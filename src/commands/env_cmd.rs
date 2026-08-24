use crate::cli::{EnvAction, EnvArgs};
use crate::config::{Config, RepoEntry};
use crate::context::AppContext;
use crate::modules::env_merge::{merge, EnvFile};
use crate::ui::{print, select};
use anyhow::{anyhow, Result};
use colored::*;
use std::fs;
use std::path::{Path, PathBuf};

pub fn run(ctx: &AppContext, args: EnvArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    let action = match args.action {
        Some(a) => a,
        None => {
            let p = select::pick_one(
                "Acción de env",
                vec!["switch".into(), "audit".into(), "list".into()],
            )?;
            match p.as_str() {
                "switch" => EnvAction::Switch {
                    repo: None,
                    example: None,
                },
                "audit" => EnvAction::Audit {
                    repos: None,
                    strict: false,
                    show_orphans: false,
                },
                _ => EnvAction::List { repo: None },
            }
        }
    };

    match action {
        EnvAction::List { repo } => list_examples(&cfg, repo),
        EnvAction::Switch { repo, example } => switch(ctx, &cfg, repo, example),
        EnvAction::Audit {
            repos,
            strict,
            show_orphans,
        } => audit(&cfg, repos, strict, show_orphans),
    }
}

fn pick_repo<'a>(cfg: &'a Config, repo: Option<String>) -> Result<&'a RepoEntry> {
    match repo {
        Some(n) => cfg
            .repo_by_name(&n)
            .ok_or_else(|| anyhow!("Repo desconocido `{}`", n)),
        None => {
            let names: Vec<String> = cfg.repos.iter().map(|r| r.name.clone()).collect();
            let chosen = select::pick_one("Repo", names)?;
            cfg.repo_by_name(&chosen)
                .ok_or_else(|| anyhow!("El repo seleccionado ya no está disponible"))
        }
    }
}

/// Find example .env files within a repo. We look in three places:
///   1. The repo root
///   2. <repo>/envs/
///   3. <repo>/.envs/
/// A file qualifies if its filename starts with `.env.example` (or `env.example`)
/// or contains `example` and starts with `.env`.
fn discover_examples(repo_path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let candidates: [PathBuf; 3] = [
        repo_path.to_path_buf(),
        repo_path.join("envs"),
        repo_path.join(".envs"),
    ];
    for dir in candidates {
        if !dir.is_dir() {
            continue;
        }
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.starts_with(".env.example") || lower.starts_with("env.example") {
                out.push(p);
            } else if lower.starts_with(".env") && lower.contains("example") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn base_env_path(repo_path: &Path) -> PathBuf {
    repo_path.join(".env")
}

fn list_examples(cfg: &Config, repo: Option<String>) -> Result<()> {
    let repo = pick_repo(cfg, repo)?;
    let found = discover_examples(&repo.path);
    print::section(&format!("Examples para [{}]", repo.name));
    if found.is_empty() {
        print::warn("No se encontraron archivos .env.example*");
        return Ok(());
    }
    for p in &found {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        print::step(name, p.display().to_string());
    }
    Ok(())
}

fn switch(
    ctx: &AppContext,
    cfg: &Config,
    repo: Option<String>,
    example: Option<String>,
) -> Result<()> {
    let repo = pick_repo(cfg, repo)?;
    let base_path = base_env_path(&repo.path);

    let examples = discover_examples(&repo.path);
    if examples.is_empty() {
        return Err(anyhow!(
            "No se encontraron archivos .env.example en {}",
            repo.path.display()
        ));
    }

    let example_path = match example {
        Some(name) => examples
            .into_iter()
            .find(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.eq_ignore_ascii_case(&name))
                    .unwrap_or(false)
            })
            .ok_or_else(|| anyhow!("Example `{}` no encontrado", name))?,
        None => {
            let labels: Vec<String> = examples
                .iter()
                .map(|p| p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string())
                .collect();
            let chosen = select::pick_one("¿Qué example usar?", labels)?;
            examples
                .into_iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map(|n| n == chosen)
                        .unwrap_or(false)
                })
                .ok_or_else(|| anyhow!("El example seleccionado ya no está disponible"))?
        }
    };

    let base = if base_path.exists() {
        EnvFile::load(&base_path)?
    } else {
        print::warn(format!(
            "{} no existe — se creará desde el example (las claves privadas quedarán vacías)",
            base_path.display()
        ));
        EnvFile::default()
    };
    let example_file = EnvFile::load(&example_path)?;
    let report = merge(&base, &example_file);

    print::section(&format!(
        "[{}] aplicando merge {} → {}",
        repo.name,
        example_path.display(),
        base_path.display()
    ));
    print::info(format!(
        "{} reemplazadas · {} preservadas-vacías · {} añadidas · {} sin cambios",
        report.replaced.len(),
        report.preserved_empty.len(),
        report.added.len(),
        report.untouched.len()
    ));
    for (k, v) in &report.replaced {
        print::step(format!("reemplazada {}", k), v.clone());
    }
    for k in &report.preserved_empty {
        print::step(format!("preservada {}", k), "(vacía en el example)");
    }
    for (k, v) in &report.added {
        print::step(format!("añadida {}", k), v.clone());
    }

    let rendered = report.merged.render();
    if ctx.dry_run {
        print::dry_run(format!(
            "se escribiría {} ({} bytes)",
            base_path.display(),
            rendered.len()
        ));
        return Ok(());
    }

    // Backup antes de sobrescribir, por si el dev quiere revertir.
    if base_path.exists() {
        let backup = base_path.with_extension("env.bak");
        fs::copy(&base_path, &backup)?;
        print::info(format!("backup → {}", backup.display()));
    }
    fs::write(&base_path, rendered)?;
    print::success(format!("escrito {}", base_path.display()));
    Ok(())
}

/// Outcome of auditing a single repo.
struct RepoAuditReport {
    repo: String,
    /// Path of the active .env (may not exist).
    base_path: PathBuf,
    /// Whether a base .env was found at all.
    base_exists: bool,
    /// Example files we considered (union of their keys).
    examples_used: Vec<PathBuf>,
    /// Keys present in examples but missing (or empty) from the active .env.
    missing: Vec<String>,
    /// Keys in .env but not declared by any example. Only populated if `show_orphans`.
    orphans: Vec<String>,
    /// True if the repo had no example files at all (nothing to compare).
    no_examples: bool,
}

/// Audit every configured repo: compare its active .env against the union of keys
/// declared in any .env.example* file. Flag any key declared by an example that
/// is absent (or empty) in the active .env.
fn audit(
    cfg: &Config,
    repos: Option<Vec<String>>,
    strict: bool,
    show_orphans: bool,
) -> Result<()> {
    let selected: Vec<&RepoEntry> = match repos {
        Some(list) => {
            let r = cfg.select_repos(&list);
            if r.is_empty() {
                return Err(anyhow!("Ningún repo coincide con la lista provista"));
            }
            r
        }
        None => cfg.repos.iter().collect(),
    };

    if selected.is_empty() {
        print::warn("No hay repositorios para auditar.");
        return Ok(());
    }

    print::section("Auditoría de variables de entorno");
    print::info(format!(
        "Revisando {} repo(s){}",
        selected.len(),
        if show_orphans { " (incluyendo huérfanas)" } else { "" }
    ));

    let mut reports: Vec<RepoAuditReport> = Vec::with_capacity(selected.len());

    for repo in &selected {
        let base_path = base_env_path(&repo.path);
        let examples = discover_examples(&repo.path);

        if examples.is_empty() {
            reports.push(RepoAuditReport {
                repo: repo.name.clone(),
                base_path,
                base_exists: base_env_path(&repo.path).exists(),
                examples_used: Vec::new(),
                missing: Vec::new(),
                orphans: Vec::new(),
                no_examples: true,
            });
            continue;
        }

        // Union of keys across every example file we found. A new variable added
        // by a teammate to *any* example will surface here.
        let mut expected: Vec<String> = Vec::new();
        for ex in &examples {
            if let Ok(ef) = EnvFile::load(ex) {
                for (k, _) in ef.as_map() {
                    if !expected.iter().any(|e| e == &k) {
                        expected.push(k);
                    }
                }
            }
        }

        let base_exists = base_path.exists();
        let base_map = if base_exists {
            EnvFile::load(&base_path)
                .map(|f| f.as_map())
                .unwrap_or_default()
        } else {
            indexmap::IndexMap::new()
        };

        // A key is "missing" when it isn't in the active .env at all,
        // OR when it's there but with an empty value (private key never filled in).
        let missing: Vec<String> = expected
            .iter()
            .filter(|k| match base_map.get(*k) {
                None => true,
                Some(v) => v.trim().is_empty(),
            })
            .cloned()
            .collect();

        let orphans: Vec<String> = if show_orphans {
            base_map
                .keys()
                .filter(|k| !expected.iter().any(|e| e == *k))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        reports.push(RepoAuditReport {
            repo: repo.name.clone(),
            base_path,
            base_exists,
            examples_used: examples,
            missing,
            orphans,
            no_examples: false,
        });
    }

    // Per-repo output.
    let mut total_missing = 0usize;
    let mut repos_with_problems = 0usize;
    for r in &reports {
        let header = format!("[{}]", r.repo);
        if r.no_examples {
            println!("\n  {} {}", header.bold(), "(sin .env.example)".bright_black());
            print::warn("  no se encontraron archivos .env.example*; nada que comparar");
            continue;
        }
        if !r.base_exists {
            println!("\n  {} {}", header.bold(), "(sin .env)".bright_black());
            print::warn(format!(
                "  no existe {}; deberías crearlo (todas las variables del example faltan)",
                r.base_path.display()
            ));
        } else {
            println!("\n  {}", header.bold());
        }

        if r.missing.is_empty() && r.orphans.is_empty() && r.base_exists {
            print::success("  todo en orden");
            continue;
        }

        if !r.missing.is_empty() {
            repos_with_problems += 1;
            total_missing += r.missing.len();
            for key in &r.missing {
                println!(
                    "  {} {} {}",
                    "✗".red().bold(),
                    format!("Falta {}", key).red().bold(),
                    format!("en el repositorio de {}", r.repo).red()
                );
            }
        }
        if show_orphans && !r.orphans.is_empty() {
            for key in &r.orphans {
                println!(
                    "  {} {} {}",
                    "?".bright_black().bold(),
                    format!("Huérfana {}", key).bright_black(),
                    "(en tu .env pero no en ningún example)".bright_black()
                );
            }
        }
        print::step(
            "examples usados",
            r.examples_used
                .iter()
                .filter_map(|p| p.file_name().and_then(|s| s.to_str()))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    // Summary.
    print::section("Resumen de auditoría");
    if total_missing == 0 {
        print::success(format!(
            "Sin variables faltantes en {} repo(s).",
            reports.iter().filter(|r| !r.no_examples).count()
        ));
    } else {
        let msg = format!(
            "{} variable(s) faltante(s) en {} repo(s).",
            total_missing, repos_with_problems
        );
        println!("  {} {}", "✗".red().bold(), msg.red().bold());
        if strict {
            return Err(anyhow!(
                "Auditoría estricta: hay {} variable(s) faltante(s)",
                total_missing
            ));
        }
    }
    Ok(())
}

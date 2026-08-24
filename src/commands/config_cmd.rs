use crate::config::{
    discover_git_dirs, Config, RepoEntry, RepoKind, BACKEND_PREFIXES, DEFAULT_BACKEND_PATH,
    DEFAULT_FRONTEND_PATH, FRONTEND_PREFIXES,
};
use crate::context::AppContext;
use crate::ui::{print, select};
use anyhow::Result;
use colored::*;
use std::path::{Path, PathBuf};

fn starts_with(p: &Path, prefix: &str) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(|n| n.starts_with(prefix))
        .unwrap_or(false)
}

pub fn run(ctx: &AppContext) -> Result<()> {
    print::section("tg config — configuración inicial");

    let existing = Config::load().ok();
    let defaults = existing.clone().unwrap_or_default();

    let dev_name_default = if defaults.dev_name.is_empty() {
        whoami_guess()
    } else {
        defaults.dev_name.clone()
    };
    let dev_name = select::ask_text("¿Cómo te llamas?", Some(&dev_name_default))?;

    let backend_root = select::ask_text(
        "Ruta raíz del backend",
        Some(
            defaults
                .backend_root
                .to_str()
                .unwrap_or(DEFAULT_BACKEND_PATH),
        ),
    )?;
    let frontend_root = select::ask_text(
        "Ruta raíz del frontend",
        Some(
            defaults
                .frontend_root
                .to_str()
                .unwrap_or(DEFAULT_FRONTEND_PATH),
        ),
    )?;
    let dev_branch = select::ask_text("Rama dev por defecto", Some(&defaults.dev_branch))?;

    let backend_root = PathBuf::from(backend_root);
    let frontend_root = PathBuf::from(frontend_root);

    let mut repos: Vec<RepoEntry> = Vec::new();

    // Discover repos under each root (one level deep, must contain `.git`, and must
    // match the prefix convention: `svc-` / `bom-` for backend, `app-` for frontend).
    let backend_found = discover_git_dirs(&backend_root, BACKEND_PREFIXES);
    let frontend_found = discover_git_dirs(&frontend_root, FRONTEND_PREFIXES);

    if backend_found.is_empty() && frontend_found.is_empty() {
        print::warn(format!(
            "No encontré repos en {} (prefijos: {}) ni en {} (prefijos: {}). \
             Puedes registrarlos manualmente.",
            backend_root.display(),
            BACKEND_PREFIXES.join(", "),
            frontend_root.display(),
            FRONTEND_PREFIXES.join(", "),
        ));
    }

    // Build a single normalized list, then partition for display.
    let all_found: Vec<(PathBuf, RepoKind)> = backend_found
        .into_iter()
        .map(|p| (p, RepoKind::Backend))
        .chain(frontend_found.into_iter().map(|p| (p, RepoKind::Frontend)))
        .collect();

    let svc_count = all_found
        .iter()
        .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "svc-"))
        .count();
    let bom_count = all_found
        .iter()
        .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "bom-"))
        .count();
    let app_count = all_found
        .iter()
        .filter(|(_, k)| *k == RepoKind::Frontend)
        .count();

    print::section("Microservicios detectados");
    print::info(format!(
        "{} svc · {} bom · {} app (total: {})",
        svc_count,
        bom_count,
        app_count,
        all_found.len()
    ));
    if svc_count > 0 {
        println!("  {}", "svc- (backend)".bright_yellow().bold());
        for (p, _) in all_found.iter().filter(|(p, k)| {
            *k == RepoKind::Backend && starts_with(p, "svc-")
        }) {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }
    if bom_count > 0 {
        println!("  {}", "bom- (backend)".bright_yellow().bold());
        for (p, _) in all_found.iter().filter(|(p, k)| {
            *k == RepoKind::Backend && starts_with(p, "bom-")
        }) {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }
    if app_count > 0 {
        println!("  {}", "app- (frontend)".bright_magenta().bold());
        for (p, _) in all_found.iter().filter(|(_, k)| *k == RepoKind::Frontend) {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }

    if !all_found.is_empty() {
        let keep_all = select::confirm(
            "¿Quieres registrarlos todos? (responde no para elegir cuáles)",
            true,
        )?;
        if keep_all {
            for (p, kind) in all_found {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("repo")
                    .to_string();
                repos.push(RepoEntry { name, path: p, kind });
            }
        } else {
            let labels: Vec<String> = all_found
                .iter()
                .map(|(p, k)| {
                    let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                    format!("[{}] {:<28} {}", k.label(), n, p.display())
                })
                .collect();
            let chosen = inquire::MultiSelect::new(
                "Selecciona los repos que quieras registrar:",
                labels.clone(),
            )
            .with_default(&(0..labels.len()).collect::<Vec<_>>())
            .with_page_size(select::page_size_for(labels.len()))
            .with_help_message(select::MULTISELECT_HELP)
            .prompt()?;
            for label in chosen {
                if let Some(idx) = labels.iter().position(|l| l == &label) {
                    let (p, kind) = all_found[idx].clone();
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("repo")
                        .to_string();
                    repos.push(RepoEntry { name, path: p, kind });
                }
            }
        }
    }

    // Optional manual additions for repos that live outside the standard roots.
    while select::confirm("¿Registrar otro repo manualmente?", false)? {
        let name = select::ask_text("  Nombre corto", None)?;
        let path = select::ask_text("  Ruta absoluta", None)?;
        let kind_label =
            select::pick_one("  Tipo", vec!["backend".into(), "frontend".into(), "other".into()])?;
        let kind = match kind_label.as_str() {
            "backend" => RepoKind::Backend,
            "frontend" => RepoKind::Frontend,
            _ => RepoKind::Unknown,
        };
        repos.push(RepoEntry {
            name,
            path: PathBuf::from(path),
            kind,
        });
    }

    let cfg = Config {
        dev_name,
        backend_root,
        frontend_root,
        repos,
        dev_branch,
        // Git/GitLab settings keep their previous values — they are edited by hand in
        // config.toml on the rare occasion they differ from the defaults.
        remote: defaults.remote.clone(),
        mr_target: defaults.mr_target.clone(),
        mr_remove_source_branch: defaults.mr_remove_source_branch,
        // Los comandos del front/storybook se editan a mano en config.toml.
        front_serve: defaults.front_serve.clone(),
        front_build: defaults.front_build.clone(),
        storybook_serve: defaults.storybook_serve.clone(),
        tasks: defaults.tasks.clone(),
        heap: defaults.heap.clone(),
    };

    if ctx.dry_run {
        print::dry_run(format!(
            "se escribiría la configuración en {}",
            Config::default_path()?.display()
        ));
        print::info(format!("repos que se guardarían: {}", cfg.repos.len()));
        return Ok(());
    }

    let name = cfg.dev_name.clone();
    let path = cfg.save()?;
    ctx.refresh_config(cfg);
    print::success(format!("configuración guardada en {}", path.display()));
    if !name.is_empty() {
        print::info(format!("¡Listo, {}! Ya puedes usar tg.", name));
    }
    Ok(())
}

/// Best-effort guess of the developer's name based on environment variables.
/// Used only as a default value the user can edit during the wizard.
fn whoami_guess() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

use crate::cli::SyncArgs;
use crate::config::RepoEntry;
use crate::context::AppContext;
use crate::modules::git::{self, Integration};
use crate::ui::print;
use crate::ui::select::{self, Scope};
use anyhow::Result;
use colored::*;

/// Result of syncing one repo, kept so the final summary can be read at a glance.
enum Outcome {
    UpToDate,
    Updated {
        commits: usize,
        stash_restored: bool,
    },
    Conflicts {
        files: Vec<String>,
        stashed: bool,
    },
    Skipped(String),
    Failed(String),
}

pub fn run(ctx: &AppContext, args: SyncArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    let source = args.from.clone().unwrap_or_else(|| cfg.dev_branch.clone());
    let remote = cfg.remote.clone();

    let (repos, scope) = select::resolve_repos_smart(
        &cfg,
        &args.scope,
        &format!("¿En qué repos traer `{}`?", source),
    )?;
    if repos.is_empty() {
        print::warn("Ningún repo seleccionado — nada por hacer.");
        return Ok(());
    }

    let verb = if args.rebase {
        "rebase sobre"
    } else {
        "merge de"
    };
    print::section(&format!(
        "Sync: {} {}/{} → tu rama actual",
        verb, remote, source
    ));
    if scope == Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — sincronizando solo ese repo (usa --all para todos)",
            repos[0].name.bold()
        ));
    }

    // Fetch everything up front, in parallel. This is where the wall-clock time goes:
    // a fetch is seconds of network latency, and doing them one at a time turns a
    // 5-second command into a minute-long one.
    let fetch_errors = if ctx.dry_run {
        Default::default()
    } else {
        if repos.len() > 1 {
            print::info(format!(
                "trayendo {}/{} de {} repos en paralelo…",
                remote,
                source,
                repos.len()
            ));
        }
        crate::ui::progress::during("Descargando cambios de los repositorios", || {
            git::fetch_many(&repos, &remote, &source)
        })
    };

    let mut results: Vec<(String, String, Outcome)> = Vec::with_capacity(repos.len());
    for repo in &repos {
        let (branch, outcome) = match fetch_errors.get(&repo.name) {
            Some(err) => (String::new(), Outcome::Failed(err.clone())),
            None => {
                let _progress = (!ctx.dry_run).then(|| {
                    crate::ui::progress::Progress::new(format!(
                        "Integrando cambios · {}",
                        repo.name
                    ))
                });
                sync_one(ctx, repo, &remote, &source, &args)
            }
        };
        report_one(&repo.name, &branch, &outcome);
        results.push((repo.name.clone(), branch, outcome));
    }

    summarize(&results, &source);

    let mut eq = format!("tg sync {}", select::scope_flags(&cfg, &repos));
    if args.from.is_some() {
        eq.push_str(&format!(" --from {}", source));
    }
    if args.rebase {
        eq.push_str(" --rebase");
    }
    select::echo_equivalent(&eq);
    Ok(())
}

fn sync_one(
    ctx: &AppContext,
    repo: &RepoEntry,
    remote: &str,
    source: &str,
    args: &SyncArgs,
) -> (String, Outcome) {
    let snap = git::snapshot(repo);
    if let Some(err) = &snap.error {
        return (String::new(), Outcome::Failed(err.clone()));
    }
    let branch = snap.branch.clone();

    if snap.detached {
        return (branch, Outcome::Skipped("HEAD desacoplado".into()));
    }
    if snap.conflicted > 0 || git::merge_in_progress(&repo.path) {
        return (
            branch,
            Outcome::Skipped("hay un merge a medias sin resolver".into()),
        );
    }
    if branch == source {
        // Already on the source branch: a plain fast-forward pull is what's wanted.
        if ctx.dry_run {
            print::dry_run(format!(
                "[{}] ya estás en `{}`: se haría fast-forward de `{}/{}`",
                repo.name, source, remote, source
            ));
            return (branch, Outcome::UpToDate);
        }
        // Already fetched above, so fast-forward the local ref without a second
        // round trip to the server.
        let before = git::head_sha(&repo.path);
        let source_ref = git::fetched_ref(&repo.path, remote, source);
        let cap = git::capture_quiet(&repo.path, &["merge", "--ff-only", &source_ref]);
        if !cap.ok() {
            return (branch, Outcome::Failed(cap.err_line()));
        }
        let after = git::head_sha(&repo.path);
        return if before == after {
            (branch, Outcome::UpToDate)
        } else {
            (
                branch,
                Outcome::Updated {
                    commits: git::count_commits(
                        &repo.path,
                        &format!("{}..HEAD", before.unwrap_or_default()),
                    ),
                    stash_restored: false,
                },
            )
        };
    }

    if ctx.dry_run {
        print::dry_run(format!(
            "[{}] se traería `{}/{}` a `{}`{}",
            repo.name,
            remote,
            source,
            branch,
            if snap.dirty() {
                " (guardando primero los cambios sin commitear)"
            } else {
                ""
            }
        ));
        return (branch, Outcome::UpToDate);
    }

    // 1) the fetch already happened in parallel before this loop
    let source_ref = git::fetched_ref(&repo.path, remote, source);

    // Nothing incoming → don't touch the working tree at all.
    if git::count_commits(&repo.path, &format!("HEAD..{}", source_ref)) == 0 {
        return (branch, Outcome::UpToDate);
    }

    // 2) stash local edits out of the way. Doing this explicitly (instead of
    //    `--autostash`) keeps a conflict from being tangled with uncommitted work.
    let mut stash_sha: Option<String> = None;
    if snap.dirty() {
        if args.no_stash {
            return (
                branch,
                Outcome::Skipped("cambios sin commitear (--no-stash)".into()),
            );
        }
        match git::stash_push(&repo.path, &format!("tg-sync {}", branch)) {
            Ok(sha) => stash_sha = sha,
            Err(e) => {
                return (
                    branch,
                    Outcome::Failed(format!("no pude guardar tus cambios: {}", e)),
                )
            }
        }
    }

    // 3) integrate
    match git::integrate(&repo.path, &source_ref, args.rebase) {
        Integration::UpToDate => {
            let restored = restore(&repo.path, &stash_sha);
            (
                branch,
                Outcome::Updated {
                    commits: 0,
                    stash_restored: restored,
                },
            )
        }
        Integration::Merged(n) => {
            let restored = restore(&repo.path, &stash_sha);
            (
                branch,
                Outcome::Updated {
                    commits: n,
                    stash_restored: restored,
                },
            )
        }
        Integration::Conflicts(files) => (
            branch,
            Outcome::Conflicts {
                files,
                stashed: stash_sha.is_some(),
            },
        ),
        Integration::Failed(e) => {
            let _ = restore(&repo.path, &stash_sha);
            (branch, Outcome::Failed(e))
        }
    }
}

/// Put stashed work back. Returns true when there was something to restore and it
/// landed cleanly.
fn restore(path: &std::path::Path, stash_sha: &Option<String>) -> bool {
    let Some(sha) = stash_sha else { return false };
    match git::stash_apply(path, sha) {
        git::StashApply::Applied => {
            git::stash_drop_by_sha(path, sha);
            true
        }
        _ => false,
    }
}

fn report_one(repo: &str, branch: &str, outcome: &Outcome) {
    let head = if branch.is_empty() {
        repo.to_string()
    } else {
        format!("{} ({})", repo, branch)
    };
    match outcome {
        Outcome::UpToDate => println!(
            "  {} {} {}",
            "•".bright_black(),
            head.bold(),
            "ya al día".bright_black()
        ),
        Outcome::Updated {
            commits,
            stash_restored,
        } => {
            let msg = if *commits == 0 {
                "actualizado".to_string()
            } else {
                format!("+{} commit(s) de dev", commits)
            };
            println!("  {} {} {}", "✓".green().bold(), head.bold(), msg.green());
            if *stash_restored {
                print::detail("tus cambios sin commitear se restauraron");
            }
        }
        Outcome::Conflicts { files, stashed } => {
            println!(
                "  {} {} {}",
                "✗".red().bold(),
                head.bold(),
                "CONFLICTOS".red().bold()
            );
            for f in files.iter().take(10) {
                print::detail(format!("· {}", f));
            }
            if files.len() > 10 {
                print::detail(format!("… y {} más", files.len() - 10));
            }
            if *stashed {
                print::detail(
                    "tus cambios sin commitear quedaron a salvo en el stash (`git stash list`)",
                );
            }
        }
        Outcome::Skipped(why) => {
            println!(
                "  {} {} {}",
                "-".yellow().bold(),
                head.bold(),
                format!("saltado: {}", why).yellow()
            )
        }
        Outcome::Failed(e) => {
            println!("  {} {} {}", "✗".red().bold(), head.bold(), e.red())
        }
    }
}

fn summarize(results: &[(String, String, Outcome)], source: &str) {
    let updated = results
        .iter()
        .filter(|(_, _, o)| matches!(o, Outcome::Updated { .. }))
        .count();
    let uptodate = results
        .iter()
        .filter(|(_, _, o)| matches!(o, Outcome::UpToDate))
        .count();
    let conflicts: Vec<&str> = results
        .iter()
        .filter(|(_, _, o)| matches!(o, Outcome::Conflicts { .. }))
        .map(|(r, _, _)| r.as_str())
        .collect();
    let failed: Vec<&str> = results
        .iter()
        .filter(|(_, _, o)| matches!(o, Outcome::Failed(_) | Outcome::Skipped(_)))
        .map(|(r, _, _)| r.as_str())
        .collect();

    print::section("Resumen");
    print::info(format!(
        "{} actualizados · {} ya al día · {} con conflictos · {} sin tocar",
        updated,
        uptodate,
        conflicts.len(),
        failed.len()
    ));
    if !conflicts.is_empty() {
        print::error(format!(
            "resuelve los conflictos en: {}",
            conflicts.join(", ")
        ));
        print::hint("edita los archivos, `git add` y `git commit` — luego repite `tg sync`");
        print::hint("o descarta la integración con `git merge --abort`");
    } else if updated > 0 {
        print::success(format!("`{}` integrado en tus ramas", source));
    }
}

use crate::cli::PrArgs;
use crate::config::{Config, RepoEntry};
use crate::context::AppContext;
use crate::modules::git::{self, Integration};
use crate::modules::gitlab::{self, MrOutcome, MrRequest};
use crate::ui::{print, select};
use anyhow::Result;
use colored::*;

/// A repo that passed verification and is ready to be published.
struct Ready<'a> {
    repo: &'a RepoEntry,
    branch: String,
    commits: Vec<String>,
    /// Files never added to git — they will NOT be part of the MR, which is a classic
    /// way to publish a branch that does not build.
    untracked: usize,
}

/// A repo that cannot be published yet, and why.
struct Blocked {
    repo: String,
    branch: String,
    reason: String,
    conflicts: Vec<String>,
}

pub fn run(ctx: &AppContext, args: PrArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    let target = args.target.clone().unwrap_or_else(|| cfg.mr_target_branch());
    let remote = cfg.remote.clone();

    let (repos, scope) = select::resolve_repos_smart(
        &cfg,
        &args.scope,
        "¿De qué repos publicar la merge request?",
    )?;
    if repos.is_empty() {
        print::warn("Ningún repo seleccionado — nada por hacer.");
        return Ok(());
    }
    if scope == select::Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — solo ese repo (usa --all o --repos para más)",
            repos[0].name.bold()
        ));
    }

    // ── Fase 1: traer `target` y verificar que todo integre limpio ───────────
    print::section(&format!(
        "1/2 · Verificando contra {}/{}",
        remote, target
    ));
    if args.no_sync {
        print::warn("--no-sync: se omite la verificación contra dev (no recomendado)");
    }

    // Same reasoning as `tg sync`: get the network latency out of the way in parallel
    // before doing the local, sequential work.
    let fetch_errors = if ctx.dry_run {
        Default::default()
    } else {
        if repos.len() > 1 {
            print::info(format!(
                "trayendo {}/{} de {} repos en paralelo…",
                remote,
                target,
                repos.len()
            ));
        }
        git::fetch_many(&repos, &remote, &target)
    };

    let mut ready: Vec<Ready> = Vec::new();
    let mut blocked: Vec<Blocked> = Vec::new();

    for repo in &repos {
        if let Some(err) = fetch_errors.get(&repo.name) {
            println!(
                "  {} {} {}",
                "✗".red().bold(),
                repo.name.bold(),
                err.red()
            );
            blocked.push(Blocked {
                repo: repo.name.clone(),
                branch: String::new(),
                reason: err.clone(),
                conflicts: vec![],
            });
            continue;
        }
        match verify_one(ctx, repo, &remote, &target, args.no_sync) {
            Ok(r) => {
                println!(
                    "  {} {} {}",
                    "✓".green().bold(),
                    format!("{} ({})", r.repo.name, r.branch).bold(),
                    format!("{} commit(s) listos", r.commits.len()).green()
                );
                if r.untracked > 0 {
                    print::detail(format!(
                        "⚠ {} archivo(s) sin trackear NO irán en la MR (`git add` si hacen falta)",
                        r.untracked
                    ));
                }
                ready.push(r);
            }
            Err(b) => {
                let icon = if b.conflicts.is_empty() { "-".yellow() } else { "✗".red() };
                println!(
                    "  {} {} {}",
                    icon.bold(),
                    format!("{} ({})", b.repo, b.branch).bold(),
                    b.reason.yellow()
                );
                for f in b.conflicts.iter().take(10) {
                    print::detail(format!("· {}", f));
                }
                if b.conflicts.len() > 10 {
                    print::detail(format!("… y {} más", b.conflicts.len() - 10));
                }
                blocked.push(b);
            }
        }
    }

    let with_conflicts: Vec<&Blocked> = blocked.iter().filter(|b| !b.conflicts.is_empty()).collect();
    if !with_conflicts.is_empty() {
        print::section("Conflictos");
        print::error(format!(
            "{} repo(s) no pueden publicarse hasta resolver conflictos con `{}`",
            with_conflicts.len(),
            target
        ));
        for b in &with_conflicts {
            print::info(format!("{}: {} archivo(s)", b.repo, b.conflicts.len()));
        }
        print::hint("resuelve, `git add` y `git commit`, luego vuelve a lanzar `tg pr`");
        print::hint("o descarta la integración con `git merge --abort`");
    }

    if args.check {
        print::section("Resumen (--check)");
        print::info(format!(
            "{} listos para MR · {} bloqueados",
            ready.len(),
            blocked.len()
        ));
        // Be explicit: verifying means dev was actually merged into the branch. The
        // working tree is not the same as before this command ran.
        if !args.no_sync && !ctx.dry_run {
            print::info(format!(
                "`{}` quedó integrado en las ramas verificadas (no se hizo push ni MR)",
                target
            ));
        }
        return Ok(());
    }

    if ready.is_empty() {
        print::warn("Ningún repo quedó listo para publicar.");
        return Ok(());
    }

    // Partial publishing is allowed but never silent: a feature split across
    // microservices is usually meant to land together.
    if !blocked.is_empty()
        && !ctx.confirm(
            &format!(
                "{} repo(s) quedaron fuera. ¿Publicar las MRs de los {} que sí están listos?",
                blocked.len(),
                ready.len()
            ),
            false,
        )?
    {
        print::info("Cancelado — no se publicó nada.");
        return Ok(());
    }

    // ── Fase 2: título, push y merge request ────────────────────────────────
    let title = resolve_title(ctx, &args, &ready)?;

    print::section(&format!("2/2 · Publicando {} merge request(s)", ready.len()));
    let mut outcomes: Vec<(String, MrOutcome)> = Vec::new();

    for r in &ready {
        let description = args
            .description
            .clone()
            .unwrap_or_else(|| build_description(&r.commits, &r.branch, &target));

        let req = MrRequest {
            target: target.clone(),
            title: title.clone(),
            description,
            draft: args.draft,
            remove_source_branch: cfg.mr_remove_source_branch,
        };

        print::info(format!("{} → push + MR…", r.repo.name.bold()));
        let outcome = gitlab::push_and_open_mr(&r.repo.path, &remote, &r.branch, &req, ctx.dry_run);
        report_mr(&r.repo.name, &outcome);
        outcomes.push((r.repo.name.clone(), outcome));
    }

    summarize(&outcomes, &blocked, &title, &target, &cfg);

    let mut eq = format!("tg pr {}", select::scope_flags(&cfg, &repos));
    eq.push_str(&format!(" --title {}", select::quote(&title)));
    if args.target.is_some() {
        eq.push_str(&format!(" --target {}", target));
    }
    if args.draft {
        eq.push_str(" --draft");
    }
    select::echo_equivalent(&eq);
    Ok(())
}

/// Bring `target` into the repo's branch and confirm the result is publishable.
fn verify_one<'a>(
    ctx: &AppContext,
    repo: &'a RepoEntry,
    remote: &str,
    target: &str,
    no_sync: bool,
) -> std::result::Result<Ready<'a>, Blocked> {
    let snap = git::snapshot(repo);
    let branch = snap.branch.clone();
    let block = |reason: &str, conflicts: Vec<String>| Blocked {
        repo: repo.name.clone(),
        branch: branch.clone(),
        reason: reason.to_string(),
        conflicts,
    };

    if let Some(e) = &snap.error {
        return Err(block(e, vec![]));
    }
    if snap.detached {
        return Err(block("HEAD desacoplado — cambia a una rama primero", vec![]));
    }
    if snap.branch == target {
        return Err(block(
            &format!("estás en `{}`, no hay rama de feature que publicar", target),
            vec![],
        ));
    }
    if snap.conflicted > 0 || git::merge_in_progress(&repo.path) {
        return Err(block(
            "hay un merge a medias — resuélvelo antes de publicar",
            git::conflicted_files(&repo.path),
        ));
    }
    // `git commit` is deliberately outside this CLI's remit, so uncommitted work is
    // a hard stop rather than something we guess at.
    if snap.tracked_changes() > 0 {
        return Err(block(
            &format!(
                "{} archivo(s) sin commitear — haz commit primero (o `tg park`)",
                snap.tracked_changes()
            ),
            vec![],
        ));
    }

    if ctx.dry_run {
        return Ok(Ready {
            repo,
            branch,
            commits: vec!["(dry-run)".into()],
            untracked: snap.untracked,
        });
    }

    // The fetch already happened in parallel before this loop.
    let target_ref = git::fetched_ref(&repo.path, remote, target);

    if !no_sync {
        match git::integrate(&repo.path, &target_ref, false) {
            Integration::UpToDate | Integration::Merged(_) => {}
            Integration::Conflicts(files) => {
                return Err(Blocked {
                    repo: repo.name.clone(),
                    branch,
                    reason: format!("CONFLICTOS con {} — {} archivo(s)", target, files.len()),
                    conflicts: files,
                });
            }
            Integration::Failed(e) => return Err(block(&e, vec![])),
        }
    }

    let commits = git::commit_subjects(&repo.path, &format!("{}..HEAD", target_ref), 50);
    if commits.is_empty() {
        return Err(block(
            &format!("sin commits nuevos respecto a `{}` — nada que publicar", target),
            vec![],
        ));
    }

    Ok(Ready {
        repo,
        branch,
        commits,
        untracked: snap.untracked,
    })
}

fn resolve_title(ctx: &AppContext, args: &PrArgs, ready: &[Ready]) -> Result<String> {
    if let Some(t) = &args.title {
        return Ok(t.clone());
    }
    let derived = gitlab::title_from_branch(&ready[0].branch);
    if ctx.assume_yes || ctx.dry_run {
        return Ok(derived);
    }
    select::ask_text("Título de la merge request", Some(&derived))
}

/// Build the MR body.
///
/// Deliberately one line: git rejects newlines inside a push option value, so the
/// description has to read well as a single sentence. Commits are joined with `·`.
fn build_description(commits: &[String], branch: &str, target: &str) -> String {
    const MAX: usize = 12;
    let shown: Vec<&str> = commits.iter().take(MAX).map(String::as_str).collect();
    let mut d = format!("`{}` → `{}`. Cambios: {}", branch, target, shown.join(" · "));
    if commits.len() > MAX {
        d.push_str(&format!(" · … y {} commit(s) más", commits.len() - MAX));
    }
    d.push_str(&format!(
        ". — Abierta con `tg pr`; `{}` ya integrado sin conflictos.",
        target
    ));
    d
}

fn report_mr(repo: &str, outcome: &MrOutcome) {
    match outcome {
        MrOutcome::Ready { url, existed } => {
            let tag = if *existed { "MR ya abierta" } else { "MR creada" };
            println!("  {} {} {}", "✓".green().bold(), repo.bold(), tag.green());
            println!("    {}", url.bright_cyan().underline());
        }
        MrOutcome::PushedOnly { hint, manual_url } => {
            println!("  {} {} {}", "!".yellow().bold(), repo.bold(), hint.yellow());
            if let Some(u) = manual_url {
                println!("    {}", u.bright_cyan().underline());
            }
        }
        MrOutcome::Failed(e) => {
            println!("  {} {} {}", "✗".red().bold(), repo.bold(), e.red());
        }
    }
}

fn summarize(
    outcomes: &[(String, MrOutcome)],
    blocked: &[Blocked],
    title: &str,
    target: &str,
    _cfg: &Config,
) {
    let created = outcomes
        .iter()
        .filter(|(_, o)| matches!(o, MrOutcome::Ready { .. }))
        .count();
    let failed: Vec<&str> = outcomes
        .iter()
        .filter(|(_, o)| matches!(o, MrOutcome::Failed(_)))
        .map(|(r, _)| r.as_str())
        .collect();

    print::section("Resumen");
    print::info(format!("\"{}\" → `{}`", title, target));
    if created > 0 {
        print::success(format!("{} merge request(s) listas en GitLab", created));
    }
    if !failed.is_empty() {
        print::error(format!("falló el push en: {}", failed.join(", ")));
    }
    if !blocked.is_empty() {
        print::warn(format!(
            "{} repo(s) pendientes: {}",
            blocked.len(),
            blocked
                .iter()
                .map(|b| b.repo.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

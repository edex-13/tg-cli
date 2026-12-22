use crate::cli::PrArgs;
use crate::config::{Config, RepoEntry};
use crate::context::AppContext;
use crate::modules::features::{self, Feature, FeatureStore};
use crate::modules::git::{self, Integration};
use crate::modules::gitlab::{self, MrOutcome, MrRequest};
use crate::ui::{print, select};
use anyhow::{anyhow, ensure, Result};
use colored::*;
use std::io::IsTerminal;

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

    let selected_feature = resolve_feature(&cfg, &args)?;
    let target = args.target.clone().unwrap_or_else(|| {
        selected_feature
            .as_ref()
            .map(|feature| feature.base.clone())
            .unwrap_or_else(|| cfg.mr_target_branch())
    });
    let remote = cfg.remote.clone();

    let feature_repositories = selected_feature
        .as_ref()
        .map(|feature| resolve_feature_repositories(ctx, &cfg, feature))
        .transpose()?;
    let (repos, scope) = if let Some(repositories) = &feature_repositories {
        (
            repositories.iter().collect::<Vec<_>>(),
            select::Scope::Picked,
        )
    } else {
        select::resolve_repos_smart(
            &cfg,
            &args.scope,
            "¿De qué repos publicar la merge request?",
        )?
    };
    if repos.is_empty() {
        print::warn("Ningún repo seleccionado — nada por hacer.");
        return Ok(());
    }
    if let Some(feature) = &selected_feature {
        if ctx.dry_run {
            for repository in &repos {
                print::dry_run(format!(
                    "{}: verificar `{}` contra {}/{}{}",
                    repository.name,
                    feature.branch,
                    remote,
                    target,
                    if args.check {
                        ""
                    } else {
                        " y abrir su merge request"
                    }
                ));
            }
            return Ok(());
        }
    }
    if scope == select::Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — solo ese repo (usa --all o --repos para más)",
            repos[0].name.bold()
        ));
    }

    let snapshots = crate::ui::progress::during("Leyendo ramas y cambios", || git::scan(&repos));
    print::section("Ramas actuales");
    crate::commands::status_cmd::render_table(&snapshots, &cfg.dev_branch);

    // ── Fase 1: traer `target` y verificar que todo integre limpio ───────────
    print::section(&format!("1/2 · Verificando contra {}/{}", remote, target));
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
        crate::ui::progress::during("Descargando cambios para verificar la MR", || {
            git::fetch_many(&repos, &remote, &target)
        })
    };

    let mut ready: Vec<Ready> = Vec::new();
    let mut blocked: Vec<Blocked> = Vec::new();

    for (repo, snapshot) in repos.iter().zip(&snapshots) {
        if let Some(err) = fetch_errors.get(&repo.name) {
            println!(
                "  {} {} {}",
                "✗".red().bold(),
                format!("{} ({})", repo.name, snapshot.branch).bold(),
                err.red()
            );
            blocked.push(Blocked {
                repo: repo.name.clone(),
                branch: snapshot.branch.clone(),
                reason: err.clone(),
                conflicts: vec![],
            });
            continue;
        }
        match verify_one(
            ctx,
            repo,
            &remote,
            &target,
            args.no_sync,
            selected_feature
                .as_ref()
                .map(|feature| feature.branch.as_str()),
        ) {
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
                let icon = if b.conflicts.is_empty() {
                    "-".yellow()
                } else {
                    "✗".red()
                };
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

    let with_conflicts: Vec<&Blocked> =
        blocked.iter().filter(|b| !b.conflicts.is_empty()).collect();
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

    print::section(&format!(
        "2/2 · Publicando {} merge request(s)",
        ready.len()
    ));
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
        let outcome = {
            let _progress = (!ctx.dry_run).then(|| {
                crate::ui::progress::Progress::new(format!("Publicando MR · {}", r.repo.name))
            });
            gitlab::push_and_open_mr(&r.repo.path, &remote, &r.branch, &req, ctx.dry_run)
        };
        report_mr(&r.repo.name, &outcome);
        outcomes.push((r.repo.name.clone(), outcome));
    }

    summarize(&outcomes, &blocked, &title, &target, &cfg);

    let mut eq = if let Some(feature) = &selected_feature {
        format!("tg pr --feature {}", select::quote(&feature.branch))
    } else {
        format!("tg pr {}", select::scope_flags(&cfg, &repos))
    };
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

fn resolve_feature(config: &Config, arguments: &PrArgs) -> Result<Option<Feature>> {
    if arguments.feature.is_none()
        && (arguments.scope.is_explicit() || !std::io::stdin().is_terminal())
    {
        return Ok(None);
    }
    let store = FeatureStore::load()?;
    if let Some(name) = arguments.feature.as_deref() {
        return Ok(Some(store.find(config, name)?.clone()));
    }
    let features = store.available(config);
    if features.is_empty() {
        return Ok(None);
    }
    let mut options: Vec<String> = features
        .iter()
        .map(|feature| crate::commands::flow_cmd::feature_label(feature))
        .collect();
    const REPOSITORIES: &str = "Elegir repositorios directamente…";
    options.push(REPOSITORIES.into());
    let selected = select::pick_one("¿Qué feature publicas?", options.clone())?;
    if selected == REPOSITORIES {
        return Ok(None);
    }
    let index = options
        .iter()
        .position(|option| option == &selected)
        .ok_or_else(|| anyhow!("feature seleccionada no disponible"))?;
    Ok(Some(features[index].clone()))
}

fn resolve_feature_repositories(
    ctx: &AppContext,
    config: &Config,
    selected_feature: &Feature,
) -> Result<Vec<RepoEntry>> {
    let mut feature = selected_feature.clone();
    let progress = crate::ui::progress::during("Buscando repos usados en la feature", || {
        features::inspect(config, &feature)
    });
    if features::discover(&mut feature, &progress) && !ctx.dry_run {
        let mut store = FeatureStore::load()?;
        store.upsert(feature.clone());
        store.save()?;
    }
    crate::commands::flow_cmd::show_progress(&feature, &progress);
    let errors: Vec<_> = progress
        .repositories
        .iter()
        .filter(|repository| repository.error.is_some())
        .map(|repository| repository.repository.name.as_str())
        .collect();
    ensure!(
        errors.is_empty(),
        "no se puede verificar la feature en: {}. Revisa `tg flow status --feature {}`",
        errors.join(", "),
        feature.branch
    );
    let used: Vec<_> = progress
        .repositories
        .iter()
        .filter(|repository| repository.has_work(&feature.branch))
        .collect();
    for repository in &used {
        ensure!(
            repository.snapshot.branch == feature.branch || !repository.snapshot.dirty(),
            "{} tiene cambios en `{}`; guárdalos antes de cambiar a `{}`",
            repository.repository.name,
            repository.snapshot.branch,
            feature.branch
        );
        ensure!(
            !repository.snapshot.detached,
            "{} tiene HEAD separado; cambia a `{}` antes de publicar",
            repository.repository.name,
            feature.branch
        );
    }
    if !ctx.dry_run {
        for repository in &used {
            if repository.snapshot.branch != feature.branch {
                print::info(format!(
                    "{}: cambiando a {}",
                    repository.repository.name, feature.branch
                ));
                ensure!(
                    git::run_one(
                        &repository.repository.path,
                        &["switch", "--", &feature.branch],
                        false
                    )?,
                    "no se pudo cambiar de rama en {}",
                    repository.repository.name
                );
            }
        }
    }
    Ok(used
        .into_iter()
        .map(|repository| repository.repository.clone())
        .collect())
}

#[cfg(test)]
mod feature_tests {
    use super::*;
    use crate::modules::features::tests::{commit, run, start, TestWorkspace};

    #[test]
    fn feature_scope_skips_unused_repos_and_switches_only_clean_used_branches() {
        let workspace = TestWorkspace::new();
        let used = workspace.repository("used");
        let unused = workspace.repository("unused");
        let config = workspace.config(&[used.clone(), unused.clone()]);
        let mut feature = Feature::new(&config, "feature/login", "dev");
        feature.track(start(&used, &feature));
        feature.track(start(&unused, &feature));
        std::fs::write(used.path.join("tracked.txt"), "login\n").unwrap();
        commit(&used, "Login");
        run(&used, &["switch", "dev"]);
        run(&unused, &["switch", "dev"]);
        let context = AppContext::new(false, true);
        let repositories = resolve_feature_repositories(&context, &config, &feature).unwrap();
        assert_eq!(repositories.len(), 1);
        assert_eq!(repositories[0].name, "used");
        assert_eq!(git::snapshot(&used).branch, feature.branch);
        assert_eq!(git::snapshot(&unused).branch, "dev");
    }

    #[test]
    fn feature_scope_checks_all_worktrees_before_changing_any_branch() {
        let workspace = TestWorkspace::new();
        let first = workspace.repository("first");
        let second = workspace.repository("second");
        let config = workspace.config(&[first.clone(), second.clone()]);
        let mut feature = Feature::new(&config, "feature/login", "dev");
        for repository in [&first, &second] {
            feature.track(start(repository, &feature));
            std::fs::write(repository.path.join("tracked.txt"), "login\n").unwrap();
            commit(repository, "Login");
            run(repository, &["switch", "dev"]);
        }
        std::fs::write(second.path.join("tracked.txt"), "unrelated dirty work\n").unwrap();
        let context = AppContext::new(false, true);
        assert!(resolve_feature_repositories(&context, &config, &feature).is_err());
        assert_eq!(git::snapshot(&first).branch, "dev");
        assert_eq!(git::snapshot(&second).branch, "dev");
    }

    #[test]
    fn feature_scope_dry_run_never_switches_branches() {
        let workspace = TestWorkspace::new();
        let repository = workspace.repository("service");
        let config = workspace.config(&[repository.clone()]);
        let mut feature = Feature::new(&config, "feature/login", "dev");
        feature.track(start(&repository, &feature));
        std::fs::write(repository.path.join("tracked.txt"), "login\n").unwrap();
        commit(&repository, "Login");
        run(&repository, &["switch", "dev"]);
        let context = AppContext::new(true, true);
        assert_eq!(
            resolve_feature_repositories(&context, &config, &feature)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(git::snapshot(&repository).branch, "dev");
    }
}

/// Bring `target` into the repo's branch and confirm the result is publishable.
fn verify_one<'a>(
    ctx: &AppContext,
    repo: &'a RepoEntry,
    remote: &str,
    target: &str,
    no_sync: bool,
    expected_branch: Option<&str>,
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
        return Err(block(
            "HEAD desacoplado — cambia a una rama primero",
            vec![],
        ));
    }
    if expected_branch.is_some_and(|expected| expected != branch) {
        return Err(block(
            &format!(
                "la rama cambió durante la operación; se esperaba `{}`",
                expected_branch.unwrap_or_default()
            ),
            vec![],
        ));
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
    // Publishing requires an explicit commit; never stage or commit local work here.
    if snap.tracked_changes() > 0 {
        return Err(block(
            &format!(
                "{} archivo(s) sin commitear — prepara los cambios y haz commit primero",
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
            &format!(
                "sin commits nuevos respecto a `{}` — nada que publicar",
                target
            ),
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
    let mut d = format!(
        "`{}` → `{}`. Cambios: {}",
        branch,
        target,
        shown.join(" · ")
    );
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
            let tag = if *existed {
                "MR ya abierta"
            } else {
                "MR creada"
            };
            println!("  {} {} {}", "✓".green().bold(), repo.bold(), tag.green());
            println!("    {}", url.bright_cyan().underline());
        }
        MrOutcome::PushedOnly { hint, manual_url } => {
            println!(
                "  {} {} {}",
                "!".yellow().bold(),
                repo.bold(),
                hint.yellow()
            );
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

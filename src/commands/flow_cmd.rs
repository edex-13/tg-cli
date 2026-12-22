use crate::cli::{FlowAction, FlowArgs, PrArgs, ScopeArgs};
use crate::config::{Config, RepoEntry};
use crate::context::AppContext;
use crate::modules::features::{self, Feature, FeatureProgress, FeatureStore};
use crate::modules::git;
use crate::ui::{print, select};
use anyhow::{anyhow, ensure, Result};
use colored::Colorize;

pub fn run(ctx: &AppContext, args: FlowArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    let action = match args.action {
        Some(a) => a,
        None => {
            let pick = select::pick_one(
                "¿Qué flujo?",
                vec![
                    "init-feature (iniciar funcionalidad desde dev)".into(),
                    "init-hotfix (corrección urgente desde otra rama)".into(),
                    "init-resolve-bug (corregir un error)".into(),
                    "add (añadir repos a una feature)".into(),
                    "status (ver repos de una feature)".into(),
                    "finish (verificar dev + abrir merge request)".into(),
                ],
            )?;
            match pick.as_str() {
                "init-feature (iniciar funcionalidad desde dev)" => FlowAction::InitFeature {
                    name: None,
                    scope: ScopeArgs::default(),
                },
                "init-hotfix (corrección urgente desde otra rama)" => FlowAction::InitHotfix {
                    name: None,
                    base: None,
                    scope: ScopeArgs::default(),
                },
                "init-resolve-bug (corregir un error)" => FlowAction::InitResolveBug {
                    name: None,
                    base: None,
                    scope: ScopeArgs::default(),
                },
                "add (añadir repos a una feature)" => FlowAction::Add {
                    feature: None,
                    scope: ScopeArgs::default(),
                },
                "status (ver repos de una feature)" => FlowAction::Status { feature: None },
                _ => FlowAction::Finish(PrArgs {
                    scope: ScopeArgs::default(),
                    feature: None,
                    title: None,
                    description: None,
                    target: None,
                    draft: false,
                    no_sync: false,
                    check: false,
                }),
            }
        }
    };

    match action {
        FlowAction::Add { feature, scope } => {
            let mut store = FeatureStore::load()?;
            let feature = choose_feature(&cfg, &store, feature.as_deref())?;
            let repositories =
                select::resolve_repos(&cfg, &scope, "¿Qué repos añades a la feature?")?;
            attach_repositories(ctx, &cfg, &mut store, feature, &repositories)
        }
        FlowAction::Status { feature } => {
            let mut store = FeatureStore::load()?;
            if store.available(&cfg).is_empty() {
                print::info("No hay features registradas en este proyecto. Inicia una con `tg flow init-feature`.");
                return Ok(());
            }
            let mut feature = choose_feature(&cfg, &store, feature.as_deref())?;
            let progress = crate::ui::progress::during("Buscando cambios de la feature", || {
                features::inspect(&cfg, &feature)
            });
            if features::discover(&mut feature, &progress) && !ctx.dry_run {
                store.upsert(feature.clone());
                store.save()?;
            }
            show_progress(&feature, &progress);
            Ok(())
        }
        FlowAction::InitFeature { name, scope } => {
            let base = cfg.dev_branch.clone();
            init_branch(ctx, &cfg, "feature", &base, name, &scope)
        }
        FlowAction::InitHotfix { name, base, scope } => {
            let base = resolve_base(base, &cfg, "Rama base del hotfix")?;
            init_branch(ctx, &cfg, "hotfix", &base, name, &scope)
        }
        FlowAction::InitResolveBug { name, base, scope } => {
            let base = resolve_base(base, &cfg, "Rama base del resolve-bug")?;
            init_branch(ctx, &cfg, "resolve-bug", &base, name, &scope)
        }
        // `finish` is the mirror of `init-*`: same mental model, opposite end of the
        // feature. It is the same code path as the top-level `tg pr`.
        FlowAction::Finish(pr_args) => crate::commands::pr_cmd::run(ctx, pr_args),
    }
}

fn resolve_base(base: Option<String>, cfg: &Config, prompt: &str) -> Result<String> {
    if let Some(b) = base {
        return Ok(b);
    }
    // Offer common candidates plus the configured dev branch, plus free-text.
    let mut options = vec![cfg.dev_branch.clone(), "main".into(), "master".into()];
    options.dedup();
    options.push("<otra…>".into());
    let pick = select::pick_one(prompt, options)?;
    if pick == "<otra…>" {
        select::ask_text("Escribe el nombre de la rama base", None)
    } else {
        Ok(pick)
    }
}

fn init_branch(
    ctx: &AppContext,
    cfg: &Config,
    prefix: &str,
    base: &str,
    name: Option<String>,
    scope_args: &ScopeArgs,
) -> Result<()> {
    let branch_name = match name {
        Some(n) => n,
        None => select::ask_text(&format!("Nombre de la rama de {}", prefix), None)?,
    };
    let full_branch = format!("{}/{}", prefix, slugify(&branch_name));
    ensure!(
        !slugify(&branch_name).is_empty(),
        "el nombre de la feature no puede estar vacío"
    );
    let validation = git::capture(
        &std::env::current_dir()?,
        &["check-ref-format", "--branch", &full_branch],
    )?;
    ensure!(validation.ok(), "nombre de rama inválido: {}", full_branch);

    let (selected, scope): (Vec<&RepoEntry>, _) =
        select::resolve_repos_smart(cfg, scope_args, "¿A qué repos aplicar?")?;
    if selected.is_empty() {
        print::warn("Ningún repo seleccionado — cancelando.");
        return Ok(());
    }
    if scope == select::Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — solo ese repo (usa --all o --repos para más)",
            selected[0].name
        ));
    }

    let mut store = FeatureStore::load()?;
    let feature = store
        .available(cfg)
        .into_iter()
        .find(|feature| feature.branch == full_branch)
        .cloned()
        .unwrap_or_else(|| Feature::new(cfg, &full_branch, base));
    ensure!(
        feature.base == base,
        "{} ya está registrada desde {}; usa `tg flow add` para añadir repos",
        feature.branch,
        feature.base
    );
    attach_repositories(ctx, cfg, &mut store, feature, &selected)?;

    let mut eq = format!(
        "tg flow init-{} --name {} {}",
        prefix,
        select::quote(&branch_name),
        select::scope_flags(cfg, &selected)
    );
    if prefix != "feature" {
        eq.push_str(&format!(" --base {}", base));
    }
    select::echo_equivalent(&eq);
    Ok(())
}

pub(crate) fn choose_feature(
    config: &Config,
    store: &FeatureStore,
    name: Option<&str>,
) -> Result<Feature> {
    if let Some(name) = name {
        return Ok(store.find(config, name)?.clone());
    }
    let available = store.available(config);
    ensure!(
        !available.is_empty(),
        "no hay features registradas; inicia una con `tg flow init-feature`"
    );
    let labels: Vec<String> = available
        .iter()
        .map(|feature| feature_label(feature))
        .collect();
    let selected = select::pick_one("Feature", labels.clone())?;
    let index = labels
        .iter()
        .position(|label| label == &selected)
        .ok_or_else(|| anyhow!("feature seleccionada no disponible"))?;
    Ok(available[index].clone())
}

pub(crate) fn feature_label(feature: &Feature) -> String {
    format!(
        "{} · {} repos vinculados",
        feature.branch,
        feature.repositories.len()
    )
}

fn attach_repositories(
    ctx: &AppContext,
    config: &Config,
    store: &mut FeatureStore,
    mut feature: Feature,
    repositories: &[&RepoEntry],
) -> Result<()> {
    if repositories.is_empty() {
        print::info("Ningún repo seleccionado.");
        return Ok(());
    }
    print::section(format!("{} · desde {}", feature.branch, feature.base));
    if !ctx.dry_run {
        store.upsert(feature.clone());
        store.save()?;
    }
    let mut failures = Vec::new();
    let mut attached = 0;
    for repository in repositories {
        print::section(&repository.name);
        match features::attach(repository, &feature, &config.remote, ctx.dry_run) {
            Ok(tracked) => {
                attached += 1;
                feature.track(tracked);
                if !ctx.dry_run {
                    store.upsert(feature.clone());
                    store.save()?;
                }
            }
            Err(error) => {
                print::error(format!("{}: {:#}", repository.name, error));
                failures.push(repository.name.clone());
            }
        }
    }
    print::info(format!(
        "{}: {} de {} repos {}",
        feature.branch,
        attached,
        repositories.len(),
        if ctx.dry_run {
            "planificados"
        } else {
            "vinculados"
        }
    ));
    print::hint(format!(
        "`tg flow status --feature {}` · `tg pr --feature {}`",
        select::quote(&feature.branch),
        select::quote(&feature.branch)
    ));
    ensure!(failures.is_empty(), "no se incorporaron: {}. Los repos correctos quedaron registrados; repite `tg flow add` con los pendientes", failures.join(", "));
    Ok(())
}

pub(crate) fn show_progress(feature: &Feature, progress: &FeatureProgress) {
    print::section(format!("{} · base {}", feature.branch, feature.base));
    let mut used = 0;
    let mut errors = 0;
    for repository in &progress.repositories {
        let status = if let Some(error) = &repository.error {
            errors += 1;
            format!("! {}", error).bright_red().to_string()
        } else if repository.has_work(&feature.branch) {
            used += 1;
            let mut details = vec![format!("{} commit(s)", repository.commits)];
            if repository.snapshot.branch == feature.branch && repository.snapshot.dirty() {
                details.push("cambios sin commit".into());
            }
            if repository.snapshot.branch != feature.branch {
                details.push(format!("ahora en {}", repository.snapshot.branch));
            }
            format!("● {}", details.join(" · "))
                .bright_yellow()
                .to_string()
        } else {
            "✓ sin trabajo · se omite del PR".green().to_string()
        };
        println!(
            "  {}  {}",
            print::pad(&repository.repository.name, 24),
            status
        );
    }
    print::info(format!(
        "{} con trabajo · {} sin trabajo · {} con error",
        used,
        progress.repositories.len() - used - errors,
        errors
    ));
    if !progress.other_changes.is_empty() {
        print::hint(format!("Cambios en otras ramas: {}. Para vincularlos: `tg flow add --feature {} --repos <repos>`", progress.other_changes.iter().map(|repository| repository.name.as_str()).collect::<Vec<_>>().join(", "), select::quote(&feature.branch)));
    }
}

/// Branch-safe slug: keep letters, digits, dot, underscore, dash; collapse the rest to '-'.
fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_dash = false;
    for ch in input.trim().chars() {
        let keep = ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/');
        if keep {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::features::tests::{commit, TestWorkspace};

    #[test]
    fn flow_persists_initial_and_late_membership_and_dry_run_writes_nothing() {
        let workspace = TestWorkspace::new();
        let used = workspace.repository("used");
        let unused = workspace.repository("unused");
        let late = workspace.repository("late");
        for repository in [&used, &unused, &late] {
            workspace.origin(repository);
        }
        let config = workspace.config(&[used.clone(), unused.clone(), late.clone()]);
        let feature = Feature::new(&config, "feature/login", "dev");
        let path = workspace.0.join("features.json");
        let mut store = FeatureStore::load_from(&path).unwrap();
        let context = AppContext::new(false, true);
        attach_repositories(&context, &config, &mut store, feature, &[&used, &unused]).unwrap();
        let loaded = FeatureStore::load_from(&path).unwrap();
        let feature = loaded.find(&config, "login").unwrap().clone();
        assert_eq!(feature.repositories.len(), 2);
        std::fs::write(used.path.join("tracked.txt"), "login\n").unwrap();
        commit(&used, "Login");
        attach_repositories(&context, &config, &mut store, feature, &[&late]).unwrap();
        std::fs::write(late.path.join("new-file.txt"), "late work\n").unwrap();
        let loaded = FeatureStore::load_from(&path).unwrap();
        let feature = loaded.find(&config, "login").unwrap();
        let progress = features::inspect(&config, feature);
        assert_eq!(feature.repositories.len(), 3);
        assert_eq!(
            progress
                .repositories
                .iter()
                .filter(|repository| repository.has_work(&feature.branch))
                .count(),
            2
        );

        let preview_path = workspace.0.join("preview-features.json");
        let mut preview_store = FeatureStore::load_from(&preview_path).unwrap();
        let preview = Feature::new(&config, "feature/preview", "dev");
        attach_repositories(
            &AppContext::new(true, true),
            &config,
            &mut preview_store,
            preview,
            &[&unused],
        )
        .unwrap();
        assert!(!preview_path.exists());
        assert!(!git::rev_exists(&unused.path, "refs/heads/feature/preview"));
    }
}

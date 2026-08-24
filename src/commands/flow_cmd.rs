use crate::cli::{FlowAction, FlowArgs, PrArgs, ScopeArgs};
use crate::config::{Config, RepoEntry};
use crate::context::AppContext;
use crate::modules::git;
use crate::ui::{print, select};
use anyhow::Result;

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
                    "init-feature".into(),
                    "init-hotfix".into(),
                    "init-resolve-bug".into(),
                    "finish (verificar dev + abrir merge request)".into(),
                ],
            )?;
            match pick.as_str() {
                "init-feature" => FlowAction::InitFeature {
                    name: None,
                    scope: ScopeArgs::default(),
                },
                "init-hotfix" => FlowAction::InitHotfix {
                    name: None,
                    base: None,
                    scope: ScopeArgs::default(),
                },
                "init-resolve-bug" => FlowAction::InitResolveBug {
                    name: None,
                    base: None,
                    scope: ScopeArgs::default(),
                },
                _ => FlowAction::Finish(PrArgs {
                    scope: ScopeArgs::default(),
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

    print::section(&format!("Creando `{}` desde `{}`", full_branch, base));

    for repo in &selected {
        print::section(&format!("[{}]", repo.name));

        // 1) checkout base
        git::run_one(&repo.path, &["checkout", base], ctx.dry_run)?;
        // 2) pull base to stay current — non-destructive enough; surfaces fast-forward issues early
        git::run_one(&repo.path, &["pull", "--ff-only"], ctx.dry_run)?;
        // 3) create + switch to the new branch
        git::run_one(&repo.path, &["checkout", "-b", &full_branch], ctx.dry_run)?;
    }

    print::section("Resumen");
    if ctx.dry_run {
        print::info(format!(
            "se crearía `{}` en {} repo(s)",
            full_branch,
            selected.len()
        ));
    } else {
        print::success(format!(
            "se creó `{}` en {} repo(s)",
            full_branch,
            selected.len()
        ));
    }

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

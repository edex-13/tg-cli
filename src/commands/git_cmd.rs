use crate::cli::GitArgs;
use crate::context::AppContext;
use crate::modules::git;
use crate::ui::{print, select};
use anyhow::Result;

/// tg's own flags must precede the git arguments, because everything after the
/// operation is forwarded to git verbatim. Catching the mix-up here beats sending
/// `--all` to git and letting it fail with something cryptic.
fn check_flag_order(args: &GitArgs) -> Result<()> {
    const TG_FLAGS: &[&str] = &["--all", "--repos", "--dry-run", "--yes"];
    if let Some(found) = args
        .passthrough
        .iter()
        .find(|a| TG_FLAGS.iter().any(|f| *a == f || a.starts_with(&format!("{}=", f))))
    {
        let op = args.operation.as_deref().unwrap_or("<op>");
        let rest: Vec<&str> = args
            .passthrough
            .iter()
            .filter(|a| a != &found)
            .map(String::as_str)
            .collect();
        anyhow::bail!(
            "`{}` es un flag de tg, no de git, y va antes de la operación.\n  \
             Escribe:  tg git {} {} {}",
            found,
            found,
            op,
            rest.join(" ")
        );
    }
    Ok(())
}

pub fn run(ctx: &AppContext, args: GitArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    check_flag_order(&args)?;

    let op = match args.operation {
        Some(o) => o,
        None => select::pick_one(
            "¿Qué operación de git?",
            git::ALLOWED_OPS.iter().map(|s| s.to_string()).collect(),
        )?,
    };

    git::validate_op(&op)?;

    let (repos, scope) = select::resolve_repos_smart(
        &cfg,
        &args.scope,
        &format!("¿A qué repos aplicar `git {}`?", op),
    )?;
    if scope == select::Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — solo ese repo (usa --all o --repos para más)",
            repos[0].name
        ));
    }

    let argv = git::build_args(&op, &args.passthrough);
    let outcomes = if git::is_parallel_safe(&op) && repos.len() > 1 {
        print::info(format!("ejecutando en {} repos en paralelo…", repos.len()));
        git::run_on_repos_parallel(&repos, &argv, ctx.dry_run)
    } else {
        git::run_on_repos(&repos, &argv, ctx.dry_run)?
    };

    // A "1/1 completado" summary under a single repo is noise, not information.
    let ok = outcomes.iter().filter(|o| o.ok).count();
    let total = outcomes.len();
    if total > 1 {
        print::section("Resumen");
        if ctx.dry_run {
            print::info(format!("{}/{} repos planificados (dry-run)", total, total));
        } else {
            print::info(format!("{}/{} repos completados", ok, total));
        }
    }

    let mut eq = format!("tg git {} {}", select::scope_flags(&cfg, &repos), op);
    if !args.passthrough.is_empty() {
        eq.push(' ');
        eq.push_str(&args.passthrough.join(" "));
    }
    select::echo_equivalent(&eq);
    Ok(())
}

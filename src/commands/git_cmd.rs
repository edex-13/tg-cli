use crate::cli::GitArgs;
use crate::context::AppContext;
use crate::modules::git;
use crate::ui::{print, select};
use anyhow::Result;

/// tg's own flags must precede the git arguments, because everything after the
/// operation is forwarded to git verbatim. Catching the mix-up here beats sending
/// a misplaced scope flag to git. `add` and `commit` accept `--all` and `--dry-run`.
fn check_flag_order(args: &GitArgs) -> Result<()> {
    const TG_FLAGS: &[&str] = &["--all", "--repos", "--dry-run", "--yes"];
    let operation = args.arguments.first().map(String::as_str).unwrap_or("<op>");
    // Commit messages and option values may themselves look like tg flags.
    if operation.eq_ignore_ascii_case("commit") {
        return Ok(());
    }
    let operation_supports_shared_flags = operation.eq_ignore_ascii_case("add");
    if let Some(found) = args
        .arguments
        .iter()
        .skip(1)
        .take_while(|argument| argument.as_str() != "--")
        .filter(|argument| {
            !(operation_supports_shared_flags && matches!(argument.as_str(), "--all" | "--dry-run"))
        })
        .find(|a| {
            TG_FLAGS
                .iter()
                .any(|f| *a == f || a.starts_with(&format!("{}=", f)))
        })
    {
        let rest: Vec<&str> = args
            .arguments
            .iter()
            .skip(1)
            .filter(|a| a != &found)
            .map(String::as_str)
            .collect();
        anyhow::bail!(
            "`{}` es un flag de tg, no de git, y va antes de la operación.\n  \
             Escribe:  tg git {} {} {}",
            found,
            found,
            operation,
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

    let (operation, git_arguments) = match args.arguments.split_first() {
        Some((operation, git_arguments)) => (operation.clone(), git_arguments),
        None => (choose_operation()?, [].as_slice()),
    };

    git::validate_op(&operation)?;

    let (repos, scope) = select::resolve_repos_smart(
        &cfg,
        &args.scope,
        &format!("¿A qué repos aplicar `git {}`?", operation),
    )?;
    if scope == select::Scope::Cwd {
        print::info(format!(
            "estás dentro de {} — solo ese repo (usa --all o --repos para más)",
            repos[0].name
        ));
    }

    let argv = git::build_args(&operation, git_arguments);
    let outcomes = if git::is_parallel_safe(&operation) && repos.len() > 1 {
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

    let mut eq = format!("tg git {} {}", select::scope_flags(&cfg, &repos), operation);
    if !git_arguments.is_empty() {
        eq.push(' ');
        eq.push_str(
            &git_arguments
                .iter()
                .map(|argument| select::quote(argument))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    select::echo_equivalent(&eq);
    anyhow::ensure!(
        ok == total,
        "Git falló en {} de {} repositorios; revisa la salida anterior",
        total - ok,
        total
    );
    Ok(())
}

fn choose_operation() -> Result<String> {
    let labels = git::ALLOWED_OPS
        .iter()
        .map(|operation| {
            let description = match *operation {
                "status" => "ver archivos modificados",
                "add" => "preparar archivos para commit",
                "commit" => "guardar cambios preparados",
                "pull" => "descargar e integrar cambios",
                "fetch" => "actualizar referencias remotas",
                "push" => "subir commits al remoto",
                "stash" => "guardar cambios temporalmente",
                "checkout" | "switch" => "cambiar de rama",
                "branch" => "ver y administrar ramas",
                "log" => "ver historial de commits",
                "diff" => "ver diferencias de archivos",
                "merge" => "integrar otra rama",
                _ => "",
            };
            format!("{operation:9} {description}")
        })
        .collect::<Vec<_>>();
    let selected = select::pick_one("¿Qué operación de Git?", labels.clone())?;
    let index = labels
        .iter()
        .position(|label| label == &selected)
        .expect("selected Git operation");
    Ok(git::ALLOWED_OPS[index].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    fn parse_git(arguments: &[&str]) -> GitArgs {
        let cli = Cli::try_parse_from(arguments).unwrap();
        match cli.command.unwrap() {
            Command::Git(arguments) => arguments,
            command => panic!("expected git arguments, got {command:?}"),
        }
    }

    #[test]
    fn add_all_is_forwarded_without_changing_the_repo_scope() {
        let arguments = parse_git(&["tg", "git", "--repos", "svc-auth", "add", "--all"]);
        assert_eq!(arguments.scope.repos, Some(vec!["svc-auth".into()]));
        assert!(!arguments.scope.all);
        assert_eq!(arguments.arguments, ["add", "--all"]);
        assert!(check_flag_order(&arguments).is_ok());
    }

    #[test]
    fn commit_preserves_messages_and_git_options() {
        let arguments = parse_git(&[
            "tg",
            "git",
            "--all",
            "commit",
            "--all",
            "-m",
            "Fix login validation",
            "-m",
            "Preserve the configured author and signing options.",
        ]);
        assert!(arguments.scope.all);
        assert_eq!(
            arguments.arguments,
            [
                "commit",
                "--all",
                "-m",
                "Fix login validation",
                "-m",
                "Preserve the configured author and signing options."
            ]
        );
        assert!(check_flag_order(&arguments).is_ok());
    }

    #[test]
    fn add_preserves_paths_after_the_git_separator() {
        let arguments = parse_git(&["tg", "git", "--all", "add", "--", "--repos"]);
        assert_eq!(arguments.arguments, ["add", "--", "--repos"]);
        assert!(check_flag_order(&arguments).is_ok());
    }

    #[test]
    fn add_and_commit_can_use_gits_dry_run() {
        for operation in ["add", "commit"] {
            let arguments = parse_git(&["tg", "git", "--all", operation, "--dry-run"]);
            assert!(arguments.scope.all);
            assert_eq!(arguments.arguments, [operation, "--dry-run"]);
            assert!(check_flag_order(&arguments).is_ok());
        }
    }

    #[test]
    fn commit_messages_can_look_like_tg_flags() {
        for message in ["--all", "--repos", "--dry-run", "--yes"] {
            let arguments = parse_git(&["tg", "git", "--all", "commit", "-m", message]);
            assert_eq!(arguments.arguments, ["commit", "-m", message]);
            assert!(check_flag_order(&arguments).is_ok());
        }
    }

    #[test]
    fn misplaced_scope_flags_still_report_the_correct_order() {
        for arguments in [
            vec!["tg", "git", "stash", "pop", "--all"],
            vec!["tg", "git", "add", "--repos", "svc-auth", "."],
        ] {
            let error = check_flag_order(&parse_git(&arguments)).unwrap_err();
            assert!(error.to_string().contains("va antes de la operación"));
        }
    }
}

//! Clean, finite validation builds. Kept separate from startup and database operations.
use crate::cli::UpArgs;
use crate::config::Config;
use crate::context::AppContext;
use crate::modules::services::{self, Runner, Service};
use crate::modules::{exe, maven, state::State};
use crate::ui::print;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const NPM_EXECUTABLES: &[&str] = &["npm.cmd", "npm.bat", "npm"];
const ANGULAR_EXECUTABLES: &[&str] = &["ng.cmd", "ng.bat", "ng"];
const FRONTEND_OUTPUTS: &[&str] = &["dist", "storybook-static"];

#[derive(Debug)]
struct BuildTarget {
    name: String,
    directory: PathBuf,
    runner: Runner,
}

pub fn run(context: &AppContext, config: &Config, arguments: &UpArgs) -> Result<()> {
    anyhow::ensure!(
        !arguments.tenant && !arguments.skip_build,
        "--build no admite --tenant ni --skip-build"
    );
    let targets = build_targets(context, config, arguments)?;
    anyhow::ensure!(
        !targets.is_empty(),
        "ningún servicio seleccionado para compilar"
    );
    // Validate every target before cleaning or installing anything.
    for target in &targets {
        validate_target(target)?;
    }
    print::section(&format!(
        "Compilación limpia · {} proyecto(s)",
        targets.len()
    ));
    let started = Instant::now();
    for target in &targets {
        build_target(target, context.dry_run)
            .with_context(|| format!("falló la compilación de {}", target.name))?;
    }
    if !context.dry_run {
        print::success(format!(
            "{} proyecto(s) compilados desde cero en {:.1}s",
            targets.len(),
            started.elapsed().as_secs_f64()
        ));
    }
    Ok(())
}

fn build_targets(
    context: &AppContext,
    config: &Config,
    arguments: &UpArgs,
) -> Result<Vec<BuildTarget>> {
    let bom_directory = maven::bom_directory(&config.backend_root);
    if arguments
        .service
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case("bom"))
    {
        return Ok(vec![BuildTarget {
            name: "BOM".into(),
            directory: bom_directory,
            runner: Runner::Maven,
        }]);
    }
    let selected = select_services(context, arguments)?;
    let mut targets = Vec::new();
    if selected
        .iter()
        .any(|service| service.runner == Runner::Maven)
        && bom_directory.is_dir()
    {
        targets.push(BuildTarget {
            name: "BOM".into(),
            directory: bom_directory,
            runner: Runner::Maven,
        });
    }
    for service in selected {
        let directory = service.path(&config.backend_root, &config.frontend_root);
        if !targets
            .iter()
            .any(|target| target.directory == directory && target.runner == service.runner)
        {
            targets.push(BuildTarget {
                name: service.alias,
                directory,
                runner: service.runner,
            });
        }
    }
    Ok(targets)
}

fn select_services(context: &AppContext, arguments: &UpArgs) -> Result<Vec<Service>> {
    let mut available = services::all();
    // A custom tg.toml defines its complete service set, including any migration job.
    if services::project_root().is_none()
        && !available.iter().any(|service| service.alias == "tenant")
    {
        available.push(services::tenant());
    }
    let resolve = |name: &str| {
        available
            .iter()
            .find(|service| service.alias.eq_ignore_ascii_case(name))
            .cloned()
            .map(Ok)
            .unwrap_or_else(|| services::resolve(name))
    };
    if let Some(name) = &arguments.service {
        return Ok(vec![resolve(name)?]);
    }
    let names = if let Some(names) = &arguments.only {
        Some(names.clone())
    } else if arguments.core || arguments.with.is_some() || arguments.last {
        let mut names: Vec<String> = available
            .iter()
            .filter(|service| service.core)
            .map(|service| service.alias.clone())
            .collect();
        if let Some(extra) = &arguments.with {
            names.extend(extra.clone());
        } else if arguments.last {
            names.extend(State::load_for(context.project_manifest()).last_services);
        }
        Some(names)
    } else {
        None
    };
    let Some(names) = names else {
        return Ok(available);
    };
    let mut selected = Vec::new();
    for name in names {
        let service = resolve(&name)?;
        if !selected
            .iter()
            .any(|selected: &Service| selected.alias == service.alias)
        {
            selected.push(service);
        }
    }
    selected.sort_by_key(|service| {
        available
            .iter()
            .position(|entry| entry.alias == service.alias)
            .unwrap_or(usize::MAX)
    });
    Ok(selected)
}

fn validate_target(target: &BuildTarget) -> Result<()> {
    let manifest = target.directory.join(if target.runner == Runner::Maven {
        "pom.xml"
    } else {
        "package.json"
    });
    anyhow::ensure!(
        manifest.is_file(),
        "falta {} para compilar {}",
        manifest.display(),
        target.name
    );
    if target.runner != Runner::Maven {
        let package: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&manifest)?)
            .with_context(|| format!("package.json inválido: {}", manifest.display()))?;
        for script in frontend_scripts(target.runner) {
            anyhow::ensure!(
                package["scripts"][*script]
                    .as_str()
                    .is_some_and(|command| !command.trim().is_empty()),
                "falta el script `{}` en {}",
                script,
                manifest.display()
            );
        }
    }
    Ok(())
}

fn frontend_scripts(runner: Runner) -> &'static [&'static str] {
    match runner {
        Runner::Storybook => &["build", "build-storybook"],
        Runner::Npm => &["build"],
        Runner::Maven => &[],
    }
}

fn build_target(target: &BuildTarget, dry_run: bool) -> Result<()> {
    print::step(&target.name, target.directory.display().to_string());
    if target.runner == Runner::Maven {
        return run_command(
            &target.directory,
            maven::EXECUTABLES,
            maven::CLEAN_BUILD_ARGUMENTS,
            dry_run,
        );
    }
    for output in FRONTEND_OUTPUTS {
        clean_output(&target.directory, output, dry_run)?;
    }
    for script in frontend_scripts(target.runner) {
        clean_output(&target.directory, "node_modules/.cache", dry_run)?;
        // Let Angular read its own JSON/JSONC config, including a custom cache path.
        // Repeat for Storybook so it cannot reuse the preceding library build either.
        if target.directory.join("angular.json").is_file() {
            run_command(
                &target.directory,
                ANGULAR_EXECUTABLES,
                &["cache", "clean"],
                dry_run,
            )?;
        }
        run_command(
            &target.directory,
            NPM_EXECUTABLES,
            &["run", script],
            dry_run,
        )?;
    }
    Ok(())
}

fn clean_output(directory: &Path, output: &str, dry_run: bool) -> Result<()> {
    let path = directory.join(output);
    if dry_run {
        print::dry_run(format!("borrar {}", path.display()));
        Ok(())
    } else {
        remove_generated_directory(directory, &path)
    }
}

fn run_command(
    directory: &Path,
    candidates: &[&str],
    arguments: &[&str],
    dry_run: bool,
) -> Result<()> {
    let description = format!(
        "{} {} en {}",
        candidates[0],
        arguments.join(" "),
        directory.display()
    );
    if dry_run {
        print::dry_run(description);
        return Ok(());
    }
    let executable = exe::resolve_in(Some(directory), candidates)
        .ok_or_else(|| anyhow!(exe::missing_message(candidates)))?;
    print::info(&description);
    let status = Command::new(executable)
        .args(arguments)
        .current_dir(directory)
        .env("CI", "true")
        .env("NX_SKIP_NX_CACHE", "true")
        .env("NX_SKIP_REMOTE_CACHE", "true")
        .status()
        .with_context(|| format!("no pude ejecutar {}", description))?;
    anyhow::ensure!(
        status.success(),
        "{} terminó con código {}",
        description,
        status.code().unwrap_or(1)
    );
    Ok(())
}

/// Resolve before deletion: refuse links/junctions that escape the selected project.
fn remove_generated_directory(directory: &Path, generated_path: &Path) -> Result<()> {
    if !generated_path.try_exists()? {
        return Ok(());
    }
    let project_root = directory.canonicalize()?;
    let resolved_path = generated_path.canonicalize()?;
    anyhow::ensure!(
        resolved_path.starts_with(&project_root) && resolved_path != project_root,
        "la carpeta generada sale del proyecto: {}",
        generated_path.display()
    );
    std::fs::remove_dir_all(generated_path)
        .with_context(|| format!("no pude limpiar {}", generated_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::modules::features::tests::TestWorkspace;
    use clap::Parser;

    fn build_arguments() -> UpArgs {
        UpArgs {
            build: true,
            ..Default::default()
        }
    }

    fn write_fixture(directory: &Path, relative_path: &str, contents: &str) {
        let destination = directory.join(relative_path);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::write(destination, contents).unwrap();
    }

    #[test]
    fn build_flags_parse_and_reject_startup_side_effects() {
        for flag in ["--build", "--build-only"] {
            assert!(Cli::try_parse_from(["tg", "up", flag]).is_ok());
            assert!(Cli::try_parse_from(["tg", "up", "pos", flag]).is_ok());
            assert!(Cli::try_parse_from(["tg", "up", flag, "--all"]).is_ok());
            for conflict in ["--tenant", "--skip-build"] {
                assert!(Cli::try_parse_from(["tg", "up", flag, conflict]).is_err());
            }
        }
    }

    #[test]
    fn selection_defaults_to_all_including_tenant_and_keeps_explicit_scope() {
        services::reset_services();
        let context = AppContext::new(true, false);
        let selected = select_services(&context, &build_arguments()).unwrap();
        assert_eq!(selected.len(), services::all().len() + 1);
        assert!(selected.iter().any(|service| service.alias == "tenant"));
        let selected = select_services(
            &context,
            &UpArgs {
                only: Some(vec!["pos".into(), "tenant".into(), "pos".into()]),
                ..build_arguments()
            },
        )
        .unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|service| service.alias.as_str())
                .collect::<Vec<_>>(),
            ["pos", "tenant"]
        );
    }

    #[test]
    fn custom_project_keeps_its_declared_services_and_tenant_path() {
        let workspace = TestWorkspace::new();
        write_fixture(
            &workspace.0,
            "tg.toml",
            "[services.tenant]\ndir = 'custom-migrations'\n[services.front]\nrunner = 'npm'\n",
        );
        services::init(Some(&workspace.0)).unwrap();
        let context = AppContext::new_with_project(true, false, Some(&workspace.0));
        let selected = select_services(&context, &build_arguments()).unwrap();
        assert_eq!(selected.len(), 2);
        let selected = select_services(
            &context,
            &UpArgs {
                service: Some("tenant".into()),
                ..build_arguments()
            },
        )
        .unwrap();
        assert_eq!(selected[0].dir, "custom-migrations");
        services::reset_services();
    }

    #[test]
    fn plan_builds_shared_dependencies_first_and_dry_run_preserves_outputs() {
        services::reset_services();
        let workspace = TestWorkspace::new();
        let config = workspace.config(&[]);
        for relative_path in ["bom/pom.xml", "svc-pos/pom.xml", "svc-pos/target/old.class"] {
            write_fixture(&workspace.0, relative_path, "unchanged");
        }
        let context = AppContext::new(true, false);
        let arguments = UpArgs {
            service: Some("pos".into()),
            ..build_arguments()
        };
        let targets = build_targets(&context, &config, &arguments).unwrap();
        assert_eq!(
            targets
                .iter()
                .map(|target| target.name.as_str())
                .collect::<Vec<_>>(),
            ["BOM", "pos"]
        );
        run(&context, &config, &arguments).unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.0.join("svc-pos/target/old.class")).unwrap(),
            "unchanged"
        );
    }

    #[test]
    fn frontend_only_does_not_require_backend_or_bom_and_preserves_files_in_dry_run() {
        services::reset_services();
        let workspace = TestWorkspace::new();
        let config = Config {
            backend_root: workspace.0.join("absent"),
            frontend_root: workspace.0.clone(),
            ..Config::default()
        };
        let directory = workspace.0.join("app-gestion-servicios-alimentacion");
        write_fixture(
            &directory,
            "package.json",
            r#"{"scripts":{"build":"ng build"}}"#,
        );
        for relative_path in [
            "angular.json",
            "dist/old.js",
            ".angular/cache/old",
            "node_modules/.cache/old",
        ] {
            write_fixture(&directory, relative_path, "unchanged");
        }
        let context = AppContext::new(true, false);
        let arguments = UpArgs {
            service: Some("front".into()),
            ..build_arguments()
        };
        let targets = build_targets(&context, &config, &arguments).unwrap();
        assert_eq!(targets.len(), 1);
        run(&context, &config, &arguments).unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.join("dist/old.js")).unwrap(),
            "unchanged"
        );
        assert_eq!(
            std::fs::read_to_string(directory.join(".angular/cache/old")).unwrap(),
            "unchanged"
        );
    }

    #[test]
    fn cleanup_refuses_the_project_root_and_directories_outside_it() {
        let workspace = TestWorkspace::new();
        let project = workspace.0.join("project");
        write_fixture(&project, "dist/old.js", "old");
        write_fixture(&workspace.0, "outside/keep.txt", "keep");
        assert!(remove_generated_directory(&project, &project).is_err());
        assert!(remove_generated_directory(&project, &workspace.0.join("outside")).is_err());
        remove_generated_directory(&project, &project.join("dist")).unwrap();
        assert!(!project.join("dist").exists());
        assert!(workspace.0.join("outside/keep.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn build_only_executes_clean_commands_and_propagates_failure_without_starting() {
        services::reset_services();
        let workspace = TestWorkspace::new();
        let config = workspace.config(&[]);
        for directory in ["bom", "svc-pos"] {
            write_fixture(&workspace.0.join(directory), "pom.xml", "fixture");
            write_fixture(
                &workspace.0.join(directory),
                "mvnw.cmd",
                "@echo off\r\necho %*>> commands.txt\r\nexit /b 0\r\n",
            );
        }
        let context = AppContext::new(false, false);
        context.refresh_config(config.clone());
        let arguments = UpArgs {
            service: Some("pos".into()),
            ..build_arguments()
        };
        crate::commands::up_cmd::run(&context, arguments).unwrap();
        for directory in ["bom", "svc-pos"] {
            let commands =
                std::fs::read_to_string(workspace.0.join(directory).join("commands.txt")).unwrap();
            assert!(commands.starts_with("clean install"));
            assert!(commands.contains("-Dmaven.build.cache.enabled=false"));
            assert!(commands.contains("-Dmaven.test.skip=false"));
            assert!(!commands.contains("spring-boot:run"));
        }
        write_fixture(&workspace.0.join("bom"), "mvnw.cmd", "@exit /b 17\r\n");
        write_fixture(&workspace.0.join("svc-pos"), "commands.txt", "must-not-run");
        let error = run(
            &context,
            &config,
            &UpArgs {
                service: Some("pos".into()),
                ..build_arguments()
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("17"));
        assert_eq!(
            std::fs::read_to_string(workspace.0.join("svc-pos/commands.txt")).unwrap(),
            "must-not-run"
        );
    }

    #[cfg(windows)]
    #[test]
    fn storybook_builds_library_then_catalogue_with_cache_cleaning_and_stops_on_error() {
        let workspace = TestWorkspace::new();
        write_fixture(
            &workspace.0,
            "package.json",
            r#"{"scripts":{"build":"ng build","build-storybook":"ng run ui:build-storybook"}}"#,
        );
        write_fixture(&workspace.0, "angular.json", "{}");
        write_fixture(&workspace.0, "dist/stale.js", "old");
        write_fixture(&workspace.0, "node_modules/.cache/old", "old");
        write_fixture(&workspace.0, "npm.cmd", "@echo off\r\necho npm %*>> commands.txt\r\nif exist dist\\stale.js exit /b 8\r\nif exist node_modules\\.cache\\old exit /b 9\r\nexit /b 0\r\n");
        write_fixture(
            &workspace.0,
            "ng.cmd",
            "@echo off\r\necho ng %*>> commands.txt\r\nexit /b 0\r\n",
        );
        let target = BuildTarget {
            name: "storybook".into(),
            directory: workspace.0.clone(),
            runner: Runner::Storybook,
        };
        validate_target(&target).unwrap();
        build_target(&target, false).unwrap();
        let commands = std::fs::read_to_string(workspace.0.join("commands.txt")).unwrap();
        assert_eq!(
            commands.lines().collect::<Vec<_>>(),
            [
                "ng cache clean",
                "npm run build",
                "ng cache clean",
                "npm run build-storybook"
            ]
        );
        write_fixture(&workspace.0, "commands.txt", "");
        write_fixture(&workspace.0, "ng.cmd", "@exit /b 23\r\n");
        assert!(build_target(&target, false).is_err());
        assert_eq!(
            std::fs::read_to_string(workspace.0.join("commands.txt")).unwrap(),
            ""
        );
    }
}

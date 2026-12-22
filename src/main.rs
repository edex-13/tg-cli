mod cli;
mod commands;
mod config;
mod context;
mod modules;
mod ui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command};
use context::AppContext;
use modules::{project_config, services};

fn main() {
    if let Err(err) = run() {
        if ui::select::is_cancelled(&err) {
            return;
        }
        ui::print::error(&format!("{:#}", err));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    ui::theme::initialize();
    let cli = Cli::parse();

    if let Some(Command::Project { action }) = &cli.command {
        return commands::project_cmd::run(action.as_ref(), cli.dry_run, cli.yes);
    }
    if matches!(cli.command, Some(Command::ShellInit)) {
        return commands::back_cmd::shell_init();
    }
    let config = config::Config::load()?;
    let cwd = std::env::current_dir()?;
    let selected_project = if let Some(requested) = &cli.project {
        Some(project_config::resolve_manifest(&config, requested, &cwd)?)
    } else {
        config
            .active_project
            .clone()
            .or_else(|| project_config::discover(&cwd))
            .or_else(|| project_config::discover(&config.backend_root))
    };
    let project_override = selected_project.as_deref();
    let machine_output = matches!(cli.command, Some(Command::Back { .. }));
    let discovered = services::init(project_override)?;
    let ctx = AppContext::new_with_project(cli.dry_run, cli.yes, project_override);
    if let (false, Some(path), Some(project)) =
        (machine_output, discovered.as_deref(), ctx.project_config())
    {
        let name = project_config::registered_profile(&config, path)
            .map(|(name, _)| name.to_owned())
            .unwrap_or_else(|| project_config::project_name(path, project));
        ui::print::info(format!("Proyecto · {name}"));
    }

    if cli.dry_run && !machine_output {
        ui::print::dry_run_banner();
    }

    match cli.command {
        None => commands::interactive::run(&ctx),
        Some(Command::Config {
            section: Some(section),
        }) => commands::config_cmd::run_section(&ctx, section),
        Some(Command::Config { section: None }) => commands::config_cmd::run(&ctx),
        Some(Command::Project { .. }) => {
            unreachable!("los proyectos se gestionan antes de cargar el activo")
        }
        Some(Command::Back { print }) => commands::back_cmd::run(&ctx, print),
        Some(Command::ShellInit) => unreachable!("la integración de shell se procesa al principio"),
        Some(Command::Git(args)) => commands::git_cmd::run(&ctx, args),
        Some(Command::Status(args)) => commands::status_cmd::run(&ctx, args),
        Some(Command::Sync(args)) => commands::sync_cmd::run(&ctx, args),
        Some(Command::Pr(args)) => commands::pr_cmd::run(&ctx, args),
        Some(Command::Up(args)) => commands::up_cmd::run(&ctx, args),
        Some(Command::Flow(args)) => commands::flow_cmd::run(&ctx, args),
    }
}

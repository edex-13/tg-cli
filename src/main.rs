mod cli;
mod config;
mod context;
mod commands;
mod modules;
mod ui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command};
use context::AppContext;
use modules::services;

fn main() {
    if let Err(err) = run() {
        ui::print::error(&format!("{:#}", err));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    let project_override = cli.project.as_deref();
    let discovered = services::init(project_override)?;
    if let Some(ref path) = discovered {
        let name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("proyecto");
        ui::print::info(format!("Proyecto: {}", name));
    }

    let ctx = AppContext::new_with_project(cli.dry_run, cli.yes, project_override);

    if cli.dry_run {
        ui::print::dry_run_banner();
    }

    match cli.command {
        None => commands::interactive::run(&ctx),
        Some(Command::Config) => commands::config_cmd::run(&ctx),
        Some(Command::Git(args)) => commands::git_cmd::run(&ctx, args),
        Some(Command::Status(args)) => commands::status_cmd::run(&ctx, args),
        Some(Command::Sync(args)) => commands::sync_cmd::run(&ctx, args),
        Some(Command::Pr(args)) => commands::pr_cmd::run(&ctx, args),
        Some(Command::Park(args)) => commands::park_cmd::run(&ctx, args),
        Some(Command::Parked) => commands::park_cmd::list(),
        Some(Command::Resume(args)) => commands::park_cmd::resume(&ctx, args),
        Some(Command::Up(args)) => commands::up_cmd::run(&ctx, args),
        Some(Command::Flow(args)) => commands::flow_cmd::run(&ctx, args),
        Some(Command::Env(args)) => commands::env_cmd::run(&ctx, args),
    }
}

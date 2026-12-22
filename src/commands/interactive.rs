use crate::cli::{FlowArgs, GitArgs, PrArgs, ScopeArgs, SyncArgs, UpArgs};
use crate::commands::{config_cmd, flow_cmd, git_cmd, pr_cmd, status_cmd, sync_cmd, up_cmd};
use crate::config::Config;
use crate::context::AppContext;
use crate::ui::{print, select};
use anyhow::Result;

const MENU_STATUS: &str = "status   ver ramas, cambios y sincronización";
const MENU_UP: &str = "up       levantar y administrar servicios";
const MENU_GIT: &str = "git      ejecutar Git en varios repos";
const MENU_SYNC: &str = "sync     traer dev a mi rama";
const MENU_PR: &str = "pr       verificar y abrir merge request";
const MENU_FLOW: &str = "flow     crear rama o cerrar feature";
const MENU_CONFIG: &str = "config   configurar rutas y preferencias";
const MENU_EXIT: &str = "salir";

pub fn run(ctx: &AppContext) -> Result<()> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!(
            "`tg` abre un menú interactivo. Usa `tg status`, `tg git --all status` o `tg --help`."
        );
    }
    if !Config::exists() {
        config_cmd::run_section(ctx, crate::cli::ConfigCommand::Repos)?;
    }
    print::section("TechGrow · servicios y repositorios");
    let mut previous_choice = 0;
    let options: Vec<String> = [
        MENU_STATUS,
        MENU_UP,
        MENU_GIT,
        MENU_SYNC,
        MENU_PR,
        MENU_FLOW,
        MENU_CONFIG,
        MENU_EXIT,
    ]
    .iter()
    .map(|label| label.to_string())
    .collect();
    loop {
        let choice = match select::pick_one_at("¿Qué necesitas?", options.clone(), previous_choice)
        {
            Ok(choice) => choice,
            Err(error) if select::is_cancelled(&error) => break,
            Err(error) => return Err(error),
        };
        previous_choice = options
            .iter()
            .position(|option| option == &choice)
            .unwrap_or(0);
        let result = match choice.as_str() {
            MENU_STATUS => status_cmd::run(ctx, ScopeArgs::default()),
            MENU_UP => up_cmd::run(ctx, UpArgs::default()),
            MENU_GIT => git_cmd::run(
                ctx,
                GitArgs {
                    scope: ScopeArgs::default(),
                    arguments: Vec::new(),
                },
            ),
            MENU_SYNC => sync_cmd::run(
                ctx,
                SyncArgs {
                    scope: ScopeArgs::default(),
                    from: None,
                    rebase: false,
                    no_stash: false,
                },
            ),
            MENU_PR => pr_cmd::run(
                ctx,
                PrArgs {
                    scope: ScopeArgs::default(),
                    feature: None,
                    title: None,
                    description: None,
                    target: None,
                    draft: false,
                    no_sync: false,
                    check: false,
                },
            ),
            MENU_FLOW => flow_cmd::run(ctx, FlowArgs { action: None }),
            MENU_CONFIG => config_cmd::run(ctx),
            _ => break,
        };
        if let Err(error) = result {
            if !select::is_cancelled(&error) {
                print::error(format!("{:#}", error));
            }
        }
    }
    Ok(())
}

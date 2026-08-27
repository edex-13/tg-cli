use crate::cli::{
    EnvArgs, FlowArgs, GitArgs, ParkArgs, PrArgs, ResumeArgs, ScopeArgs, SyncArgs,
    UpArgs,
};
use crate::commands::{
    config_cmd, env_cmd, flow_cmd, git_cmd, park_cmd, pr_cmd, status_cmd, sync_cmd,
    up_cmd,
};
use crate::config::Config;
use crate::context::AppContext;
use crate::ui::{print, select};
use anyhow::Result;

// Daily drivers only. Everything occasional lives behind `otros…` so the list you
// read on every launch stays short.
const M_RESUME: &str = "resume   retomar un trabajo pausado";
const M_STATUS: &str = "status   cómo está todo";
const M_SYNC: &str = "sync     traer dev a mi rama";
const M_PR: &str = "pr       verificar dev y abrir merge request";
const M_PARK: &str = "park     pausar el trabajo actual";
const M_UP: &str = "up       centro de control: servicios + CLI integrado";
const M_FLOW: &str = "flow     nueva rama (feature / hotfix / resolve-bug)";
const M_GIT: &str = "git      comando de git multi-repo";
const M_OTHER: &str = "otros…";
const M_EXIT: &str = "salir";

const O_PARKED: &str = "parked   ver los trabajos pausados";
const O_ENV: &str = "env      cambiar .env";
const O_CONFIG: &str = "config   reconfigurar tg";
const O_BACK: &str = "‹ volver";

pub fn run(ctx: &AppContext) -> Result<()> {
    // The whole command is a menu, so without a terminal there is nothing to do.
    // Say so instead of exiting with a cheerful goodbye.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!(
            "`tg` sin argumentos abre el menú interactivo y aquí no hay terminal.\n  \
             Usa un subcomando: `tg status`, `tg sync --all`, `tg pr --all` … (`tg --help`)."
        );
    }

    // First-run experience: if there is no config file, jump straight to setup.
    if !Config::exists() {
        print::greet("");
        print::warn("No encontré configuración — vamos a crearla.");
        config_cmd::run(ctx)?;
    }

    let cfg = ctx.config()?;
    print::greet(&cfg.dev_name);

    // The whole point of parking work is being reminded of it — do that before the
    // menu, every single time.
    park_cmd::show_parked_banner();
    let has_parked = park_checked();

    loop {
        let mut options: Vec<String> = Vec::new();
        // Parked work floats to the top so retomar is always one keystroke away.
        if has_parked {
            options.push(M_RESUME.into());
        }
        options.extend([
            M_STATUS.into(),
            M_SYNC.into(),
            M_PR.into(),
            M_PARK.into(),
            M_UP.into(),
            M_FLOW.into(),
            M_GIT.into(),
            M_OTHER.into(),
            M_EXIT.into(),
        ]);

        // Esc / Ctrl+C at the menu means "I'm done" — not an error to shout about.
        let choice = match select::pick_one("¿Qué hacemos?", options) {
            Ok(c) => c,
            Err(_) => break,
        };

        match choice.as_str() {
            M_STATUS => status_cmd::run(ctx, ScopeArgs::default())?,
            M_SYNC => sync_cmd::run(
                ctx,
                SyncArgs {
                    scope: ScopeArgs::default(),
                    from: None,
                    rebase: false,
                    no_stash: false,
                },
            )?,
            M_PR => pr_cmd::run(ctx, default_pr_args())?,
            M_PARK => park_cmd::run(
                ctx,
                ParkArgs {
                    scope: ScopeArgs::default(),
                    name: None,
                    note: None,
                    switch_to: None,
                    action: None,
                },
            )?,
            M_RESUME => park_cmd::resume(ctx, ResumeArgs { name: None, keep: false })?,
            M_UP => up_cmd::run(ctx, up_menu_args()?)?,
            M_FLOW => flow_cmd::run(ctx, FlowArgs { action: None })?,
            M_GIT => git_cmd::run(
                ctx,
                GitArgs {
                    operation: None,
                    scope: ScopeArgs::default(),
                    passthrough: Vec::new(),
                },
            )?,
            M_OTHER => others(ctx)?,
            _ => break,
        }

        // No "¿algo más?" — after an action you land back on the menu, and `salir`
        // (or Esc) is always right there. One keystroke less per action.
    }

    let bye = if cfg.dev_name.is_empty() {
        "¡Hasta luego!".to_string()
    } else {
        format!("¡Hasta luego, {}!", cfg.dev_name)
    };
    print::info(bye);
    Ok(())
}

/// Occasional commands, one level down.
fn others(ctx: &AppContext) -> Result<()> {
    let choice = match select::pick_one(
        "otros",
        vec![
            O_PARKED.into(),
            O_ENV.into(),
            O_CONFIG.into(),
            O_BACK.into(),
        ],
    ) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    match choice.as_str() {
        O_PARKED => park_cmd::list(),
        O_ENV => env_cmd::run(ctx, EnvArgs { action: None }),
        O_CONFIG => config_cmd::run(ctx),
        _ => Ok(()),
    }
}

fn up_menu_args() -> Result<UpArgs> {
    const LAST: &str = "los del último uso (core + opcionales previos)";
    const PICK: &str = "obligatorios + elegir opcionales";
    const CORE: &str = "solo los obligatorios";
    const ALL: &str = "todos los servicios";
    const ONE: &str = "un solo servicio, en esta terminal…";

    let pick = select::pick_one(
        "¿Qué levanto?",
        vec![LAST.into(), PICK.into(), CORE.into(), ALL.into(), ONE.into()],
    )?;

    let mut args = UpArgs::default();
    match pick.as_str() {
        LAST => args.last = true,
        CORE => args.core = true,
        ALL => args.all = true,
        ONE => {
            let mut choices = crate::modules::services::names();
            if !choices.iter().any(|c| c == "bom") {
                choices.push("bom".into());
            }
            let svc = select::pick_one(
                "¿Cuál?",
                choices,
            )?;
            args.service = Some(svc);
        }
        // PICK falls through: `up` asks about the optional ones itself.
        _ => {}
    }
    Ok(args)
}

fn park_checked() -> bool {
    park_cmd::has_parked()
}

fn default_pr_args() -> PrArgs {
    PrArgs {
        scope: ScopeArgs::default(),
        title: None,
        description: None,
        target: None,
        draft: false,
        no_sync: false,
        check: false,
    }
}

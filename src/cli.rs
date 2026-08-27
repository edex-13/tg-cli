use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "tg",
    version,
    about = "TechGrow developer CLI — multi-repo git, flow, env",
    long_about = "TechGrow developer CLI.\n\n\
        Run `tg` with no arguments to enter the interactive UI.\n\
        Run `tg <command> --help` for headless usage.\n\n\
        Atajos del día a día:\n  \
        tg up         centro de control: servicios + comandos CLI en una sola ventana\n  \
        tg status     panorama de todos los repos\n  \
        tg sync       trae `dev` a tu rama actual\n  \
        tg pr         verifica conflictos y abre la merge request en GitLab\n  \
        tg park       guarda un feature a medias\n  \
        tg resume     retoma un feature guardado\n\n\
        Global flags:\n  \
        --dry-run    Simulate without executing destructive actions.\n  \
        --yes        Answer every confirmation with yes (automation)."
)]
pub struct Cli {
    /// Simulate execution without modifying state (no git ops, no .env writes)
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Assume "yes" for every confirmation prompt
    #[arg(long, short = 'y', global = true)]
    pub yes: bool,

    /// Ruta al archivo tg.toml o al directorio del proyecto
    #[arg(long, global = true)]
    pub project: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Initialize or re-configure tg (repo paths, defaults)
    Config,

    /// Multi-repo git wrapper (pull, status, fetch, stash, merge, ...). `commit` is blocked.
    #[command(visible_alias = "g")]
    Git(GitArgs),

    /// Panorama multi-repo: rama, adelanto/atraso y cambios sin commitear
    // No `s` alias on purpose — it would read as either `status` or `sync`.
    #[command(visible_alias = "st")]
    Status(ScopeArgs),

    /// Trae los cambios de `dev` a tu rama actual (atajo a `git pull origin dev`)
    #[command(visible_alias = "sy")]
    Sync(SyncArgs),

    /// Verifica conflictos contra `dev` y abre la merge request en GitLab
    #[command(visible_alias = "mr")]
    Pr(PrArgs),

    /// Guarda un feature a medias (rama + cambios sin commitear) para retomarlo luego
    #[command(visible_alias = "pk", alias = "pause")]
    Park(ParkArgs),

    /// Lista los features guardados
    #[command(alias = "paused")]
    Parked,

    /// Retoma un feature guardado: vuelve a su rama y restaura los cambios
    #[command(visible_alias = "re", alias = "unpark")]
    Resume(ResumeArgs),

    /// Centro de control: levanta el stack en orden y permite ejecutar comandos CLI
    #[command(visible_alias = "u")]
    Up(UpArgs),

    /// TechGrow flow helpers (feature / hotfix / resolve-bug)
    Flow(FlowArgs),

    /// .env environment switcher with safe merge semantics
    Env(EnvArgs),
}

/// Repo-selection flags shared by every multi-repo command.
#[derive(Args, Debug, Default, Clone)]
pub struct ScopeArgs {
    /// Apply to all configured repos (skip the selection menu)
    #[arg(long)]
    pub all: bool,

    /// Comma-separated repo names, partial names allowed (e.g. --repos auth,portal)
    #[arg(long, value_delimiter = ',')]
    pub repos: Option<Vec<String>>,

    /// Reutiliza los repos que seleccionaste en el comando anterior
    #[arg(long, short = 'l')]
    pub last: bool,
}

impl ScopeArgs {
    /// True when the user named the scope explicitly, so a command's own default
    /// (all repos for `status`, work-in-progress repos for `park`) must not apply.
    pub fn is_explicit(&self) -> bool {
        self.all || self.last || self.repos.is_some()
    }
}

#[derive(Args, Debug)]
pub struct GitArgs {
    /// Git operation: pull | status | fetch | stash | push | checkout | branch | log | diff | merge
    #[arg(value_name = "OPERATION")]
    pub operation: Option<String>,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Argumentos extra que se pasan a git tal cual: `tg git stash pop`,
    /// `tg git log --oneline`. Los flags de tg (`--all`, `--repos`) van ANTES
    /// de la operación: `tg git --all stash pop`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Rama de la que traer los cambios (default: la rama dev configurada)
    #[arg(long = "from")]
    pub from: Option<String>,

    /// Integrar con rebase en vez de merge
    #[arg(long)]
    pub rebase: bool,

    /// No guardar automáticamente los cambios sin commitear (salta esos repos)
    #[arg(long)]
    pub no_stash: bool,
}

#[derive(Args, Debug)]
pub struct PrArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Título de la merge request (default: derivado del nombre de la rama)
    #[arg(long)]
    pub title: Option<String>,

    /// Descripción de la merge request (default: lista de commits)
    #[arg(long = "desc")]
    pub description: Option<String>,

    /// Rama destino (default: la rama dev configurada)
    #[arg(long)]
    pub target: Option<String>,

    /// Crear la MR como borrador (Draft)
    #[arg(long)]
    pub draft: bool,

    /// No traer `dev` antes de publicar (no recomendado)
    #[arg(long)]
    pub no_sync: bool,

    /// Solo verificar: trae `dev` y reporta conflictos, sin hacer push ni MR
    #[arg(long)]
    pub check: bool,
}

#[derive(Args, Debug)]
pub struct ParkArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Nombre con el que guardar el trabajo (default: derivado de la rama actual)
    #[arg(long)]
    pub name: Option<String>,

    /// Nota para tu yo del futuro ("falta validar token expirado")
    #[arg(long)]
    pub note: Option<String>,

    /// Después de guardar, cambiar a esta rama (ej. --to dev)
    #[arg(long = "to", value_name = "BRANCH")]
    pub switch_to: Option<String>,

    #[command(subcommand)]
    pub action: Option<ParkAction>,
}

#[derive(Subcommand, Debug)]
pub enum ParkAction {
    /// Lista los features guardados
    List,
    /// Olvida un feature guardado (no toca tus ramas; sí libera el stash guardado)
    Drop {
        #[arg(value_name = "NAME")]
        name: String,
    },
}

#[derive(Args, Debug)]
pub struct ResumeArgs {
    /// Nombre del trabajo guardado (si se omite, se elige de una lista)
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Conserva la entrada guardada después de restaurar
    #[arg(long)]
    pub keep: bool,
}

#[derive(Args, Debug)]
pub struct UpArgs {
    /// Solo este servicio, en la terminal actual (pos, facturacion, auth, gateway, tenant…)
    #[arg(value_name = "SERVICIO")]
    pub service: Option<String>,

    /// Heap máximo en MB para TODOS los servicios. Sin este flag manda la memoria
    /// por servicio de `config.toml` (sección `[heap]`).
    #[arg(long = "max-heap")]
    pub max_heap_mb: Option<u32>,

    /// Heap inicial en MB para TODOS los servicios (ver --max-heap)
    #[arg(long = "min-heap")]
    pub min_heap_mb: Option<u32>,

    /// Segundos de espera en el health check de config y auth
    #[arg(long, default_value_t = 120)]
    pub timeout: u32,

    /// Todos los servicios (obligatorios + opcionales)
    #[arg(long)]
    pub all: bool,

    /// Solo los obligatorios: config, auth, gateway, usuarios, admin, bff, front
    #[arg(long)]
    pub core: bool,

    /// Usar la selección de servicios del último uso (core + opcionales previos)
    #[arg(short = 'l', long = "last")]
    pub last: bool,

    /// Los obligatorios más estos (ej. --with pos,facturacion)
    #[arg(long, value_delimiter = ',', value_name = "SERVICIOS")]
    pub with: Option<Vec<String>>,

    /// Exactamente estos, sin añadir los obligatorios (ej. --only pos)
    #[arg(long, value_delimiter = ',', value_name = "SERVICIOS")]
    pub only: Option<Vec<String>>,

    /// Ejecuta svc-tenant primero (migraciones/init, sin servidor HTTP)
    #[arg(long)]
    pub tenant: bool,

    /// Omite el `mvn install` del BOM (ya está en ~/.m2)
    #[arg(long = "skip-build")]
    pub skip_build: bool,

    /// BOM con `mvn clean install` completo (lento)
    #[arg(long = "force-bom-clean")]
    pub force_bom_clean: bool,

    /// Config server en perfil `native` (config local, sin git)
    #[arg(long)]
    pub native: bool,

    /// No matar los procesos que ya ocupan los puertos
    #[arg(long = "no-kill")]
    pub no_kill: bool,

    /// Borra las carpetas `target` antes de arrancar
    #[arg(long)]
    pub clean: bool,
}

impl Default for UpArgs {
    /// Must mirror the `default_value_t` above — the interactive menu builds its args
    /// from here, and the `equivalent` line compares against the same numbers.
    fn default() -> Self {
        Self {
            service: None,
            all: false,
            core: false,
            last: false,
            with: None,
            only: None,
            max_heap_mb: None,
            min_heap_mb: None,
            timeout: 120,
            tenant: false,
            skip_build: false,
            force_bom_clean: false,
            native: false,
            no_kill: false,
            clean: false,
        }
    }
}

#[derive(Args, Debug)]
pub struct FlowArgs {
    #[command(subcommand)]
    pub action: Option<FlowAction>,
}

#[derive(Subcommand, Debug)]
pub enum FlowAction {
    /// Start a new feature branch from `dev`
    InitFeature {
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Start a new hotfix branch from a chosen base branch
    InitHotfix {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Start a new resolve-bug branch from a chosen base branch
    InitResolveBug {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Cierra el feature: trae `dev`, verifica conflictos y abre la merge request
    Finish(PrArgs),
}

#[derive(Args, Debug)]
pub struct EnvArgs {
    #[command(subcommand)]
    pub action: Option<EnvAction>,
}

#[derive(Subcommand, Debug)]
pub enum EnvAction {
    /// List discovered .env example files for a repo
    List {
        #[arg(long)]
        repo: Option<String>,
    },
    /// Switch the active .env by merging values from a chosen example
    Switch {
        #[arg(long)]
        repo: Option<String>,
        /// Example file name (e.g. `.env.example.telepresence`)
        #[arg(long)]
        example: Option<String>,
    },
    /// Audit every repo's .env against its .env.example (a.k.a. `doctor`).
    /// Flags variables present in the example but missing from the active .env.
    #[command(alias = "doctor")]
    Audit {
        /// Limit the audit to a comma-separated list of repos
        #[arg(long, value_delimiter = ',')]
        repos: Option<Vec<String>>,
        /// Exit with a non-zero status if any variable is missing (CI-friendly)
        #[arg(long)]
        strict: bool,
        /// Also report keys present in your .env but absent from the example (orphans)
        #[arg(long)]
        show_orphans: bool,
    },
}

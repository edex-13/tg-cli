use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "tg",
    version,
    max_term_width = 100,
    styles = cli_styles(),
    about = "TechGrow · servicios y Git multi-repositorio",
    long_about = "TechGrow · servicios y Git multi-repositorio.\n\n\
        Ejecuta `tg` para abrir el menú.\n\
        Usa `tg <comando> --help` para ver opciones y ejemplos.\n\n\
        Atajos del día a día:\n  \
        tg up         centro de control: servicios + comandos CLI en una sola ventana\n  \
        tg b          vuelve a la carpeta raíz del backend\n  \
        tg status     panorama de todos los repos\n  \
        tg sync       trae `dev` a tu rama actual\n  \
        tg pr         verifica conflictos y abre la merge request en GitLab\n\n\
        Opciones globales:\n  \
        --dry-run    Muestra el plan sin ejecutar cambios.\n  \
        --yes        Acepta las confirmaciones (automatización)."
)]
pub struct Cli {
    /// Muestra el plan sin ejecutar cambios
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Acepta automáticamente las confirmaciones
    #[arg(long, short = 'y', global = true)]
    pub yes: bool,

    /// Cambia de proyecto solo para este comando; acepta nombre, carpeta o tg.toml
    #[arg(long, global = true)]
    pub project: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Abre el menú de configuración de tg
    #[command(
        after_help = "Ejecuta `tg config` para elegir una sección. Enter conserva el valor mostrado; Esc vuelve al menú."
    )]
    Config {
        #[command(subcommand)]
        section: Option<ConfigCommand>,
    },

    /// Lista proyectos y selecciona el proyecto activo para futuros comandos
    #[command(visible_alias = "proyect")]
    Project {
        #[command(subcommand)]
        action: Option<ProjectCommand>,
    },

    /// Vuelve a la carpeta raíz del backend (requiere `tg shell-init` en PowerShell)
    #[command(visible_alias = "b", after_help = "Ejemplos:\n  tg b\n  tg b --print")]
    Back {
        /// Imprime únicamente la ruta, para scripts e integración con la terminal
        #[arg(long)]
        print: bool,
    },

    /// Imprime la integración de PowerShell: `tg shell-init | Out-String | Invoke-Expression`
    ShellInit,

    /// Ejecuta Git en varios repositorios (status, add, commit, pull, push…)
    #[command(
        visible_alias = "g",
        after_help = "Ejemplos:\n  tg git\n  tg git --repos auth,pos status\n  tg git --last diff\n  tg git --all commit -m \"Corrige validación\"\n\nLas opciones de tg van antes de la operación de Git."
    )]
    Git(GitArgs),

    /// Panorama multi-repo: rama, adelanto/atraso y cambios sin commitear
    // No `s` alias on purpose — it would read as either `status` or `sync`.
    #[command(
        visible_alias = "st",
        after_help = "Ejemplos:\n  tg status\n  tg status --repos auth,pos\n  tg status --last"
    )]
    Status(ScopeArgs),

    /// Trae los cambios de `dev` a tu rama actual (atajo a `git pull origin dev`)
    #[command(
        visible_alias = "sy",
        after_help = "Ejemplos:\n  tg sync\n  tg sync --repos auth,pos\n  tg sync --last --from dev\n  tg sync --all --dry-run"
    )]
    Sync(SyncArgs),

    /// Verifica conflictos contra `dev` y abre la merge request en GitLab
    #[command(
        visible_alias = "mr",
        after_help = "Ejemplos:\n  tg pr\n  tg pr --feature checkout --check\n  tg pr --feature checkout --draft\n  tg pr --repos auth,pos --title \"Corrige acceso\""
    )]
    Pr(PrArgs),

    /// Centro de control: levanta el stack en orden y permite ejecutar comandos CLI
    #[command(
        visible_alias = "u",
        after_help = "Ejemplos:\n  tg up --last\n  tg up --with pos\n  tg up front\n  tg up --build\n  tg up --build --only pos,front\n  tg up --core --dry-run\n  tg up tenant\n  tg up tenant --no-seed --yes\n  tg up tenant --seed --yes\n  tg up tenant --migrate-only\n\n`tg up` usa el proyecto activo de `tg project use`.\n`tg up tenant` recrea y migra la base del proyecto y pregunta si quieres cargar el backup. Con --yes, añade --seed para importarlo."
    )]
    Up(UpArgs),

    /// Crea ramas feature/hotfix/resolve-bug o publica el feature
    #[command(
        after_help = "Ejemplos:\n  tg flow\n  tg flow init-feature --name checkout --repos pos,bff\n  tg flow add --feature checkout --repos auth\n  tg flow status --feature checkout"
    )]
    Flow(FlowArgs),
}

#[derive(Subcommand, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigCommand {
    /// Configura perfil, rutas y repositorios
    Repos,
    /// Configura rama base, remoto y merge requests
    Git,
    /// Configura el archivo seed .tar y la conexión a PostgreSQL en Docker
    Tenant,
    /// Configura Xms y Xmx por servicio Java
    Memoria,
    /// Configura los comandos de Angular y Storybook
    Frontend,
    /// Agrega, edita y elimina tareas del panel
    Tareas,
    /// Genera el archivo de configuración tg.toml del proyecto
    Proyecto,
}

#[derive(Subcommand, Debug)]
pub enum ProjectCommand {
    /// Lista los proyectos y muestra el activo
    List,
    /// Genera tg.toml para un proyecto nuevo desde sus carpetas Java y Angular
    Init {
        #[arg(value_name = "CARPETA", default_value = ".")]
        directory: std::path::PathBuf,
    },
    /// Selecciona el proyecto por nombre, carpeta o ruta a tg.toml
    Use {
        #[arg(value_name = "PROYECTO")]
        project: std::path::PathBuf,
        /// Nombre con el que se registra el proyecto
        #[arg(long = "as", value_name = "NOMBRE")]
        alias: Option<String>,
    },
}

/// Repo-selection flags shared by every multi-repo command.
#[derive(Args, Debug, Default, Clone)]
pub struct ScopeArgs {
    /// Aplica a todos los repos configurados, sin abrir el selector
    #[arg(long, conflicts_with_all = ["repos", "last"])]
    pub all: bool,

    /// Repos separados por comas; acepta nombres parciales (ej. --repos auth,pos)
    #[arg(long, value_delimiter = ',', conflicts_with = "last")]
    pub repos: Option<Vec<String>>,

    /// Reutiliza los repos que seleccionaste en el comando anterior
    #[arg(long, short = 'l')]
    pub last: bool,
}

impl ScopeArgs {
    /// True when the user named the scope explicitly, so a command's own default
    /// (all repos for `status`) must not apply.
    pub fn is_explicit(&self) -> bool {
        self.all || self.last || self.repos.is_some()
    }
}

#[derive(Args, Debug)]
pub struct GitArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Operación de Git y sus argumentos: add | commit | pull | status | fetch |
    /// stash | push | checkout | switch | branch | log | diff | merge.
    /// Se pasan a git tal cual: `tg git stash pop`,
    /// `tg git log --oneline`. Los flags de tg (`--all`, `--repos`) van ANTES
    /// de la operación: `tg git --all stash pop`. En `add --all` y `commit --all`,
    /// `--all` es de git y se aplica dentro de cada repo seleccionado.
    #[arg(value_names = ["OPERATION", "GIT_ARGS"], num_args = 0.., trailing_var_arg = true)]
    pub arguments: Vec<String>,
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

    /// Publica los repos con trabajo de esta feature, detectados desde Git
    #[arg(long, value_name = "NOMBRE", conflicts_with_all = ["all", "repos", "last"])]
    pub feature: Option<String>,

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

#[derive(Args, Debug, PartialEq)]
pub struct UpArgs {
    /// Solo este servicio, en la terminal actual (pos, facturacion, auth, gateway, tenant…)
    #[arg(value_name = "SERVICIO", conflicts_with_all = ["all", "core", "last", "with", "only"])]
    pub service: Option<String>,

    /// Heap máximo en MB para TODOS los servicios. Sin este flag manda la memoria
    /// por servicio de `config.toml` (sección `[heap]`).
    #[arg(long = "max-heap", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_heap_mb: Option<u32>,

    /// Heap inicial en MB para TODOS los servicios (ver --max-heap)
    #[arg(long = "min-heap", value_parser = clap::value_parser!(u32).range(1..))]
    pub min_heap_mb: Option<u32>,

    /// Segundos de espera en el health check de config y auth
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u32).range(1..))]
    pub timeout: u32,

    /// Todos los servicios (obligatorios + opcionales)
    #[arg(long, conflicts_with_all = ["core", "last", "with", "only"])]
    pub all: bool,

    /// Solo los obligatorios: config, auth, gateway, usuarios, admin, bff, front
    #[arg(long, conflicts_with_all = ["last", "with", "only"])]
    pub core: bool,

    /// Usar la selección de servicios del último uso (core + opcionales previos)
    #[arg(short = 'l', long = "last", conflicts_with_all = ["with", "only"])]
    pub last: bool,

    /// Los obligatorios más estos (ej. --with pos,facturacion)
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "SERVICIOS",
        conflicts_with = "only"
    )]
    pub with: Option<Vec<String>>,

    /// Exactamente estos, sin añadir los obligatorios (ej. --only pos)
    #[arg(long, value_delimiter = ',', value_name = "SERVICIOS")]
    pub only: Option<Vec<String>>,

    /// Compila desde cero sin arrancar; por defecto todos. Limpia artefactos y cachés de build
    #[arg(long, visible_alias = "build-only", conflicts_with_all = ["tenant", "backup", "backup_url", "skip_build"])]
    pub build: bool,

    /// Recrea y migra la base del tenant antes de levantar servicios
    #[arg(long)]
    pub tenant: bool,

    /// Ejecuta solo las migraciones con `tg up tenant`
    #[arg(long, requires = "service", conflicts_with_all = ["build", "tenant", "backup", "backup_url"])]
    pub migrate_only: bool,

    /// Ejecuta las migraciones de la base maestra con `tg up tenant`
    #[arg(long, requires = "service", conflicts_with_all = ["build", "migrate_only", "tenant", "backup", "backup_url", "backup_database", "seed", "no_seed"])]
    pub master_only: bool,

    /// Carga los datos de este backup PostgreSQL .tar después de migrar
    #[arg(long, value_name = "ARCHIVO.tar")]
    pub backup: Option<std::path::PathBuf>,

    /// Descarga un backup PostgreSQL .tar al almacenamiento local de tg y lo importa
    #[arg(long, value_name = "URL", conflicts_with = "backup")]
    pub backup_url: Option<String>,

    /// Base local destino para esta ejecución
    #[arg(long, value_parser = crate::modules::database::parse_tenant_database)]
    pub backup_database: Option<String>,

    /// Contenedor Docker de PostgreSQL para esta importación
    #[arg(long, value_name = "CONTENEDOR")]
    pub backup_container: Option<String>,

    /// Carga el backup configurado después de migrar, sin preguntar
    #[arg(long, conflicts_with_all = ["no_seed", "build", "migrate_only"])]
    pub seed: bool,

    /// Recrea y migra la base sin cargar backup
    #[arg(long, conflicts_with_all = ["seed", "backup", "backup_url", "build", "migrate_only"])]
    pub no_seed: bool,

    /// Omite verificar/instalar el BOM; usa las dependencias existentes en ~/.m2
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
            build: false,
            max_heap_mb: None,
            min_heap_mb: None,
            timeout: 120,
            tenant: false,
            migrate_only: false,
            master_only: false,
            backup: None,
            backup_url: None,
            backup_database: None,
            backup_container: None,
            seed: false,
            no_seed: false,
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
    /// Incorpora repos a una feature existente y cambia a su rama
    Add {
        #[arg(long, value_name = "NOMBRE")]
        feature: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Muestra los repos usados, sin trabajo y pendientes de commit de una feature
    Status {
        #[arg(long, value_name = "NOMBRE")]
        feature: Option<String>,
    },
    /// Inicia una feature desde la rama dev configurada
    InitFeature {
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Inicia una corrección urgente desde la rama elegida
    InitHotfix {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Inicia una corrección de error desde la rama elegida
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

fn cli_styles() -> clap::builder::Styles {
    use clap::builder::styling::AnsiColor;
    clap::builder::Styles::styled()
        .header(AnsiColor::Cyan.on_default().bold())
        .usage(AnsiColor::Cyan.on_default().bold())
        .literal(AnsiColor::Cyan.on_default().bold())
        .placeholder(AnsiColor::White.on_default())
        .error(AnsiColor::Red.on_default().bold())
        .valid(AnsiColor::Green.on_default())
        .invalid(AnsiColor::Yellow.on_default())
}

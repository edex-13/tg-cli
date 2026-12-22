use crate::cli::ConfigCommand;
use crate::config::{
    discover_git_dirs, Config, DatabaseConfig, HeapLimits, RepoEntry, RepoKind, TaskDef,
    BACKEND_PREFIXES, DEFAULT_BACKEND_PATH, DEFAULT_FRONTEND_PATH, FRONTEND_PREFIXES,
};
use crate::context::AppContext;
use crate::modules::{database, services};
use crate::ui::{print, select};
use anyhow::{ensure, Context, Result};
use colored::*;
use inquire::{validator::Validation, Password, Text};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

const SECTIONS: &[(ConfigCommand, &str, &str)] = &[
    (
        ConfigCommand::Repos,
        "repos",
        "Perfil, rutas y repositorios",
    ),
    (ConfigCommand::Git, "git", "Git y merge requests"),
    (
        ConfigCommand::Tenant,
        "tenant",
        "Base de datos y seed del tenant",
    ),
    (
        ConfigCommand::Memoria,
        "memoria",
        "Memoria JVM por servicio",
    ),
    (
        ConfigCommand::Frontend,
        "frontend",
        "Comandos de Angular y Storybook",
    ),
    (ConfigCommand::Tareas, "tareas", "Tareas del panel"),
    (
        ConfigCommand::Proyecto,
        "proyecto",
        "Generar el archivo tg.toml del proyecto",
    ),
];

pub fn run(ctx: &AppContext) -> Result<()> {
    print::section("Configuración de tg");
    let options: Vec<String> = SECTIONS
        .iter()
        .map(|(_, name, label)| format!("{label} · tg config {name}"))
        .collect();
    if ctx.dry_run || !io::stdin().is_terminal() {
        for option in options {
            print::info(option);
        }
        return Ok(());
    }

    let mut cursor = 0;
    loop {
        cursor = match select::pick_index_at("¿Qué quieres configurar?", options.clone(), cursor)
        {
            Ok(index) => index,
            Err(error) if select::is_cancelled(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        if let Err(error) = run_section(ctx, SECTIONS[cursor].0) {
            if !select::is_cancelled(&error) {
                print::error(format!("{error:#}"));
            }
        }
    }
}

pub fn run_section(ctx: &AppContext, section: ConfigCommand) -> Result<()> {
    if ctx.dry_run {
        let (_, _, label) = SECTIONS
            .iter()
            .find(|(candidate, _, _)| *candidate == section)
            .context("sección de configuración desconocida")?;
        print::dry_run(format!("Se abriría la configuración de {label}"));
        return Ok(());
    }
    ensure!(
        io::stdin().is_terminal(),
        "abre la configuración en una terminal interactiva"
    );
    match section {
        ConfigCommand::Repos => run_repos(ctx),
        ConfigCommand::Git => run_git(ctx),
        ConfigCommand::Tenant => run_tenant(ctx),
        ConfigCommand::Memoria => run_memory(ctx),
        ConfigCommand::Frontend => run_frontend(ctx),
        ConfigCommand::Tareas => run_tasks(ctx),
        ConfigCommand::Proyecto => {
            let root = ctx
                .project_root()
                .map(Path::to_path_buf)
                .map_or_else(std::env::current_dir, Ok)?;
            check_and_offer_tg_toml(ctx, &root)
        }
    }
}

fn starts_with(p: &Path, prefix: &str) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(|n| n.starts_with(prefix))
        .unwrap_or(false)
}

fn run_repos(ctx: &AppContext) -> Result<()> {
    print::section("tg config — configuración inicial");

    let mut config = Config::load()?;

    let dev_name_default = if config.dev_name.is_empty() {
        whoami_guess()
    } else {
        config.dev_name.clone()
    };
    let dev_name = select::ask_text("¿Cómo te llamas?", Some(&dev_name_default))?;

    let backend_root = select::ask_text(
        "Ruta raíz del backend",
        Some(config.backend_root.to_str().unwrap_or(DEFAULT_BACKEND_PATH)),
    )?;
    let frontend_root = select::ask_text(
        "Ruta raíz del frontend",
        Some(
            config
                .frontend_root
                .to_str()
                .unwrap_or(DEFAULT_FRONTEND_PATH),
        ),
    )?;
    let backend_root = PathBuf::from(backend_root);
    let frontend_root = PathBuf::from(frontend_root);

    let mut repos: Vec<RepoEntry> = Vec::new();

    // Discover repos under each root (one level deep, must contain `.git`, and must
    // match the prefix convention: `svc-` / `bom-` for backend, `app-` for frontend).
    let (backend_found, frontend_found) =
        crate::ui::progress::during("Buscando repositorios", || {
            (
                discover_git_dirs(&backend_root, BACKEND_PREFIXES),
                discover_git_dirs(&frontend_root, FRONTEND_PREFIXES),
            )
        });

    if backend_found.is_empty() && frontend_found.is_empty() {
        print::warn(format!(
            "No encontré repos en {} (prefijos: {}) ni en {} (prefijos: {}). \
             Puedes registrarlos manualmente.",
            backend_root.display(),
            BACKEND_PREFIXES.join(", "),
            frontend_root.display(),
            FRONTEND_PREFIXES.join(", "),
        ));
    }

    // Build a single normalized list, then partition for display.
    let all_found: Vec<(PathBuf, RepoKind)> = backend_found
        .into_iter()
        .map(|p| (p, RepoKind::Backend))
        .chain(frontend_found.into_iter().map(|p| (p, RepoKind::Frontend)))
        .collect();

    let svc_count = all_found
        .iter()
        .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "svc-"))
        .count();
    let bom_count = all_found
        .iter()
        .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "bom-"))
        .count();
    let app_count = all_found
        .iter()
        .filter(|(_, k)| *k == RepoKind::Frontend)
        .count();

    print::section("Microservicios detectados");
    print::info(format!(
        "{} svc · {} bom · {} app (total: {})",
        svc_count,
        bom_count,
        app_count,
        all_found.len()
    ));
    if svc_count > 0 {
        println!("  {}", "svc- (backend)".bright_yellow().bold());
        for (p, _) in all_found
            .iter()
            .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "svc-"))
        {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }
    if bom_count > 0 {
        println!("  {}", "bom- (backend)".bright_yellow().bold());
        for (p, _) in all_found
            .iter()
            .filter(|(p, k)| *k == RepoKind::Backend && starts_with(p, "bom-"))
        {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }
    if app_count > 0 {
        println!("  {}", "app- (frontend)".bright_magenta().bold());
        for (p, _) in all_found.iter().filter(|(_, k)| *k == RepoKind::Frontend) {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            print::step(format!("• {}", n), p.display().to_string());
        }
    }

    if !all_found.is_empty() {
        let keep_all = select::confirm(
            "¿Quieres registrarlos todos? (responde no para elegir cuáles)",
            true,
        )?;
        if keep_all {
            for (p, kind) in all_found {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("repo")
                    .to_string();
                repos.push(RepoEntry {
                    name,
                    path: p,
                    kind,
                });
            }
        } else {
            let labels: Vec<String> = all_found
                .iter()
                .map(|(p, k)| {
                    let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                    format!("[{}] {:<28} {}", k.label(), n, p.display())
                })
                .collect();
            let chosen = inquire::MultiSelect::new(
                "Selecciona los repos que quieras registrar:",
                labels.clone(),
            )
            .with_default(&(0..labels.len()).collect::<Vec<_>>())
            .with_page_size(select::page_size_for(labels.len()))
            .with_help_message(select::MULTISELECT_HELP)
            .prompt()?;
            for label in chosen {
                if let Some(idx) = labels.iter().position(|l| l == &label) {
                    let (p, kind) = all_found[idx].clone();
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("repo")
                        .to_string();
                    repos.push(RepoEntry {
                        name,
                        path: p,
                        kind,
                    });
                }
            }
        }
    }

    // Optional manual additions for repos that live outside the standard roots.
    while select::confirm("¿Registrar otro repo manualmente?", false)? {
        let name = select::ask_text("  Nombre corto", None)?;
        let path = select::ask_text("  Ruta absoluta", None)?;
        let kind_label = select::pick_one(
            "  Tipo",
            vec!["backend".into(), "frontend".into(), "other".into()],
        )?;
        let kind = match kind_label.as_str() {
            "backend" => RepoKind::Backend,
            "frontend" => RepoKind::Frontend,
            _ => RepoKind::Unknown,
        };
        repos.push(RepoEntry {
            name,
            path: PathBuf::from(path),
            kind,
        });
    }

    config.dev_name = dev_name;
    config.backend_root = backend_root;
    config.frontend_root = frontend_root;
    config.repos = repos;
    save_settings(
        ctx,
        &config,
        &["dev_name", "backend_root", "frontend_root", "repos"],
    )
}

fn run_tenant(ctx: &AppContext) -> Result<()> {
    let config_path = Config::default_path()?;
    let config = Config::load()?;
    let profile = ctx
        .project_manifest()
        .map(|manifest| super::project_cmd::profile_for(&config, manifest))
        .transpose()?;
    let legacy = super::project_cmd::legacy_database(&config, ctx.project_manifest());
    let mut current = match profile
        .as_ref()
        .and_then(|(_, profile)| profile.database.clone())
    {
        Some(database) => database,
        None if legacy => {
            let mut database = config.database.clone();
            if database.seed_file.is_none() {
                database.seed_file = Some(database::default_seed_file(&config.backend_root)?);
            }
            database
                .master_database
                .get_or_insert_with(|| database::GASTRO_MASTER_DATABASE.into());
            database
        }
        None => DatabaseConfig {
            backup_database: String::new(),
            ..DatabaseConfig::default()
        },
    };
    let project_label = profile
        .as_ref()
        .map_or_else(|| "local".into(), |(name, _)| name.clone());
    print::section(&format!("Configuración del tenant · {project_label}"));
    let container = ask_value(
        "Contenedor Docker",
        &current.container,
        database::validate_container,
    )?;
    let backup_database = ask_value(
        "Base de datos destino",
        current.tenant_database(),
        |input| {
            database::parse_tenant_database(input)
                .map(|_| ())
                .map_err(anyhow::Error::msg)
        },
    )?;
    let master_database = if select::confirm(
        "¿Consultar los roles del tenant en una base maestra?",
        current.master_database.is_some(),
    )? {
        let destination = backup_database.clone();
        Some(ask_value(
            "Nombre de la base maestra",
            current.master_database.as_deref().unwrap_or_default(),
            move |name| {
                database::validate_database_name(name)?;
                ensure!(
                    !name.eq_ignore_ascii_case(&destination),
                    "la base maestra y la base del tenant deben ser distintas"
                );
                Ok(())
            },
        )?)
    } else {
        None
    };
    let username = ask_value("Usuario PostgreSQL", &current.username, validate_nonempty)?;
    let port = ask_value(
        "Puerto PostgreSQL dentro del contenedor",
        &current.port.to_string(),
        |input| {
            ensure!(
                input.parse::<u16>().is_ok_and(|port| port > 0),
                "indica un puerto entre 1 y 65535"
            );
            Ok(())
        },
    )?
    .parse()?;

    const UPDATE_PASSWORD: &str = "Introducir una contraseña";
    const USE_SOCKET: &str = "Usar el socket local sin contraseña";
    let authentication = select::pick_one(
        "Autenticación PostgreSQL",
        vec![
            "Conservar la configuración actual".into(),
            UPDATE_PASSWORD.into(),
            USE_SOCKET.into(),
        ],
    )?;
    let password = match authentication.as_str() {
        UPDATE_PASSWORD => Password::new("Contraseña PostgreSQL")
            .without_confirmation()
            .with_validator(|value: &str| {
                Ok(if value.is_empty() {
                    Validation::Invalid("escribe una contraseña o elige el socket local".into())
                } else {
                    Validation::Valid
                })
            })
            .prompt()?,
        USE_SOCKET => String::new(),
        _ => std::mem::take(&mut current.password),
    };
    let seed_file = if select::confirm(
        "¿Configurar un backup .tar para este proyecto?",
        current.seed_file.is_some(),
    )? {
        let seed = ask_value(
            "Ruta del backup .tar",
            &current
                .seed_file
                .as_deref()
                .unwrap_or(Path::new(""))
                .to_string_lossy(),
            |input| database::validate_seed_file(seed_path(input)),
        )?;
        Some(
            std::path::absolute(seed_path(&seed))
                .context("no se pudo resolver la ruta del backup")?,
        )
    } else {
        None
    };
    let database = DatabaseConfig {
        container,
        username,
        password,
        port,
        seed_file,
        backup_database,
        master_database,
    };
    if ctx.dry_run {
        print::dry_run(format!(
            "Se guardaría la configuración del tenant · {project_label}"
        ));
        return Ok(());
    }
    if let Some((name, mut profile)) = profile {
        profile.database = Some(database);
        super::project_cmd::save_profile(&config_path, &name, &profile, false)?;
    } else {
        save_tenant_config(&config_path, &database)?;
    }
    ctx.invalidate_config();
    print::success(format!(
        "Configuración del tenant guardada · {project_label}"
    ));
    Ok(())
}

fn run_git(ctx: &AppContext) -> Result<()> {
    let mut config = Config::load()?;
    config.dev_branch = ask_value("Rama base", &config.dev_branch, validate_nonempty)?;
    config.remote = ask_value("Remoto Git", &config.remote, validate_nonempty)?;
    config.mr_target = if select::confirm(
        "¿Usar la rama base como destino de los merge requests?",
        config.mr_target.is_none(),
    )? {
        None
    } else {
        Some(ask_value(
            "Rama destino de los merge requests",
            config.mr_target.as_deref().unwrap_or(&config.dev_branch),
            validate_nonempty,
        )?)
    };
    config.mr_remove_source_branch = select::confirm(
        "¿Eliminar la rama de origen al fusionar el merge request?",
        config.mr_remove_source_branch,
    )?;
    save_settings(
        ctx,
        &config,
        &[
            "dev_branch",
            "remote",
            "mr_target",
            "mr_remove_source_branch",
        ],
    )
}

fn run_frontend(ctx: &AppContext) -> Result<()> {
    let mut config = Config::load()?;
    config.front_serve = ask_value(
        "Comando para iniciar Angular",
        &config.front_serve,
        validate_nonempty,
    )?;
    config.front_build = ask_value(
        "Comando para compilar Angular",
        &config.front_build,
        validate_nonempty,
    )?;
    config.storybook_serve = ask_value(
        "Comando para iniciar Storybook",
        &config.storybook_serve,
        validate_nonempty,
    )?;
    save_settings(
        ctx,
        &config,
        &["front_serve", "front_build", "storybook_serve"],
    )
}

fn run_memory(ctx: &AppContext) -> Result<()> {
    let config = Config::load()?;
    let service_aliases: BTreeSet<_> = services::all()
        .into_iter()
        .filter(|service| service.runner == services::Runner::Maven)
        .map(|service| service.alias)
        .chain(config.heap.keys().cloned())
        .chain(std::iter::once(services::tenant().alias))
        .filter(|alias| alias != "default")
        .collect();
    let aliases: Vec<_> = std::iter::once("default".to_owned())
        .chain(service_aliases)
        .collect();
    let options = aliases
        .iter()
        .map(|alias| {
            let limits = config.heap_for(alias);
            let description = match alias.as_str() {
                "default" => " · predeterminada",
                _ if !config.heap.contains_key(alias) => " · heredada",
                _ => "",
            };
            format!(
                "{alias} · Xms {} MB · Xmx {} MB{description}",
                limits.min_mb, limits.max_mb
            )
        })
        .collect();
    let selected = select::pick_index_at("Memoria de los servicios Java", options, 0)?;
    let alias = &aliases[selected];
    let use_default = alias != "default"
        && config.heap.contains_key(alias)
        && select::pick_index_at(
            "Límites del servicio",
            vec![
                "Editar Xms y Xmx".into(),
                "Usar los valores predeterminados".into(),
            ],
            0,
        )? == 1;
    let limits = if use_default {
        None
    } else {
        let current = config.heap_for(alias);
        let max_mb = ask_value("Xmx máximo en MB", &current.max_mb.to_string(), |input| {
            ensure!(
                input.parse::<u32>().is_ok_and(|max| max > 0),
                "Xmx debe ser un entero mayor que cero"
            );
            Ok(())
        })?
        .parse()?;
        let min_mb = ask_value(
            "Xms inicial en MB",
            &current.min_mb.min(max_mb).to_string(),
            move |input| {
                let min_mb = input
                    .parse()
                    .context("Xms debe ser un entero mayor que cero")?;
                HeapLimits { max_mb, min_mb }.validate()
            },
        )?
        .parse()?;
        Some(HeapLimits { max_mb, min_mb })
    };
    let path = Config::default_path()?;
    save_heap_limits(&path, &config, alias, limits)?;
    ctx.invalidate_config();
    print::success("Memoria guardada para el próximo arranque de tg up");
    Ok(())
}

fn run_tasks(ctx: &AppContext) -> Result<()> {
    let mut config = Config::load()?;
    let options = std::iter::once("Agregar tarea".into())
        .chain(
            config
                .tasks
                .iter()
                .map(|task| format!("{} · {} · {}", task.name, task.project, task.command)),
        )
        .collect();
    let selected = select::pick_index_at("Tareas del panel", options, 0)?;
    if selected == 0 {
        config.tasks.push(ask_task(None)?);
    } else {
        let index = selected - 1;
        let action = select::pick_index_at(
            "Tarea seleccionada",
            vec!["Editar".into(), "Eliminar".into()],
            0,
        )?;
        if action == 0 {
            config.tasks[index] = ask_task(Some(&config.tasks[index]))?;
        } else {
            config.tasks.remove(index);
        }
    }
    save_settings(ctx, &config, &["tasks"])
}

fn ask_task(current: Option<&TaskDef>) -> Result<TaskDef> {
    Ok(TaskDef {
        name: ask_value(
            "Nombre de la tarea",
            current.map_or("", |task| task.name.as_str()),
            validate_nonempty,
        )?,
        project: ask_value(
            "Servicio (* para todos)",
            current.map_or("*", |task| task.project.as_str()),
            validate_nonempty,
        )?,
        command: ask_value(
            "Comando",
            current.map_or("", |task| task.command.as_str()),
            validate_nonempty,
        )?,
    })
}

fn validate_nonempty(value: &str) -> Result<()> {
    ensure!(!value.is_empty(), "indica un valor");
    Ok(())
}

fn ask_value(
    prompt: &str,
    current: &str,
    validate: impl Fn(&str) -> Result<()> + Clone + 'static,
) -> Result<String> {
    let input = Text::new(prompt)
        .with_default(current)
        .with_help_message("enter confirma · esc cancela")
        .with_validator(move |value: &str| {
            Ok(match validate(value.trim()) {
                Ok(()) => Validation::Valid,
                Err(error) => Validation::Invalid(error.to_string().into()),
            })
        })
        .prompt()?;
    Ok(input.trim().to_owned())
}

fn seed_path(input: &str) -> &Path {
    let path = input
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(input);
    Path::new(path)
}

fn save_tenant_config(path: &Path, database: &DatabaseConfig) -> Result<()> {
    edit_config(path, |document| {
        let database_table = document
            .entry("database")
            .or_insert(toml_edit::table())
            .as_table_like_mut()
            .context("[database] debe ser una tabla TOML")?;
        for (key, item) in toml_edit::ser::to_document(database)?.iter() {
            database_table.insert(key, item.clone());
        }
        database_table.remove("backup_url");
        if database.seed_file.is_none() {
            database_table.remove("seed_file");
        }
        if database.master_database.is_none() {
            database_table.remove("master_database");
        }
        Ok(())
    })
}

fn save_settings(ctx: &AppContext, config: &Config, fields: &[&str]) -> Result<()> {
    let path = Config::default_path()?;
    save_config_fields(&path, config, fields)?;
    ctx.invalidate_config();
    print::success(format!("Configuración guardada en {}", path.display()));
    Ok(())
}

fn save_config_fields(path: &Path, config: &Config, fields: &[&str]) -> Result<()> {
    let updated = toml_edit::ser::to_document(config)?;
    edit_config(path, |document| {
        for key in fields {
            if let Some(value) = updated.get(key) {
                document.insert(key, value.clone());
            } else {
                document.remove(key);
            }
        }
        Ok(())
    })
}

fn save_heap_limits(
    path: &Path,
    config: &Config,
    alias: &str,
    limits: Option<HeapLimits>,
) -> Result<()> {
    edit_config(path, |document| {
        if document.get("heap").is_none() {
            let defaults = toml_edit::ser::to_document(config)?;
            document.insert("heap", defaults["heap"].clone());
        }
        let heap_item = &mut document["heap"];
        let new_service = if heap_item.is_inline_table() {
            toml_edit::value(toml_edit::InlineTable::new())
        } else {
            toml_edit::table()
        };
        let heap = heap_item
            .as_table_like_mut()
            .context("[heap] debe ser una tabla TOML")?;
        if let Some(limits) = limits {
            let service_heap = heap
                .entry(alias)
                .or_insert(new_service)
                .as_table_like_mut()
                .context("el heap del servicio debe ser una tabla TOML")?;
            service_heap.insert("max_mb", toml_edit::value(i64::from(limits.max_mb)));
            service_heap.insert("min_mb", toml_edit::value(i64::from(limits.min_mb)));
        } else {
            heap.remove(alias);
        }
        Ok(())
    })
}

pub(crate) fn edit_config(
    path: &Path,
    update: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    let directory = path.parent().context("ruta de configuración inválida")?;
    fs::create_dir_all(directory)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock().context("no se pudo bloquear config.toml")?;
    let mut document = match fs::read_to_string(path) {
        Ok(contents) => contents
            .parse::<toml_edit::DocumentMut>()
            .context("config.toml inválido")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            toml_edit::ser::to_document(&Config::default())?
        }
        Err(error) => return Err(error).context("no se pudo leer config.toml"),
    };
    update(&mut document)?;

    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(document.to_string().as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .context("no se pudo guardar config.toml")?;
    Ok(())
}

/// Derive service alias from a directory name (e.g. `svc-servidor-configuracion` -> `configuracion`).
pub fn derive_alias(dir_name: &str) -> String {
    let mut alias = dir_name;
    if let Some(rest) = alias.strip_prefix("svc-") {
        alias = rest;
    } else if let Some(rest) = alias.strip_prefix("app-") {
        alias = rest;
    } else if let Some(rest) = alias.strip_prefix("servicio-") {
        alias = rest;
    } else if let Some(rest) = alias.strip_prefix("servidor-") {
        alias = rest;
    }

    if let Some(rest) = alias.strip_prefix("servidor-") {
        alias = rest;
    } else if let Some(rest) = alias.strip_prefix("servicio-") {
        alias = rest;
    }

    alias.to_string()
}

/// Generate TOML content for a product's tg.toml with detected services.
pub fn generate_tg_toml(product_name: &str, detected: &[(String, String, &'static str)]) -> String {
    let mut toml = String::new();
    toml.push_str(&format!("name = \"{}\"\n\n", product_name));
    for (alias, dir_name, runner) in detected {
        toml.push_str(&format!("[services.{}]\n", alias));
        toml.push_str(&format!("dir = \"{}\"\n", dir_name));
        toml.push_str(&format!("runner = \"{}\"\n", runner));
        toml.push_str("core = false\n");
        toml.push_str("gate = false\n\n");
    }
    toml
}

/// Check if cwd contains service subdirectories and offer to generate `tg.toml`.
pub(crate) fn check_and_offer_tg_toml(ctx: &AppContext, cwd: &Path) -> Result<()> {
    let mut detected: Vec<(String, String, &'static str)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(cwd) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let is_java = path.join("pom.xml").is_file() && name != "bom";
            let is_angular = path.join("angular.json").is_file();
            let is_service_dir = is_java
                || is_angular
                || name.starts_with("svc-")
                || name.starts_with("servicio-")
                || name.starts_with("servidor-")
                || name.starts_with("app-")
                || name.starts_with("tg-");
            if is_service_dir {
                let alias = derive_alias(name);
                let runner = if is_java {
                    "maven"
                } else if is_angular
                    || name.starts_with("app-")
                    || name.starts_with("tg-")
                    || name.contains("front")
                    || name.contains("ui")
                {
                    "npm"
                } else {
                    "maven"
                };
                detected.push((alias, name.to_string(), runner));
            }
        }
    }
    detected.sort_by(|a, b| a.0.cmp(&b.0));

    if detected.is_empty() {
        print::info(format!(
            "No se encontraron servicios para generar tg.toml en {}",
            cwd.display()
        ));
        return Ok(());
    }

    print::section("Directorio de producto detectado");
    let product_name = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("producto");
    print::info(format!(
        "Detecté {} servicio(s) en este directorio (`{}`):",
        detected.len(),
        product_name
    ));
    for (alias, dir, runner) in &detected {
        print::step(format!("• {}", alias), format!("{} ({})", dir, runner));
    }

    let tg_toml_path = cwd.join("tg.toml");
    let exists = tg_toml_path.exists();

    let should_generate = if ctx.dry_run {
        true
    } else if exists {
        ctx.confirm(
            "Ya existe un `tg.toml` en este directorio. ¿Deseas sobrescribirlo?",
            false,
        )?
    } else {
        ctx.confirm("¿Deseas generar `tg.toml` para este producto?", true)?
    };

    if !should_generate {
        return Ok(());
    }

    let toml_content = generate_tg_toml(product_name, &detected);

    println!("\n{}", "─── tg.toml generado ───".dimmed());
    println!("{}", toml_content.trim());
    println!("{}\n", "────────────────────────".dimmed());

    if ctx.dry_run {
        print::dry_run(format!("se escribiría {}", tg_toml_path.display()));
        return Ok(());
    }

    let confirm_write = ctx.confirm("¿Confirmas la creación de este tg.toml?", true)?;
    if confirm_write {
        std::fs::write(&tg_toml_path, toml_content)?;
        print::success(format!("archivo guardado en {}", tg_toml_path.display()));
    }

    Ok(())
}

/// Best-effort guess of the developer's name based on environment variables.
/// Used only as a default value the user can edit during the wizard.
fn whoami_guess() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_memory_or_git_preserves_other_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let original = "# preferencias existentes\nbackend_root = 'back'\nfrontend_root = 'front'\nrepos = []\nmr_target = 'release'\n\n[database]\ncontainer = 'dev-db'\n";
        fs::write(&path, original).unwrap();
        let mut config: Config = toml::from_str(original).unwrap();
        let original_auth = config.heap_for("auth");
        let limits = HeapLimits {
            min_mb: 96,
            max_mb: 320,
        };
        save_heap_limits(&path, &config, "inventarios", Some(limits)).unwrap();
        let with_limits: Config = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(with_limits.heap_for("inventarios"), limits);
        assert_eq!(with_limits.heap_for("auth"), original_auth);
        config.mr_target = None;
        save_config_fields(&path, &config, &["mr_target"]).unwrap();
        save_heap_limits(&path, &with_limits, "inventarios", None).unwrap();

        let saved_text = fs::read_to_string(&path).unwrap();
        let saved: Config = toml::from_str(&saved_text).unwrap();
        assert_eq!(saved.mr_target, None);
        assert_eq!(saved.heap_for("inventarios"), saved.heap_for("default"));
        assert_eq!(saved.database.container, "dev-db");
        assert!(saved_text.contains("# preferencias existentes"));
    }

    #[test]
    fn tenant_setup_updates_only_database_settings_and_stores_a_local_seed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(&path, "# configuración existente\nbackend_root = 'backend'\nfrontend_root = 'front'\nrepos = []\n\n[database]\nbackup_url = 'https://ejemplo.com/legacy.tar'\n\n[future_options]\nvalue = 7\n").unwrap();
        let database = DatabaseConfig {
            container: "local-postgres".into(),
            backup_database: "demo".into(),
            seed_file: Some(directory.path().join("programación local.tar")),
            ..Default::default()
        };
        save_tenant_config(&path, &database).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let saved: Config = toml::from_str(&contents).unwrap();
        assert_eq!(saved.database, database);
        assert_eq!(saved.backend_root, Path::new("backend"));
        assert!(contents.contains("# configuración existente"));
        assert!(contents.contains("[future_options]\nvalue = 7"));
        assert!(!contents.contains("backup_url"));

        let new_path = directory.path().join("new-profile/config.toml");
        save_tenant_config(&new_path, &database).unwrap();
        let new_config: Config = toml::from_str(&fs::read_to_string(new_path).unwrap()).unwrap();
        assert_eq!(new_config.database, database);
    }

    #[test]
    fn derives_aliases_cleanly() {
        assert_eq!(derive_alias("svc-servidor-configuracion"), "configuracion");
        assert_eq!(derive_alias("svc-servicio-usuarios"), "usuarios");
        assert_eq!(derive_alias("svc-pos"), "pos");
        assert_eq!(derive_alias("svc-bff-web"), "bff-web");
        assert_eq!(
            derive_alias("app-gestion-servicios-alimentacion"),
            "gestion-servicios-alimentacion"
        );
        assert_eq!(derive_alias("tg-ui-angular"), "tg-ui-angular");
    }

    #[test]
    fn generates_parseable_tg_toml() {
        let detected = vec![
            (
                "configuracion".to_string(),
                "svc-servidor-configuracion".to_string(),
                "maven",
            ),
            ("front".to_string(), "app-front".to_string(), "npm"),
        ];
        let content = generate_tg_toml("empresas", &detected);
        let parsed: crate::modules::project_config::ProjectConfig =
            toml::from_str(&content).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("empresas"));
        assert_eq!(parsed.services.len(), 2);
        assert_eq!(
            parsed.services["configuracion"].dir,
            "svc-servidor-configuracion"
        );
        assert_eq!(
            parsed.services["configuracion"].runner,
            crate::modules::services::Runner::Maven
        );
        assert_eq!(
            parsed.services["front"].runner,
            crate::modules::services::Runner::Npm
        );
    }
}

use crate::cli::UpArgs;
use crate::config::{Config, HeapLimits};
use crate::context::AppContext;
use crate::modules::database::{DatabasePlan, TenantMigration, MIGRATION_DOMAIN};
use crate::modules::maven;
use crate::modules::ports;
use crate::modules::services::{self, Service};
use crate::modules::state::State;
use crate::modules::supervisor::{RunConfig, Supervisor};
use crate::ui::{print, select, tui};
use anyhow::{anyhow, Context, Result};
use colored::*;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run(ctx: &AppContext, args: UpArgs) -> Result<()> {
    let cfg = ctx.config()?;
    let is_tenant = args
        .service
        .as_deref()
        .is_some_and(|name| services::resolve(name).is_ok_and(|service| service.alias == "tenant"));
    anyhow::ensure!(
        !(args.migrate_only || args.master_only) || is_tenant,
        "usa --migrate-only o --master-only con `tg up tenant`"
    );
    let reset_with_services = args.tenant || args.backup.is_some() || args.backup_url.is_some();
    anyhow::ensure!(
        is_tenant
            || reset_with_services
            || !(args.seed
                || args.no_seed
                || args.backup_container.is_some()
                || args.backup_database.is_some()),
        "usa las opciones de base y backup con `tg up tenant` o `tg up --tenant`"
    );
    if args.build {
        return crate::modules::clean_build::run(ctx, &cfg, &args);
    }
    let backend_root = cfg.backend_root.clone();
    let frontend_root = cfg.frontend_root.clone();

    anyhow::ensure!(
        !(reset_with_services
            && args
                .service
                .as_deref()
                .is_some_and(|service| service.eq_ignore_ascii_case("bom"))),
        "el seed no se puede restaurar al compilar solo el BOM"
    );
    let heap = configured_heap(&cfg, &args)?;
    let clean_roots = [backend_root.clone(), frontend_root.clone()];

    let run_cfg = RunConfig {
        backend_root: backend_root.clone(),
        frontend_root: frontend_root.clone(),
        heap,
        native_config: args.native,
        ready_timeout: Duration::from_secs(args.timeout as u64),
        front_serve: cfg.front_serve.clone(),
        front_build: cfg.front_build.clone(),
        storybook_serve: cfg.storybook_serve.clone(),
        tasks: cfg.tasks.clone(),
    };

    if is_tenant {
        run_tenant_database(ctx, &cfg, &args, &run_cfg)?;
        return Ok(());
    }
    if !backend_root.exists() {
        return Err(anyhow!(
            "la carpeta de backend no existe: {}\n  Revisa `backend_root` con `tg config`.",
            backend_root.display()
        ));
    }

    if args
        .service
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("bom"))
        .unwrap_or(false)
    {
        if ctx.dry_run {
            let bom = maven::bom_directory(&backend_root);
            if bom.exists() {
                print_bom_plan(args.force_bom_clean);
            } else {
                print::warn("No se encontró la carpeta `bom`.");
            }
            return Ok(());
        }
        if args.clean {
            clean_targets(&clean_roots);
        }
        print::section("Compilando BOM");
        build_bom(&backend_root, args.force_bom_clean)?;
        return Ok(());
    }

    let selection = resolve_selection(ctx, &args)?;
    if selection.is_empty() {
        print::warn("Ningún servicio seleccionado — nada por hacer.");
        return Ok(());
    }

    if reset_with_services && !run_tenant_database(ctx, &cfg, &args, &run_cfg)? {
        return Ok(());
    }

    if ctx.dry_run {
        return plan_only(&args, &run_cfg, &selection);
    }

    if args.clean {
        clean_targets(&clean_roots);
    }

    // A single service is more useful in the foreground: you are debugging it.
    if args.service.is_some() && selection.len() == 1 {
        if !reset_with_services {
            prepare_bom(&args, &backend_root, &selection)?;
        }
        return run_single(&args, &run_cfg, selection[0].clone(), &[]);
    }

    print::section(&format!("Levantando {} servicio(s)", selection.len()));
    print::info(
        selection
            .iter()
            .map(|s| {
                if s.core {
                    s.alias.bold().to_string()
                } else {
                    s.alias.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" · "),
    );
    let mut command = equivalent(&args, &selection);
    if let Some(manifest) = ctx.project_manifest() {
        command.push_str(&format!(
            " --project {}",
            select::quote(&manifest.display().to_string())
        ));
    }
    select::echo_equivalent(command);

    // 1) free the ports we are about to bind — one listener scan, kills in one go
    if !args.no_kill {
        free_ports(&selection);
    }

    // 2) let Maven evaluate and install shared dependencies before any backend starts.
    if !reset_with_services {
        prepare_bom(&args, &backend_root, &selection)?;
    }

    // Hand over to the supervisor + UI.
    //    The supervisor holds EVERY service, not just the selected ones, so the ones
    //    you did not pick show up as `inactivo` and `a` starts them without leaving.
    //    Repository state is loaded alongside it for context. Git operations are
    //    executed through the typed CLI command bar instead of dashboard shortcuts.
    let git = Arc::new(crate::modules::gitcenter::GitCenter::new(&cfg.repos));
    let everything = services::runtime();
    let sup = Arc::new(Supervisor::new(&everything, run_cfg));
    let boot: Vec<usize> = everything
        .iter()
        .enumerate()
        .filter(|(_, s)| selection.iter().any(|x| x.alias == s.alias))
        .map(|(i, _)| i)
        .collect();

    // Compile the frontend alongside backend gates; keep all startup paths consistent.
    {
        let sup = sup.clone();
        std::thread::spawn(move || sup.start_sequence(&boot));
    }

    let result = tui::run(sup, git);
    ctx.invalidate_config();
    result
}

fn run_tenant_database(
    ctx: &AppContext,
    config: &Config,
    args: &UpArgs,
    run_cfg: &RunConfig,
) -> Result<bool> {
    let (database, legacy) =
        super::project_cmd::tenant_database(&ctx.base_config()?, ctx.project_manifest())?;
    let explicit_backup = args.seed || args.backup.is_some() || args.backup_url.is_some();
    let mut load_seed = explicit_backup;
    let reset = !(args.migrate_only || args.master_only);
    if reset
        && !args.no_seed
        && !explicit_backup
        && !ctx.assume_yes
        && !ctx.dry_run
        && io::stdin().is_terminal()
    {
        load_seed = select::confirm("¿Cargar el backup después de migrar?", false)?;
    }
    let plan = DatabasePlan::prepare(
        &config.backend_root,
        ctx.project_manifest(),
        &database,
        args,
        load_seed,
        legacy,
    )?;
    let tenant = services::tenant();
    let directory = tenant.path(&run_cfg.backend_root, &run_cfg.frontend_root);
    let settings = std::fs::read_to_string(directory.join("src/main/resources/application.yml"))
        .unwrap_or_default();
    let supports_master = settings.contains("TENANT_MASTER_ONLY");
    if args.master_only {
        anyhow::ensure!(
            supports_master,
            "el servicio tenant del proyecto debe admitir TENANT_MASTER_ONLY"
        );
        anyhow::ensure!(
            plan.master_destination().is_some(),
            "configura la base maestra con `tg config tenant`"
        );
    }
    let master = plan.master_destination().filter(|_| supports_master);
    let section = if args.master_only {
        "Migraciones de la base maestra"
    } else if args.migrate_only {
        "Migraciones del tenant"
    } else {
        "Reinicio de la base del tenant"
    };
    print::section(section);
    let destination = plan.destination();
    let migration = tenant.dir.as_str();
    let message = if args.migrate_only {
        format!("Migrar {destination} con {migration}")
    } else if let Some(source) = plan.source_description() {
        format!("Recrear {destination}, migrar con {migration} y cargar {source}")
    } else {
        format!("Recrear {destination} y migrar con {migration} · sin importar backup")
    };
    if ctx.dry_run {
        if let Some(master) = &master {
            print::dry_run(format!("Migrar {master} con {}", tenant.dir));
        }
        if !args.master_only {
            print::dry_run(message);
        }
        return Ok(true);
    }
    if !args.master_only {
        print::info(message);
    }
    if reset {
        anyhow::ensure!(
            ctx.assume_yes || io::stdin().is_terminal(),
            "ejecuta el comando en una terminal o confirma el reemplazo de {destination} con --yes"
        );
        if !ctx.confirm(
            &format!("¿Reemplazar {destination} y eliminar todos sus datos actuales?"),
            false,
        )? {
            print::info("Reinicio cancelado");
            return Ok(false);
        }
    }
    anyhow::ensure!(
        directory.is_dir(),
        "no se encontró el servicio tenant en {}",
        directory.display()
    );
    anyhow::ensure!(
        args.master_only || settings.contains("TENANT_REVIEW_DOMAIN"),
        "el servicio tenant de {} debe admitir TENANT_REVIEW_DOMAIN para migrar una sola base",
        directory.display()
    );
    prepare_bom(args, &run_cfg.backend_root, std::slice::from_ref(&tenant))?;
    if let Some(master) = master {
        print::info(format!("Migrando {master} con {}…", tenant.dir));
        plan.migrate_master(|jdbc_url, username, password| {
            run_single(
                args,
                run_cfg,
                tenant.clone(),
                &[
                    ("DB_MASTER_URL".into(), jdbc_url.into()),
                    ("DB_MASTER_USERNAME".into(), username.into()),
                    ("DB_MASTER_PASSWORD".into(), password.into()),
                    ("TENANT_MASTER_ONLY".into(), "true".into()),
                    ("TENANT_REVIEW_DOMAIN".into(), String::new()),
                    ("SPRING_FLYWAY_ENABLED".into(), "false".into()),
                ],
            )
        })?;
        print::success(format!("Base maestra migrada · {master}"));
    }
    if args.master_only {
        return Ok(true);
    }
    let migrate = |connection| {
        run_single(
            args,
            run_cfg,
            tenant,
            &tenant_migration_environment(connection),
        )
    };
    if args.migrate_only {
        plan.migrate(migrate)?;
    } else {
        plan.rebuild(migrate)?;
    }
    Ok(true)
}

fn tenant_migration_environment(connection: TenantMigration) -> [(String, String); 10] {
    [
        (
            "DB_MASTER_URL".into(),
            format!("{}?currentSchema=tg_seed_registry", connection.jdbc_url),
        ),
        ("DB_MASTER_USERNAME".into(), connection.admin_username),
        ("DB_MASTER_PASSWORD".into(), connection.admin_password),
        ("TENANT_MASTER_ONLY".into(), "false".into()),
        ("TENANT_DEFAULT_DOMAIN".into(), MIGRATION_DOMAIN.into()),
        ("TENANT_REVIEW_DOMAIN".into(), MIGRATION_DOMAIN.into()),
        ("TENANT_MIGRATIONS_ENABLED".into(), "true".into()),
        ("TENANT_RECONCILE_ENABLED".into(), "false".into()),
        ("SPRING_FLYWAY_ENABLED".into(), "false".into()),
        ("SPRING_CLOUD_CONFIG_ENABLED".into(), "false".into()),
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// selection
// ─────────────────────────────────────────────────────────────────────────────

fn clean_targets(roots: &[std::path::PathBuf]) {
    let dirs = crate::modules::targets::find_all(roots);
    let freed = crate::modules::targets::size_of(&dirs);
    let r = crate::modules::targets::remove(&dirs);
    print::success(format!(
        "{} carpeta(s) target borradas · {} liberados",
        r.removed,
        crate::modules::targets::human_bytes(freed)
    ));
    for f in r.failed.iter().take(5) {
        print::warn(format!("no pude borrar {}", f));
    }
    println!();
}

fn configured_heap(
    config: &Config,
    arguments: &UpArgs,
) -> Result<indexmap::IndexMap<String, HeapLimits>> {
    let mut heap = config.heap.clone();
    heap.entry("default".into()).or_insert(HeapLimits::FALLBACK);
    for (alias, limits) in &mut heap {
        limits.max_mb = arguments.max_heap_mb.unwrap_or(limits.max_mb);
        limits.min_mb = arguments.min_heap_mb.unwrap_or(limits.min_mb);
        limits
            .validate()
            .with_context(|| format!("memoria inválida para {}", alias))?;
    }
    Ok(heap)
}

fn resolve_selection(ctx: &AppContext, args: &UpArgs) -> Result<Vec<Service>> {
    let remember = |services: &[String]| {
        if !ctx.dry_run {
            State::remember_services(services);
        }
    };

    if let Some(one) = &args.service {
        return Ok(vec![services::resolve(one)?]);
    }
    if let Some(only) = &args.only {
        let selection = services::resolve_all(only)?;
        anyhow::ensure!(
            selection.iter().all(|service| service.alias != "tenant"),
            "usa `tg up tenant` o `tg up --tenant` para inicializar la base"
        );
        return Ok(services::in_startup_order(&selection));
    }
    if args.all {
        let optional = services::optional();
        let names: Vec<String> = optional.iter().map(|s| s.alias.clone()).collect();
        remember(&names);
        return Ok(services::runtime());
    }
    if args.core {
        remember(&[]);
        return Ok(services::core());
    }
    if let Some(with) = &args.with {
        let resolved_with = services::resolve_all(with)?;
        anyhow::ensure!(
            resolved_with
                .iter()
                .all(|service| service.alias != "tenant"),
            "usa `tg up tenant` o `tg up --tenant` para inicializar la base"
        );
        let names: Vec<String> = resolved_with.iter().map(|s| s.alias.clone()).collect();
        remember(&names);
        let mut sel = services::core();
        sel.extend(resolved_with);
        return Ok(services::in_startup_order(&sel));
    }

    let optional = services::optional();
    if optional.is_empty() {
        return Ok(services::core());
    }

    let state = State::load();
    let previous: Vec<_> = state
        .last_services
        .into_iter()
        .filter(|alias| alias != "tenant")
        .collect();

    if args.last {
        let mut sel = services::core();
        for p in &previous {
            if let Ok(svc) = services::resolve(p) {
                if !sel.iter().any(|s| s.alias == svc.alias) {
                    sel.push(svc);
                }
            }
        }
        return Ok(services::in_startup_order(&sel));
    }

    if ctx.assume_yes {
        return Ok(services::core());
    }

    // Fast interactive selection menu:
    let prev_desc = if !previous.is_empty() {
        format!("core + {}", previous.join(", "))
    } else {
        "solo obligatorios (core)".to_string()
    };

    let opt_last = format!("Último uso — {}", prev_desc);
    let opt_core = format!(
        "Solo obligatorios / core ({} servicios)",
        services::core().len()
    );
    let opt_all = format!(
        "Todos los servicios ({} servicios)",
        services::runtime().len()
    );
    let opt_pick = "Elegir opcionales…".to_string();

    let mut choices = vec![opt_core.clone(), opt_all.clone(), opt_pick.clone()];
    if !previous.is_empty() {
        choices.insert(0, opt_last.clone());
    }

    print::info(format!(
        "obligatorios (siempre): {}",
        services::core()
            .iter()
            .map(|s| s.alias.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    let chosen_choice = select::pick_one("¿Qué servicios deseas levantar?", choices)?;

    if chosen_choice == opt_last {
        let mut sel = services::core();
        for p in &previous {
            if let Ok(svc) = services::resolve(p) {
                if !sel.iter().any(|s| s.alias == svc.alias) {
                    sel.push(svc);
                }
            }
        }
        return Ok(services::in_startup_order(&sel));
    } else if chosen_choice == opt_core {
        remember(&[]);
        return Ok(services::core());
    } else if chosen_choice == opt_all {
        let names: Vec<String> = optional.iter().map(|s| s.alias.clone()).collect();
        remember(&names);
        return Ok(services::runtime());
    }

    // "Elegir opcionales…": show multiselect with preselected checkboxes
    let labels: Vec<String> = optional
        .iter()
        .map(|s| format!("{:<14} :{}", s.alias, s.port.unwrap_or(0)))
        .collect();
    let preselected: Vec<usize> = optional
        .iter()
        .enumerate()
        .filter(|(_, s)| previous.iter().any(|p| p == &s.alias))
        .map(|(i, _)| i)
        .collect();

    let chosen = select::pick_many("¿Qué servicios opcionales añades?", &labels, &preselected)?;

    let extra: Vec<Service> = chosen.iter().map(|i| optional[*i].clone()).collect();
    let names: Vec<String> = extra.iter().map(|s| s.alias.to_string()).collect();
    remember(&names);

    let mut sel = services::core();
    sel.extend(extra);
    Ok(services::in_startup_order(&sel))
}

// ─────────────────────────────────────────────────────────────────────────────
// preparation
// ─────────────────────────────────────────────────────────────────────────────

fn free_ports(selection: &[Service]) {
    let wanted: Vec<u16> = selection.iter().filter_map(|s| s.port).collect();
    for f in ports::free(&wanted, false) {
        if f.ok {
            print::step(
                format!("puerto {}", f.port),
                format!("liberado ({} lo tenía)", f.process),
            );
        } else {
            print::warn(format!(
                "no pude liberar el puerto {} ({}, PID {})",
                f.port, f.process, f.pid
            ));
        }
    }
}

fn needs_bom(selection: &[Service]) -> bool {
    selection
        .iter()
        .any(|service| service.runner == services::Runner::Maven)
}

fn prepare_bom(args: &UpArgs, backend_root: &Path, selection: &[Service]) -> Result<()> {
    if !needs_bom(selection) {
        return Ok(());
    }
    if args.skip_build {
        print::warn(
            "BOM omitido (--skip-build): se usarán las dependencias ya instaladas en Maven.",
        );
        return Ok(());
    }
    build_bom(backend_root, args.force_bom_clean)
}

fn print_bom_plan(force_clean: bool) {
    print::dry_run(format!(
        "BOM: mvn {}",
        maven::install_arguments(force_clean).join(" ")
    ));
}

fn build_bom(root: &Path, force_clean: bool) -> Result<()> {
    let bom = maven::bom_directory(root);
    if !bom.exists() {
        return Ok(());
    }

    let started = Instant::now();
    print::info(if force_clean {
        "compilando BOM desde cero (clean install)…"
    } else {
        "verificando e instalando BOM en paralelo…"
    });

    let mut command = maven::install_command(&bom, force_clean)?;
    let output =
        crate::ui::progress::during("Maven · compilando e instalando dependencias", || {
            command.output()
        })
        .context("no pude ejecutar maven para el BOM")?;
    // Maven runs quietly; keep diagnostics intact after the progress line is cleared.
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        if !text.trim().is_empty() {
            eprintln!("{}", text.trim_end());
        }
    }
    if !output.status.success() {
        return Err(anyhow!(
            "falló la instalación del BOM. A mano: cd {} && mvn install -T1C -Dmaven.test.skip=true",
            bom.display()
        ));
    }
    print::success(format!(
        "BOM instalado en {:.1}s",
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// One service, output straight to this terminal — the debugging case.
fn run_single(
    args: &UpArgs,
    run_cfg: &RunConfig,
    svc: Service,
    extra_env: &[(String, String)],
) -> Result<()> {
    let dir = svc.path(&run_cfg.backend_root, &run_cfg.frontend_root);
    if !dir.exists() {
        return Err(anyhow!("directorio no encontrado: {}", dir.display()));
    }
    if svc.port.is_some() && !args.no_kill {
        free_ports(&[svc.clone()]);
    }
    // Same resolution the supervisor uses, so the configured front command applies here
    // too and `Command` gets a full path instead of a name it cannot find.
    let (candidates, cmd_args) = crate::modules::supervisor::command_for(&svc, run_cfg);
    let cand: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
    let prog_path = crate::modules::exe::resolve_in(Some(&dir), &cand)
        .ok_or_else(|| anyhow!(crate::modules::exe::missing_message(&cand)))?;
    print::section(&format!("{} en esta terminal", svc.alias));
    print::info(format!(
        "{} {} · {}",
        cand[0],
        cmd_args.join(" "),
        dir.display()
    ));

    let status = Command::new(&prog_path)
        .args(&cmd_args)
        .current_dir(&dir)
        .envs(crate::modules::supervisor::env_for_public(
            &svc, &dir, run_cfg,
        ))
        .envs(extra_env.iter().map(|(name, value)| (name, value)))
        .status()
        .with_context(|| format!("no pude lanzar {} en {}", cand[0], dir.display()))?;
    if !status.success() {
        anyhow::bail!(
            "{} terminó con código {}; el arranque se detuvo",
            svc.alias,
            status.code().unwrap_or(1)
        );
    }
    Ok(())
}

fn plan_only(args: &UpArgs, run_cfg: &RunConfig, selection: &[Service]) -> Result<()> {
    if args.clean {
        print::dry_run("se borrarían los target antes de arrancar");
    }
    if !args.skip_build
        && needs_bom(selection)
        && maven::bom_directory(&run_cfg.backend_root).exists()
    {
        print_bom_plan(args.force_bom_clean);
    }
    let busy = ports::listeners();
    let indices: Vec<usize> = (0..selection.len()).collect();
    let plan = crate::modules::supervisor::startup_plan(selection, &indices);
    for (index, _) in plan {
        let svc = &selection[index];
        let dir = svc.path(&run_cfg.backend_root, &run_cfg.frontend_root);
        // Resolve exactly like the supervisor will, so the plan shows the command that
        // is really going to run — including the configured front command.
        let (cand, cmd_args) = crate::modules::supervisor::command_for(svc, run_cfg);
        let mut notes: Vec<String> = Vec::new();
        if !dir.exists() {
            notes.push("FALTA el directorio".into());
        }
        if let Some(p) = svc.port {
            if busy.contains_key(&p) {
                notes.push(format!(
                    "puerto {} ocupado ({})",
                    p,
                    if args.no_kill {
                        "se conserva por --no-kill"
                    } else {
                        "se liberaría"
                    }
                ));
            }
        }
        if svc.gate {
            notes.push("se espera su health check".into());
        }
        print::dry_run(format!(
            "{} {} en {}{}",
            cand.first().map(|s| s.as_str()).unwrap_or("?"),
            cmd_args.join(" "),
            dir.display(),
            if notes.is_empty() {
                String::new()
            } else {
                format!("  [{}]", notes.join(" · "))
            }
        ));
    }
    Ok(())
}

fn equivalent(args: &UpArgs, selection: &[Service]) -> String {
    let mut s = "tg up".to_string();
    if let Some(svc) = &args.service {
        s.push(' ');
        s.push_str(svc);
    } else {
        let extras: Vec<&str> = selection
            .iter()
            .filter(|service| !service.core)
            .map(|service| service.alias.as_str())
            .collect();
        if selection.len() == services::runtime().len() {
            s.push_str(" --all");
        } else if extras.is_empty() {
            s.push_str(" --core");
        } else {
            s.push_str(&format!(" --with {}", extras.join(",")));
        }
    }
    if let Some(m) = args.max_heap_mb {
        s.push_str(&format!(" --max-heap {}", m));
    }
    if let Some(m) = args.min_heap_mb {
        s.push_str(&format!(" --min-heap {}", m));
    }
    if let Some(backup) = &args.backup {
        s.push_str(&format!(
            " --backup {}",
            select::quote(&backup.display().to_string())
        ));
    }
    if args.backup_url.is_some() {
        s.push_str(" --backup-url \"<URL>\"");
    }
    if let Some(database) = &args.backup_database {
        s.push_str(&format!(" --backup-database {}", database));
    }
    if let Some(container) = &args.backup_container {
        s.push_str(&format!(" --backup-container {}", select::quote(container)));
    }
    for (on, flag) in [
        (args.tenant, "--tenant"),
        (args.migrate_only, "--migrate-only"),
        (args.master_only, "--master-only"),
        (args.seed, "--seed"),
        (args.no_seed, "--no-seed"),
        (args.skip_build, "--skip-build"),
        (args.native, "--native"),
        (args.clean, "--clean"),
        (args.no_kill, "--no-kill"),
        (args.force_bom_clean, "--force-bom-clean"),
    ] {
        if on {
            s.push(' ');
            s.push_str(flag);
        }
    }
    if args.timeout != UpArgs::default().timeout {
        s.push_str(&format!(" --timeout {}", args.timeout));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_every_service_keeps_tenant_migrations_explicit() {
        let workspace = tempfile::tempdir().unwrap();
        let manifest = workspace.path().join("tg.toml");
        std::fs::write(
            &manifest,
            "[services.tenant]\ndir = 'service-tenant'\n[services.front]\nrunner = 'npm'",
        )
        .unwrap();
        services::init(Some(&manifest)).unwrap();
        let context = AppContext::new_with_project(true, false, Some(&manifest));
        let arguments = UpArgs {
            all: true,
            ..Default::default()
        };
        let selection = resolve_selection(&context, &arguments).unwrap();
        assert_eq!(
            selection
                .iter()
                .map(|service| service.alias.as_str())
                .collect::<Vec<_>>(),
            ["front"]
        );
        assert_eq!(services::tenant().dir, "service-tenant");
        services::reset_services();
    }

    #[test]
    fn tenant_dry_run_preserves_backup_and_never_contacts_docker() {
        let workspace = crate::modules::features::tests::TestWorkspace::new();
        let backup = workspace.0.join("datos.tar");
        std::fs::write(&backup, b"backup fixture").unwrap();
        let mut config = workspace.config(&[]);
        config.backend_root = workspace.0.join("backend-that-does-not-exist");
        config.database.container = "container-that-does-not-exist".into();
        config.database.seed_file = Some(backup.clone());
        let context = AppContext::new(true, true);
        context.refresh_config(config);
        let arguments = UpArgs {
            service: Some("tenant".into()),
            ..Default::default()
        };
        run(&context, arguments).unwrap();
        assert_eq!(std::fs::read(backup).unwrap(), b"backup fixture");
    }

    #[test]
    fn single_service_equivalent_keeps_tenant_and_backup_options() {
        let arguments = UpArgs {
            service: Some("pos".into()),
            tenant: true,
            backup: Some(std::path::PathBuf::from("datos locales.tar")),
            backup_database: Some("techgrow".into()),
            no_kill: true,
            ..Default::default()
        };
        let command = equivalent(&arguments, &[]);
        assert!(command.starts_with("tg up pos"));
        assert!(command.contains(" --tenant"));
        assert!(command.contains(" --backup \"datos locales.tar\""));
        assert!(command.contains(" --backup-database techgrow"));
        assert!(command.contains(" --no-kill"));
    }

    #[test]
    fn partial_heap_flags_preserve_other_per_service_limits_and_validate() {
        let config = Config::default();
        let maximum = configured_heap(
            &config,
            &UpArgs {
                max_heap_mb: Some(1024),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            maximum["auth"],
            HeapLimits {
                max_mb: 1024,
                min_mb: 192
            }
        );
        let minimum = configured_heap(
            &config,
            &UpArgs {
                min_heap_mb: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            minimum["auth"],
            HeapLimits {
                max_mb: 384,
                min_mb: 64
            }
        );
        assert!(configured_heap(
            &config,
            &UpArgs {
                max_heap_mb: Some(64),
                ..Default::default()
            }
        )
        .is_err());
    }

    fn args() -> UpArgs {
        UpArgs::default()
    }

    #[test]
    fn equivalent_reports_all_core_and_extras() {
        let mut a = args();
        assert_eq!(equivalent(&a, &services::all()), "tg up --all");
        assert_eq!(equivalent(&a, &services::core()), "tg up --core");

        let mut sel = services::core();
        sel.push(services::resolve("pos").unwrap());
        let sel = services::in_startup_order(&sel);
        assert_eq!(equivalent(&a, &sel), "tg up --with pos");

        a.skip_build = true;
        assert_eq!(equivalent(&a, &sel), "tg up --with pos --skip-build");
    }

    #[test]
    fn menu_aliases_all_resolve() {
        for s in services::names() {
            assert!(services::resolve(&s).is_ok(), "no resuelve `{}`", s);
        }
    }

    #[test]
    fn shared_dependencies_are_prepared_for_single_backends_but_not_frontends() {
        assert!(needs_bom(&[services::resolve("pos").unwrap()]));
        assert!(needs_bom(&[services::tenant()]));
        assert!(!needs_bom(&[services::resolve("front").unwrap()]));
    }

    #[test]
    fn up_bom_dry_run_executes_cleanly() {
        let mut a = args();
        a.service = Some("bom".into());
        let ctx = crate::context::AppContext::new(true, false);
        assert!(run(&ctx, a).is_ok());
    }
}

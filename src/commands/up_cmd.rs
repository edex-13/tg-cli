use crate::cli::UpArgs;
use crate::context::AppContext;
use crate::modules::services::{self, Service};
use crate::modules::state::State;
use crate::modules::supervisor::{RunConfig, Supervisor};
use crate::modules::ports;
use crate::ui::{print, select, tui};
use anyhow::{anyhow, Context, Result};
use colored::*;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};



pub fn run(ctx: &AppContext, args: UpArgs) -> Result<()> {
    let cfg = ctx.config()?;
    let backend_root = cfg.backend_root.clone();
    let frontend_root = cfg.frontend_root.clone();
    if !backend_root.exists() {
        return Err(anyhow!(
            "la carpeta de backend no existe: {}\n  Revisa `backend_root` con `tg config`.",
            backend_root.display()
        ));
    }

    if args.clean {
        let roots = vec![backend_root.clone(), frontend_root.clone()];
        let dirs = crate::modules::targets::find_all(&roots);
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

    let run_cfg = RunConfig {
        backend_root: backend_root.clone(),
        frontend_root: frontend_root.clone(),
        heap: cfg.heap.clone(),
        // Both flags together mean "use exactly this everywhere"; one alone still
        // overrides, filling the other from the built-in.
        heap_override: match (args.max_heap_mb, args.min_heap_mb) {
            (None, None) => None,
            (max, min) => Some(crate::config::HeapLimits {
                max_mb: max.unwrap_or(crate::config::HeapLimits::FALLBACK.max_mb),
                min_mb: min.unwrap_or(crate::config::HeapLimits::FALLBACK.min_mb),
            }),
        },
        native_config: args.native,
        ready_timeout: Duration::from_secs(args.timeout as u64),
        front_serve: cfg.front_serve.clone(),
        front_build: cfg.front_build.clone(),
        storybook_serve: cfg.storybook_serve.clone(),
        tasks: cfg.tasks.clone(),
    };

    if args
        .service
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("bom"))
        .unwrap_or(false)
    {
        let project_root = services::project_root().unwrap_or_else(|| backend_root.clone());
        if ctx.dry_run {
            let bom = backend_root.join("bom");
            if bom.exists() {
                print::dry_run(if bom_is_stale(&bom) || args.force_bom_clean {
                    "BOM desactualizado: se instalaría"
                } else {
                    "BOM al día: se saltaría"
                });
            } else {
                print::warn("No se encontró la carpeta `bom`.");
            }
            return Ok(());
        }
        print::section("Compilando BOM");
        build_bom(&project_root, args.force_bom_clean)?;
        return Ok(());
    }

    let selection = resolve_selection(ctx, &args)?;
    if selection.is_empty() {
        print::warn("Ningún servicio seleccionado — nada por hacer.");
        return Ok(());
    }

    // A single service is more useful in the foreground: you are debugging it.
    if args.service.is_some() && selection.len() == 1 {
        return run_single(&args, &run_cfg, selection[0].clone());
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
    select::echo_equivalent(equivalent(&args, &selection));

    if ctx.dry_run {
        return plan_only(&args, &run_cfg, &selection);
    }

    // 1) free the ports we are about to bind — one listener scan, kills in one go
    free_ports(&selection);

    // 2) the BOM, but only when it is actually stale: each Maven invocation costs
    //    seconds of pure JVM startup on this machine
    let project_root = services::project_root().unwrap_or_else(|| backend_root.clone());
    if args.skip_build {
        print::info("BOM omitido (--skip-build)");
    } else {
        build_bom(&project_root, args.force_bom_clean)?;
    }

    // 3) optional one-shot tenant job
    if args.tenant {
        run_tenant(&args, &run_cfg)?;
    }

    // 4) hand over to the supervisor + UI.
    //    The supervisor holds EVERY service, not just the selected ones, so the ones
    //    you did not pick show up as `inactivo` and `a` starts them without leaving.
    //    Repository state is loaded alongside it for context. Git operations are
    //    executed through the typed CLI command bar instead of dashboard shortcuts.
    let git = Arc::new(crate::modules::gitcenter::GitCenter::new(&cfg.repos));
    let everything = services::all();
    let sup = Arc::new(Supervisor::new(&everything, run_cfg));
    let boot: Vec<usize> = everything
        .iter()
        .enumerate()
        .filter(|(_, s)| selection.iter().any(|x| x.alias == s.alias))
        .map(|(i, _)| i)
        .collect();

    // Boot in declared order on its own thread so the UI is live from the first frame
    // and you watch config come up instead of staring at a blank terminal.
    {
        let sup = sup.clone();
        let gates: Vec<usize> = boot
            .iter()
            .copied()
            .filter(|i| everything[*i].gate)
            .collect();
        std::thread::spawn(move || {
            for i in boot {
                sup.start(i);
                // Everything else configures and authenticates against the gates, so
                // wait for those two before continuing. The rest start together.
                if gates.contains(&i) {
                    sup.wait_ready(i);
                }
            }
        });
    }

    tui::run(sup, git)
}

// ─────────────────────────────────────────────────────────────────────────────
// selection
// ─────────────────────────────────────────────────────────────────────────────

fn resolve_selection(ctx: &AppContext, args: &UpArgs) -> Result<Vec<Service>> {
    let project_name = ctx.project_config().and_then(|c| c.name.as_deref());

    if let Some(one) = &args.service {
        return Ok(vec![services::resolve(one)?]);
    }
    if let Some(only) = &args.only {
        return Ok(services::in_startup_order(&services::resolve_all(only)?));
    }
    if args.all {
        let optional = services::optional();
        let names: Vec<String> = optional.iter().map(|s| s.alias.clone()).collect();
        State::remember_services_for(project_name, &names);
        return Ok(services::all());
    }
    if args.core {
        State::remember_services_for(project_name, &[]);
        return Ok(services::core());
    }
    if let Some(with) = &args.with {
        let resolved_with = services::resolve_all(with)?;
        let names: Vec<String> = resolved_with.iter().map(|s| s.alias.clone()).collect();
        State::remember_services_for(project_name, &names);
        let mut sel = services::core();
        sel.extend(resolved_with);
        return Ok(services::in_startup_order(&sel));
    }

    let optional = services::optional();
    if optional.is_empty() {
        return Ok(services::core());
    }

    let state = State::load();
    let previous = state.last_services_for(project_name);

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
    let opt_core = format!("Solo obligatorios / core ({} servicios)", services::core().len());
    let opt_all = format!("Todos los servicios ({} servicios)", services::all().len());
    let opt_pick = "Elegir opcionales…".to_string();

    let choices = vec![
        opt_last.clone(),
        opt_core.clone(),
        opt_all.clone(),
        opt_pick.clone(),
    ];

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
        State::remember_services_for(project_name, &[]);
        return Ok(services::core());
    } else if chosen_choice == opt_all {
        let names: Vec<String> = optional.iter().map(|s| s.alias.clone()).collect();
        State::remember_services_for(project_name, &names);
        return Ok(services::all());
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
    State::remember_services_for(project_name, &names);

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

fn build_bom(root: &Path, force_clean: bool) -> Result<()> {
    let bom = root.join("bom");
    if !bom.exists() {
        return Ok(());
    }
    if !force_clean && !bom_is_stale(&bom) {
        print::success("BOM al día — me lo salto (una invocación de Maven menos)");
        return Ok(());
    }

    let started = Instant::now();
    print::info(if force_clean {
        "compilando BOM desde cero (clean install)…"
    } else {
        "instalando BOM…"
    });

    let mvn = crate::modules::exe::resolve_in(
        Some(&bom),
        &["mvnw.cmd", "mvnw.bat", "mvnw", "mvn.cmd", "mvn.bat", "mvn"],
    )
    .ok_or_else(|| anyhow!(crate::modules::exe::missing_message(&["mvn"])))?;
    let mut cmd = Command::new(&mvn);
    if force_clean {
        cmd.arg("clean");
    }
    let status = cmd
        .args(bom_install_args())
        .current_dir(&bom)
        // Maven needs more room than the services it builds.
        .env("JAVA_TOOL_OPTIONS", "-Xmx1024m -Xms256m")
        .status()
        .context("no pude ejecutar maven para el BOM")?;
    if !status.success() {
        return Err(anyhow!(
            "falló la instalación del BOM. A mano: cd {} && mvn install -T1C -DskipTests",
            bom.display()
        ));
    }
    print::success(format!(
        "BOM instalado en {:.1}s",
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// Arguments for the BOM build. `-T1C` runs the reactor with one thread per core:
/// the BOM has ~9 modules that otherwise build strictly one after another, and
/// the reactor already orders them by dependency. If a plugin ever proves not
/// thread-safe (build failure), revert to sequential and record it in PERF.
fn bom_install_args() -> [&'static str; 5] {
    ["install", "-T", "1C", "-Dmaven.test.skip=true", "-q"]
}

/// True when any source file is newer than the newest built jar, or when any submodule is missing its jar.
fn bom_is_stale(bom: &Path) -> bool {
    // Check all subdirectories that contain a pom.xml
    if let Ok(entries) = std::fs::read_dir(bom) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("pom.xml").exists() {
                let target = path.join("target");
                let has_jar = target.exists()
                    && std::fs::read_dir(&target)
                        .map(|mut d| {
                            d.any(|f| {
                                f.map(|e| {
                                    e.path()
                                        .extension()
                                        .map(|ext| ext == "jar")
                                        .unwrap_or(false)
                                })
                                .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                if !has_jar {
                    return true;
                }
            }
        }
    }

    let in_target = |e: &walkdir::DirEntry| e.path().components().any(|c| c.as_os_str() == "target");

    let newest_jar = newest_mtime(bom, &|e| {
        e.file_type().is_file()
            && in_target(e)
            && e.path().extension().map(|x| x == "jar").unwrap_or(false)
    });
    let Some(jar) = newest_jar else { return true };

    let newest_src = newest_mtime(bom, &|e| {
        e.file_type().is_file()
            && !in_target(e)
            && (e.file_name() == "pom.xml"
                || e.path()
                    .extension()
                    .map(|x| {
                        x == "java" || x == "xml" || x == "yml" || x == "yaml" || x == "properties"
                    })
                    .unwrap_or(false))
    });
    newest_src.map(|src| src > jar).unwrap_or(false)
}

fn newest_mtime(
    dir: &Path,
    keep: &dyn Fn(&walkdir::DirEntry) -> bool,
) -> Option<std::time::SystemTime> {
    walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| keep(e))
        .filter_map(|e| e.metadata().ok().and_then(|m| m.modified().ok()))
        .max()
}

// ─────────────────────────────────────────────────────────────────────────────
// single service / tenant / plan
// ─────────────────────────────────────────────────────────────────────────────

/// One service, output straight to this terminal — the debugging case.
fn run_single(args: &UpArgs, run_cfg: &RunConfig, svc: Service) -> Result<()> {
    let dir = svc.path(&run_cfg.backend_root, &run_cfg.frontend_root);
    if !dir.exists() {
        return Err(anyhow!("directorio no encontrado: {}", dir.display()));
    }
    if svc.port.is_some() {
        free_ports(&[svc.clone()]);
    }
    // Same resolution the supervisor uses, so the configured front command applies here
    // too and `Command` gets a full path instead of a name it cannot find.
    let (candidates, cmd_args) = crate::modules::supervisor::command_for(&svc, run_cfg);
    let cand: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
    let prog_path = crate::modules::exe::resolve(&cand)
        .ok_or_else(|| anyhow!(crate::modules::exe::missing_message(&cand)))?;
    print::section(&format!("{} en esta terminal", svc.alias));
    print::info(format!("{} {} · {}", cand[0], cmd_args.join(" "), dir.display()));

    let _ = args;
    let status = Command::new(&prog_path)
        .args(&cmd_args)
        .current_dir(&dir)
        .envs(crate::modules::supervisor::env_for_public(&svc, &dir, run_cfg))
        .status()
        .with_context(|| format!("no pude lanzar {} en {}", cand[0], dir.display()))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn run_tenant(args: &UpArgs, run_cfg: &RunConfig) -> Result<()> {
    let svc = services::tenant();
    let dir = svc.path(&run_cfg.backend_root, &run_cfg.frontend_root);
    if !dir.exists() {
        print::warn(format!("{} no encontrado — lo salto", svc.dir));
        return Ok(());
    }
    print::info("ejecutando tenant (migraciones/init)…");
    run_single(args, run_cfg, svc)
}

fn plan_only(args: &UpArgs, run_cfg: &RunConfig, selection: &[Service]) -> Result<()> {
    let busy = ports::listeners();
    for svc in selection {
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
                notes.push(format!("puerto {} ocupado (se liberaría)", p));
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
    if !args.skip_build {
        let bom = run_cfg.backend_root.join("bom");
        if bom.exists() {
            print::dry_run(if bom_is_stale(&bom) {
                "BOM desactualizado: se instalaría"
            } else {
                "BOM al día: se saltaría"
            });
        }
    }
    Ok(())
}

fn equivalent(args: &UpArgs, selection: &[Service]) -> String {
    let mut s = "tg up".to_string();
    if let Some(svc) = &args.service {
        s.push(' ');
        s.push_str(svc);
        return s;
    }
    let extras: Vec<&str> = selection.iter().filter(|x| !x.core).map(|x| x.alias.as_str()).collect();
    if selection.len() == services::all().len() {
        s.push_str(" --all");
    } else if extras.is_empty() {
        s.push_str(" --core");
    } else {
        s.push_str(&format!(" --with {}", extras.join(",")));
    }
    if let Some(m) = args.max_heap_mb {
        s.push_str(&format!(" --max-heap {}", m));
    }
    if let Some(m) = args.min_heap_mb {
        s.push_str(&format!(" --min-heap {}", m));
    }
    for (on, flag) in [
        (args.tenant, "--tenant"),
        (args.skip_build, "--skip-build"),
        (args.native, "--native"),
        (args.clean, "--clean"),
    ] {
        if on {
            s.push(' ');
            s.push_str(flag);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn stale_bom_detection_treats_missing_jars_as_stale() {
        let tmp = std::env::temp_dir().join(format!("tg-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("common")).unwrap();
        std::fs::write(tmp.join("common").join("pom.xml"), "<project/>").unwrap();
        assert!(bom_is_stale(&tmp));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fresh_bom_is_not_rebuilt() {
        let tmp = std::env::temp_dir().join(format!("tg-bom-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("common").join("target")).unwrap();
        std::fs::write(tmp.join("common").join("pom.xml"), "<project/>").unwrap();
        // Jar written after the source, so nothing to rebuild.
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(tmp.join("common").join("target").join("common.jar"), "x").unwrap();
        assert!(!bom_is_stale(&tmp));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bom_build_uses_parallel_reactor() {
        let args = bom_install_args();
        assert!(args.contains(&"install"));
        assert!(
            args.contains(&"-T") && args.contains(&"1C"),
            "el BOM debe compilarse en paralelo, args: {:?}",
            args
        );
        assert!(args.contains(&"-Dmaven.test.skip=true"));
    }

    #[test]
    fn up_bom_dry_run_executes_cleanly() {
        let mut a = args();
        a.service = Some("bom".into());
        let ctx = crate::context::AppContext::new(true, false);
        assert!(run(&ctx, a).is_ok());
    }
}

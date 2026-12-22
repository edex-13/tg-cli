//! The service registry: what exists, what is mandatory, in what order things come
//! up, and how each one is actually launched.

use crate::modules::project_config;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::RwLock;

/// How a service is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    /// `mvn spring-boot:run -q`
    #[default]
    Maven,
    /// `npm start` (Angular dev server)
    Npm,
    /// `npm run storybook` (the UI library's component catalogue)
    Storybook,
}

/// Which configured root the service's directory hangs off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Root {
    #[default]
    Backend,
    Frontend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Short name used on the command line, in the TUI and in log prefixes.
    pub alias: String,
    /// Name used by the team / in the original script.
    pub full: String,
    /// Directory, relative to its root.
    pub dir: String,
    pub port: Option<u16>,
    /// Part of the mandatory core: nothing else works without these.
    pub core: bool,
    /// The rest of the stack waits for this one to be healthy before starting.
    pub gate: bool,
    pub runner: Runner,
    pub root: Root,
    /// Optional command override from tg.toml.
    pub custom_command: Option<String>,
    /// Optional health endpoint override from tg.toml (`health_path`).
    /// `None` means "use the runner default"; an empty string forces a
    /// TCP-only check. This is what lets non-Spring services such as the
    /// FastAPI agents (`/health/live`) report readiness without faking an
    /// `/actuator/health` alias that would hide the configuration problem.
    pub health_path_override: Option<String>,
}

/// Hardcoded fallback service definitions.
fn hardcoded_services() -> Vec<Service> {
    vec![
        Service {
            alias: "config".into(),
            full: "servidor-configuracion".into(),
            dir: "svc-servidor-configuracion".into(),
            port: Some(8071),
            core: true,
            gate: true,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "auth".into(),
            full: "servidor-autenticacion".into(),
            dir: "svc-servidor-autenticacion".into(),
            port: Some(8073),
            core: true,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "gateway".into(),
            full: "servidor-gateway".into(),
            dir: "svc-servidor-gateway".into(),
            port: Some(8072),
            core: true,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "usuarios".into(),
            full: "servicio-usuarios".into(),
            dir: "svc-usuarios".into(),
            port: Some(8080),
            core: true,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "inventarios".into(),
            full: "servicio-inventarios".into(),
            dir: "svc-inventarios".into(),
            port: Some(8081),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "facturacion".into(),
            full: "servicio-facturacion".into(),
            dir: "svc-facturacion".into(),
            port: Some(8082),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "contabilidad".into(),
            full: "servicio-contabilidad".into(),
            dir: "svc-contabilidad".into(),
            port: Some(8083),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "financiero".into(),
            full: "servicio-financiero".into(),
            dir: "svc-financiero".into(),
            port: Some(8085),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "pos".into(),
            full: "servicio-pos".into(),
            dir: "svc-pos".into(),
            port: Some(8086),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "organizacion".into(),
            full: "servicio-organizacion".into(),
            dir: "svc-organizacion".into(),
            port: Some(8084),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "reportes".into(),
            full: "servicio-reportes".into(),
            dir: "svc-reportes".into(),
            port: Some(8090),
            core: false,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "admin".into(),
            full: "servicio-admin".into(),
            dir: "svc-admin".into(),
            port: Some(8075),
            core: true,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        Service {
            alias: "bff".into(),
            full: "servicio-bff-web".into(),
            dir: "svc-bff-web".into(),
            port: Some(8074),
            core: true,
            gate: false,
            runner: Runner::Maven,
            root: Root::Backend,
            custom_command: None,
            health_path_override: None,
        },
        // Frontend compilation can start while backend dependencies become ready.
        Service {
            alias: "front".into(),
            full: "app-gestion-servicios-alimentacion".into(),
            dir: "app-gestion-servicios-alimentacion".into(),
            port: Some(4200),
            core: true,
            gate: false,
            runner: Runner::Npm,
            root: Root::Frontend,
            custom_command: None,
            health_path_override: None,
        },
        // The UI library's Storybook. Independent of the backend, so it is optional and
        // goes last: you turn it on when you are working on components.
        Service {
            alias: "storybook".into(),
            full: "tg-ui-angular (storybook)".into(),
            dir: "tg-ui-angular".into(),
            port: Some(6006),
            core: false,
            gate: false,
            runner: Runner::Storybook,
            root: Root::Frontend,
            custom_command: None,
            health_path_override: None,
        },
    ]
}

/// Migrations / init job: runs to completion, serves no HTTP.
pub fn tenant() -> Service {
    let mut tenant = Service {
        alias: "tenant".into(),
        full: "servicio-tenant".into(),
        dir: "svc-tenant".into(),
        port: None,
        core: false,
        gate: false,
        runner: Runner::Maven,
        root: Root::Backend,
        custom_command: None,
        health_path_override: None,
    };
    if let Some(service) = get_services()
        .into_iter()
        .find(|service| service.alias == "tenant")
    {
        return service;
    }
    if let Some(project) = project_manifest().and_then(|path| project_config::load(&path).ok()) {
        if let Some(repository) = project
            .repos
            .get("tenant")
            .filter(|repo| !repo.dir.is_empty())
        {
            tenant.dir.clone_from(&repository.dir);
        }
    }
    tenant.full.clone_from(&tenant.dir);
    tenant
}

/// Extra spellings people actually type.
const EXTRA_ALIASES: &[(&str, &str)] = &[
    ("configuracion", "config"),
    ("autenticacion", "auth"),
    ("inventario", "inventarios"),
    ("facturación", "facturacion"),
    ("bff-web", "bff"),
    ("reporte", "reportes"),
    ("app", "front"),
    ("angular", "front"),
    ("web", "front"),
    ("lib", "storybook"),
    ("libreria", "storybook"),
    ("librería", "storybook"),
    ("ui", "storybook"),
    ("sb", "storybook"),
];

#[cfg(test)]
thread_local! {
    static LOADED_SERVICES: std::cell::RefCell<Option<Vec<Service>>> = const { std::cell::RefCell::new(None) };
    static LOADED_MANIFEST: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(not(test))]
static LOADED_SERVICES: RwLock<Option<Vec<Service>>> = RwLock::new(None);
#[cfg(not(test))]
static LOADED_MANIFEST: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Set loaded services dynamically.
pub fn set_services(svcs: Vec<Service>) {
    #[cfg(test)]
    LOADED_SERVICES.with(|cell| *cell.borrow_mut() = Some(svcs));
    #[cfg(not(test))]
    {
        let mut lock = LOADED_SERVICES.write().unwrap();
        *lock = Some(svcs);
    }
}

/// Reset loaded services to default/uninitialized.
pub fn reset_services() {
    #[cfg(test)]
    {
        LOADED_SERVICES.with(|cell| *cell.borrow_mut() = None);
        LOADED_MANIFEST.with(|cell| *cell.borrow_mut() = None);
    }
    #[cfg(not(test))]
    {
        let mut lock = LOADED_SERVICES.write().unwrap();
        *lock = None;
        *LOADED_MANIFEST.write().unwrap() = None;
    }
}

pub fn project_manifest() -> Option<PathBuf> {
    #[cfg(test)]
    {
        LOADED_MANIFEST.with(|cell| cell.borrow().clone())
    }
    #[cfg(not(test))]
    {
        LOADED_MANIFEST.read().unwrap().clone()
    }
}

pub fn project_root() -> Option<PathBuf> {
    project_manifest().and_then(|manifest| manifest.parent().map(Path::to_path_buf))
}

fn get_services() -> Vec<Service> {
    #[cfg(test)]
    {
        LOADED_SERVICES.with(|cell| match cell.borrow().as_ref() {
            Some(s) => s.clone(),
            None => hardcoded_services(),
        })
    }
    #[cfg(not(test))]
    {
        let lock = LOADED_SERVICES.read().unwrap();
        match lock.as_ref() {
            Some(s) => s.clone(),
            None => hardcoded_services(),
        }
    }
}

/// Initialize services from `tg.toml` (if found) or fallback to hardcoded list.
/// Returns the path to `tg.toml` if one was discovered and loaded.
pub fn init(project_root: Option<&Path>) -> Result<Option<PathBuf>> {
    let loaded = project_config::load_from_path_or_cwd(project_root)?;
    if let Some((path, cfg)) = loaded {
        let manifest = Some(path.clone());
        #[cfg(test)]
        LOADED_MANIFEST.with(|cell| *cell.borrow_mut() = manifest);
        #[cfg(not(test))]
        {
            *LOADED_MANIFEST.write().unwrap() = manifest;
        }

        let mut svcs = Vec::new();
        for (alias, s_cfg) in cfg.services {
            let dir = if s_cfg.dir.is_empty() {
                alias.clone()
            } else {
                s_cfg.dir
            };
            let root = match s_cfg.runner {
                Runner::Npm | Runner::Storybook => Root::Frontend,
                Runner::Maven => Root::Backend,
            };
            svcs.push(Service {
                alias: alias.clone(),
                full: dir.clone(),
                dir,
                port: s_cfg.port,
                core: s_cfg.core,
                gate: s_cfg.gate,
                runner: s_cfg.runner,
                root,
                custom_command: s_cfg.command,
                health_path_override: s_cfg.health_path,
            });
        }
        set_services(svcs);
        Ok(Some(path))
    } else {
        #[cfg(test)]
        LOADED_MANIFEST.with(|cell| *cell.borrow_mut() = None);
        #[cfg(not(test))]
        {
            *LOADED_MANIFEST.write().unwrap() = None;
        }
        set_services(hardcoded_services());
        Ok(None)
    }
}

pub fn core() -> Vec<Service> {
    runtime()
        .into_iter()
        .filter(|service| service.core)
        .collect()
}

pub fn optional() -> Vec<Service> {
    runtime()
        .into_iter()
        .filter(|service| !service.core)
        .collect()
}

pub fn runtime() -> Vec<Service> {
    get_services()
        .into_iter()
        .filter(|service| service.alias != "tenant")
        .collect()
}

pub fn all() -> Vec<Service> {
    get_services()
}

/// Resolve one user-typed token: exact alias, known synonym, then unique substring
/// over alias / full name / directory.
pub fn resolve(token: &str) -> Result<Service> {
    let t = token.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err(anyhow!("nombre de servicio vacío"));
    }
    if matches!(t.as_str(), "tenant" | "svc-tenant" | "servicio-tenant") {
        return Ok(tenant());
    }
    let svcs = get_services();
    if let Some(s) = svcs.iter().find(|s| s.alias.to_ascii_lowercase() == t) {
        return Ok(s.clone());
    }
    if let Some((_, target)) = EXTRA_ALIASES.iter().find(|(k, _)| *k == t) {
        return resolve(target);
    }
    let hits: Vec<Service> = svcs
        .into_iter()
        .filter(|s| {
            s.alias.to_ascii_lowercase().contains(&t)
                || s.full.to_ascii_lowercase().contains(&t)
                || s.dir.to_ascii_lowercase().contains(&t)
        })
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(anyhow!(
            "no conozco el servicio `{}`. Disponibles: {}",
            token,
            names().join(", ")
        )),
        _ => Err(anyhow!(
            "`{}` es ambiguo — coincide con: {}",
            token,
            hits.iter()
                .map(|s| s.alias.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub fn resolve_all(tokens: &[String]) -> Result<Vec<Service>> {
    let mut out: Vec<Service> = Vec::with_capacity(tokens.len());
    for t in tokens {
        let s = resolve(t)?;
        if !out.iter().any(|e| e.alias == s.alias) {
            out.push(s);
        }
    }
    Ok(out)
}

pub fn names() -> Vec<String> {
    let mut v: Vec<String> = get_services().into_iter().map(|s| s.alias).collect();
    if !v.iter().any(|name| name == "tenant") {
        v.push("tenant".into());
    }
    v
}

/// Put a selection back into declared startup order, so callers can pass services in
/// any order and still get a correct boot sequence. This is what guarantees the order.
pub fn in_startup_order(selected: &[Service]) -> Vec<Service> {
    let all_svcs = get_services();
    all_svcs
        .into_iter()
        .filter(|s| selected.iter().any(|x| x.alias == s.alias))
        .collect()
}

impl Service {
    /// Working directory, resolved against the right configured root.
    pub fn path(&self, backend_root: &Path, frontend_root: &Path) -> PathBuf {
        if let Some(p_root) = project_root() {
            return p_root.join(&self.dir);
        }
        match self.root {
            Root::Backend => backend_root.join(&self.dir),
            Root::Frontend => frontend_root.join(&self.dir),
        }
    }

    /// Program candidates plus arguments. Candidates rather than one name because
    /// `Command` ignores `PATHEXT`: Maven and npm exist only as `.cmd` wrappers, so a
    /// bare "mvn" fails with "program not found". See `modules::exe`.
    pub fn command(&self) -> (&'static [&'static str], Vec<&'static str>) {
        match self.runner {
            Runner::Maven => (
                super::maven::EXECUTABLES,
                super::maven::RUN_ARGUMENTS.to_vec(),
            ),
            Runner::Npm => (&["npm.cmd", "npm.bat", "npm"], vec!["start"]),
            Runner::Storybook => (&["npm.cmd", "npm.bat", "npm"], vec!["run", "storybook"]),
        }
    }

    /// Name shown to the user when reporting what is being run.
    pub fn program_label(&self) -> &'static str {
        self.command().0.first().copied().unwrap_or("?")
    }

    /// Health endpoint path, or `None` when only a TCP check makes sense.
    ///
    /// A `health_path` set in `tg.toml` always wins over the runner default,
    /// so non-Spring services (FastAPI agents on `/health/live`, …) are
    /// probed where they really serve instead of faking an
    /// `/actuator/health` alias. An explicit empty string forces the
    /// TCP-only check.
    pub fn health_path(&self) -> Option<&str> {
        if let Some(o) = self.health_path_override.as_deref() {
            return if o.is_empty() { None } else { Some(o) };
        }
        match self.runner {
            Runner::Maven => Some("/actuator/health"),
            // Neither the Angular dev server nor Storybook has an actuator; an open
            // port means they are serving.
            Runner::Npm | Runner::Storybook => None,
        }
    }

    /// URL worth opening in a browser, when there is one.
    pub fn url(&self) -> Option<String> {
        self.port.map(|p| format!("http://localhost:{}", p))
    }

    pub fn label(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{}", self.alias, p),
            None => self.alias.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_is_the_mandatory_set_plus_front() {
        reset_services();
        let mut got: Vec<String> = core().into_iter().map(|s| s.alias).collect();
        got.sort();
        assert_eq!(
            got,
            vec!["admin", "auth", "bff", "config", "front", "gateway", "usuarios"]
        );
    }

    #[test]
    fn optional_covers_the_rest_including_storybook() {
        reset_services();
        assert_eq!(core().len() + optional().len(), all().len());
        let mut got: Vec<String> = optional().into_iter().map(|s| s.alias).collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                "contabilidad",
                "facturacion",
                "financiero",
                "inventarios",
                "organizacion",
                "pos",
                "reportes",
                "storybook"
            ]
        );
    }

    #[test]
    fn storybook_runs_the_library_from_the_frontend_root() {
        reset_services();
        let sb = resolve("storybook").unwrap();
        assert_eq!(sb.runner, Runner::Storybook);
        assert_eq!(sb.port, Some(6006));
        let (candidates, args) = sb.command();
        assert_eq!(candidates[0], "npm.cmd");
        assert_eq!(args, vec!["run", "storybook"]);
        assert!(sb.health_path().is_none());
        assert_eq!(
            sb.path(Path::new(r"C:\back"), Path::new(r"C:\tech-grow")),
            Path::new(r"C:\tech-grow\tg-ui-angular")
        );
    }

    #[test]
    fn library_synonyms_resolve_to_storybook() {
        reset_services();
        for token in ["lib", "libreria", "ui", "sb", "tg-ui-angular"] {
            assert_eq!(
                resolve(token).unwrap().alias,
                "storybook",
                "falló `{}`",
                token
            );
        }
    }

    #[test]
    fn only_config_gates_the_rest() {
        reset_services();
        let gates: Vec<String> = all()
            .into_iter()
            .filter(|s| s.gate)
            .map(|s| s.alias)
            .collect();
        assert_eq!(gates, vec!["config"]);
    }

    #[test]
    fn registry_lists_config_then_backends_then_frontends() {
        reset_services();
        let services = all();
        assert_eq!(services[0].alias, "config");
        assert_eq!(services[1].alias, "auth");

        let pos = |alias: &str| services.iter().position(|s| s.alias == alias).unwrap();
        // Registry/display order; the supervisor schedules frontend compilation early.
        assert!(pos("front") > pos("bff"));
        assert!(pos("front") > pos("admin"));
        // Storybook is independent of the stack, so it brings up the rear.
        assert_eq!(services[services.len() - 1].alias, "storybook");
        assert!(pos("storybook") > pos("front"));
    }

    #[test]
    fn ports_are_unique() {
        reset_services();
        let mut ports: Vec<u16> = all().iter().filter_map(|s| s.port).collect();
        let total = ports.len();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), total, "hay puertos repetidos");
    }

    #[test]
    fn aliases_are_unique() {
        reset_services();
        let mut a: Vec<String> = all().into_iter().map(|s| s.alias).collect();
        let total = a.len();
        a.sort();
        a.dedup();
        assert_eq!(a.len(), total);
    }

    #[test]
    fn resolves_aliases_and_synonyms() {
        reset_services();
        assert_eq!(resolve("pos").unwrap().dir, "svc-pos");
        assert_eq!(resolve("configuracion").unwrap().alias, "config");
        assert_eq!(resolve("autenticacion").unwrap().alias, "auth");
        assert_eq!(resolve("bff-web").unwrap().alias, "bff");
        assert_eq!(resolve("angular").unwrap().alias, "front");
        assert_eq!(resolve("tenant").unwrap().dir, "svc-tenant");
    }

    #[test]
    fn rejects_unknown_and_reports_options() {
        reset_services();
        let err = resolve("noexiste").unwrap_err().to_string();
        assert!(err.contains("no conozco"), "{}", err);
        assert!(
            err.contains("Disponibles:") && err.contains("config"),
            "{}",
            err
        );
    }

    #[test]
    fn startup_order_is_restored_regardless_of_input_order() {
        reset_services();
        let scrambled = vec![
            resolve("front").unwrap(),
            resolve("bff").unwrap(),
            resolve("config").unwrap(),
            resolve("pos").unwrap(),
        ];
        let ordered: Vec<String> = in_startup_order(&scrambled)
            .into_iter()
            .map(|s| s.alias)
            .collect();
        assert_eq!(ordered, vec!["config", "pos", "bff", "front"]);
    }

    #[test]
    fn front_runs_with_npm_from_the_frontend_root() {
        reset_services();
        let f = resolve("front").unwrap();
        assert_eq!(f.runner, Runner::Npm);
        assert_eq!(f.root, Root::Frontend);
        let (candidates, args) = f.command();
        assert_eq!(candidates[0], "npm.cmd");
        assert_eq!(args, vec!["start"]);
        assert!(f.health_path().is_none());
        let p = f.path(Path::new(r"C:\back"), Path::new(r"C:\tech-grow"));
        assert_eq!(
            p,
            Path::new(r"C:\tech-grow\app-gestion-servicios-alimentacion")
        );
    }

    #[test]
    fn backend_services_run_with_maven_from_the_backend_root() {
        reset_services();
        let s = resolve("pos").unwrap();
        assert_eq!(s.runner, Runner::Maven);
        let (candidates, args) = s.command();
        assert_eq!(candidates[0], "mvnw.cmd");
        assert!(
            candidates.contains(&"mvn"),
            "debe quedar `mvn` como último recurso"
        );
        assert!(args.contains(&"spring-boot:run"));
        assert_eq!(s.health_path(), Some("/actuator/health"));
        let p = s.path(Path::new(r"C:\back"), Path::new(r"C:\front"));
        assert_eq!(p, Path::new(r"C:\back\svc-pos"));
    }

    #[test]
    fn health_path_override_wins_over_runner_default() {
        reset_services();
        let mut agentes = resolve("pos").unwrap();
        // Default de Spring sin override.
        assert_eq!(agentes.health_path(), Some("/actuator/health"));
        // El agente FastAPI declara su propio endpoint.
        agentes.health_path_override = Some("/health/live".into());
        assert_eq!(agentes.health_path(), Some("/health/live"));
        // Cadena vacía = solo TCP, sin HTTP.
        agentes.health_path_override = Some(String::new());
        assert!(agentes.health_path().is_none());
    }

    #[test]
    fn init_with_toml_sets_dynamic_services() {
        let tmp = std::env::temp_dir().join(format!("tg-services-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let toml_file = tmp.join("tg.toml");
        std::fs::write(
            &toml_file,
            r#"
name = "custom-product"

[services.custom_api]
dir = "api"
port = 9090
runner = "maven"
core = true
gate = false

[services.agentes]
dir = "svc-agentes"
port = 8090
runner = "maven"
command = ".venv\\Scripts\\python.exe -m uvicorn app.main:app --host 0.0.0.0 --port 8090"
core = true
gate = false
health_path = "/health/live"
"#,
        )
        .unwrap();

        let loaded_path = init(Some(&toml_file)).unwrap();
        assert_eq!(loaded_path, Some(toml_file));

        assert_eq!(all().len(), 2);
        assert_eq!(all()[0].alias, "custom_api");
        assert_eq!(all()[0].port, Some(9090));
        assert!(all()[0].core);
        // Sin override se mantiene el default de Spring.
        assert_eq!(all()[0].health_path(), Some("/actuator/health"));

        let agentes = resolve("agentes").unwrap();
        assert_eq!(agentes.dir, "svc-agentes");
        assert_eq!(
            agentes.health_path(),
            Some("/health/live"),
            "el agente debe sondar /health/live, no /actuator/health"
        );

        reset_services();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

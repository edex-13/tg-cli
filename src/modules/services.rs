//! The service registry: what exists, what is mandatory, in what order things come
//! up, and how each one is actually launched.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// How a service is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    /// `mvn spring-boot:run -q`
    Maven,
    /// `npm start` (Angular dev server)
    Npm,
    /// `npm run storybook` (the UI library's component catalogue)
    Storybook,
}

/// Which configured root the service's directory hangs off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    Backend,
    Frontend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Service {
    /// Short name used on the command line, in the TUI and in log prefixes.
    pub alias: &'static str,
    /// Name used by the team / in the original script.
    pub full: &'static str,
    /// Directory, relative to its root.
    pub dir: &'static str,
    pub port: Option<u16>,
    /// Part of the mandatory core: nothing else works without these.
    pub core: bool,
    /// The rest of the stack waits for this one to be healthy before starting.
    pub gate: bool,
    pub runner: Runner,
    pub root: Root,
}

/// Declared in startup order — this order *is* the contract, everything else derives
/// from it. Mandatory core: config, auth, gateway, usuarios, admin, bff (+ front).
pub const SERVICES: &[Service] = &[
    Service { alias: "config",       full: "servidor-configuracion", dir: "svc-servidor-configuracion", port: Some(8071), core: true,  gate: true,  runner: Runner::Maven, root: Root::Backend },
    Service { alias: "auth",         full: "servidor-autenticacion", dir: "svc-servidor-autenticacion", port: Some(8073), core: true,  gate: true,  runner: Runner::Maven, root: Root::Backend },
    Service { alias: "gateway",      full: "servidor-gateway",       dir: "svc-servidor-gateway",       port: Some(8072), core: true,  gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "usuarios",     full: "servicio-usuarios",      dir: "svc-usuarios",               port: Some(8080), core: true,  gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "inventarios",  full: "servicio-inventarios",   dir: "svc-inventarios",            port: Some(8081), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "facturacion",  full: "servicio-facturacion",   dir: "svc-facturacion",            port: Some(8082), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "contabilidad", full: "servicio-contabilidad",  dir: "svc-contabilidad",           port: Some(8083), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "pos",          full: "servicio-pos",           dir: "svc-pos",                    port: Some(8086), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "organizacion", full: "servicio-organizacion",  dir: "svc-organizacion",           port: Some(8084), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "reportes",     full: "servicio-reportes",      dir: "svc-reportes",               port: Some(8090), core: false, gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "admin",        full: "servicio-admin",         dir: "svc-admin",                  port: Some(8075), core: true,  gate: false, runner: Runner::Maven, root: Root::Backend },
    Service { alias: "bff",          full: "servicio-bff-web",       dir: "svc-bff-web",                port: Some(8074), core: true,  gate: false, runner: Runner::Maven, root: Root::Backend },
    // The Angular app: after the backend, because it talks to everything above it.
    Service { alias: "front",        full: "app-gestion-servicios-alimentacion", dir: "app-gestion-servicios-alimentacion", port: Some(4200), core: true, gate: false, runner: Runner::Npm, root: Root::Frontend },
    // The UI library's Storybook. Independent of the backend, so it is optional and
    // goes last: you turn it on when you are working on components.
    Service { alias: "storybook",    full: "tg-ui-angular (storybook)", dir: "tg-ui-angular", port: Some(6006), core: false, gate: false, runner: Runner::Storybook, root: Root::Frontend },
];

/// Migrations / init job: runs to completion, serves no HTTP.
pub const TENANT: Service = Service {
    alias: "tenant",
    full: "servicio-tenant",
    dir: "svc-tenant",
    port: None,
    core: false,
    gate: false,
    runner: Runner::Maven,
    root: Root::Backend,
};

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

pub fn core() -> Vec<Service> {
    SERVICES.iter().copied().filter(|s| s.core).collect()
}

pub fn optional() -> Vec<Service> {
    SERVICES.iter().copied().filter(|s| !s.core).collect()
}

pub fn all() -> Vec<Service> {
    SERVICES.to_vec()
}

/// Resolve one user-typed token: exact alias, known synonym, then unique substring
/// over alias / full name / directory.
pub fn resolve(token: &str) -> Result<Service> {
    let t = token.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err(anyhow!("nombre de servicio vacío"));
    }
    if t == TENANT.alias || t.contains("tenant") {
        return Ok(TENANT);
    }
    if let Some(s) = SERVICES.iter().find(|s| s.alias == t) {
        return Ok(*s);
    }
    if let Some((_, target)) = EXTRA_ALIASES.iter().find(|(k, _)| *k == t) {
        return resolve(target);
    }
    let hits: Vec<Service> = SERVICES
        .iter()
        .copied()
        .filter(|s| s.alias.contains(&t) || s.full.contains(&t) || s.dir.contains(&t))
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(anyhow!(
            "no conozco el servicio `{}`. Disponibles: {}",
            token,
            names().join(", ")
        )),
        _ => Err(anyhow!(
            "`{}` es ambiguo — coincide con: {}",
            token,
            hits.iter().map(|s| s.alias).collect::<Vec<_>>().join(", ")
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

pub fn names() -> Vec<&'static str> {
    let mut v: Vec<&str> = SERVICES.iter().map(|s| s.alias).collect();
    v.push(TENANT.alias);
    v
}

/// Put a selection back into declared startup order, so callers can pass services in
/// any order and still get a correct boot sequence. This is what guarantees the order.
pub fn in_startup_order(selected: &[Service]) -> Vec<Service> {
    SERVICES
        .iter()
        .copied()
        .filter(|s| selected.iter().any(|x| x.alias == s.alias))
        .collect()
}

impl Service {
    /// Working directory, resolved against the right configured root.
    pub fn path(&self, backend_root: &Path, frontend_root: &Path) -> PathBuf {
        match self.root {
            Root::Backend => backend_root.join(self.dir),
            Root::Frontend => frontend_root.join(self.dir),
        }
    }

    /// Program candidates plus arguments. Candidates rather than one name because
    /// `Command` ignores `PATHEXT`: Maven and npm exist only as `.cmd` wrappers, so a
    /// bare "mvn" fails with "program not found". See `modules::exe`.
    pub fn command(&self) -> (&'static [&'static str], Vec<&'static str>) {
        match self.runner {
            Runner::Maven => (&["mvn.cmd", "mvn.bat", "mvn"], vec!["spring-boot:run", "-q"]),
            Runner::Npm => (&["npm.cmd", "npm.bat", "npm"], vec!["start"]),
            Runner::Storybook => (&["npm.cmd", "npm.bat", "npm"], vec!["run", "storybook"]),
        }
    }

    /// Name shown to the user when reporting what is being run.
    pub fn program_label(&self) -> &'static str {
        self.command().0.first().copied().unwrap_or("?")
    }

    /// Health endpoint path, or `None` when only a TCP check makes sense.
    pub fn health_path(&self) -> Option<&'static str> {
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
            None => self.alias.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_is_the_mandatory_set_plus_front() {
        let mut got: Vec<&str> = core().iter().map(|s| s.alias).collect();
        got.sort();
        assert_eq!(
            got,
            vec!["admin", "auth", "bff", "config", "front", "gateway", "usuarios"]
        );
    }

    #[test]
    fn optional_covers_the_rest_including_storybook() {
        assert_eq!(core().len() + optional().len(), SERVICES.len());
        let mut got: Vec<&str> = optional().iter().map(|s| s.alias).collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                "contabilidad", "facturacion", "inventarios", "organizacion", "pos",
                "reportes", "storybook"
            ]
        );
    }

    #[test]
    fn storybook_runs_the_library_from_the_frontend_root() {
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
        for token in ["lib", "libreria", "ui", "sb", "tg-ui-angular"] {
            assert_eq!(resolve(token).unwrap().alias, "storybook", "falló `{}`", token);
        }
    }

    #[test]
    fn only_config_and_auth_gate_the_rest() {
        let gates: Vec<&str> = SERVICES.iter().filter(|s| s.gate).map(|s| s.alias).collect();
        assert_eq!(gates, vec!["config", "auth"]);
    }

    #[test]
    fn order_contract_gates_first_then_front_then_storybook() {
        // The gates lead because everything authenticates and configures against them.
        assert_eq!(SERVICES[0].alias, "config");
        assert_eq!(SERVICES[1].alias, "auth");

        let pos = |alias: &str| SERVICES.iter().position(|s| s.alias == alias).unwrap();
        // The app comes after every backend service it calls.
        assert!(pos("front") > pos("bff"));
        assert!(pos("front") > pos("admin"));
        // Storybook is independent of the stack, so it brings up the rear.
        assert_eq!(SERVICES[SERVICES.len() - 1].alias, "storybook");
        assert!(pos("storybook") > pos("front"));
    }

    #[test]
    fn ports_are_unique() {
        let mut ports: Vec<u16> = SERVICES.iter().filter_map(|s| s.port).collect();
        let total = ports.len();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), total, "hay puertos repetidos");
    }

    #[test]
    fn aliases_are_unique() {
        let mut a: Vec<&str> = SERVICES.iter().map(|s| s.alias).collect();
        let total = a.len();
        a.sort();
        a.dedup();
        assert_eq!(a.len(), total);
    }

    #[test]
    fn resolves_aliases_and_synonyms() {
        assert_eq!(resolve("pos").unwrap().dir, "svc-pos");
        assert_eq!(resolve("configuracion").unwrap().alias, "config");
        assert_eq!(resolve("autenticacion").unwrap().alias, "auth");
        assert_eq!(resolve("bff-web").unwrap().alias, "bff");
        assert_eq!(resolve("angular").unwrap().alias, "front");
        assert_eq!(resolve("tenant").unwrap().dir, "svc-tenant");
    }

    #[test]
    fn rejects_unknown_and_reports_options() {
        let err = resolve("noexiste").unwrap_err().to_string();
        assert!(err.contains("no conozco"), "{}", err);
        assert!(err.contains("pos"), "{}", err);
    }

    #[test]
    fn startup_order_is_restored_regardless_of_input_order() {
        let scrambled = vec![
            resolve("front").unwrap(),
            resolve("bff").unwrap(),
            resolve("config").unwrap(),
            resolve("pos").unwrap(),
        ];
        let ordered: Vec<&str> = in_startup_order(&scrambled).iter().map(|s| s.alias).collect();
        assert_eq!(ordered, vec!["config", "pos", "bff", "front"]);
    }

    #[test]
    fn front_runs_with_npm_from_the_frontend_root() {
        let f = resolve("front").unwrap();
        assert_eq!(f.runner, Runner::Npm);
        assert_eq!(f.root, Root::Frontend);
        let (candidates, args) = f.command();
        // `.cmd` must come first: Command ignores PATHEXT, so a bare "npm" is not found.
        assert_eq!(candidates[0], "npm.cmd");
        assert_eq!(args, vec!["start"]);
        assert!(f.health_path().is_none());
        let p = f.path(Path::new(r"C:\back"), Path::new(r"C:\tech-grow"));
        assert_eq!(p, Path::new(r"C:\tech-grow\app-gestion-servicios-alimentacion"));
    }

    #[test]
    fn backend_services_run_with_maven_from_the_backend_root() {
        let s = resolve("pos").unwrap();
        assert_eq!(s.runner, Runner::Maven);
        let (candidates, args) = s.command();
        // The bug that broke every backend service: `mvn` exists only as mvn.cmd.
        assert_eq!(candidates[0], "mvn.cmd");
        assert!(candidates.contains(&"mvn"), "debe quedar `mvn` como último recurso");
        assert!(args.contains(&"spring-boot:run"));
        assert_eq!(s.health_path(), Some("/actuator/health"));
        let p = s.path(Path::new(r"C:\back"), Path::new(r"C:\front"));
        assert_eq!(p, Path::new(r"C:\back\svc-pos"));
    }
}

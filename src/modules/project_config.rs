//! Product-aware project configuration (`tg.toml`).
//!
//! Provides schema definitions, TOML parsing, and walk-up directory discovery
//! for product-level service configurations.

use crate::modules::services::Runner;
use anyhow::{bail, Context, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Per-service configuration within `tg.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// Directory relative to the product root (defaults to alias if omitted).
    #[serde(default)]
    pub dir: String,

    /// HTTP / dev server port.
    #[serde(default)]
    pub port: Option<u16>,

    /// How the service is run (`maven`, `npm`, `storybook`).
    #[serde(default)]
    pub runner: Runner,

    /// Whether this service is part of the mandatory core.
    #[serde(default)]
    pub core: bool,

    /// Whether subsequent services wait for this service's health check.
    #[serde(default)]
    pub gate: bool,

    /// Custom environment variables for this service.
    #[serde(default)]
    pub env: IndexMap<String, String>,

    /// Custom command line (e.g. `ng serve --host ...` or `npm run dev`).
    #[serde(default)]
    pub command: Option<String>,

    /// Health endpoint path probed by `tg up` (e.g. `/actuator/health` for
    /// Spring Boot, `/health/live` for FastAPI agents). When omitted the
    /// default for the runner applies; use an empty string to force a
    /// TCP-only check with no HTTP request.
    #[serde(default)]
    pub health_path: Option<String>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            port: None,
            runner: Runner::default(),
            core: false,
            gate: false,
            env: IndexMap::new(),
            command: None,
            health_path: None,
        }
    }
}

use crate::config::{Config, ProjectProfile, RepoKind};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConfig {
    #[serde(default)]
    pub dev_branch: Option<String>,
    #[serde(default)]
    pub remote: Option<String>,
    #[serde(default)]
    pub mr_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub kind: RepoKind,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            kind: RepoKind::default(),
        }
    }
}

/// Project-level configuration parsed from `tg.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// Optional product name (e.g. "empresas").
    #[serde(default)]
    pub name: Option<String>,

    /// Git configuration for this project.
    #[serde(default)]
    pub git: GitConfig,

    /// Defined services keyed by alias.
    #[serde(default)]
    pub services: IndexMap<String, ServiceConfig>,

    /// Additional repositories keyed by name.
    #[serde(default)]
    pub repos: IndexMap<String, RepoConfig>,
}

pub struct WorkspaceProject {
    pub name: String,
    pub manifest: PathBuf,
}

pub fn same_manifest(left: &Path, right: &Path) -> bool {
    left == right
        || match (left.canonicalize(), right.canonicalize()) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
}

pub fn storage_key(project_path: &Path) -> String {
    let canonical = project_path
        .canonicalize()
        .unwrap_or_else(|_| project_path.to_path_buf());
    let path = canonical.to_string_lossy();
    let id = path.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!("project-{id:016x}")
}

pub fn registered_profile<'config>(
    config: &'config Config,
    manifest: &Path,
) -> Option<(&'config str, &'config ProjectProfile)> {
    config
        .projects
        .iter()
        .find(|(_, profile)| same_manifest(&profile.manifest, manifest))
        .map(|(name, profile)| (name.as_str(), profile))
}

pub fn project_name(manifest: &Path, project: &ProjectConfig) -> String {
    project
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            manifest
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
        })
        .unwrap_or("proyecto")
        .to_owned()
}

pub fn known_projects(config: &Config, cwd: &Path) -> Vec<WorkspaceProject> {
    let mut projects = workspace_projects(cwd, &[&config.backend_root, &config.frontend_root]);
    for (name, profile) in &config.projects {
        projects.retain(|project| !same_manifest(&project.manifest, &profile.manifest));
        projects.push(WorkspaceProject {
            name: name.clone(),
            manifest: profile.manifest.clone(),
        });
    }
    projects.sort_by_key(|project| project.name.to_ascii_lowercase());
    projects
}

pub fn resolve_manifest(config: &Config, input: &Path, cwd: &Path) -> Result<PathBuf> {
    let requested_name = input.to_string_lossy();
    if let Some((_, profile)) = config
        .projects
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&requested_name))
    {
        let (manifest, _) = load_from_path_or_cwd(Some(&profile.manifest))?
            .context("no encontré el proyecto registrado")?;
        return Ok(manifest);
    }
    if !input.exists()
        && input.components().count() == 1
        && !input
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        let projects = known_projects(config, cwd);
        return project_by_name(&projects, &input.to_string_lossy()).map(Path::to_path_buf);
    }
    let (manifest, _) = load_from_path_or_cwd(Some(input))?.context("no encontré el proyecto")?;
    Ok(manifest)
}

/// Discover product manifests near the configured workspace and current directory.
pub fn workspace_projects(cwd: &Path, roots: &[&Path]) -> Vec<WorkspaceProject> {
    let roots = std::iter::once(cwd).chain(roots.iter().copied());
    let mut manifests = BTreeSet::new();
    let mut directories = BTreeSet::new();
    for root in roots {
        if let Some(manifest) = discover(root) {
            manifests.insert(manifest);
        }
        directories.extend(
            [Some(root), root.parent()]
                .into_iter()
                .flatten()
                .filter(|path| path.parent().is_some()),
        );
    }
    for directory in directories {
        let Ok(children) = fs::read_dir(directory) else {
            continue;
        };
        for child in children.flatten() {
            let manifest = child.path().join("tg.toml");
            if manifest.is_file() {
                manifests.insert(manifest);
            }
        }
    }

    let mut seen = BTreeSet::new();
    let mut projects: Vec<_> = manifests
        .into_iter()
        .filter_map(|manifest| {
            if !seen.insert(fs::canonicalize(&manifest).ok()?) {
                return None;
            }
            let config = load(&manifest).ok()?;
            if config.services.is_empty() {
                return None;
            }
            let directory_name = manifest.parent()?.file_name()?.to_string_lossy();
            let name = config
                .name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| directory_name.into_owned());
            Some(WorkspaceProject { name, manifest })
        })
        .collect();
    projects.sort_by_key(|project| project.name.to_ascii_lowercase());
    projects
}

pub fn project_by_name<'project>(
    projects: &'project [WorkspaceProject],
    name: &str,
) -> Result<&'project Path> {
    let mut matches = projects.iter().filter(|project| {
        project.name.eq_ignore_ascii_case(name)
            || project
                .manifest
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|directory| directory.eq_ignore_ascii_case(name))
    });
    let project = matches.next().with_context(|| {
        format!("no encontré el proyecto {name}; indica la carpeta con --project")
    })?;
    if matches.next().is_some() {
        bail!("hay varios proyectos llamados {name}; indica la carpeta con --project");
    }
    Ok(&project.manifest)
}

/// Walk up parent directories starting at `cwd` to find the nearest `tg.toml`.
pub fn discover(cwd: &Path) -> Option<PathBuf> {
    let start = if cwd.is_file() {
        if cwd.file_name().map(|n| n == "tg.toml").unwrap_or(false) && cwd.exists() {
            return Some(cwd.to_path_buf());
        }
        cwd.parent()?
    } else {
        cwd
    };

    for ancestor in start.ancestors() {
        let candidate = ancestor.join("tg.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Load and parse a `tg.toml` file from the given path.
pub fn load(path: &Path) -> Result<ProjectConfig> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("no pude leer el archivo {}", path.display()))?;
    let config: ProjectConfig = toml::from_str(&content)
        .with_context(|| format!("error al parsear TOML en {}", path.display()))?;
    Ok(config)
}

/// Discover and load `tg.toml` by walking up from the current working directory.
pub fn load_from_cwd() -> Option<ProjectConfig> {
    let (path, config) = load_from_cwd_with_path()?;
    let _ = path;
    Some(config)
}

/// Discover and load `tg.toml` returning both the file path and parsed config.
pub fn load_from_cwd_with_path() -> Option<(PathBuf, ProjectConfig)> {
    let cwd = std::env::current_dir().ok()?;
    let path = discover(&cwd)?;
    let cfg = load(&path).ok()?;
    Some((path, cfg))
}

/// Load `tg.toml` from an explicit path or by discovering from cwd.
pub fn load_from_path_or_cwd(
    override_path: Option<&Path>,
) -> Result<Option<(PathBuf, ProjectConfig)>> {
    let toml_path = match override_path {
        Some(p) => {
            let absolute = std::path::absolute(p)
                .with_context(|| format!("ruta no válida para --project: {}", p.display()))?;
            let p = absolute.as_path();
            if p.is_file() {
                p.to_path_buf()
            } else if p.is_dir() {
                let candidate = p.join("tg.toml");
                if candidate.exists() {
                    candidate
                } else {
                    anyhow::bail!("no se encontró `tg.toml` en {}", p.display());
                }
            } else {
                anyhow::bail!("ruta no válida para --project: {}", p.display());
            }
        }
        None => match load_from_cwd_with_path() {
            Some((p, cfg)) => return Ok(Some((p, cfg))),
            None => return Ok(None),
        },
    };
    let cfg = load(&toml_path)?;
    Ok(Some((toml_path, cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_neighboring_products_by_name_and_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let gastro = workspace.path().join("back");
        let empresas = workspace.path().join("techgrow-empresas");
        let repos_only = workspace.path().join("tools");
        for directory in [&gastro, &empresas, &repos_only] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(
            gastro.join("tg.toml"),
            "name = 'gastro'\n[services.front]\nrunner = 'npm'\n",
        )
        .unwrap();
        fs::write(
            empresas.join("tg.toml"),
            "name = 'empresas'\n[services.auth]\nrunner = 'maven'\n",
        )
        .unwrap();
        fs::write(
            repos_only.join("tg.toml"),
            "name = 'tools'\n[repos.tools]\ndir = '.'\n",
        )
        .unwrap();

        let projects = workspace_projects(&gastro, &[workspace.path(), &gastro]);
        assert_eq!(
            projects
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            ["empresas", "gastro"]
        );
        assert_eq!(
            project_by_name(&projects, "GASTRO").unwrap(),
            gastro.join("tg.toml")
        );
        assert_eq!(
            project_by_name(&projects, "techgrow-empresas").unwrap(),
            empresas.join("tg.toml")
        );
        assert!(project_by_name(&projects, "tools").is_err());
    }

    #[test]
    fn parses_full_tg_toml() {
        let toml_str = r#"
name = "empresas"

[services.config]
dir = "svc-servidor-configuracion"
port = 8071
runner = "maven"
core = true
gate = true

[services.front]
dir = "app-gestion-servicios-alimentacion"
port = 4200
runner = "npm"
core = true
gate = false

[services.storybook]
dir = "tg-ui-angular"
port = 6006
runner = "storybook"
core = false
gate = false
"#;
        let cfg: ProjectConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.name.as_deref(), Some("empresas"));
        assert_eq!(cfg.services.len(), 3);

        let config_svc = &cfg.services["config"];
        assert_eq!(config_svc.dir, "svc-servidor-configuracion");
        assert_eq!(config_svc.port, Some(8071));
        assert_eq!(config_svc.runner, Runner::Maven);
        assert!(config_svc.core);
        assert!(config_svc.gate);

        let front_svc = &cfg.services["front"];
        assert_eq!(front_svc.runner, Runner::Npm);
        assert_eq!(front_svc.port, Some(4200));

        let sb_svc = &cfg.services["storybook"];
        assert_eq!(sb_svc.runner, Runner::Storybook);
        assert_eq!(sb_svc.port, Some(6006));
    }

    #[test]
    fn parses_with_sensible_defaults() {
        let toml_str = r#"
[services.simple]
port = 8080
"#;
        let cfg: ProjectConfig = toml::from_str(toml_str).unwrap();
        let svc = &cfg.services["simple"];
        assert_eq!(svc.dir, "");
        assert_eq!(svc.port, Some(8080));
        assert_eq!(svc.runner, Runner::Maven);
        assert!(!svc.core);
        assert!(!svc.gate);
        assert!(svc.env.is_empty());
        assert!(svc.health_path.is_none());
    }

    #[test]
    fn parses_health_path_override() {
        let toml_str = r#"
[services.agentes]
dir = "svc-agentes"
port = 8090
runner = "maven"
command = ".venv\\Scripts\\python.exe -m uvicorn app.main:app --host 0.0.0.0 --port 8090"
health_path = "/health/live"
"#;
        let cfg: ProjectConfig = toml::from_str(toml_str).unwrap();
        let svc = &cfg.services["agentes"];
        assert_eq!(svc.health_path.as_deref(), Some("/health/live"));
    }

    #[test]
    fn round_trip_serialization() {
        let mut cfg = ProjectConfig {
            name: Some("test-project".to_string()),
            services: IndexMap::new(),
            ..Default::default()
        };
        cfg.services.insert(
            "api".to_string(),
            ServiceConfig {
                dir: "svc-api".to_string(),
                port: Some(9000),
                runner: Runner::Maven,
                core: true,
                gate: true,
                command: None,
                health_path: None,
                env: IndexMap::new(),
            },
        );

        let serialized = toml::to_string(&cfg).unwrap();
        assert!(serialized.contains("runner = \"maven\""));
        let deserialized: ProjectConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(cfg, deserialized);
    }

    #[test]
    fn runner_serialization_names() {
        #[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
        struct Wrapper {
            runner: Runner,
        }
        let w_maven = Wrapper {
            runner: Runner::Maven,
        };
        let s_maven = toml::to_string(&w_maven).unwrap();
        assert!(s_maven.contains("runner = \"maven\""));

        let w_npm = Wrapper {
            runner: Runner::Npm,
        };
        let s_npm = toml::to_string(&w_npm).unwrap();
        assert!(s_npm.contains("runner = \"npm\""));

        let w_sb = Wrapper {
            runner: Runner::Storybook,
        };
        let s_sb = toml::to_string(&w_sb).unwrap();
        assert!(s_sb.contains("runner = \"storybook\""));
    }

    #[test]
    fn discover_walks_up_parent_directories() {
        let tmp_root =
            std::env::temp_dir().join(format!("tg-test-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_root);

        let deep_dir = tmp_root
            .join("apps")
            .join("empresas")
            .join("svc-pos")
            .join("src");
        fs::create_dir_all(&deep_dir).unwrap();

        let tg_toml_path = tmp_root.join("apps").join("empresas").join("tg.toml");
        fs::write(&tg_toml_path, "[services]\n").unwrap();

        let found = discover(&deep_dir);
        assert_eq!(found, Some(tg_toml_path.clone()));

        let loaded = load(&tg_toml_path).unwrap();
        assert!(loaded.services.is_empty());

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn test_apps_empresas_config() {
        let path = PathBuf::from("../../apps/empresas/tg.toml");
        if !path.exists() {
            return;
        }
        let cfg = load(&path).expect("Failed to load apps/empresas/tg.toml");
        assert_eq!(cfg.name.as_deref(), Some("empresas"));
        assert_eq!(cfg.services.len(), 7);
        assert!(cfg.services.contains_key("config"));
        assert!(cfg.services.contains_key("auth"));
        assert!(cfg.services.contains_key("gateway"));
        assert!(cfg.services.contains_key("admin"));
        assert!(cfg.services.contains_key("usuarios"));
        assert!(cfg.services.contains_key("bff"));
        assert!(cfg.services.contains_key("front"));

        let front = &cfg.services["front"];
        assert_eq!(front.dir, "app-gestion-empresarial");
        assert_eq!(front.runner, Runner::Npm);
        assert_eq!(front.port, Some(4200));

        let config = &cfg.services["config"];
        assert_eq!(config.dir, "servidor-configuracion");
        assert_eq!(config.runner, Runner::Maven);
        assert_eq!(config.port, Some(8071));
        assert!(config.gate);
        assert!(config.core);
    }

    #[test]
    fn test_apps_gastro_config() {
        let path = PathBuf::from("../../apps/gastro/tg.toml");
        if !path.exists() {
            return;
        }
        let cfg = load(&path).expect("Failed to load apps/gastro/tg.toml");
        assert_eq!(cfg.name.as_deref(), Some("gastro"));
        assert_eq!(cfg.services.len(), 13);
        assert!(cfg.services.contains_key("config"));
        assert!(cfg.services.contains_key("auth"));
        assert!(cfg.services.contains_key("pos"));
        assert!(cfg.services.contains_key("front"));

        let pos = &cfg.services["pos"];
        assert_eq!(pos.dir, "svc-pos");
        assert_eq!(pos.runner, Runner::Maven);
        assert_eq!(pos.port, Some(8086));
        assert!(!pos.core);

        let front = &cfg.services["front"];
        assert_eq!(front.dir, "app-gestion-servicios-alimentacion");
        assert_eq!(front.runner, Runner::Npm);
        assert_eq!(front.port, Some(4200));
    }

    #[test]
    fn test_services_init_integration_with_apps() {
        let empresas_path = PathBuf::from("../../apps/empresas/tg.toml");
        if empresas_path.exists() {
            let res = crate::modules::services::init(Some(&empresas_path)).unwrap();
            assert_eq!(res, Some(empresas_path));
            assert_eq!(crate::modules::services::all().len(), 7);
            let front = crate::modules::services::resolve("front").unwrap();
            assert_eq!(front.dir, "app-gestion-empresarial");
        }

        let gastro_path = PathBuf::from("../../apps/gastro/tg.toml");
        if gastro_path.exists() {
            let res = crate::modules::services::init(Some(&gastro_path)).unwrap();
            assert_eq!(res, Some(gastro_path));
            assert_eq!(crate::modules::services::all().len(), 13);
            let pos = crate::modules::services::resolve("pos").unwrap();
            assert_eq!(pos.dir, "svc-pos");
        }

        crate::modules::services::reset_services();
    }
}

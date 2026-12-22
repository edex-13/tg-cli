use anyhow::{Context, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_BACKEND_PATH: &str = "/techgrow/back/";
pub const DEFAULT_FRONTEND_PATH: &str = "/techgrow/front/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoEntry {
    /// Short name used in CLI flags and menus (e.g. "back", "front-checkout")
    pub name: String,
    /// Absolute path to the git working tree
    pub path: PathBuf,
    /// Logical kind — informational; helps the UI group repos
    #[serde(default)]
    pub kind: RepoKind,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RepoKind {
    #[default]
    Unknown,
    Backend,
    Frontend,
}

impl RepoKind {
    pub fn label(&self) -> &'static str {
        match self {
            RepoKind::Backend => "backend",
            RepoKind::Frontend => "frontend",
            RepoKind::Unknown => "repo",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Friendly name of the developer (shown in greetings)
    #[serde(default)]
    pub dev_name: String,
    /// Root directory that holds backend microservices
    pub backend_root: PathBuf,
    /// Root directory that holds frontend apps
    pub frontend_root: PathBuf,
    /// Repos discovered/registered for multi-repo operations
    pub repos: Vec<RepoEntry>,
    /// Default base branch for feature flow
    #[serde(default = "default_dev_branch")]
    pub dev_branch: String,
    /// Git remote used for sync / push / merge requests
    #[serde(default = "default_remote")]
    pub remote: String,
    /// Target branch for merge requests. Falls back to `dev_branch` when unset.
    #[serde(default)]
    pub mr_target: Option<String>,
    /// Ask GitLab to delete the source branch once the MR is merged
    #[serde(default = "default_true")]
    pub mr_remove_source_branch: bool,

    /// Command that serves the Angular app. Configurable because the host, port and
    /// proxy file are environment-specific.
    #[serde(default = "default_front_serve")]
    pub front_serve: String,
    /// Command that builds the Angular app without serving it.
    #[serde(default = "default_front_build")]
    pub front_build: String,
    /// Command that serves the UI library's Storybook.
    #[serde(default = "default_storybook_serve")]
    pub storybook_serve: String,

    /// One-off commands runnable from the UI without stopping anything: linters,
    /// formatters, tests. Add your own here.
    #[serde(default = "default_tasks")]
    pub tasks: Vec<TaskDef>,

    /// JVM heap per service, keyed by service alias. The reserved key `default` covers
    /// everything without its own entry. Infrastructure services barely need memory;
    /// business services with JPA do, and sizing them the same wastes a lot of RAM
    /// across thirteen JVMs.
    #[serde(default = "default_heap")]
    pub heap: IndexMap<String, HeapLimits>,

    #[serde(default)]
    pub database: DatabaseConfig,

    #[serde(default)]
    pub active_project: Option<PathBuf>,

    #[serde(default)]
    pub projects: IndexMap<String, ProjectProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectProfile {
    pub manifest: PathBuf,
    #[serde(default)]
    pub database: Option<DatabaseConfig>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DatabaseConfig {
    pub container: String,
    pub username: String,
    pub password: String,
    pub port: u16,
    pub seed_file: Option<PathBuf>,
    pub backup_database: String,
    pub master_database: Option<String>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            container: "postgres-db".into(),
            username: "postgres".into(),
            password: "123".into(),
            port: 5432,
            seed_file: None,
            backup_database: "techgrow".into(),
            master_database: None,
        }
    }
}

impl std::fmt::Debug for DatabaseConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DatabaseConfig")
            .field("container", &self.container)
            .field("username", &self.username)
            .field("password", &"[oculta]")
            .field("port", &self.port)
            .field("seed_file", &self.seed_file)
            .field("backup_database", &self.backup_database)
            .field("master_database", &self.master_database)
            .finish()
    }
}

impl DatabaseConfig {
    pub fn tenant_database(&self) -> &str {
        match self.backup_database.as_str() {
            // Previous SQL seeds used the master database as their entry point.
            "techgrow_gastro_db" => "techgrow",
            database => database,
        }
    }
}

/// JVM heap limits in megabytes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeapLimits {
    pub max_mb: u32,
    pub min_mb: u32,
}

impl HeapLimits {
    pub const FALLBACK: HeapLimits = HeapLimits {
        max_mb: 512,
        min_mb: 256,
    };

    pub fn validate(self) -> Result<()> {
        anyhow::ensure!(
            self.max_mb > 0 && self.min_mb > 0,
            "Xms y Xmx deben ser mayores que cero"
        );
        anyhow::ensure!(self.min_mb <= self.max_mb, "Xms no puede superar a Xmx");
        Ok(())
    }
}

/// Starting point, not gospel: the infrastructure services are given less because they
/// hold little state, and everything else falls back to `default`. Tune freely.
fn default_heap() -> IndexMap<String, HeapLimits> {
    let mut m = IndexMap::new();
    let lim = |max_mb, min_mb| HeapLimits { max_mb, min_mb };
    m.insert("default".to_string(), lim(512, 256));
    // Spring Cloud Config Server: serves files, holds nothing.
    m.insert("config".to_string(), lim(256, 128));
    // Reactive gateway: routing tables, no persistence.
    m.insert("gateway".to_string(), lim(320, 160));
    // Authorization server: tokens and keys.
    m.insert("auth".to_string(), lim(384, 192));
    // Migrations job: runs and exits.
    m.insert("tenant".to_string(), lim(384, 192));
    m
}

impl Config {
    /// Heap for one service alias: its own entry, else `default`, else the built-in.
    pub fn heap_for(&self, alias: &str) -> HeapLimits {
        self.heap
            .get(alias)
            .or_else(|| self.heap.get("default"))
            .copied()
            .unwrap_or(HeapLimits::FALLBACK)
    }
}

/// A command you can fire at a project while it keeps running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDef {
    /// Shown in the palette.
    pub name: String,
    /// Service alias it applies to (`front`, `storybook`, …) or `*` for every project.
    pub project: String,
    pub command: String,
}

fn default_tasks() -> Vec<TaskDef> {
    let t = |name: &str, project: &str, command: &str| TaskDef {
        name: name.to_string(),
        project: project.to_string(),
        command: command.to_string(),
    };
    vec![
        // The front's lint comes from the UI library (`tg-ui-lint`).
        t("lint (tg-ui-lint)", "front", "npm run lint:tg"),
        t("lint estricto", "front", "npm run lint:tg:strict"),
        t("lint stats", "front", "npm run lint:tg:stats"),
        t("lint angular", "front", "npm run lint"),
        t("formatear", "front", "npm run format"),
        t("comprobar formato", "front", "npm run format:check"),
        t("tests", "front", "npm run test"),
        t("build", "front", "npm run build"),
        // The library's own checks.
        t("verify completo", "storybook", "npm run verify"),
        t("catálogo MCP", "storybook", "npm run mcp:catalog:update"),
        t("tests de ui-lint", "storybook", "npm run ui-lint:test"),
        t("build storybook", "storybook", "npm run build-storybook"),
        // Any backend service.
        t("tests", "*", "mvn -q test"),
        t("compilar", "*", "mvn -q compile -DskipTests"),
    ]
}

fn default_front_serve() -> String {
    "ng serve".to_string()
}

fn default_front_build() -> String {
    "ng build --configuration development".to_string()
}

fn default_storybook_serve() -> String {
    "npm run storybook".to_string()
}

/// Split a configured command line into program + arguments, honouring double quotes
/// so paths with spaces survive.
pub fn split_command(line: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in line.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn default_dev_branch() -> String {
    "dev".to_string()
}

fn default_remote() -> String {
    "origin".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dev_name: String::new(),
            backend_root: PathBuf::from(DEFAULT_BACKEND_PATH),
            frontend_root: PathBuf::from(DEFAULT_FRONTEND_PATH),
            repos: Vec::new(),
            dev_branch: default_dev_branch(),
            remote: default_remote(),
            mr_target: None,
            mr_remove_source_branch: true,
            front_serve: default_front_serve(),
            front_build: default_front_build(),
            storybook_serve: default_storybook_serve(),
            tasks: default_tasks(),
            heap: default_heap(),
            database: DatabaseConfig::default(),
            active_project: None,
            projects: IndexMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_is_per_service_with_a_default_fallback() {
        let cfg = Config::default();
        // The light infrastructure services get less than the business ones.
        assert_eq!(
            cfg.heap_for("config"),
            HeapLimits {
                max_mb: 256,
                min_mb: 128
            }
        );
        assert_eq!(
            cfg.heap_for("gateway"),
            HeapLimits {
                max_mb: 320,
                min_mb: 160
            }
        );
        // Anything without its own entry falls back to `default`.
        assert_eq!(
            cfg.heap_for("pos"),
            HeapLimits {
                max_mb: 512,
                min_mb: 256
            }
        );
        assert_eq!(cfg.heap_for("inventarios"), cfg.heap_for("default"));
    }

    #[test]
    fn heap_falls_back_to_the_builtin_when_nothing_is_configured() {
        let mut cfg = Config::default();
        cfg.heap.clear();
        assert_eq!(cfg.heap_for("pos"), HeapLimits::FALLBACK);
    }

    #[test]
    fn a_custom_entry_wins_over_the_default() {
        let mut cfg = Config::default();
        cfg.heap.insert(
            "pos".into(),
            HeapLimits {
                max_mb: 1024,
                min_mb: 512,
            },
        );
        assert_eq!(cfg.heap_for("pos").max_mb, 1024);
        // and does not leak into its neighbours
        assert_eq!(cfg.heap_for("facturacion").max_mb, 512);
    }

    #[test]
    fn heap_survives_a_toml_round_trip() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(
            text.contains("[heap"),
            "el heap debe quedar visible y editable:
{}",
            text
        );
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.heap_for("config"), cfg.heap_for("config"));
    }

    #[test]
    fn default_tasks_cover_the_front_lint_from_the_library() {
        let tasks = default_tasks();
        let front: Vec<&TaskDef> = tasks.iter().filter(|t| t.project == "front").collect();
        assert!(front.iter().any(|t| t.command.contains("lint:tg")));
        assert!(front.iter().any(|t| t.command == "npm run lint:tg:stats"));
        assert!(front.iter().any(|t| t.command.contains("format")));
        // `*` tasks apply to any project, so backend services get something too.
        assert!(tasks.iter().any(|t| t.project == "*"));
    }

    #[test]
    fn splits_a_plain_command() {
        assert_eq!(
            split_command("ng serve --port 4200"),
            vec!["ng", "serve", "--port", "4200"]
        );
    }

    #[test]
    fn splits_the_real_front_command() {
        let cmd = "ng serve --host techgrow.techgrowgastro.com --port 4200 --proxy-config proxy.conf.local.json";
        let parts = split_command(cmd);
        assert_eq!(parts[0], "ng");
        assert!(parts.contains(&"--host".to_string()));
        assert!(parts.contains(&"techgrow.techgrowgastro.com".to_string()));
        assert!(parts.contains(&"--proxy-config".to_string()));
        assert!(parts.iter().any(|p| p.contains("proxy.conf.local.json")));
    }

    #[test]
    fn keeps_quoted_paths_with_spaces_together() {
        assert_eq!(
            split_command(r#"ng build --output "C:\mi carpeta\dist""#),
            vec!["ng", "build", "--output", r"C:\mi carpeta\dist"]
        );
    }

    #[test]
    fn collapses_extra_whitespace() {
        assert_eq!(split_command("  ng   serve  "), vec!["ng", "serve"]);
    }

    #[test]
    fn empty_command_yields_nothing() {
        assert!(split_command("").is_empty());
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn project_config_populates_repos_and_resolves_cleanly() {
        let mut cfg = Config::default();
        let mut pcfg = crate::modules::project_config::ProjectConfig::default();
        pcfg.name = Some("demo".into());
        pcfg.git.dev_branch = Some("main".into());
        pcfg.services.insert(
            "auth".into(),
            crate::modules::project_config::ServiceConfig {
                dir: "servidor-autenticacion".into(),
                runner: crate::modules::services::Runner::Maven,
                ..Default::default()
            },
        );
        pcfg.services.insert(
            "front".into(),
            crate::modules::project_config::ServiceConfig {
                dir: "app-front".into(),
                runner: crate::modules::services::Runner::Npm,
                ..Default::default()
            },
        );

        let root = PathBuf::from(r"C:\workspace\demo");
        cfg.apply_project_config(&pcfg, &root);

        assert_eq!(cfg.dev_branch, "main");
        assert_eq!(cfg.repos.len(), 2);

        // Resolves by alias
        let r_auth = cfg.resolve_one("auth").unwrap();
        assert_eq!(r_auth.name, "auth");
        assert_eq!(r_auth.path, root.join("servidor-autenticacion"));
        assert_eq!(r_auth.kind, RepoKind::Backend);

        // Resolves by directory name
        let r_auth_dir = cfg.resolve_one("servidor-autenticacion").unwrap();
        assert_eq!(r_auth_dir.name, "auth");

        let r_front = cfg.resolve_one("front").unwrap();
        assert_eq!(r_front.kind, RepoKind::Frontend);
    }
}

impl Config {
    /// OS-native config file location:
    ///   * Windows  → %APPDATA%\tg\config.toml
    ///   * macOS    → ~/Library/Application Support/tg/config.toml
    ///   * Linux/WSL → $XDG_CONFIG_HOME/tg/config.toml (≈ ~/.config/tg/config.toml)
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::config_dir().context("Could not resolve the OS config directory")?;
        Ok(base.join("tg").join("config.toml"))
    }

    pub fn exists() -> bool {
        Self::default_path().map(|p| p.exists()).unwrap_or(false)
    }

    pub fn load() -> Result<Self> {
        let path = Self::default_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw =
            fs::read_to_string(&path).with_context(|| format!("Reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&raw).with_context(|| format!("Parsing TOML at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::default_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("Creating {}", parent.display()))?;
        }
        let raw = toml::to_string_pretty(self).context("Serializing config")?;
        fs::write(&path, raw).with_context(|| format!("Writing {}", path.display()))?;
        Ok(path)
    }

    /// Enriches/overrides global config with product-level `tg.toml` configuration.
    pub fn apply_project_config(
        &mut self,
        pcfg: &crate::modules::project_config::ProjectConfig,
        root: &Path,
    ) {
        self.backend_root = root.to_path_buf();
        self.frontend_root = root.to_path_buf();

        if let Some(ref b) = pcfg.git.dev_branch {
            self.dev_branch = b.clone();
        }
        if let Some(ref r) = pcfg.git.remote {
            self.remote = r.clone();
        }
        if let Some(ref m) = pcfg.git.mr_target {
            self.mr_target = Some(m.clone());
        }

        let mut project_repos = Vec::new();

        // 1. Repos from services defined in tg.toml
        for (alias, svc) in &pcfg.services {
            let dir_name = if svc.dir.is_empty() {
                alias.as_str()
            } else {
                svc.dir.as_str()
            };
            let path = root.join(dir_name);
            let kind = match svc.runner {
                crate::modules::services::Runner::Npm
                | crate::modules::services::Runner::Storybook => RepoKind::Frontend,
                _ => RepoKind::Backend,
            };
            project_repos.push(RepoEntry {
                name: alias.clone(),
                path,
                kind,
            });
        }

        // 2. Explicit extra repos defined in tg.toml
        for (name, repo_cfg) in &pcfg.repos {
            let dir_name = if repo_cfg.dir.is_empty() {
                name.as_str()
            } else {
                repo_cfg.dir.as_str()
            };
            let path = root.join(dir_name);
            if !project_repos
                .iter()
                .any(|r| r.name.eq_ignore_ascii_case(name) || r.path == path)
            {
                project_repos.push(RepoEntry {
                    name: name.clone(),
                    path,
                    kind: repo_cfg.kind,
                });
            }
        }

        // 3. Auto-discover any other subdirectories with .git in root (e.g. bom, tenant)
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join(".git").exists() {
                    let dir_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_string();
                    if dir_name.starts_with('.') {
                        continue;
                    }
                    if !project_repos.iter().any(|r| r.path == path) {
                        let name = if let Some(stripped) = dir_name.strip_prefix("servicio-") {
                            stripped.to_string()
                        } else if let Some(stripped) = dir_name.strip_prefix("svc-") {
                            stripped.to_string()
                        } else {
                            dir_name.clone()
                        };
                        let kind = if path.join("package.json").exists() {
                            RepoKind::Frontend
                        } else {
                            RepoKind::Backend
                        };
                        project_repos.push(RepoEntry { name, path, kind });
                    }
                }
            }
        }

        self.repos = project_repos;
    }

    pub fn repo_by_name(&self, name: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| {
            r.name.eq_ignore_ascii_case(name)
                || r.path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .map(|d| d.eq_ignore_ascii_case(name))
                    .unwrap_or(false)
        })
    }

    pub fn select_repos<'a>(&'a self, names: &[String]) -> Vec<&'a RepoEntry> {
        names
            .iter()
            .filter_map(|n| self.resolve_one(n).ok())
            .collect()
    }

    /// Resolve a single user-typed repo token. Tries, in order:
    ///   1. exact name (case-insensitive)  → `svc-auth`
    ///   2. unique suffix/substring match  → `auth` matches `svc-auth`
    ///
    /// Returns a descriptive error on no-match or ambiguity so the user can fix the
    /// flag instead of silently operating on the wrong subset of repos.
    pub fn resolve_one(&self, token: &str) -> Result<&RepoEntry> {
        let token = token.trim();
        if token.is_empty() {
            anyhow::bail!("nombre de repo vacío");
        }
        if let Some(r) = self.repo_by_name(token) {
            return Ok(r);
        }
        let lower = token.to_ascii_lowercase();
        let hits: Vec<&RepoEntry> = self
            .repos
            .iter()
            .filter(|r| {
                r.name.to_ascii_lowercase().contains(&lower)
                    || r.path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .map(|d| d.to_ascii_lowercase().contains(&lower))
                        .unwrap_or(false)
            })
            .collect();
        match hits.len() {
            1 => Ok(hits[0]),
            0 => anyhow::bail!(
                "no conozco ningún repo que coincida con `{}`. Registrados: {}",
                token,
                self.repo_names().join(", ")
            ),
            _ => anyhow::bail!(
                "`{}` es ambiguo — coincide con: {}",
                token,
                hits.iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Strict multi-resolve: every token must match exactly one repo.
    pub fn resolve_all(&self, tokens: &[String]) -> Result<Vec<&RepoEntry>> {
        let mut out: Vec<&RepoEntry> = Vec::with_capacity(tokens.len());
        for t in tokens {
            let r = self.resolve_one(t)?;
            if !out.iter().any(|e| e.name == r.name) {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn repo_names(&self) -> Vec<&str> {
        self.repos.iter().map(|r| r.name.as_str()).collect()
    }

    /// Find the configured repo that contains `dir` (the repo itself or any subdir).
    /// Powers the "just operate on the repo I'm standing in" default.
    pub fn repo_containing(&self, dir: &Path) -> Option<&RepoEntry> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        // Longest path first so nested repos resolve to the innermost one.
        let mut candidates: Vec<&RepoEntry> = self
            .repos
            .iter()
            .filter(|r| {
                let p = r.path.canonicalize().unwrap_or_else(|_| r.path.clone());
                dir.starts_with(&p)
            })
            .collect();
        candidates.sort_by_key(|r| std::cmp::Reverse(r.path.components().count()));
        candidates.first().copied()
    }

    pub fn repo_in_cwd(&self) -> Option<&RepoEntry> {
        std::env::current_dir()
            .ok()
            .and_then(|d| self.repo_containing(&d))
    }

    /// Branch merge requests target by default.
    pub fn mr_target_branch(&self) -> String {
        self.mr_target
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.dev_branch.clone())
    }
}

/// Valid microservice prefixes for backend roots.
pub const BACKEND_PREFIXES: &[&str] = &["svc-", "bom-"];
/// Valid app prefixes for frontend roots.
pub const FRONTEND_PREFIXES: &[&str] = &["app-"];

/// Walk a root directory one level deep and return immediate sub-directories that
///   * contain a `.git` entry (real git working tree), AND
///   * whose folder name starts with one of the accepted prefixes.
///
/// Folders that don't match a prefix are silently skipped — not every directory
/// inside a TechGrow root is a managed project (some are scratch space, tooling, etc).
pub fn discover_git_dirs(root: &Path, prefixes: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(read) = fs::read_dir(root) else {
        return out;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        if path.join(".git").exists() {
            out.push(path);
        }
    }
    out.sort();
    out
}

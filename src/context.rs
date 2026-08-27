use crate::config::Config;
use crate::modules::project_config::{self, ProjectConfig};
use crate::ui::select;
use anyhow::Result;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// Per-invocation state — dry-run / assume-yes flags plus a lazily-loaded config.
pub struct AppContext {
    pub dry_run: bool,
    /// When true every confirmation resolves to "yes" without prompting.
    pub assume_yes: bool,
    config: RefCell<Option<Config>>,
    project_config: Option<ProjectConfig>,
    project_root: Option<PathBuf>,
}

impl AppContext {
    pub fn new(dry_run: bool, assume_yes: bool) -> Self {
        Self::new_with_project(dry_run, assume_yes, None)
    }

    pub fn new_with_project(
        dry_run: bool,
        assume_yes: bool,
        project_override: Option<&Path>,
    ) -> Self {
        let (project_root, project_config) =
            match project_config::load_from_path_or_cwd(project_override) {
                Ok(Some((path, cfg))) => (path.parent().map(|p| p.to_path_buf()), Some(cfg)),
                _ => (None, None),
            };
        Self {
            dry_run,
            assume_yes,
            config: RefCell::new(None),
            project_config,
            project_root,
        }
    }

    pub fn project_config(&self) -> Option<&ProjectConfig> {
        self.project_config.as_ref()
    }

    pub fn project_root(&self) -> Option<&Path> {
        self.project_root.as_deref()
    }

    /// Load (and cache) the config from disk, returning the default if no file exists yet.
    pub fn config(&self) -> Result<Config> {
        if let Some(c) = self.config.borrow().as_ref() {
            return Ok(c.clone());
        }
        let mut cfg = Config::load()?;
        if let Some(ref pcfg) = self.project_config {
            if let Some(ref root) = self.project_root {
                cfg.apply_project_config(pcfg, root);
            }
        }
        *self.config.borrow_mut() = Some(cfg.clone());
        Ok(cfg)
    }

    pub fn refresh_config(&self, cfg: Config) {
        *self.config.borrow_mut() = Some(cfg);
    }

    /// Confirmation that honors `--yes`.
    pub fn confirm(&self, prompt: &str, default: bool) -> Result<bool> {
        if self.assume_yes {
            return Ok(true);
        }
        select::confirm(prompt, default)
    }
}

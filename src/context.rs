use crate::config::Config;
use crate::ui::select;
use anyhow::Result;
use std::cell::RefCell;

/// Per-invocation state — dry-run / assume-yes flags plus a lazily-loaded config.
pub struct AppContext {
    pub dry_run: bool,
    /// When true every confirmation resolves to "yes" without prompting.
    pub assume_yes: bool,
    config: RefCell<Option<Config>>,
}

impl AppContext {
    pub fn new(dry_run: bool, assume_yes: bool) -> Self {
        Self {
            dry_run,
            assume_yes,
            config: RefCell::new(None),
        }
    }

    /// Load (and cache) the config from disk, returning the default if no file exists yet.
    pub fn config(&self) -> Result<Config> {
        if let Some(c) = self.config.borrow().as_ref() {
            return Ok(c.clone());
        }
        let cfg = Config::load()?;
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

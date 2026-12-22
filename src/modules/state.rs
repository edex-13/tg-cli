//! Small scratch state that survives between invocations.
//!
//! Right now it holds one thing: the repos you picked last time. Re-ticking the same
//! six microservices for every command in a sequence (`sync` → work → `pr`) is the
//! kind of friction that makes people stop using a tool.

use crate::modules::{project_config, services};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// Repo names from the most recent selection, in config order.
    #[serde(default)]
    pub last_repos: Vec<String>,
    /// Which command made that selection — shown so the offer is self-explanatory.
    #[serde(default)]
    pub last_command: Option<String>,
    #[serde(default)]
    pub last_used_at: Option<DateTime<Utc>>,
    /// Optional microservices picked the last time `tg up` asked.
    #[serde(default)]
    pub last_services: Vec<String>,
    /// Selections written by versions that used a shared state file.
    #[serde(default, skip_serializing)]
    project_services: std::collections::HashMap<String, Vec<String>>,
}

impl State {
    fn directory() -> Result<PathBuf> {
        let path = crate::config::Config::default_path()?;
        Ok(path
            .parent()
            .context("ruta de configuración inválida")?
            .to_path_buf())
    }

    /// Never fails the caller: a missing or corrupt scratch file just means "no memory".
    pub fn load() -> Self {
        Self::load_for(services::project_manifest().as_deref())
    }

    pub fn load_for(manifest: Option<&std::path::Path>) -> Self {
        let Ok(directory) = Self::directory() else {
            return Self::default();
        };
        let legacy_file = directory.join("state.json");
        let Some(manifest) = manifest else {
            return Self::read(&legacy_file).unwrap_or_default();
        };
        let project_file = directory
            .join(project_config::storage_key(manifest))
            .join("state.json");
        Self::read(&project_file).unwrap_or_else(|| {
            let last_services = project_config::load(manifest)
                .ok()
                .and_then(|project| {
                    let name = project_config::project_name(manifest, &project);
                    Self::read(&legacy_file)?.project_services.remove(&name)
                })
                .unwrap_or_default();
            Self {
                last_services,
                ..Default::default()
            }
        })
    }

    fn read(path: &std::path::Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    pub fn save(&self) -> Result<()> {
        let mut directory = Self::directory()?;
        if let Some(manifest) = services::project_manifest() {
            directory = directory.join(project_config::storage_key(&manifest));
        }
        fs::create_dir_all(&directory)?;
        let path = directory.join("state.json");
        let raw = serde_json::to_string_pretty(self).context("serializando state.json")?;
        let temporary = tempfile::NamedTempFile::new_in(&directory)?;
        fs::write(temporary.path(), raw)?;
        temporary
            .persist(&path)
            .with_context(|| format!("escribiendo {}", path.display()))?;
        Ok(())
    }

    /// Persist the optional services chosen for `tg up`, keeping the repo memory intact.
    pub fn remember_services(names: &[String]) {
        let mut state = Self::load();
        state.last_services = names.to_vec();
        let _ = state.save();
    }

    pub fn has_selection(&self) -> bool {
        !self.last_repos.is_empty()
    }

    /// Short description for menus: `3 repos (svc-pos, svc-tenant, bom)`, truncated.
    pub fn describe(&self) -> String {
        let n = self.last_repos.len();
        let shown: Vec<&str> = self.last_repos.iter().take(3).map(String::as_str).collect();
        let mut s = format!("{} repo{}", n, if n == 1 { "" } else { "s" });
        s.push_str(&format!(" ({}", shown.join(", ")));
        if n > shown.len() {
            s.push_str(&format!(", +{}", n - shown.len()));
        }
        s.push(')');
        s
    }
}

/// Record a selection. Best-effort: failing to write scratch state must never abort
/// the command the user actually asked for.
pub fn remember(repos: &[String], command: &str) {
    if repos.is_empty() {
        return;
    }
    // Read-modify-write rather than building a fresh State: the file also holds the
    // `tg up` service selection, and overwriting it here would silently wipe it.
    let mut state = State::load();
    state.last_repos = repos.to_vec();
    state.last_command = Some(command.to_string());
    state.last_used_at = Some(Utc::now());
    let _ = state.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_short_selection() {
        let s = State {
            last_repos: vec!["svc-pos".into(), "bom".into()],
            ..Default::default()
        };
        assert_eq!(s.describe(), "2 repos (svc-pos, bom)");
    }

    #[test]
    fn describes_truncated_selection() {
        let s = State {
            last_repos: vec!["a".into(), "b".into(), "c".into(), "d".into(), "e".into()],
            ..Default::default()
        };
        assert_eq!(s.describe(), "5 repos (a, b, c, +2)");
    }

    #[test]
    fn empty_selection_is_not_offered() {
        assert!(!State::default().has_selection());
    }
}

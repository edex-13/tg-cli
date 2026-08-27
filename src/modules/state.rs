//! Small scratch state that survives between invocations.
//!
//! Right now it holds one thing: the repos you picked last time. Re-ticking the same
//! six microservices for every command in a sequence (`sync` → work → `pr`) is the
//! kind of friction that makes people stop using a tool.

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
    /// Optional microservices per project (e.g. "gastro" -> ["pos", "facturacion"]).
    #[serde(default)]
    pub project_services: std::collections::HashMap<String, Vec<String>>,
}

impl State {
    /// Sits next to config.toml (e.g. `%APPDATA%\tg\state.json`).
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::config_dir().context("no pude resolver el directorio de configuración")?;
        Ok(base.join("tg").join("state.json"))
    }

    /// Never fails the caller: a missing or corrupt scratch file just means "no memory".
    pub fn load() -> Self {
        let Ok(path) = Self::default_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::default_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creando {}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self).context("serializando state.json")?;
        fs::write(&path, raw).with_context(|| format!("escribiendo {}", path.display()))?;
        Ok(())
    }

    /// Get remembered optional services for current project (or global fallback).
    pub fn last_services_for(&self, project: Option<&str>) -> Vec<String> {
        if let Some(proj) = project {
            if let Some(svcs) = self.project_services.get(proj) {
                return svcs.clone();
            }
        }
        self.last_services.clone()
    }

    /// Persist the optional services chosen for `tg up`, keeping the repo memory intact.
    pub fn remember_services(names: &[String]) {
        Self::remember_services_for(None, names);
    }

    /// Persist the optional services chosen for `tg up` for a specific project.
    pub fn remember_services_for(project: Option<&str>, names: &[String]) {
        let mut st = Self::load();
        st.last_services = names.to_vec();
        if let Some(proj) = project {
            st.project_services.insert(proj.to_string(), names.to_vec());
        }
        let _ = st.save();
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

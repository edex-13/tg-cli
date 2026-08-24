//! Persistent store for "parked" work — features left half-finished.
//!
//! A park records, per repo: the branch you were on and (if the tree was dirty) a
//! stash commit holding your uncommitted work. Two things make it safe to leave
//! parked for weeks:
//!
//!   * we store the stash **commit sha**, not `stash@{0}` — stack indices shift as
//!     soon as anything else stashes, commit ids never do;
//!   * we pin that commit under `refs/tg-park/<slug>` inside the repo, so `git gc`
//!     cannot reclaim it even if the stash stack is cleared.

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParkEntry {
    pub repo: String,
    pub path: PathBuf,
    /// Branch the developer was working on.
    pub branch: String,
    /// Stash commit holding uncommitted work; `None` when the tree was clean.
    #[serde(default)]
    pub stash_sha: Option<String>,
    /// Ref pinning the stash commit against garbage collection.
    #[serde(default)]
    pub pinned_ref: Option<String>,
    #[serde(default)]
    pub changed: usize,
    #[serde(default)]
    pub untracked: usize,
    /// Commits already made on this branch that are not in the integration branch yet.
    /// This is the common case: the work *is* committed, it just cannot be merged yet.
    #[serde(default)]
    pub commits_ahead: usize,
}

impl ParkEntry {
    /// Uncommitted changes were stashed away.
    pub fn has_wip(&self) -> bool {
        self.stash_sha.is_some()
    }

    /// Anything at all to come back to — committed work counts.
    pub fn has_work(&self) -> bool {
        self.has_wip() || self.commits_ahead > 0
    }

    /// What this repo is holding, in words. Committed work is named first because it
    /// is the usual reason a feature sits parked: done, but not mergeable yet.
    pub fn work_label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.commits_ahead > 0 {
            parts.push(format!("{} commit(s) sin mergear", self.commits_ahead));
        }
        if self.has_wip() {
            parts.push(format!(
                "{} cambio(s) sin commitear",
                self.changed + self.untracked
            ));
        }
        if parts.is_empty() {
            "sin cambios pendientes".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Park {
    pub slug: String,
    #[serde(default)]
    pub note: String,
    pub created_at: DateTime<Utc>,
    pub entries: Vec<ParkEntry>,
}

impl Park {
    pub fn repos_with_wip(&self) -> usize {
        self.entries.iter().filter(|e| e.has_wip()).count()
    }

    pub fn total_commits(&self) -> usize {
        self.entries.iter().map(|e| e.commits_ahead).sum()
    }

    pub fn age(&self) -> String {
        human_age(self.created_at)
    }

    pub fn created_local(&self) -> String {
        self.created_at
            .with_timezone(&Local)
            .format("%d/%m/%Y %H:%M")
            .to_string()
    }

    /// One-line summary used in listings and menus.
    pub fn summary(&self) -> String {
        let repos = self.entries.len();
        let mut s = format!(
            "{}  ·  {} repo{}",
            self.slug,
            repos,
            if repos == 1 { "" } else { "s" }
        );
        let commits = self.total_commits();
        if commits > 0 {
            s.push_str(&format!(", {} commit(s) sin mergear", commits));
        }
        let wip = self.repos_with_wip();
        if wip > 0 {
            s.push_str(&format!(", {} con cambios sin commitear", wip));
        }
        s.push_str(&format!("  ·  {}", self.age()));
        if !self.note.trim().is_empty() {
            s.push_str(&format!("  ·  \"{}\"", self.note.trim()));
        }
        s
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParkStore {
    #[serde(default)]
    pub parks: Vec<Park>,
}

impl ParkStore {
    /// Sits next to config.toml (e.g. `%APPDATA%\tg\parks.json`).
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::config_dir().context("no pude resolver el directorio de configuración")?;
        Ok(base.join("tg").join("parks.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::default_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("leyendo {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&raw).with_context(|| format!("parseando {}", path.display()))
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::default_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creando {}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self).context("serializando parks.json")?;
        fs::write(&path, raw).with_context(|| format!("escribiendo {}", path.display()))?;
        Ok(path)
    }

    pub fn is_empty(&self) -> bool {
        self.parks.is_empty()
    }

    pub fn find(&self, name: &str) -> Option<&Park> {
        let n = name.trim().to_ascii_lowercase();
        self.parks
            .iter()
            .find(|p| p.slug.to_ascii_lowercase() == n)
            .or_else(|| {
                let hits: Vec<&Park> = self
                    .parks
                    .iter()
                    .filter(|p| p.slug.to_ascii_lowercase().contains(&n))
                    .collect();
                if hits.len() == 1 {
                    Some(hits[0])
                } else {
                    None
                }
            })
    }

    /// Insert, replacing any park with the same slug.
    pub fn upsert(&mut self, park: Park) {
        self.parks.retain(|p| p.slug != park.slug);
        self.parks.push(park);
        // Newest first — that is the order the menus and banners want.
        self.parks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    }

    pub fn remove(&mut self, slug: &str) -> Option<Park> {
        let idx = self.parks.iter().position(|p| p.slug == slug)?;
        Some(self.parks.remove(idx))
    }
}

/// Ref name used to pin a park's stash inside a repo.
pub fn pinned_ref_name(slug: &str) -> String {
    format!("refs/tg-park/{}", slug)
}

/// Branch-and-ref-safe slug.
pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_dash = false;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches(['-', '.']).to_string()
}

/// "hace 3 días" / "hace 2 h" / "hace un momento".
pub fn human_age(then: DateTime<Utc>) -> String {
    let secs = (Utc::now() - then).num_seconds().max(0);
    match secs {
        s if s < 90 => "hace un momento".to_string(),
        s if s < 3600 => format!("hace {} min", s / 60),
        s if s < 7200 => "hace 1 hora".to_string(),
        s if s < 86_400 => format!("hace {} horas", s / 3600),
        s if s < 172_800 => "hace 1 día".to_string(),
        s if s < 2_592_000 => format!("hace {} días", s / 86_400),
        s => format!("hace {} meses", (s / 2_592_000).max(1)),
    }
}

/// Derive a park name from the branches in play: the most common branch tail wins,
/// so `feature/login` across 5 repos becomes `login`.
pub fn suggest_slug(branches: &[String]) -> String {
    let mut best = String::new();
    let mut best_count = 0usize;
    for b in branches {
        let tail = b.rsplit('/').next().unwrap_or(b);
        let count = branches
            .iter()
            .filter(|o| o.rsplit('/').next().unwrap_or(o) == tail)
            .count();
        if count > best_count {
            best_count = count;
            best = tail.to_string();
        }
    }
    slugify(&best)
}

/// Report whether a park's pinned stash is still present in a repo — a park whose
/// repo was re-cloned is worth flagging before the developer trusts it.
pub fn wip_reachable(repo_path: &Path, sha: &str) -> bool {
    crate::modules::git::rev_exists(repo_path, sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_normalizes() {
        assert_eq!(slugify("Login Refactor!"), "login-refactor");
        assert_eq!(slugify("feature/TG-42"), "feature-tg-42");
        assert_eq!(slugify("  --x--  "), "x");
    }

    #[test]
    fn suggests_most_common_branch_tail() {
        let branches = vec![
            "feature/login".to_string(),
            "feature/login".to_string(),
            "dev".to_string(),
        ];
        assert_eq!(suggest_slug(&branches), "login");
    }

    #[test]
    fn find_matches_exact_then_unique_substring() {
        let mut store = ParkStore::default();
        store.upsert(Park {
            slug: "login-refactor".into(),
            note: String::new(),
            created_at: Utc::now(),
            entries: vec![],
        });
        assert!(store.find("login-refactor").is_some());
        assert!(store.find("login").is_some());
        assert!(store.find("nope").is_none());
    }
}

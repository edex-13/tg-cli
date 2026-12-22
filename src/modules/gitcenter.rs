//! Read-only repository context used by the `tg up` dashboard.
//!
//! Git actions belong to the regular `tg git`, `tg sync` and `tg pr` commands.
//! The dashboard only scans repository state so the service list can show the
//! current branch and pending changes without creating another Git workflow.

use crate::config::RepoEntry;
use crate::modules::git::{self, Snapshot};
use std::sync::Mutex;

/// Repository state shown next to its associated service.
pub struct RepoRow {
    pub entry: RepoEntry,
    pub snap: Snapshot,
    /// False until the first background scan completes.
    pub scanned: bool,
}

pub struct GitCenter {
    pub rows: Mutex<Vec<RepoRow>>,
}

impl GitCenter {
    pub fn new(repos: &[RepoEntry]) -> Self {
        let rows = repos
            .iter()
            .map(|entry| RepoRow {
                snap: Snapshot {
                    repo: entry.name.clone(),
                    ..Default::default()
                },
                entry: entry.clone(),
                scanned: false,
            })
            .collect();
        Self {
            rows: Mutex::new(rows),
        }
    }

    pub fn len(&self) -> usize {
        self.rows.lock().expect("gitcenter").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn name_of(&self, index: usize) -> String {
        self.rows
            .lock()
            .expect("gitcenter")
            .get(index)
            .map(|row| row.entry.name.clone())
            .unwrap_or_default()
    }

    pub fn path_of(&self, index: usize) -> Option<std::path::PathBuf> {
        self.rows
            .lock()
            .expect("gitcenter")
            .get(index)
            .map(|row| row.entry.path.clone())
    }

    /// Scan every repository off the render loop.
    pub fn refresh(&self) {
        let entries: Vec<RepoEntry> = {
            let rows = self.rows.lock().expect("gitcenter");
            rows.iter().map(|row| row.entry.clone()).collect()
        };
        if entries.is_empty() {
            return;
        }

        let references: Vec<&RepoEntry> = entries.iter().collect();
        let snapshots = git::scan(&references);
        let mut rows = self.rows.lock().expect("gitcenter");
        for (row, snapshot) in rows.iter_mut().zip(snapshots) {
            row.snap = snapshot;
            row.scanned = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoKind;
    use std::path::PathBuf;

    fn repo(name: &str) -> RepoEntry {
        RepoEntry {
            name: name.into(),
            path: PathBuf::from(format!(r"C:\missing\{}", name)),
            kind: RepoKind::Backend,
        }
    }

    #[test]
    fn keeps_repository_identity_without_running_git() {
        let center = GitCenter::new(&[repo("svc-pos")]);
        assert_eq!(center.len(), 1);
        assert_eq!(center.name_of(0), "svc-pos");
        assert_eq!(
            center.path_of(0),
            Some(PathBuf::from(r"C:\missing\svc-pos"))
        );
        assert!(!center.rows.lock().unwrap()[0].scanned);
    }

    #[test]
    fn refresh_marks_missing_repositories_as_scanned() {
        let center = GitCenter::new(&[repo("missing")]);
        center.refresh();
        let rows = center.rows.lock().unwrap();
        assert!(rows[0].scanned);
        assert!(rows[0].snap.error.is_some());
    }

    #[test]
    fn empty_center_is_safe_to_refresh() {
        let center = GitCenter::new(&[]);
        center.refresh();
        assert!(center.is_empty());
    }
}

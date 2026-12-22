//! Feature membership is persisted; pending work is always read from Git.
use crate::config::{Config, RepoEntry, RepoKind};
use crate::modules::{git, parallel};
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FeatureRepository {
    pub name: String,
    pub path: PathBuf,
    pub baseline: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Feature {
    pub branch: String,
    pub base: String,
    pub backend_root: PathBuf,
    pub frontend_root: PathBuf,
    pub updated_at: DateTime<Utc>,
    pub repositories: Vec<FeatureRepository>,
}

impl Feature {
    pub fn new(config: &Config, branch: &str, base: &str) -> Self {
        Self {
            branch: branch.into(),
            base: base.into(),
            backend_root: config.backend_root.clone(),
            frontend_root: config.frontend_root.clone(),
            updated_at: Utc::now(),
            repositories: Vec::new(),
        }
    }

    pub fn belongs_to(&self, config: &Config) -> bool {
        self.backend_root == config.backend_root && self.frontend_root == config.frontend_root
    }

    pub fn track(&mut self, repository: FeatureRepository) {
        if let Some(existing) = self
            .repositories
            .iter_mut()
            .find(|existing| existing.path == repository.path)
        {
            *existing = repository;
        } else {
            self.repositories.push(repository);
        }
        self.updated_at = Utc::now();
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct FeatureStore {
    #[serde(skip)]
    storage_path: Option<PathBuf>,
    #[serde(default)]
    pub features: Vec<Feature>,
}

impl FeatureStore {
    fn path() -> Result<PathBuf> {
        Ok(Config::default_path()?.with_file_name("features.json"))
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let mut store: Self = match std::fs::read_to_string(path) {
            Ok(contents) => serde_json::from_str(&contents).with_context(|| {
                format!(
                    "no se pudo leer el registro de features: {}",
                    path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("leyendo {}", path.display())),
        }?;
        store.storage_path = Some(path.to_path_buf());
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        match &self.storage_path {
            Some(path) => self.save_to(path),
            None => self.save_to(&Self::path()?),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .context("ruta del registro de features inválida")?;
        std::fs::create_dir_all(parent)?;
        let temporary = parent.join(format!(
            "features-{}-{}.tmp",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&temporary, path).with_context(|| format!("guardando {}", path.display()))
    }

    pub fn available(&self, config: &Config) -> Vec<&Feature> {
        let mut features: Vec<_> = self
            .features
            .iter()
            .filter(|feature| feature.belongs_to(config))
            .collect();
        features.sort_by_key(|feature| std::cmp::Reverse(feature.updated_at));
        features
    }

    pub fn find(&self, config: &Config, name: &str) -> Result<&Feature> {
        let available = self.available(config);
        if let Some(feature) = available.iter().find(|feature| feature.branch == name) {
            return Ok(feature);
        }
        let matches: Vec<_> = available
            .into_iter()
            .filter(|feature| {
                feature
                    .branch
                    .split_once('/')
                    .is_some_and(|(_, short_name)| short_name == name)
            })
            .collect();
        match matches.as_slice() {
            [feature] => Ok(feature),
            [] => bail!(
                "feature `{}` desconocida en este proyecto; revisa `tg flow status`",
                name
            ),
            _ => bail!(
                "`{}` coincide con varias ramas; usa el nombre completo: {}",
                name,
                matches
                    .iter()
                    .map(|feature| feature.branch.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    pub fn upsert(&mut self, feature: Feature) {
        if let Some(existing) = self.features.iter_mut().find(|existing| {
            existing.branch == feature.branch
                && existing.backend_root == feature.backend_root
                && existing.frontend_root == feature.frontend_root
        }) {
            *existing = feature;
        } else {
            self.features.push(feature);
        }
    }
}

pub struct RepositoryProgress {
    pub repository: RepoEntry,
    pub snapshot: git::Snapshot,
    pub baseline: Option<String>,
    pub committed_changes: bool,
    pub commits: usize,
    pub error: Option<String>,
}

impl RepositoryProgress {
    pub fn has_work(&self, branch: &str) -> bool {
        self.committed_changes || (self.snapshot.branch == branch && self.snapshot.dirty())
    }
}

pub struct FeatureProgress {
    pub repositories: Vec<RepositoryProgress>,
    pub other_changes: Vec<RepoEntry>,
}

fn base_reference(repository: &RepoEntry, feature: &Feature, remote: &str) -> Option<String> {
    [
        format!("refs/remotes/{}/{}", remote, feature.base),
        format!("refs/heads/{}", feature.base),
    ]
    .into_iter()
    .find(|reference| git::rev_exists(&repository.path, reference))
}

fn branch_baseline(repository: &RepoEntry, feature: &Feature, remote: &str) -> Result<String> {
    let base = base_reference(repository, feature, remote).with_context(|| {
        format!(
            "no existe una referencia local de `{}`; trae esa rama antes de incorporar el repo",
            feature.base
        )
    })?;
    let branch = format!("refs/heads/{}", feature.branch);
    let ancestor = git::capture(&repository.path, &["merge-base", &base, &branch])?;
    ensure!(
        ancestor.ok() && !ancestor.stdout.is_empty(),
        "no se pudo determinar el inicio de {}: {}",
        feature.branch,
        ancestor.err_line()
    );
    Ok(ancestor.stdout)
}

/// Scan configured repositories as well as previously linked paths. A matching local
/// branch is enough to discover a repository added outside tg.
pub fn inspect(config: &Config, feature: &Feature) -> FeatureProgress {
    let mut repositories = config.repos.clone();
    for tracked in &feature.repositories {
        if !repositories
            .iter()
            .any(|repository| repository.path == tracked.path)
        {
            repositories.push(RepoEntry {
                name: tracked.name.clone(),
                path: tracked.path.clone(),
                kind: RepoKind::Unknown,
            });
        }
    }
    let results = parallel::map(&repositories, parallel::io_workers(), |repository| {
        let snapshot = git::snapshot(repository);
        let tracked = feature
            .repositories
            .iter()
            .find(|tracked| tracked.path == repository.path);
        let branch_reference = format!("refs/heads/{}", feature.branch);
        let branch_exists = snapshot.ok() && git::rev_exists(&repository.path, &branch_reference);
        let outside_changes =
            snapshot.ok() && snapshot.dirty() && snapshot.branch != feature.branch;
        if tracked.is_none() && !branch_exists {
            return (None, outside_changes.then(|| repository.clone()));
        }
        let result = (|| -> Result<(String, bool, usize)> {
            ensure!(
                snapshot.ok(),
                "{}",
                snapshot
                    .error
                    .as_deref()
                    .unwrap_or("no se pudo inspeccionar")
            );
            ensure!(
                branch_exists,
                "no existe la rama local {}; usa `tg flow add` para incorporarlo de nuevo",
                feature.branch
            );
            let baseline = match tracked {
                Some(tracked) => tracked.baseline.clone(),
                None => branch_baseline(repository, feature, &config.remote)?,
            };
            ensure!(
                git::rev_exists(&repository.path, &baseline),
                "el commit de inicio ya no existe; revisa el historial antes de publicar"
            );
            let mut comparison = baseline.clone();
            if let Some(base) = base_reference(repository, feature, &config.remote) {
                let ancestor =
                    git::capture(&repository.path, &["merge-base", &base, &branch_reference])?;
                if ancestor.ok()
                    && git::capture(
                        &repository.path,
                        &["merge-base", "--is-ancestor", &baseline, &ancestor.stdout],
                    )?
                    .ok()
                {
                    comparison = ancestor.stdout;
                }
            }
            let difference = git::capture(
                &repository.path,
                &[
                    "diff",
                    "--quiet",
                    "--no-ext-diff",
                    &comparison,
                    &branch_reference,
                    "--",
                ],
            )?;
            ensure!(
                matches!(difference.code, 0 | 1),
                "no se pudieron comparar los cambios: {}",
                difference.err_line()
            );
            let commits = git::count_commits(
                &repository.path,
                &format!("{}..{}", comparison, branch_reference),
            );
            Ok((baseline, difference.code == 1, commits))
        })();
        let (baseline, committed_changes, commits, error) = match result {
            Ok((baseline, changed, commits)) => (Some(baseline), changed, commits, None),
            Err(error) => (None, false, 0, Some(error.to_string())),
        };
        (
            Some(RepositoryProgress {
                repository: repository.clone(),
                snapshot,
                baseline,
                committed_changes,
                commits,
                error,
            }),
            outside_changes.then(|| repository.clone()),
        )
    });
    let mut progress = FeatureProgress {
        repositories: Vec::new(),
        other_changes: Vec::new(),
    };
    for (repository, outside) in results {
        if let Some(repository) = repository {
            progress.repositories.push(repository);
        }
        if let Some(repository) = outside {
            progress.other_changes.push(repository);
        }
    }
    progress
}

/// Persist newly discovered membership without caching dirty flags or commit counts.
pub fn discover(feature: &mut Feature, progress: &FeatureProgress) -> bool {
    let mut changed = false;
    for repository in &progress.repositories {
        if feature
            .repositories
            .iter()
            .any(|tracked| tracked.path == repository.repository.path)
        {
            continue;
        }
        if let Some(baseline) = &repository.baseline {
            feature.track(FeatureRepository {
                name: repository.repository.name.clone(),
                path: repository.repository.path.clone(),
                baseline: baseline.clone(),
            });
            changed = true;
        }
    }
    changed
}

pub fn attach(
    repository: &RepoEntry,
    feature: &Feature,
    remote: &str,
    dry_run: bool,
) -> Result<FeatureRepository> {
    let snapshot = git::snapshot(repository);
    ensure!(
        snapshot.ok(),
        "{}: {}",
        repository.name,
        snapshot
            .error
            .as_deref()
            .unwrap_or("no se pudo inspeccionar")
    );
    ensure!(
        !snapshot.detached,
        "{} está en HEAD separado; cambia a una rama antes de incorporarlo",
        repository.name
    );
    ensure!(
        !snapshot.dirty() || snapshot.branch == feature.branch || snapshot.branch == feature.base,
        "{} tiene cambios en `{}`; guarda ese trabajo antes de incorporarlo a `{}`",
        repository.name,
        snapshot.branch,
        feature.branch
    );
    let branch_reference = format!("refs/heads/{}", feature.branch);
    let baseline = if git::rev_exists(&repository.path, &branch_reference) {
        let baseline = feature
            .repositories
            .iter()
            .find(|tracked| tracked.path == repository.path)
            .map(|tracked| Ok(tracked.baseline.clone()))
            .unwrap_or_else(|| branch_baseline(repository, feature, remote))?;
        if snapshot.branch != feature.branch {
            ensure!(
                git::run_one(
                    &repository.path,
                    &["switch", "--", &feature.branch],
                    dry_run
                )?,
                "no se pudo cambiar de rama en {}",
                repository.name
            );
        }
        baseline
    } else {
        if snapshot.branch != feature.base {
            ensure!(
                git::run_one(&repository.path, &["switch", "--", &feature.base], dry_run)?,
                "no se pudo cambiar a {} en {}",
                feature.base,
                repository.name
            );
        }
        ensure!(
            git::run_one(
                &repository.path,
                &["pull", "--ff-only", "--", remote, &feature.base],
                dry_run
            )?,
            "no se pudo actualizar {} en {}",
            feature.base,
            repository.name
        );
        let baseline = git::head_sha(&repository.path)
            .ok_or_else(|| anyhow!("{} no tiene un commit inicial", repository.name))?;
        ensure!(
            git::run_one(
                &repository.path,
                &["switch", "--no-track", "-c", &feature.branch],
                dry_run
            )?,
            "no se pudo crear {} en {}",
            feature.branch,
            repository.name
        );
        baseline
    };
    Ok(FeatureRepository {
        name: repository.name.clone(),
        path: repository.path.clone(),
        baseline,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub struct TestWorkspace(pub PathBuf);

    impl TestWorkspace {
        pub fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "tg-feature-tests-{}-{timestamp}",
                std::process::id()
            ));
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
        }

        pub fn repository(&self, name: &str) -> RepoEntry {
            let repository = RepoEntry {
                name: name.into(),
                path: self.0.join(name),
                kind: RepoKind::Backend,
            };
            fs::create_dir_all(&repository.path).unwrap();
            for arguments in [
                vec!["init", "--template=", "-b", "dev"],
                vec!["config", "user.name", "TG Test"],
                vec!["config", "user.email", "test@example.invalid"],
                vec!["config", "commit.gpgsign", "false"],
                vec!["config", "core.hooksPath", ".no-hooks"],
            ] {
                run(&repository, &arguments);
            }
            fs::write(repository.path.join("tracked.txt"), "base\n").unwrap();
            fs::write(repository.path.join(".gitignore"), "ignored.txt\n").unwrap();
            commit(&repository, "Initial");
            repository
        }

        pub fn config(&self, repositories: &[RepoEntry]) -> Config {
            Config {
                backend_root: self.0.clone(),
                frontend_root: self.0.join("front"),
                repos: repositories.to_vec(),
                ..Default::default()
            }
        }

        pub fn origin(&self, repository: &RepoEntry) {
            let origin = self.0.join(format!("{}-origin.git", repository.name));
            let result = git::capture(
                &self.0,
                &["init", "--bare", "--template=", origin.to_str().unwrap()],
            )
            .unwrap();
            assert!(result.ok(), "{}", result.stderr);
            run(
                repository,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            run(repository, &["push", "--set-upstream", "origin", "dev"]);
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            assert!(self.0.starts_with(std::env::temp_dir()));
            assert!(self
                .0
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("tg-feature-tests-"));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn run(repository: &RepoEntry, arguments: &[&str]) -> git::Capture {
        let result = git::capture(&repository.path, arguments).unwrap();
        assert!(result.ok(), "git {:?}: {}", arguments, result.stderr);
        result
    }

    pub fn commit(repository: &RepoEntry, message: &str) {
        run(repository, &["add", "--all"]);
        run(repository, &["commit", "-m", message]);
    }

    pub fn start(repository: &RepoEntry, feature: &Feature) -> FeatureRepository {
        let baseline = git::head_sha(&repository.path).unwrap();
        run(repository, &["switch", "-c", &feature.branch]);
        FeatureRepository {
            name: repository.name.clone(),
            path: repository.path.clone(),
            baseline,
        }
    }

    #[test]
    fn detects_used_unused_and_late_repositories_without_claiming_other_branches() {
        let workspace = TestWorkspace::new();
        let used = workspace.repository("used");
        let unused = workspace.repository("unused");
        let late = workspace.repository("late");
        let unrelated = workspace.repository("unrelated");
        let config = workspace.config(&[
            used.clone(),
            unused.clone(),
            late.clone(),
            unrelated.clone(),
        ]);
        let mut feature = Feature::new(&config, "feature/checkout", "dev");
        feature.track(start(&used, &feature));
        feature.track(start(&unused, &feature));
        fs::write(used.path.join("tracked.txt"), "feature work\n").unwrap();
        commit(&used, "Feature work");
        start(&late, &feature);
        fs::write(late.path.join("new-file.txt"), "pending\n").unwrap();
        run(&unrelated, &["switch", "-c", "feature/something-else"]);
        fs::write(unrelated.path.join("tracked.txt"), "another feature\n").unwrap();
        fs::write(unused.path.join("ignored.txt"), "ignored\n").unwrap();

        let progress = inspect(&config, &feature);
        let mut with_work: Vec<_> = progress
            .repositories
            .iter()
            .filter(|repository| repository.has_work(&feature.branch))
            .map(|repository| repository.repository.name.as_str())
            .collect();
        with_work.sort();
        assert_eq!(with_work, ["late", "used"]);
        assert_eq!(progress.other_changes.len(), 1);
        assert_eq!(progress.other_changes[0].name, "unrelated");
        assert!(discover(&mut feature, &progress));
        assert_eq!(feature.repositories.len(), 3);
        assert!(!discover(&mut feature, &progress));
    }

    #[test]
    fn follows_commits_on_inactive_branches_and_excludes_merged_or_reverted_work() {
        let workspace = TestWorkspace::new();
        let repository = workspace.repository("service");
        let config = workspace.config(&[repository.clone()]);
        let mut feature = Feature::new(&config, "feature/login", "dev");
        feature.track(start(&repository, &feature));
        fs::write(repository.path.join("tracked.txt"), "login\n").unwrap();
        commit(&repository, "Login");
        run(&repository, &["switch", "dev"]);
        let progress = inspect(&config, &feature);
        assert!(progress.repositories[0].has_work(&feature.branch));
        assert_eq!(progress.repositories[0].snapshot.branch, "dev");
        run(&repository, &["merge", "--ff-only", &feature.branch]);
        assert!(!inspect(&config, &feature).repositories[0].has_work(&feature.branch));
        run(&repository, &["switch", &feature.branch]);
        fs::write(repository.path.join("tracked.txt"), "follow-up\n").unwrap();
        commit(&repository, "Follow-up");
        let progress = inspect(&config, &feature);
        assert!(progress.repositories[0].has_work(&feature.branch));
        assert_eq!(progress.repositories[0].commits, 1);
        fs::write(repository.path.join("tracked.txt"), "login\n").unwrap();
        commit(&repository, "Revert follow-up");
        assert!(!inspect(&config, &feature).repositories[0].has_work(&feature.branch));
    }

    #[test]
    fn adds_late_repository_with_local_changes_and_stops_when_pull_fails() {
        let workspace = TestWorkspace::new();
        let repository = workspace.repository("late");
        workspace.origin(&repository);
        let config = workspace.config(&[repository.clone()]);
        let feature = Feature::new(&config, "feature/payment", "dev");
        fs::write(repository.path.join("new-file.txt"), "local work\n").unwrap();
        fs::write(
            repository.path.join("tracked.txt"),
            "pending tracked work\n",
        )
        .unwrap();
        let tracked = attach(&repository, &feature, "origin", false).unwrap();
        assert_eq!(git::snapshot(&repository).branch, feature.branch);
        assert_eq!(git::snapshot(&repository).untracked, 1);
        assert_eq!(git::snapshot(&repository).unstaged, 1);
        assert!(git::rev_exists(&repository.path, &tracked.baseline));
        let failing = workspace.repository("missing-origin");
        assert!(attach(&failing, &feature, "origin", false).is_err());
        assert!(!git::rev_exists(
            &failing.path,
            &format!("refs/heads/{}", feature.branch)
        ));
    }

    #[test]
    fn refuses_to_move_dirty_work_from_another_feature_and_preserves_dry_run() {
        let workspace = TestWorkspace::new();
        let repository = workspace.repository("service");
        let config = workspace.config(&[repository.clone()]);
        let feature = Feature::new(&config, "feature/target", "dev");
        attach(&repository, &feature, "origin", true).unwrap();
        assert_eq!(git::snapshot(&repository).branch, "dev");
        assert!(!git::rev_exists(
            &repository.path,
            "refs/heads/feature/target"
        ));
        run(&repository, &["switch", "-c", "feature/other"]);
        fs::write(repository.path.join("tracked.txt"), "other work\n").unwrap();
        assert!(attach(&repository, &feature, "origin", false).is_err());
        assert_eq!(git::snapshot(&repository).branch, "feature/other");
    }

    #[test]
    fn persists_features_separately_by_workspace_and_fails_on_corrupt_state() {
        let workspace = TestWorkspace::new();
        let first = workspace.config(&[]);
        let mut second = first.clone();
        second.backend_root = workspace.0.join("another-project");
        let mut store = FeatureStore::default();
        store.upsert(Feature::new(&first, "feature/login", "dev"));
        store.upsert(Feature::new(&second, "feature/login", "main"));
        store.upsert(Feature::new(&first, "hotfix/login", "main"));
        let path = workspace.0.join("features.json");
        store.save_to(&path).unwrap();
        store.save_to(&path).unwrap();
        let loaded = FeatureStore::load_from(&path).unwrap();
        assert_eq!(loaded.available(&first).len(), 2);
        assert_eq!(loaded.find(&second, "login").unwrap().base, "main");
        assert!(loaded.find(&first, "login").is_err());
        assert_eq!(loaded.find(&first, "feature/login").unwrap().base, "dev");
        fs::write(&path, "broken state").unwrap();
        assert!(FeatureStore::load_from(&path).is_err());
    }
}

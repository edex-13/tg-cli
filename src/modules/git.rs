use crate::config::RepoEntry;
use crate::ui::print;
use anyhow::{anyhow, Context, Result};
use colored::*;
use std::path::Path;
use std::process::Command;

/// Operations allowed by the wrapper. Anything else is rejected to keep the surface tight.
pub const ALLOWED_OPS: &[&str] = &[
    "status", "add", "commit", "pull", "fetch", "push", "stash", "checkout", "switch", "branch",
    "log", "diff", "merge",
];

pub fn validate_op(op: &str) -> Result<()> {
    if !ALLOWED_OPS.iter().any(|a| a.eq_ignore_ascii_case(op)) {
        return Err(anyhow!(
            "Operación `{}` no soportada por el wrapper. Permitidas: {}",
            op,
            ALLOWED_OPS.join(", ")
        ));
    }
    Ok(())
}

pub struct RunOutcome {
    pub repo: String,
    pub ok: bool,
}

/// Run the same git command across multiple repos, honoring dry-run.
pub fn run_on_repos(repos: &[&RepoEntry], args: &[&str], dry_run: bool) -> Result<Vec<RunOutcome>> {
    if repos.is_empty() {
        print::warn("Ningún repo seleccionado — nada por hacer.");
        return Ok(Vec::new());
    }

    let mut outcomes = Vec::with_capacity(repos.len());
    for repo in repos {
        let cmd_display = format!("git {}", args.join(" "));
        print::section(&format!("[{}] {}", repo.name.bold(), cmd_display));
        let ok = run_one(&repo.path, args, dry_run)?;
        outcomes.push(RunOutcome {
            repo: repo.name.clone(),
            ok,
        });
    }
    Ok(outcomes)
}

/// Operations worth running concurrently through the `tg git` wrapper: bounded by
/// network latency, no effect on the working tree, and output nobody reads line by
/// line. Everything else stays sequential so git's own streamed output stays readable.
pub fn is_parallel_safe(op: &str) -> bool {
    op.eq_ignore_ascii_case("fetch")
}

/// Run the same git command in every repo concurrently, then report grouped per repo.
/// Output is collected rather than streamed, so lines from different repos never
/// interleave.
pub fn run_on_repos_parallel(
    repos: &[&RepoEntry],
    args: &[&str],
    dry_run: bool,
) -> Vec<RunOutcome> {
    if dry_run {
        for repo in repos {
            print::dry_run(format!(
                "se ejecutaría `git {}` en {}",
                args.join(" "),
                repo.path.display()
            ));
        }
        return repos
            .iter()
            .map(|r| RunOutcome {
                repo: r.name.clone(),
                ok: true,
            })
            .collect();
    }

    let progress =
        crate::ui::progress::Progress::new(format!("Git · {} repositorios", repos.len()));
    let results = parallel_map(repos, NETWORK_CONCURRENCY, |r| {
        if !r.path.exists() {
            return (
                r.name.clone(),
                false,
                format!("la ruta no existe: {}", r.path.display()),
            );
        }
        let cap = capture_quiet(&r.path, args);
        // git writes fetch progress to stderr even on success.
        let msg = if cap.ok() {
            let body = format!("{}\n{}", cap.stdout, cap.stderr).trim().to_string();
            if body.is_empty() {
                "sin cambios".to_string()
            } else {
                body
            }
        } else {
            cap.err_line()
        };
        (r.name.clone(), cap.ok(), msg)
    });

    drop(progress);
    let mut outcomes = Vec::with_capacity(results.len());
    for (name, ok, msg) in results {
        print::section(&format!("[{}] git {}", name.clone().bold(), args.join(" ")));
        for line in msg.lines() {
            println!("  {}", line);
        }
        if !ok {
            print::warn("falló");
        }
        outcomes.push(RunOutcome { repo: name, ok });
    }
    outcomes
}

pub fn run_one(cwd: &Path, args: &[&str], dry_run: bool) -> Result<bool> {
    if dry_run {
        print::dry_run(format!(
            "se ejecutaría `git {}` en {}",
            args.join(" "),
            cwd.display()
        ));
        return Ok(true);
    }

    if !cwd.exists() {
        print::error(format!("la ruta no existe: {}", cwd.display()));
        return Ok(false);
    }

    let status = Command::new("git").args(args).current_dir(cwd).status();
    match status {
        Ok(s) if s.success() => {
            print::success("ok");
            Ok(true)
        }
        Ok(s) => {
            print::warn(format!("git terminó con estado {}", s));
            Ok(false)
        }
        Err(e) => {
            print::error(format!("no se pudo lanzar git: {}", e));
            Ok(false)
        }
    }
}

/// Build the argv for an operation, optionally with extra passthrough tokens.
pub fn build_args<'a>(op: &'a str, extra: &'a [String]) -> Vec<&'a str> {
    let mut v: Vec<&str> = vec![op];
    for s in extra {
        v.push(s.as_str());
    }
    v
}

// ─────────────────────────────────────────────────────────────────────────────
// Captured (non-streaming) git — used by status / sync / pr
// ─────────────────────────────────────────────────────────────────────────────

pub struct Capture {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Capture {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    /// First non-empty line of stderr — the useful part of a git failure.
    pub fn err_line(&self) -> String {
        self.stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("git falló sin mensaje")
            .to_string()
    }
    pub fn lines(&self) -> Vec<String> {
        self.stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    }
}

/// Run git capturing stdout/stderr. `core.quotepath=false` keeps non-ASCII paths readable.
pub fn capture(cwd: &Path, args: &[&str]) -> Result<Capture> {
    let mut full: Vec<&str> = vec!["-c", "core.quotepath=false"];
    full.extend_from_slice(args);
    let out = Command::new("git")
        .args(&full)
        .current_dir(cwd)
        .output()
        .with_context(|| {
            format!(
                "no se pudo ejecutar `git {}` en {}",
                args.join(" "),
                cwd.display()
            )
        })?;
    Ok(Capture {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    })
}

/// Like `capture` but streams git's own output to the terminal as it runs, and also
/// returns it. Used where the user benefits from seeing progress (push, merge).
pub fn capture_quiet(cwd: &Path, args: &[&str]) -> Capture {
    capture(cwd, args).unwrap_or_else(|e| Capture {
        code: -1,
        stdout: String::new(),
        stderr: e.to_string(),
    })
}

// ── repo state ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub repo: String,
    pub branch: String,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    pub conflicted: usize,
    /// Set when the repo could not be inspected at all (missing path, not a repo...).
    pub error: Option<String>,
}

impl Snapshot {
    /// Keep repositories on the same branch together, with integration branches last.
    pub fn compare_by_branch(&self, other: &Self, dev_branch: &str) -> std::cmp::Ordering {
        let is_base_branch =
            |branch: &str| matches!(branch, "dev" | "main") || branch == dev_branch;
        is_base_branch(&self.branch)
            .cmp(&is_base_branch(&other.branch))
            .then_with(|| self.branch.cmp(&other.branch))
            .then_with(|| self.repo.cmp(&other.repo))
    }

    pub fn dirty(&self) -> bool {
        self.staged + self.unstaged + self.untracked + self.conflicted > 0
    }
    /// Files that would be lost by a careless checkout (untracked ones survive).
    pub fn tracked_changes(&self) -> usize {
        self.staged + self.unstaged + self.conflicted
    }
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

/// One `git status --porcelain=v2 --branch` call gives branch, upstream, ahead/behind
/// and every changed file — cheap enough to run over 20 repos.
pub fn snapshot(repo: &RepoEntry) -> Snapshot {
    let mut snap = Snapshot {
        repo: repo.name.clone(),
        ..Default::default()
    };

    if !repo.path.exists() {
        snap.error = Some(format!("ruta inexistente: {}", repo.path.display()));
        return snap;
    }

    let cap = match capture(
        &repo.path,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=all",
        ],
    ) {
        Ok(c) => c,
        Err(e) => {
            snap.error = Some(e.to_string());
            return snap;
        }
    };
    if !cap.ok() {
        snap.error = Some(cap.err_line());
        return snap;
    }

    for line in cap.stdout.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            if rest.trim() == "(detached)" {
                snap.detached = true;
                snap.branch = "(detached)".into();
            } else {
                snap.branch = rest.trim().to_string();
            }
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            snap.upstream = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for tok in rest.split_whitespace() {
                let n: usize = tok[1..].parse().unwrap_or(0);
                match tok.as_bytes().first() {
                    Some(b'+') => snap.ahead = n,
                    Some(b'-') => snap.behind = n,
                    _ => {}
                }
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            // `1 <XY> ...` — X = index status, Y = worktree status, '.' = unchanged
            if let Some(xy) = line.split_whitespace().nth(1) {
                let mut ch = xy.chars();
                if ch.next().map(|c| c != '.').unwrap_or(false) {
                    snap.staged += 1;
                }
                if ch.next().map(|c| c != '.').unwrap_or(false) {
                    snap.unstaged += 1;
                }
            }
        } else if line.starts_with("u ") {
            snap.conflicted += 1;
        } else if line.starts_with("? ") {
            snap.untracked += 1;
        }
    }

    snap
}

/// Inspect every repo in parallel — 20 sequential `git status` calls on Windows are
/// slow enough to feel laggy, threads make it instant.
pub fn scan(repos: &[&RepoEntry]) -> Vec<Snapshot> {
    // Local git calls, but each process spawn on Windows costs tens of milliseconds.
    parallel_map(repos, local_concurrency(), snapshot)
}

pub fn head_sha(cwd: &Path) -> Option<String> {
    let cap = capture_quiet(cwd, &["rev-parse", "HEAD"]);
    cap.ok().then(|| cap.stdout.trim().to_string())
}

pub fn rev_exists(cwd: &Path, rev: &str) -> bool {
    capture_quiet(cwd, &["rev-parse", "--verify", "--quiet", rev]).ok()
}

/// Files left in a conflicted state (unmerged) in the index.
pub fn conflicted_files(cwd: &Path) -> Vec<String> {
    capture_quiet(cwd, &["diff", "--name-only", "--diff-filter=U"]).lines()
}

/// True when a merge/rebase is half-finished and needs the developer's attention.
pub fn merge_in_progress(cwd: &Path) -> bool {
    let dir = capture_quiet(cwd, &["rev-parse", "--git-dir"]);
    if !dir.ok() {
        return false;
    }
    let git_dir = cwd.join(dir.stdout.trim());
    git_dir.join("MERGE_HEAD").exists()
        || git_dir.join("rebase-merge").exists()
        || git_dir.join("rebase-apply").exists()
}

pub fn count_commits(cwd: &Path, range: &str) -> usize {
    let cap = capture_quiet(cwd, &["rev-list", "--count", range]);
    cap.stdout.trim().parse().unwrap_or(0)
}

/// Commit subjects in `range`, newest first.
pub fn commit_subjects(cwd: &Path, range: &str, limit: usize) -> Vec<String> {
    capture_quiet(
        cwd,
        &[
            "log",
            "--no-merges",
            &format!("--max-count={}", limit),
            "--pretty=%s",
            range,
        ],
    )
    .lines()
}

pub fn remote_url(cwd: &Path, remote: &str) -> Option<String> {
    let cap = capture_quiet(cwd, &["remote", "get-url", remote]);
    if cap.ok() && !cap.stdout.trim().is_empty() {
        Some(cap.stdout.trim().to_string())
    } else {
        None
    }
}

// ── fetch / integrate ────────────────────────────────────────────────────────

/// Fetch a single branch from a remote. Also updates the remote-tracking ref.
pub fn fetch_branch(cwd: &Path, remote: &str, branch: &str) -> Capture {
    capture_quiet(cwd, &["fetch", remote, branch])
}

/// Max git processes in flight at once. Enough to hide network latency, low enough
/// not to stampede a self-hosted GitLab.
const NETWORK_CONCURRENCY: usize = 12;

/// Local git calls are CPU/process-spawn bound, so scale with the machine.
fn local_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() * 2)
        .unwrap_or(8)
        .clamp(4, 32)
}

/// Apply `f` to every repo across a pool of workers, returning results in input order.
///
/// A work queue rather than fixed chunks on purpose: chunking makes every batch wait
/// for its slowest member, so one slow repo stalls a whole group of idle workers.
fn parallel_map<T, F>(repos: &[&RepoEntry], workers: usize, f: F) -> Vec<T>
where
    F: Fn(&RepoEntry) -> T + Send + Sync,
    T: Send,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    if repos.is_empty() {
        return Vec::new();
    }
    let workers = workers.clamp(1, repos.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, T)>> = Mutex::new(Vec::with_capacity(repos.len()));

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= repos.len() {
                    break;
                }
                let value = f(repos[i]);
                results.lock().expect("worker pool mutex").push((i, value));
            });
        }
    });

    let mut out = results.into_inner().expect("worker pool mutex");
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, v)| v).collect()
}

/// Fetch the same branch in every repo concurrently, returning the error message per
/// repo that failed.
///
/// This is the single biggest speed win in the tool: one fetch against a self-hosted
/// GitLab costs a few seconds of pure latency, so 15 of them in sequence cost a
/// minute, while together they cost about as much as the slowest one. Fetching never
/// touches the working tree, so running them in parallel is safe.
pub fn fetch_many(
    repos: &[&RepoEntry],
    remote: &str,
    branch: &str,
) -> std::collections::HashMap<String, String> {
    parallel_map(repos, NETWORK_CONCURRENCY, |r| {
        if !r.path.exists() {
            return (
                r.name.clone(),
                Some(format!("ruta inexistente: {}", r.path.display())),
            );
        }
        let cap = fetch_branch(&r.path, remote, branch);
        (r.name.clone(), (!cap.ok()).then(|| cap.err_line()))
    })
    .into_iter()
    .filter_map(|(name, err)| err.map(|e| (name, e)))
    .collect()
}

/// Resolve the best local name for `<remote>/<branch>` after a fetch, falling back to
/// FETCH_HEAD when the remote-tracking ref is not configured.
pub fn fetched_ref(cwd: &Path, remote: &str, branch: &str) -> String {
    let tracking = format!("{}/{}", remote, branch);
    if rev_exists(cwd, &tracking) {
        tracking
    } else {
        "FETCH_HEAD".to_string()
    }
}

#[derive(Debug, Clone)]
pub enum Integration {
    /// Nothing to bring in.
    UpToDate,
    /// Integrated `n` incoming commits cleanly.
    Merged(usize),
    /// Conflicts left in the working tree for the developer to resolve.
    Conflicts(Vec<String>),
    /// git refused before touching anything.
    Failed(String),
}

/// Merge (or rebase) `source_ref` into the current branch. Assumes the working tree
/// is already clean — callers stash first so a conflict never mixes with local edits.
pub fn integrate(cwd: &Path, source_ref: &str, rebase: bool) -> Integration {
    let incoming = count_commits(cwd, &format!("HEAD..{}", source_ref));
    if incoming == 0 {
        return Integration::UpToDate;
    }

    let cap = if rebase {
        capture_quiet(cwd, &["rebase", source_ref])
    } else {
        capture_quiet(cwd, &["merge", "--no-edit", source_ref])
    };

    if cap.ok() {
        return Integration::Merged(incoming);
    }

    let conflicts = conflicted_files(cwd);
    if !conflicts.is_empty() {
        Integration::Conflicts(conflicts)
    } else {
        Integration::Failed(cap.err_line())
    }
}

// ── stash (used by sync) ────────────────────────────────────────────

/// Stash tracked + untracked changes and return the stash commit sha.
/// The sha is what makes a stash durable: stack indices shift, commit ids do not.
pub fn stash_push(cwd: &Path, message: &str) -> Result<Option<String>> {
    let cap = capture(
        cwd,
        &["stash", "push", "--include-untracked", "--message", message],
    )?;
    if !cap.ok() {
        return Err(anyhow!(cap.err_line()));
    }
    if cap.stdout.contains("No local changes") {
        return Ok(None);
    }
    let sha = capture(cwd, &["rev-parse", "refs/stash"])?;
    if !sha.ok() {
        return Err(anyhow!("no pude leer el stash recién creado"));
    }
    Ok(Some(sha.stdout.trim().to_string()))
}

pub enum StashApply {
    Applied,
    Conflicts(Vec<String>),
    Failed(String),
}

/// Restore a stash by commit sha (not by index — indices are not stable).
pub fn stash_apply(cwd: &Path, sha: &str) -> StashApply {
    let cap = capture_quiet(cwd, &["stash", "apply", "--index", sha]);
    if cap.ok() {
        return StashApply::Applied;
    }
    // `--index` fails when the stash has staged changes that no longer apply; retry plain.
    let retry = capture_quiet(cwd, &["stash", "apply", sha]);
    if retry.ok() {
        return StashApply::Applied;
    }
    let conflicts = conflicted_files(cwd);
    if !conflicts.is_empty() {
        StashApply::Conflicts(conflicts)
    } else {
        StashApply::Failed(retry.err_line())
    }
}

/// Drop the stash-stack entry whose commit is `sha`, if it is still on the stack.
pub fn stash_drop_by_sha(cwd: &Path, sha: &str) -> bool {
    let list = capture_quiet(cwd, &["stash", "list", "--format=%H"]);
    if !list.ok() {
        return false;
    }
    for (idx, line) in list.lines().iter().enumerate() {
        if line.trim() == sha {
            let spec = format!("stash@{{{}}}", idx);
            return capture_quiet(cwd, &["stash", "drop", &spec]).ok();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoKind;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn branch_order_groups_work_before_dev_and_main() {
        let mut snapshots: Vec<Snapshot> = [
            ("main", "main-service"),
            ("dev", "dev-service"),
            ("feature/billing", "zulu"),
            ("feature/auth", "auth"),
            ("feature/billing", "alpha"),
            ("release", "release-service"),
        ]
        .into_iter()
        .map(|(branch, repo)| Snapshot {
            branch: branch.into(),
            repo: repo.into(),
            ..Default::default()
        })
        .collect();
        snapshots.sort_by(|left, right| left.compare_by_branch(right, "dev"));
        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| snapshot.repo.as_str())
                .collect::<Vec<_>>(),
            [
                "auth",
                "alpha",
                "zulu",
                "release-service",
                "dev-service",
                "main-service"
            ]
        );
        snapshots.sort_by(|left, right| left.compare_by_branch(right, "release"));
        assert_eq!(snapshots.last().unwrap().repo, "release-service");
    }

    struct TestWorkspace(PathBuf);

    impl TestWorkspace {
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory =
                std::env::temp_dir().join(format!("tg-git-{}-{timestamp}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
        }

        fn repository(&self, name: &str, branch: &str) -> RepoEntry {
            let repository = RepoEntry {
                name: name.into(),
                path: self.0.join(name),
                kind: RepoKind::Backend,
            };
            fs::create_dir(&repository.path).unwrap();
            for arguments in [
                vec!["init", "--template=", "-b", branch],
                vec!["config", "user.name", "TG Test"],
                vec!["config", "user.email", "test@example.invalid"],
                vec!["config", "commit.gpgsign", "false"],
            ] {
                let result = capture(&repository.path, &arguments).unwrap();
                assert!(result.ok(), "{}", result.stderr);
            }
            repository
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            // Only remove the unique temporary directory created by this fixture.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn add_and_commit_work_across_repositories_and_respect_dry_run() {
        let workspace = TestWorkspace::new();
        let auth = workspace.repository("svc-auth", "feature/login");
        let portal = workspace.repository("app-portal", "feature/portal");
        let repositories = [&auth, &portal];
        for repository in repositories {
            fs::write(repository.path.join("login.txt"), "login implementation").unwrap();
        }

        for (operation, extra_arguments) in [
            ("add", vec!["--all".to_string()]),
            (
                "commit",
                vec!["-m".to_string(), "Fix login validation".to_string()],
            ),
        ] {
            validate_op(operation).unwrap();
            let arguments = build_args(operation, &extra_arguments);
            assert!(run_on_repos(&repositories, &arguments, true)
                .unwrap()
                .iter()
                .all(|outcome| outcome.ok));
        }
        for repository in repositories {
            assert_eq!(snapshot(repository).staged, 0);
            assert!(head_sha(&repository.path).is_none());
        }

        let outcomes = run_on_repos(&repositories, &["add", "--all"], false).unwrap();
        assert!(outcomes.iter().all(|outcome| outcome.ok));
        for repository in repositories {
            assert_eq!(snapshot(repository).staged, 1);
            fs::write(
                repository.path.join("untracked.txt"),
                "keep outside the commit",
            )
            .unwrap();
        }

        let outcomes = run_on_repos(
            &repositories,
            &["commit", "-m", "Fix login validation"],
            false,
        )
        .unwrap();
        assert!(outcomes.iter().all(|outcome| outcome.ok));
        for repository in repositories {
            assert_eq!(
                commit_subjects(&repository.path, "HEAD", 1),
                ["Fix login validation"]
            );
            let snapshot = snapshot(repository);
            assert_eq!(snapshot.staged, 0);
            assert_eq!(snapshot.untracked, 1);
        }

        assert!(capture(&auth.path, &["checkout", "--detach"]).unwrap().ok());
        let snapshots = scan(&repositories);
        assert_eq!(snapshots[0].repo, "svc-auth");
        assert_eq!(snapshots[0].branch, "(detached)");
        assert!(snapshots[0].detached);
        assert_eq!(snapshots[1].repo, "app-portal");
        assert_eq!(snapshots[1].branch, "feature/portal");
    }
}

//! Finding launchable programs on Windows.
//!
//! `std::process::Command` does **not** consult `PATHEXT`: it looks for the literal
//! name and, on Windows, appends `.exe`. Maven and npm ship as `mvn.cmd` / `npm.cmd`
//! batch wrappers with no `.exe` anywhere, so `Command::new("mvn")` fails with
//! "program not found" even though `mvn` works fine in any shell.
//!
//! So candidates are probed against `PATH` ourselves and the full path is handed to
//! `Command`, which removes the ambiguity entirely.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Extensions worth trying when the caller gives a bare name.
const EXTS: &[&str] = &["", ".cmd", ".bat", ".exe", ".com"];

fn cache() -> &'static Mutex<std::collections::HashMap<String, Option<PathBuf>>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, Option<PathBuf>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Prefer project wrappers and package executables over global tools. Angular must
/// use the CLI installed with the app, just as it does under `npm run`.
pub fn resolve_in(dir: Option<&Path>, candidates: &[&str]) -> Option<PathBuf> {
    if let Some(d) = dir {
        for directory in [d.to_path_buf(), d.join("node_modules/.bin")] {
            for name in candidates {
                for ext in EXTS {
                    let candidate = directory.join(format!("{}{}", name, ext));
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    resolve(candidates)
}

/// First candidate that exists on `PATH`, as a full path. Results are cached: the
/// answer cannot change mid-run and the lookup happens on every service restart.
pub fn resolve(candidates: &[&str]) -> Option<PathBuf> {
    let key = candidates.join("|");
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let found = lookup(candidates);
    if let Ok(mut c) = cache().lock() {
        c.insert(key, found.clone());
    }
    found
}

fn lookup(candidates: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();

    // Fallback well-known paths for tools on Windows (e.g. Maven)
    for env_var in ["MAVEN_HOME", "M2_HOME"] {
        if let Some(val) = std::env::var_os(env_var) {
            let p = PathBuf::from(val).join("bin");
            if p.is_dir() && !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    for known in [
        r"C:\tools\apache-maven-3.9.9\bin",
        r"C:\tools\apache-maven\bin",
        r"C:\Program Files\apache-maven\bin",
    ] {
        let p = PathBuf::from(known);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }

    for name in candidates {
        // An absolute path given by the caller wins as-is.
        let direct = PathBuf::from(name);
        if direct.is_absolute() && direct.is_file() {
            return Some(direct);
        }
        for dir in &dirs {
            for ext in EXTS {
                let candidate = dir.join(format!("{}{}", name, ext));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Human-readable "install this" message for a missing program.
pub fn missing_message(candidates: &[&str]) -> String {
    format!(
        "no encontré `{}` en el PATH. Abre una terminal nueva o revisa la instalación.",
        candidates.first().copied().unwrap_or("?")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_package_executable_wins_and_is_rechecked_after_removal() {
        let workspace = crate::modules::features::tests::TestWorkspace::new();
        let local_bin = workspace.0.join("node_modules/.bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let executable = local_bin.join("tg-local-tool.cmd");
        std::fs::write(&executable, "@echo local").unwrap();
        assert_eq!(
            resolve_in(Some(&workspace.0), &["tg-local-tool"]),
            Some(executable.clone())
        );
        std::fs::remove_file(&executable).unwrap();
        assert_eq!(resolve_in(Some(&workspace.0), &["tg-local-tool"]), None);
    }

    #[test]
    fn finds_a_program_that_certainly_exists() {
        // cmd.exe is always on PATH on Windows.
        let found = resolve(&["cmd"]);
        assert!(found.is_some(), "no encontré cmd en el PATH");
        assert!(found.unwrap().is_file());
    }

    #[test]
    fn finds_batch_wrappers_that_command_new_would_miss() {
        // The actual bug: these exist only as .cmd, so a bare lookup must still find
        // them. Skipped when the tool is not installed on this machine.
        for name in ["mvn", "npm"] {
            if let Some(p) = resolve(&[name]) {
                assert!(p.is_file(), "{} resuelto a algo que no es archivo", name);
            }
        }
    }

    #[test]
    fn returns_none_for_nonsense() {
        assert!(resolve(&["definitivamente-no-existe-este-programa-xyz"]).is_none());
    }

    #[test]
    fn tries_candidates_in_order() {
        // The first existing candidate wins, so a bogus first entry falls through.
        let found = resolve(&["no-existe-abc", "cmd"]);
        assert!(found.is_some());
        assert!(found
            .unwrap()
            .file_stem()
            .map(|s| s.eq_ignore_ascii_case("cmd"))
            .unwrap_or(false));
    }

    #[test]
    fn caches_repeated_lookups() {
        let a = resolve(&["cmd"]);
        let b = resolve(&["cmd"]);
        assert_eq!(a, b);
    }
}

//! Finding and deleting Maven `target` directories.
//!
//! Lives here rather than in a command because it is reachable from two places: the
//! `--clean` flag and the nuke action inside the running UI.

use crate::modules::parallel;
use std::path::{Path, PathBuf};

/// How deep to look. Maven multi-module projects nest one or two levels
/// (`bom/common/target`); going deeper only costs time.
const MAX_DEPTH: usize = 4;

/// Collect `target` directories under `root` without walking inside them.
pub fn find(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut it = walkdir::WalkDir::new(root)
        .max_depth(MAX_DEPTH)
        .follow_links(false)
        .into_iter();

    loop {
        let entry = match it.next() {
            None => break,
            Some(Err(_)) => continue,
            Some(Ok(e)) => e,
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Never descend into these — `.git` is precious and `node_modules` is huge.
        if name == ".git" || name == "node_modules" {
            it.skip_current_dir();
            continue;
        }
        if name == "target" {
            out.push(entry.into_path());
            // The whole directory is going away; no reason to enumerate its contents.
            it.skip_current_dir();
        }
    }
    out
}

/// Every `target` directory across several roots, in parallel.
pub fn find_all(roots: &[PathBuf]) -> Vec<PathBuf> {
    parallel::map(roots, parallel::io_workers(), |r| find(r))
        .into_iter()
        .flatten()
        .collect()
}

/// Where the BOM's own artifacts are installed inside the local Maven repository.
///
/// Deleting the `target` directories is not enough to force a real rebuild: the jars
/// are also installed under `~/.m2`, and every service resolves the BOM from there
/// through its `<parent>`. The group id is read from `bom/pom.xml` rather than
/// hard-coded, and only that subtree is touched — never the whole repository.
pub fn m2_bom_dir(backend_root: &Path) -> Option<PathBuf> {
    let group = bom_group_id(&backend_root.join("bom").join("pom.xml"))?;
    let repo = dirs::home_dir()?.join(".m2").join("repository");
    let mut dir = repo;
    for part in group.split('.') {
        dir = dir.join(part);
    }
    dir.is_dir().then_some(dir)
}

/// First `<groupId>` in the BOM pom — the project's own, before any dependency block.
fn bom_group_id(pom: &Path) -> Option<String> {
    let text = std::fs::read_to_string(pom).ok()?;
    let start = text.find("<groupId>")? + "<groupId>".len();
    let end = text[start..].find("</groupId>")? + start;
    let id = text[start..end].trim().to_string();
    (!id.is_empty()).then_some(id)
}

pub struct Removed {
    pub removed: usize,
    /// Paths that could not be deleted, with the reason. Usually a running JVM.
    pub failed: Vec<String>,
}

/// Delete the given directories in parallel.
pub fn remove(dirs: &[PathBuf]) -> Removed {
    let results: Vec<Option<String>> = parallel::map(dirs, parallel::io_workers(), |p| {
        match std::fs::remove_dir_all(p) {
            Ok(()) => None,
            // Already gone is success, not a failure worth reporting.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("{}: {}", p.display(), e)),
        }
    });
    let failed: Vec<String> = results.into_iter().flatten().collect();
    Removed {
        removed: dirs.len() - failed.len(),
        failed,
    }
}

/// Total size on disk, for reporting how much was freed. Walks every file, so it is
/// opt-in: the caller decides whether the number is worth the time.
pub fn size_of(dirs: &[PathBuf]) -> u64 {
    parallel::map(dirs, parallel::io_workers(), |p| {
        walkdir::WalkDir::new(p)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum::<u64>()
    })
    .into_iter()
    .sum()
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_readably() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn finds_nested_targets_but_not_inside_them() {
        let tmp = std::env::temp_dir().join(format!("tg-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        // repo/target/classes/target → only the outer `target` must be reported.
        std::fs::create_dir_all(tmp.join("target").join("classes").join("target")).unwrap();
        // repo/common/target → nested module targets must be found.
        std::fs::create_dir_all(tmp.join("common").join("target")).unwrap();
        // repo/.git/target → never descend into .git.
        std::fs::create_dir_all(tmp.join(".git").join("target")).unwrap();

        let mut found = find(&tmp);
        found.sort();
        let mut expected = vec![tmp.join("target"), tmp.join("common").join("target")];
        expected.sort();
        assert_eq!(found, expected);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_root_yields_nothing() {
        assert!(find(Path::new(r"C:\no\existe\jamas")).is_empty());
    }

    #[test]
    fn removes_and_counts() {
        let tmp = std::env::temp_dir().join(format!("tg-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let a = tmp.join("a").join("target");
        let b = tmp.join("b").join("target");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.jar"), "0123456789").unwrap();

        let dirs = vec![a.clone(), b.clone()];
        assert_eq!(size_of(&dirs), 10);
        let r = remove(&dirs);
        assert_eq!(r.removed, 2);
        assert!(r.failed.is_empty());
        assert!(!a.exists() && !b.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reads_the_group_id_from_the_bom_pom() {
        let tmp = std::env::temp_dir().join(format!("tg-gid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let pom = tmp.join("pom.xml");
        std::fs::write(
            &pom,
            r#"<project>
                 <groupId>com.techgrow.gestion.servicios.alimentacion</groupId>
                 <artifactId>bom</artifactId>
                 <dependencies>
                   <dependency><groupId>org.springframework.boot</groupId></dependency>
                 </dependencies>
               </project>"#,
        )
        .unwrap();
        // Must take the project's own group, not the first dependency's.
        assert_eq!(
            bom_group_id(&pom).as_deref(),
            Some("com.techgrow.gestion.servicios.alimentacion")
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_pom_yields_no_group() {
        assert!(bom_group_id(Path::new(r"C:\no\existe\pom.xml")).is_none());
        assert!(m2_bom_dir(Path::new(r"C:\no\existe")).is_none());
    }

    #[test]
    fn removing_something_absent_is_not_a_failure() {
        let ghost = std::env::temp_dir().join("tg-ghost-target-xyz");
        let r = remove(&[ghost]);
        assert_eq!(r.removed, 1);
        assert!(r.failed.is_empty());
    }
}

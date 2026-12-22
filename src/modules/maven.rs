//! Shared Maven policy: always evaluate the lifecycle; never guess freshness from jars.
use crate::modules::{exe, services};
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXECUTABLES: &[&str] = &["mvnw.cmd", "mvnw.bat", "mvnw", "mvn.cmd", "mvn.bat", "mvn"];
pub const RUN_ARGUMENTS: &[&str] = &["spring-boot:run", "-Dmaven.test.skip=true", "-q"];
/// Validation builds also compile tests, but never execute them or start services.
pub const CLEAN_BUILD_ARGUMENTS: &[&str] = &[
    "clean",
    "install",
    "-T",
    "1C",
    "-U",
    "-DskipTests=true",
    "-Dmaven.test.skip=false",
    "-Dmaven.main.skip=false",
    "-Dmaven.clean.skip=false",
    "-Dmaven.build.cache.enabled=false",
];

pub fn bom_directory(backend_root: &Path) -> PathBuf {
    services::project_root()
        .unwrap_or_else(|| backend_root.to_path_buf())
        .join("bom")
}

pub fn install_arguments(clean: bool) -> Vec<&'static str> {
    let mut arguments = Vec::new();
    if clean {
        arguments.push("clean");
    }
    arguments.extend(["install", "-T", "1C", "-Dmaven.test.skip=true", "-q"]);
    arguments
}

pub fn install_command(directory: &Path, clean: bool) -> Result<Command> {
    let executable = exe::resolve_in(Some(directory), EXECUTABLES)
        .ok_or_else(|| anyhow!(exe::missing_message(EXECUTABLES)))?;
    let mut command = Command::new(executable);
    command
        .args(install_arguments(clean))
        .current_dir(directory)
        .env("JAVA_TOOL_OPTIONS", "-Xmx1024m -Xms256m");
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn development_builds_keep_the_main_lifecycle_and_dependency_resolution() {
        assert_eq!(RUN_ARGUMENTS[0], "spring-boot:run");
        assert!(RUN_ARGUMENTS.contains(&"-Dmaven.test.skip=true"));
        for arguments in [RUN_ARGUMENTS.to_vec(), install_arguments(false)] {
            assert!(!arguments.contains(&"-o"));
            assert!(!arguments.contains(&"-nsu"));
            assert!(!arguments.contains(&"-Dmaven.main.skip=true"));
            assert!(!arguments.contains(&"-Dmaven.compiler.useIncrementalCompilation=false"));
        }
        assert_eq!(install_arguments(true)[0], "clean");
        assert!(install_arguments(false)
            .windows(2)
            .any(|pair| pair == ["-T", "1C"]));
    }
}

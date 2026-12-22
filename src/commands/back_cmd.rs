use crate::context::AppContext;
use crate::ui::print;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

fn backend_directory(configured_root: &Path) -> Result<PathBuf> {
    if !configured_root.is_dir() {
        bail!(
            "la carpeta de backend no existe: {}\n  Revisa `backend_root` con `tg config`.",
            configured_root.display()
        );
    }
    if configured_root.is_absolute() {
        Ok(configured_root.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(configured_root))
    }
}

pub fn run(ctx: &AppContext, print_path: bool) -> Result<()> {
    let backend_root = backend_directory(&ctx.config()?.backend_root)?;
    if print_path {
        println!("{}", backend_root.display());
    } else if ctx.dry_run {
        print::dry_run(format!("cambiaría a {}", backend_root.display()));
    } else {
        bail!(
            "activa la integración en PowerShell y repite `tg back`:\n  \
             tg shell-init | Out-String | Invoke-Expression\n  \
             Añade esa línea a tu $PROFILE para conservarla."
        );
    }
    Ok(())
}

pub fn shell_init() -> Result<()> {
    let executable = std::env::current_exe()?;
    let executable_literal = executable.to_string_lossy().replace('\'', "''");
    print!(
        "{}",
        include_str!("../../assets/tg.ps1").replace("__TG_EXECUTABLE__", &executable_literal)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_directory_accepts_existing_roots_and_rejects_missing_paths() {
        let current_directory = std::env::current_dir().unwrap();
        assert_eq!(
            backend_directory(&current_directory).unwrap(),
            current_directory
        );
        assert_eq!(
            backend_directory(Path::new(".")).unwrap(),
            current_directory.join(".")
        );
        assert!(backend_directory(&current_directory.join("Cargo.toml")).is_err());
        assert!(backend_directory(&current_directory.join("missing-backend-directory")).is_err());
    }
}

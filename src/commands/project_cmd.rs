use crate::cli::ProjectCommand;
use crate::commands::config_cmd::edit_config;
use crate::config::{Config, DatabaseConfig, ProjectProfile};
use crate::modules::project_config::{self, registered_profile, same_manifest};
use crate::ui::print;
use anyhow::{ensure, Context, Result};
use std::path::Path;

pub fn run(action: Option<&ProjectCommand>, dry_run: bool, assume_yes: bool) -> Result<()> {
    if let Some(ProjectCommand::Init { directory }) = action {
        let directory = std::path::absolute(directory)?;
        let manifest = directory.join("tg.toml");
        ensure!(
            !manifest.exists(),
            "{} ya existe; actívalo con `tg project use <carpeta>`",
            manifest.display()
        );
        ensure!(
            directory.is_dir(),
            "no existe la carpeta {}",
            directory.display()
        );
        let context = crate::context::AppContext::new(dry_run, assume_yes);
        return super::config_cmd::check_and_offer_tg_toml(&context, &directory);
    }
    let config = Config::load()?;
    let cwd = std::env::current_dir()?;
    if let Some(ProjectCommand::Use { project, alias }) = action {
        let manifest = project_config::resolve_manifest(&config, project, &cwd)?;
        let (previous_name, profile) = profile_for(&config, &manifest)?;
        let name = alias.as_deref().map(str::trim).unwrap_or(&previous_name);
        ensure!(
            !name.is_empty() && !name.contains(['/', '\\', '\n', '\r']),
            "indica un alias válido para el proyecto"
        );
        ensure!(
            config.projects.iter().all(|(key, existing)| {
                !key.eq_ignore_ascii_case(name) || same_manifest(&existing.manifest, &manifest)
            }),
            "el alias {name} ya está registrado; elige otro con --as"
        );
        if dry_run {
            print::dry_run(format!("Activaría {name} · {}", manifest.display()));
        } else {
            save_profile(&Config::default_path()?, name, &profile, true)?;
            print::success(format!("Proyecto activo · {name}"));
        }
        return Ok(());
    }

    let projects = project_config::known_projects(&config, &cwd);
    let current = config
        .active_project
        .clone()
        .or_else(|| project_config::discover(&cwd))
        .or_else(|| project_config::discover(&config.backend_root));
    print::section("Proyectos");
    for project in projects {
        let active = current
            .as_deref()
            .is_some_and(|path| same_manifest(path, &project.manifest));
        let state = if active { "activo · " } else { "" };
        print::info(format!(
            "{state}{} · {}",
            project.name,
            project.manifest.display()
        ));
    }
    print::info("Cambia de proyecto con `tg project use <nombre o carpeta>`.");
    Ok(())
}

pub fn profile_for(config: &Config, manifest: &Path) -> Result<(String, ProjectProfile)> {
    if let Some((name, profile)) = registered_profile(config, manifest) {
        return Ok((name.to_owned(), profile.clone()));
    }
    let project = project_config::load(manifest)?;
    let name = project_config::project_name(manifest, &project);
    Ok((
        name,
        ProjectProfile {
            manifest: manifest.to_path_buf(),
            database: None,
        },
    ))
}

pub fn save_profile(
    path: &Path,
    name: &str,
    profile: &ProjectProfile,
    activate: bool,
) -> Result<()> {
    edit_config(path, |document| {
        let projects = document
            .entry("projects")
            .or_insert(toml_edit::table())
            .as_table_like_mut()
            .context("[projects] debe ser una tabla TOML")?;
        let mut registered_name = None;
        for (existing_name, entry) in projects.iter() {
            let same_project = entry
                .as_table_like()
                .and_then(|table| table.get("manifest"))
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|manifest| same_manifest(Path::new(manifest), &profile.manifest));
            if same_project {
                registered_name = Some(existing_name.to_owned());
            }
        }
        let registered_name = registered_name.as_deref();
        let alias = if activate {
            name
        } else {
            registered_name.unwrap_or(name)
        };
        ensure!(projects.iter().all(|(key, _)| !key.eq_ignore_ascii_case(alias) || registered_name == Some(key)),
            "el alias {alias} ya está registrado; elige otro con `tg project use <carpeta> --as <alias>`");
        let saved = if activate {
            registered_name.and_then(|key| projects.get(key)).cloned()
        } else {
            None
        };
        let updated = match saved {
            Some(saved) => saved,
            None => toml_edit::Item::Table(toml_edit::ser::to_document(profile)?.into_table()),
        };
        if let Some(previous) = registered_name.filter(|previous| *previous != alias) {
            projects.remove(previous);
        }
        projects.insert(alias, updated);
        if activate {
            document.insert(
                "active_project",
                toml_edit::value(
                    profile
                        .manifest
                        .to_str()
                        .context("ruta de proyecto inválida")?,
                ),
            );
        }
        Ok(())
    })
}

pub fn legacy_database(config: &Config, manifest: Option<&Path>) -> bool {
    manifest.is_none_or(|manifest| {
        project_config::load(manifest)
            .ok()
            .and_then(|project| project.name)
            .is_some_and(|name| name.eq_ignore_ascii_case("gastro"))
            && project_config::discover(&config.backend_root)
                .is_some_and(|default| same_manifest(&default, manifest))
    })
}

pub fn tenant_database(config: &Config, manifest: Option<&Path>) -> Result<(DatabaseConfig, bool)> {
    if let Some(database) = manifest
        .and_then(|manifest| registered_profile(config, manifest))
        .and_then(|(_, profile)| profile.database.as_ref())
    {
        return Ok((database.clone(), false));
    }
    ensure!(
        legacy_database(config, manifest),
        "configura la base de este proyecto con `tg config tenant`"
    );
    Ok((config.database.clone(), true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn switching_projects_preserves_each_database_and_seed() {
        let workspace = tempfile::tempdir().unwrap();
        let configuration = workspace.path().join("config.toml");
        let gastro = workspace.path().join("gastro.toml");
        let empresas = workspace.path().join("empresas.toml");
        fs::write(&gastro, "name = 'gastro'").unwrap();
        fs::write(&empresas, "name = 'empresas'").unwrap();
        let gastro_database = DatabaseConfig {
            backup_database: "gastro_local".into(),
            seed_file: Some("gastro.tar".into()),
            ..Default::default()
        };
        let empresas_database = DatabaseConfig {
            backup_database: "empresas_local".into(),
            seed_file: None,
            ..Default::default()
        };
        let gastro_profile = ProjectProfile {
            manifest: gastro.clone(),
            database: Some(gastro_database.clone()),
        };
        let empresas_profile = ProjectProfile {
            manifest: empresas.clone(),
            database: Some(empresas_database.clone()),
        };
        save_profile(&configuration, "gastro", &gastro_profile, true).unwrap();
        save_profile(&configuration, "empresas", &empresas_profile, false).unwrap();
        let saved: Config = toml::from_str(&fs::read_to_string(&configuration).unwrap()).unwrap();
        assert_eq!(saved.active_project.as_deref(), Some(gastro.as_path()));
        assert_eq!(
            tenant_database(&saved, Some(&empresas)).unwrap().0,
            empresas_database
        );
        save_profile(&configuration, "gestion", &empresas_profile, true).unwrap();
        let saved: Config = toml::from_str(&fs::read_to_string(&configuration).unwrap()).unwrap();
        assert_eq!(saved.active_project.as_deref(), Some(empresas.as_path()));
        assert_eq!(
            tenant_database(&saved, Some(&gastro)).unwrap().0,
            gastro_database
        );
        assert_eq!(
            tenant_database(&saved, Some(&empresas)).unwrap().0,
            empresas_database
        );
        assert!(!saved.projects.contains_key("empresas"));
        assert!(
            tenant_database(&saved, Some(&workspace.path().join("unregistered.toml"))).is_err()
        );
    }
}

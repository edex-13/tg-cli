//! Rebuild a tenant database in Docker and optionally import its backup.

use crate::cli::UpArgs;
use crate::config::DatabaseConfig;
use crate::ui::print;
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use tempfile::NamedTempFile;
use ureq::http::Uri;

const DEFAULT_ARCHIVE: &str = "dump-parmessano-202612030932-hoy-v7.tar";
pub const GASTRO_MASTER_DATABASE: &str = "techgrow_gastro_db";
pub const MIGRATION_DOMAIN: &str = "tg-seed.local";

pub struct TenantMigration {
    pub jdbc_url: String,
    pub admin_username: String,
    pub admin_password: String,
}

#[derive(Deserialize)]
struct TenantAccount {
    id: i64,
    username: String,
    password: String,
}

enum SeedSource {
    File(PathBuf),
    Download(Uri),
}

struct ArchiveEntries {
    restore_list: String,
    tables: Vec<String>,
}

pub struct DatabasePlan {
    config: DatabaseConfig,
    source: Option<SeedSource>,
    storage: PathBuf,
    target_database: String,
}

impl DatabasePlan {
    pub fn prepare(
        backend_root: &Path,
        manifest: Option<&Path>,
        config: &DatabaseConfig,
        args: &UpArgs,
        load_seed: bool,
        legacy: bool,
    ) -> Result<Self> {
        let mut storage = storage_dir()?;
        if !legacy {
            storage = storage.join(crate::modules::project_config::storage_key(
                manifest.unwrap_or(backend_root),
            ));
        }
        Self::with_storage(backend_root, config, args, load_seed, legacy, storage)
    }

    fn with_storage(
        backend_root: &Path,
        config: &DatabaseConfig,
        args: &UpArgs,
        load_seed: bool,
        legacy: bool,
        storage: PathBuf,
    ) -> Result<Self> {
        let source = if !load_seed {
            None
        } else if let Some(archive) = &args.backup {
            Some(SeedSource::File(archive.clone()))
        } else if let Some(url) = args.backup_url.as_deref() {
            let uri: Uri = url.parse().context("URL de backup inválida")?;
            ensure!(
                matches!(uri.scheme_str(), Some("http" | "https"))
                    && uri
                        .authority()
                        .is_some_and(|authority| !authority.as_str().contains('@')),
                "usa una URL HTTP o HTTPS para el backup"
            );
            Some(SeedSource::Download(uri))
        } else if let Some(archive) = &config.seed_file {
            let path = if archive.is_relative() {
                backend_root.join(archive)
            } else {
                archive.clone()
            };
            Some(SeedSource::File(path))
        } else if legacy {
            Some(SeedSource::File(fallback_archive(backend_root, &storage)))
        } else {
            let cached = storage.join("tenant-seed.tar");
            ensure!(cached.is_file(), "configura el backup de este proyecto con `tg config tenant` o indica `--backup`/`--backup-url`");
            Some(SeedSource::File(cached))
        };
        if let Some(SeedSource::File(archive)) = &source {
            validate_seed_file(archive)?;
        }

        let mut config = config.clone();
        if legacy && config.master_database.is_none() {
            config.master_database = Some(GASTRO_MASTER_DATABASE.into());
        }
        if let Some(container) = &args.backup_container {
            config.container.clone_from(container);
        }
        validate_container(&config.container)?;
        ensure!(
            !config.username.trim().is_empty(),
            "configura [database].username"
        );
        ensure!(
            config.port > 0,
            "configura un puerto PostgreSQL válido en [database].port"
        );

        let target_database = parse_tenant_database(
            args.backup_database
                .as_deref()
                .unwrap_or(config.tenant_database()),
        )
        .map_err(anyhow::Error::msg)?;
        if let Some(master_database) = &config.master_database {
            validate_database_name(master_database)?;
            ensure!(
                !master_database.eq_ignore_ascii_case(&target_database),
                "la base de destino debe ser distinta de la base maestra"
            );
        }
        Ok(Self {
            config,
            source,
            storage,
            target_database,
        })
    }

    pub fn source_description(&self) -> Option<String> {
        match &self.source {
            Some(SeedSource::File(path)) => Some(path.display().to_string()),
            Some(SeedSource::Download(_)) => Some(format!(
                "Descarga HTTP(S) · {}",
                self.cached_archive().display()
            )),
            None => None,
        }
    }

    pub fn destination(&self) -> String {
        format!("{}/{}", self.config.container, self.target_database)
    }

    pub fn master_destination(&self) -> Option<String> {
        self.config
            .master_database
            .as_ref()
            .map(|name| format!("{}/{name}", self.config.container))
    }

    pub fn migrate_master(
        &self,
        migrate: impl FnOnce(&str, &str, &str) -> Result<()>,
    ) -> Result<()> {
        let master = self
            .config
            .master_database
            .as_deref()
            .context("configura la base maestra con `tg config tenant`")?;
        ensure!(
            !matches!(
                master.to_ascii_lowercase().as_str(),
                "postgres" | "template0" | "template1"
            ),
            "indica una base maestra del proyecto distinta de las bases del sistema"
        );
        ensure_local_docker()?;
        let address = self.jdbc_address()?;
        let _lock = self.lock_database(master)?;
        if !self.database_exists(master)? {
            self.run_admin(
                &format!(
                    "CREATE DATABASE {} TEMPLATE template0",
                    quote_identifier(master)
                ),
                "crear la base maestra",
            )?;
        }
        let jdbc_url = format!("jdbc:postgresql://{address}/{master}");
        migrate(&jdbc_url, &self.config.username, &self.config.password)
    }

    pub fn rebuild(&self, migrate: impl FnOnce(TenantMigration) -> Result<()>) -> Result<()> {
        ensure_local_docker()?;
        let jdbc_address = self.jdbc_address()?;
        let _lock = self.lock_database(&self.target_database)?;
        let download = match &self.source {
            Some(SeedSource::Download(uri)) => Some(download_archive(uri, &self.storage)?),
            _ => None,
        };
        let source_file = match &self.source {
            Some(SeedSource::Download(_)) => Some(self.cached_archive()),
            Some(SeedSource::File(path)) => Some(path.clone()),
            None => None,
        };
        let archive_path = download
            .as_ref()
            .map(|file| file.path().to_path_buf())
            .or_else(|| source_file.clone());
        let archive_entries = archive_path
            .as_deref()
            .map(|path| self.archive_entries(path))
            .transpose()?;
        let account = self.tenant_account()?;

        let timestamp = Utc::now().timestamp_nanos_opt().context("fecha inválida")?;
        let generation = format!("{}_{timestamp}", std::process::id());
        let staging = format!("tg_seed_new_{generation}");
        let retired = format!("tg_seed_old_{generation}");
        let previous = self.remove_target_name(&retired)?;
        let rebuild = (|| {
            self.run_admin(
                &format!(
                    "CREATE DATABASE {} OWNER {} TEMPLATE template0",
                    quote_identifier(&staging),
                    quote_identifier(&account.username)
                ),
                "crear la nueva base del tenant",
            )?;
            print::info("Ejecutando las migraciones del tenant sobre la base nueva…");
            self.migrate_with_registry(&staging, &jdbc_address, &account, migrate)?;
            let imported = if let (Some(path), Some(entries)) =
                (archive_path.as_deref(), archive_entries.as_ref())
            {
                print::info(format!(
                    "Cargando el backup · {} tablas…",
                    entries.tables.len()
                ));
                self.import_archive(&staging, path, entries)?;
                format!("{} tablas del backup cargadas", entries.tables.len())
            } else {
                "sin datos importados".into()
            };
            if let (Some(download), Some(source_file)) = (download, source_file) {
                download
                    .persist(&source_file)
                    .context("no se pudo guardar el seed descargado")?;
                print::info(format!("Backup descargado en {}", source_file.display()));
            }
            self.activate_database(&staging, true)?;
            Ok(imported)
        })();
        let imported = match rebuild {
            Ok(imported) => imported,
            Err(error) => {
                if let Some(allowed_connections) = previous {
                    self.activate_database(&retired, allowed_connections)
                        .with_context(|| {
                            format!("{error:#}. La base anterior sigue disponible como {retired}")
                        })?;
                }
                if let Err(cleanup_error) = self.drop_database(&staging) {
                    print::warn(format!(
                        "No se pudo limpiar la base temporal {staging}: {cleanup_error}"
                    ));
                }
                return Err(error);
            }
        };
        if previous.is_some() {
            self.drop_database(&retired).with_context(|| {
                format!(
                    "{} ya está recreada, pero falta eliminar la base anterior {retired}",
                    self.destination()
                )
            })?;
        }
        print::success(format!(
            "Base recreada y migrada · {} · {imported}",
            self.destination()
        ));
        Ok(())
    }

    pub fn migrate(&self, migrate: impl FnOnce(TenantMigration) -> Result<()>) -> Result<()> {
        ensure_local_docker()?;
        let address = self.jdbc_address()?;
        let _lock = self.lock_database(&self.target_database)?;
        let account = self.tenant_account()?;
        self.migrate_with_registry(&self.target_database, &address, &account, migrate)
    }

    fn migrate_with_registry(
        &self,
        database: &str,
        address: &str,
        account: &TenantAccount,
        migrate: impl FnOnce(TenantMigration) -> Result<()>,
    ) -> Result<()> {
        validate_migration_user(&self.config.username)?;
        validate_migration_user(&account.username)?;
        let jdbc_url = format!("jdbc:postgresql://{address}/{database}");
        self.prepare_registry(database, &jdbc_url, account)?;
        let migration = migrate(TenantMigration {
            jdbc_url,
            admin_username: self.config.username.clone(),
            admin_password: self.config.password.clone(),
        });
        let cleanup = self.query(
            database,
            "DROP SCHEMA tg_seed_registry CASCADE",
            "retirar el registro temporal",
        );
        migration?;
        cleanup?;
        Ok(())
    }

    fn cached_archive(&self) -> PathBuf {
        self.storage.join("tenant-seed.tar")
    }

    fn archive_entries(&self, archive: &Path) -> Result<ArchiveEntries> {
        let output = Command::new("docker")
            .args([
                "exec",
                "--interactive",
                &self.config.container,
                "pg_restore",
                "--format=tar",
                "--list",
            ])
            .stdin(File::open(archive)?)
            .output()?;
        parse_archive_entries(&String::from_utf8(check_output(
            output,
            "leer el índice del backup",
        )?)?)
    }

    fn import_archive(
        &self,
        staging: &str,
        archive: &Path,
        entries: &ArchiveEntries,
    ) -> Result<()> {
        let entries = self.retain_existing_objects(staging, entries)?;
        self.clear_archive_tables(staging, &entries.tables)?;
        let temporary_columns = self.add_missing_dump_columns(staging, archive, &entries.tables)?;
        let remote_list = Command::new("docker")
            .args([
                "exec",
                &self.config.container,
                "mktemp",
                "/tmp/tg-restore.XXXXXXXX",
            ])
            .output()?;
        let remote_list =
            String::from_utf8(check_output(remote_list, "preparar el índice temporal")?)?;
        let remote_list = remote_list.trim();
        let result = (|| {
            let mut list = NamedTempFile::new()?;
            list.write_all(entries.restore_list.as_bytes())?;
            list.flush()?;
            let output = Command::new("docker")
                .arg("cp")
                .arg(list.path())
                .arg(format!("{}:{remote_list}", self.config.container))
                .output()?;
            check_output(output, "copiar el índice del backup")?;
            let mut command = self.postgres_command("pg_restore", staging);
            let output = command
                .args([
                    "--format=tar",
                    "--data-only",
                    "--no-owner",
                    "--no-privileges",
                    "--single-transaction",
                    "--disable-triggers",
                    "--use-list",
                    remote_list,
                ])
                .stdin(File::open(archive)?)
                .output()?;
            check_output(output, "cargar los datos del backup")?;
            self.map_legacy_backup_columns(staging, &temporary_columns)?;
            self.drop_temporary_columns(staging, &temporary_columns)?;
            Ok(())
        })();
        let _ = Command::new("docker")
            .args([
                "exec",
                &self.config.container,
                "rm",
                "-f",
                "--",
                remote_list,
            ])
            .output();
        result
    }

    fn retain_existing_objects(
        &self,
        staging: &str,
        entries: &ArchiveEntries,
    ) -> Result<ArchiveEntries> {
        let mut retained = ArchiveEntries {
            restore_list: String::new(),
            tables: Vec::new(),
        };
        for line in entries.restore_list.lines() {
            let Some((_, description)) = line.split_once(';') else {
                continue;
            };
            let mut fields = description.trim_start().splitn(3, ' ');
            let Some(entry) = fields.nth(2) else {
                continue;
            };
            let qualified = if let Some(table) = entry.strip_prefix("TABLE DATA ") {
                Some(parse_restore_object(table)?)
            } else if let Some(sequence) = entry.strip_prefix("SEQUENCE SET ") {
                Some(parse_restore_object(sequence)?)
            } else if let Some(view) = entry.strip_prefix("MATERIALIZED VIEW DATA ") {
                Some(parse_restore_object(view)?)
            } else {
                None
            };
            if let Some((schema, name)) = qualified {
                if !self.relation_exists(staging, &schema, &name)? {
                    continue;
                }
                if entry.starts_with("TABLE DATA ") {
                    retained.tables.push(format!(
                        "{}.{}",
                        quote_identifier(&schema),
                        quote_identifier(&name)
                    ));
                }
            }
            retained.restore_list.push_str(line);
            retained.restore_list.push('\n');
        }
        ensure!(
            !retained.tables.is_empty(),
            "el esquema nuevo no tiene ninguna tabla del backup"
        );
        Ok(retained)
    }

    fn add_missing_dump_columns(
        &self,
        staging: &str,
        archive: &Path,
        tables: &[String],
    ) -> Result<Vec<(String, String, String)>> {
        let present: HashSet<String> = tables.iter().cloned().collect();
        let dump_columns = self.dump_copy_columns(archive)?;
        let mut temporary_columns = Vec::new();
        for (schema, table, columns) in dump_columns {
            let quoted = format!("{}.{}", quote_identifier(&schema), quote_identifier(&table));
            if !present.contains(&quoted) {
                continue;
            }
            let existing = self.table_columns(staging, &schema, &table)?;
            for column in columns {
                if existing.contains(&column) {
                    continue;
                }
                let (target_schema, target_table) = self.alter_target(staging, &schema, &table)?;
                if temporary_columns
                    .iter()
                    .any(|(known_schema, known_table, known_column)| {
                        known_schema == &target_schema
                            && known_table == &target_table
                            && known_column == &column
                    })
                {
                    continue;
                }
                print::info(format!(
                    "Columna del backup que el esquema nuevo ya no tiene: {target_table}.{column}"
                ));
                self.query(
                    staging,
                    &format!(
                        "ALTER TABLE {}.{} ADD COLUMN {} text",
                        quote_identifier(&target_schema),
                        quote_identifier(&target_table),
                        quote_identifier(&column)
                    ),
                    "agregar columna temporal del backup",
                )?;
                temporary_columns.push((target_schema, target_table, column));
            }
        }
        Ok(temporary_columns)
    }

    fn dump_copy_columns(&self, archive: &Path) -> Result<Vec<(String, String, Vec<String>)>> {
        let mut child = Command::new("docker")
            .args([
                "exec",
                "--interactive",
                &self.config.container,
                "pg_restore",
                "--format=tar",
                "--data-only",
                "--file",
                "-",
            ])
            .stdin(File::open(archive)?)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("no se pudo leer las columnas del backup")?;
        let mut dump_columns = Vec::new();
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if let Some(header) = parse_copy_header(&line) {
                dump_columns.push(header);
            }
        }
        let status = child.wait()?;
        ensure!(status.success(), "no se pudo leer las columnas del backup");
        Ok(dump_columns)
    }

    fn map_legacy_backup_columns(
        &self,
        staging: &str,
        temporary_columns: &[(String, String, String)],
    ) -> Result<()> {
        let has_column = |table: &str, column: &str| {
            temporary_columns
                .iter()
                .any(|(_, known_table, known_column)| {
                    known_table == table && known_column == column
                })
        };
        if temporary_columns.is_empty() {
            return Ok(());
        }
        let mut script = String::from("BEGIN;\nSET LOCAL session_replication_role = replica;\n");
        if has_column("item_menu", "impuesto_id") {
            script.push_str(
                "UPDATE item_menu m
                    SET impuesto_principal_id = p.id
                   FROM impuesto_proyeccion p
                  WHERE p.id = NULLIF(BTRIM(m.impuesto_id), '')::bigint
                    AND p.tipo IN ('IVA', 'INC')
                    AND m.impuesto_principal_id IS NULL;
                 UPDATE item_menu m
                    SET impuesto_secundario_id = p.id
                   FROM impuesto_proyeccion p
                  WHERE p.id = NULLIF(BTRIM(m.impuesto_id), '')::bigint
                    AND p.tipo IN ('ICUI', 'IBUA')
                    AND m.impuesto_secundario_id IS NULL;\n",
            );
        }
        if has_column("item_menu", "destacado") {
            script.push_str(
                "UPDATE item_menu_sucursal s
                    SET destacado = TRUE
                   FROM item_menu m
                  WHERE s.item_menu_id = m.id
                    AND LOWER(BTRIM(m.destacado)) IN ('t', 'true', '1')
                    AND s.destacado IS DISTINCT FROM TRUE;\n",
            );
        }
        if has_column("pedido_item", "impuesto_id_snapshot")
            && has_column("pedido_item", "impuesto_nombre_snapshot")
            && has_column("pedido_item", "impuesto_tipo_snapshot")
            && has_column("pedido_item", "impuesto_tarifa_snapshot")
        {
            script.push_str(
                "UPDATE pedido_item
                    SET impuesto_principal_id_snapshot = NULLIF(BTRIM(impuesto_id_snapshot), '')::bigint,
                        impuesto_principal_nombre_snapshot = impuesto_nombre_snapshot,
                        impuesto_principal_tipo_snapshot = impuesto_tipo_snapshot,
                        impuesto_principal_tarifa_snapshot = COALESCE(NULLIF(BTRIM(impuesto_tarifa_snapshot), '')::numeric, 0)
                  WHERE impuesto_tipo_snapshot IN ('IVA', 'INC')
                    AND impuesto_principal_id_snapshot IS NULL;
                 UPDATE pedido_item
                    SET impuesto_secundario_id_snapshot = NULLIF(BTRIM(impuesto_id_snapshot), '')::bigint,
                        impuesto_secundario_nombre_snapshot = impuesto_nombre_snapshot,
                        impuesto_secundario_tipo_snapshot = impuesto_tipo_snapshot,
                        impuesto_secundario_tarifa_snapshot = COALESCE(NULLIF(BTRIM(impuesto_tarifa_snapshot), '')::numeric, 0)
                  WHERE impuesto_tipo_snapshot IN ('ICUI', 'IBUA')
                    AND impuesto_secundario_id_snapshot IS NULL;\n",
            );
        }
        script.push_str("COMMIT;\n");
        let mut statements = tempfile::tempfile()?;
        statements.write_all(script.as_bytes())?;
        statements.rewind()?;
        let output = self
            .psql_command(staging)
            .args(["--file", "-"])
            .stdin(statements)
            .output()?;
        check_output(output, "ajustar las columnas viejas del backup")?;
        Ok(())
    }

    fn drop_temporary_columns(
        &self,
        staging: &str,
        temporary_columns: &[(String, String, String)],
    ) -> Result<()> {
        for (schema, table, column) in temporary_columns {
            self.query(
                staging,
                &format!(
                    "ALTER TABLE {}.{} DROP COLUMN {}",
                    quote_identifier(schema),
                    quote_identifier(table),
                    quote_identifier(column)
                ),
                "quitar columna temporal del backup",
            )?;
        }
        Ok(())
    }

    fn relation_exists(&self, database: &str, schema: &str, name: &str) -> Result<bool> {
        Ok(self.query(
            database,
            &format!(
                "SELECT to_regclass(format('%I.%I', {}, {})) IS NOT NULL",
                quote_literal(schema),
                quote_literal(name)
            ),
            "buscar una tabla del backup",
        )? == "t")
    }

    fn table_columns(&self, database: &str, schema: &str, table: &str) -> Result<HashSet<String>> {
        let columns = self.query(
            database,
            &format!(
                "SELECT coalesce(string_agg(column_name, ','), '') FROM information_schema.columns
                  WHERE table_schema = {} AND table_name = {}",
                quote_literal(schema),
                quote_literal(table)
            ),
            "leer las columnas del esquema nuevo",
        )?;
        Ok(columns
            .split(',')
            .filter(|column| !column.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn alter_target(&self, database: &str, schema: &str, table: &str) -> Result<(String, String)> {
        let target = self.query(
            database,
            &format!(
                "SELECT n.nspname || '.' || c.relname
                   FROM pg_class c
                   JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE c.oid = COALESCE(
                        pg_partition_root(format('%I.%I', {schema}, {table})::regclass),
                        format('%I.%I', {schema}, {table})::regclass)",
                schema = quote_literal(schema),
                table = quote_literal(table)
            ),
            "resolver la tabla raíz de una partición",
        )?;
        let (target_schema, target_table) = target
            .split_once('.')
            .context("PostgreSQL devolvió una tabla raíz inválida")?;
        Ok((target_schema.to_owned(), target_table.to_owned()))
    }

    fn clear_archive_tables(&self, staging: &str, tables: &[String]) -> Result<()> {
        // TRUNCATE also requires referencing relations, which may be outside the archive.
        // The staging database is private until the complete restore succeeds.
        let mut statements = tempfile::tempfile()?;
        writeln!(
            statements,
            "BEGIN; SET LOCAL session_replication_role = replica;"
        )?;
        for table in tables {
            writeln!(statements, "DELETE FROM ONLY {table};")?;
        }
        writeln!(statements, "COMMIT;")?;
        statements.rewind()?;
        let output = self
            .psql_command(staging)
            .args(["--file", "-"])
            .stdin(statements)
            .output()?;
        check_output(output, "preparar las tablas incluidas en el backup")?;
        Ok(())
    }

    fn remove_target_name(&self, retired: &str) -> Result<Option<bool>> {
        let database = &self.target_database;
        let target = quote_identifier(database);
        let database = quote_literal(database);
        let allowed = self.query(
            "postgres",
            &format!("SELECT datallowconn FROM pg_database WHERE datname = {database}"),
            "consultar la base anterior",
        )?;
        let previous = match allowed.as_str() {
            "" => return Ok(None),
            "t" => true,
            "f" => false,
            _ => anyhow::bail!("PostgreSQL devolvió un estado de conexión inválido"),
        };
        let retired = quote_identifier(retired);
        // Keep the previous database under an internal name until migration and import succeed.
        self.run_admin(&format!("DO $reset$ BEGIN
            SET LOCAL lock_timeout = '10s';
            ALTER DATABASE {target} ALLOW_CONNECTIONS false;
            PERFORM pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = {database};
            ALTER DATABASE {target} RENAME TO {retired};
        END $reset$;"), "retirar la base anterior")?;
        Ok(Some(previous))
    }

    fn activate_database(&self, source: &str, allow_connections: bool) -> Result<()> {
        let source = quote_identifier(source);
        let target = quote_identifier(&self.target_database);
        self.run_admin(
            &format!(
                "BEGIN;
            ALTER DATABASE {source} RENAME TO {target};
            ALTER DATABASE {target} ALLOW_CONNECTIONS {allow_connections};
            COMMIT;"
            ),
            "activar la base del tenant",
        )
    }

    fn jdbc_address(&self) -> Result<String> {
        let output = Command::new("docker")
            .args([
                "port",
                &self.config.container,
                &format!("{}/tcp", self.config.port),
            ])
            .output()?;
        let binding = String::from_utf8(check_output(
            output,
            "encontrar el puerto publicado de PostgreSQL",
        )?)?;
        binding
            .lines()
            .filter_map(|line| line.trim().rsplit_once(':'))
            .find_map(|(host, port)| {
                let port = port.parse::<u16>().ok()?;
                let address = host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()?;
                let host = match address {
                    std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
                    std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
                    std::net::IpAddr::V4(ip) => ip.to_string(),
                    std::net::IpAddr::V6(ip) => format!("[{ip}]"),
                };
                Some(format!("{host}:{port}"))
            })
            .context("publica el puerto PostgreSQL del contenedor para ejecutar svc-tenant")
    }

    fn lock_database(&self, database: &str) -> Result<File> {
        let result = Command::new("docker")
            .args([
                "inspect",
                "--type",
                "container",
                "--format",
                "{{.Id}}",
                &self.config.container,
            ])
            .output()?;
        let id = String::from_utf8(check_output(
            result,
            "identificar el contenedor PostgreSQL",
        )?)?;
        let id = id.trim();
        ensure!(
            id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Docker devolvió un ID de contenedor inválido"
        );
        let locks = storage_dir()?.join("locks");
        fs::create_dir_all(&locks)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(locks.join(format!("{id}-{database}.lock")))?;
        lock.try_lock().with_context(|| {
            format!("ya hay otra migración o reinicio en curso para {database}")
        })?;
        Ok(lock)
    }

    fn database_exists(&self, database: &str) -> Result<bool> {
        let name = quote_literal(database);
        Ok(self.query(
            "postgres",
            &format!("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = {name})"),
            "buscar la base PostgreSQL",
        )? == "t")
    }

    fn tenant_account(&self) -> Result<TenantAccount> {
        let default_account = TenantAccount {
            id: 1,
            username: self.config.username.clone(),
            password: self.config.password.clone(),
        };
        let Some(master_database) = self.config.master_database.as_deref() else {
            return Ok(default_account);
        };
        if !self.database_exists(master_database)?
            || self.query(
                master_database,
                "SELECT to_regclass('public.tenant') IS NOT NULL",
                "buscar el registro de tenants",
            )? != "t"
        {
            return Ok(default_account);
        }
        let target = quote_literal(&self.target_database);
        let rows = self.query(
            master_database,
            &format!(
                "SELECT coalesce(json_agg(account), '[]') FROM (
            SELECT id, coalesce(username, '') AS username, coalesce(password, '') AS password
            FROM public.tenant WHERE estado = 'ACTIVO'
              AND regexp_replace(split_part(url, '?', 1), '^.*/', '') = {target}
        ) account"
            ),
            "consultar la cuenta del tenant",
        )?;
        let mut accounts: Vec<TenantAccount> = serde_json::from_str(&rows)
            .context("el registro de tenants devolvió una cuenta inválida")?;
        ensure!(
            accounts.len() <= 1,
            "hay varios tenants activos asociados a la base {}",
            self.target_database
        );
        let Some(mut account) = accounts.pop() else {
            return Ok(default_account);
        };
        if account.username.is_empty() || account.username == self.config.username {
            account.username = default_account.username;
            account.password = default_account.password;
        } else {
            ensure!(
                !account.password.is_empty(),
                "falta la contraseña del rol registrado para {}",
                self.target_database
            );
        }
        Ok(account)
    }

    fn prepare_registry(
        &self,
        database: &str,
        jdbc_url: &str,
        account: &TenantAccount,
    ) -> Result<()> {
        // The review runner reads this private registry and migrates just the freshly created database.
        let statement = format!("BEGIN;
            SET LOCAL standard_conforming_strings = on;
            CREATE SCHEMA tg_seed_registry;
            CREATE TABLE tg_seed_registry.tenant (id bigint, dominio text, url text, username text, password text, estado text);
            INSERT INTO tg_seed_registry.tenant VALUES ({}, {}, {}, {}, {}, 'ACTIVO');
            COMMIT;",
            account.id, quote_literal(MIGRATION_DOMAIN), quote_literal(jdbc_url),
            quote_literal(&account.username), quote_literal(&account.password));
        let mut child = self
            .psql_command(database)
            .args(["--file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let sent = child
            .stdin
            .take()
            .context("no se pudo enviar el registro temporal")?
            .write_all(statement.as_bytes());
        let status = child.wait()?;
        ensure!(
            status.success(),
            "no se pudo preparar el registro temporal del tenant"
        );
        sent?;
        Ok(())
    }

    fn drop_database(&self, name: &str) -> Result<()> {
        self.run_admin(
            &format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_identifier(name)
            ),
            &format!("eliminar la base {name}"),
        )
    }

    fn run_admin(&self, sql: &str, operation: &str) -> Result<()> {
        self.query("postgres", sql, operation).map(|_| ())
    }

    fn query(&self, database: &str, sql: &str, operation: &str) -> Result<String> {
        let output = self
            .psql_command(database)
            .args(["--command", sql])
            .output()?;
        Ok(String::from_utf8(check_output(output, operation)?)?
            .trim()
            .to_owned())
    }

    fn psql_command(&self, database: &str) -> Command {
        let mut command = self.postgres_command("psql", database);
        command.args(["-X", "-Atq", "--set=ON_ERROR_STOP=1"]);
        command
    }

    fn postgres_command(&self, executable: &str, database: &str) -> Command {
        let mut command = Command::new("docker");
        command.args([
            "exec",
            "--interactive",
            "--env",
            "PGCONNECT_TIMEOUT=10",
            "--env",
            "PGCLIENTENCODING=UTF8",
        ]);
        if !self.config.password.is_empty() {
            command
                .env("PGPASSWORD", &self.config.password)
                .args(["--env", "PGPASSWORD"]);
        }
        command.args([
            &self.config.container,
            executable,
            "--username",
            &self.config.username,
            "--no-password",
            "--dbname",
            database,
            "--port",
            &self.config.port.to_string(),
        ]);
        if !self.config.password.is_empty() {
            command.args(["--host", "127.0.0.1"]);
        }
        command
    }
}

fn parse_restore_object(entry: &str) -> Result<(String, String)> {
    let (schema, name_and_owner) = entry
        .split_once(' ')
        .context("esquema inválido en el índice del backup")?;
    let (name, _) = name_and_owner
        .rsplit_once(' ')
        .context("objeto inválido en el índice del backup")?;
    Ok((schema.to_owned(), name.to_owned()))
}

fn parse_copy_header(line: &str) -> Option<(String, String, Vec<String>)> {
    let rest = line.strip_prefix("COPY ")?;
    let (qualified, rest) = rest.split_once(" (")?;
    let columns = rest.strip_suffix(" FROM stdin;")?.strip_suffix(')')?;
    let (schema, table) = split_qualified_name(qualified)?;
    Some((schema, table, split_copy_columns(columns)))
}

fn split_qualified_name(qualified: &str) -> Option<(String, String)> {
    let (schema, table) = qualified.split_once('.')?;
    Some((unquote_identifier(schema), unquote_identifier(table)))
}

fn split_copy_columns(columns: &str) -> Vec<String> {
    columns
        .split(',')
        .map(|column| unquote_identifier(column.trim()))
        .filter(|column| !column.is_empty())
        .collect()
}

fn unquote_identifier(identifier: &str) -> String {
    identifier
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(identifier)
        .replace("\"\"", "\"")
}

fn parse_archive_entries(index: &str) -> Result<ArchiveEntries> {
    let mut entries = ArchiveEntries {
        restore_list: String::new(),
        tables: Vec::new(),
    };
    for line in index.lines() {
        let Some((id, description)) = line.split_once(';') else {
            continue;
        };
        if id.parse::<u32>().is_err() {
            continue;
        }
        let mut fields = description.trim_start().splitn(3, ' ');
        let Some(entry) = fields.nth(2) else {
            continue;
        };
        if let Some(table) = entry.strip_prefix("TABLE DATA ") {
            let (schema, table_and_owner) = table
                .split_once(' ')
                .context("esquema inválido en el índice del backup")?;
            let (table, _) = table_and_owner
                .rsplit_once(' ')
                .context("tabla inválida en el índice del backup")?;
            if schema == "public" && table == "flyway_schema_history" {
                continue;
            }
            entries.tables.push(format!(
                "{}.{}",
                quote_identifier(schema),
                quote_identifier(table)
            ));
        } else if !entry.starts_with("SEQUENCE SET ")
            && !entry.starts_with("MATERIALIZED VIEW DATA ")
            && !entry.starts_with("BLOB")
            && !entry.starts_with("LARGE OBJECT")
        {
            continue;
        }
        entries.restore_list.push_str(line);
        entries.restore_list.push('\n');
    }
    ensure!(
        !entries.tables.is_empty(),
        "el backup .tar no contiene datos de tablas del tenant"
    );
    Ok(entries)
}

fn validate_migration_user(username: &str) -> Result<()> {
    ensure!(
        username
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
            && username
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "svc-tenant requiere un usuario PostgreSQL formado por minúsculas, números y guiones bajos"
    );
    Ok(())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn storage_dir() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("no se encontró el directorio de datos local de tg")?
        .join("tg")
        .join("db"))
}

pub fn default_seed_file(backend_root: &Path) -> Result<PathBuf> {
    Ok(fallback_archive(backend_root, &storage_dir()?))
}

fn fallback_archive(backend_root: &Path, storage: &Path) -> PathBuf {
    let cached_archive = storage.join("tenant-seed.tar");
    if cached_archive.is_file() {
        cached_archive
    } else {
        backend_root.join("db").join(DEFAULT_ARCHIVE)
    }
}

pub fn validate_seed_file(archive: &Path) -> Result<()> {
    ensure!(
        archive
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tar")),
        "indica un backup PostgreSQL .tar"
    );
    File::open(archive).with_context(|| format!("no se pudo abrir {}", archive.display()))?;
    ensure!(
        archive.is_file(),
        "{} no es un archivo .tar",
        archive.display()
    );
    Ok(())
}

pub fn validate_container(container: &str) -> Result<()> {
    ensure!(
        container
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && container
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
        "indica un nombre o ID válido del contenedor PostgreSQL"
    );
    Ok(())
}

fn download_archive(uri: &Uri, storage: &Path) -> Result<NamedTempFile> {
    fs::create_dir_all(storage)?;
    let mut archive = NamedTempFile::new_in(storage)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into();
    let mut response = agent.get(uri.clone()).call().map_err(|error| match error {
        ureq::Error::StatusCode(status) => {
            anyhow::anyhow!("la descarga del backup devolvió HTTP {status}")
        }
        _ => anyhow::anyhow!("no se pudo conectar o completar la solicitud de descarga del backup"),
    })?;
    ensure!(
        response.status() == 200,
        "la descarga del backup devolvió HTTP {}",
        response.status()
    );
    let size = io::copy(&mut response.body_mut().as_reader(), &mut archive)
        .context("la descarga del backup quedó incompleta")?;
    ensure!(size > 0, "la descarga del backup está vacía");
    archive.as_file().sync_all()?;
    Ok(archive)
}

fn ensure_local_docker() -> Result<()> {
    let endpoint_override = std::env::var("DOCKER_HOST")
        .ok()
        .filter(|host| !host.is_empty());
    let named_context =
        std::env::var_os("DOCKER_CONTEXT").is_some_and(|context| !context.is_empty());
    let endpoint = match endpoint_override.filter(|_| !named_context) {
        Some(host) => host,
        None => {
            let output = Command::new("docker")
                .args([
                    "context",
                    "inspect",
                    "--format",
                    "{{.Endpoints.docker.Host}}",
                ])
                .output()
                .context("no se pudo ejecutar Docker")?;
            String::from_utf8(check_output(output, "consultar el contexto de Docker")?)?
        }
    };
    ensure!(
        [
            "npipe://",
            "unix://",
            "tcp://127.0.0.1:",
            "tcp://localhost:",
            "tcp://[::1]:"
        ]
        .iter()
        .any(|prefix| endpoint.trim().starts_with(prefix)),
        "selecciona un contexto de Docker local para importar el seed"
    );
    Ok(())
}

fn check_output(output: Output, operation: &str) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "no se pudo {operation}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

pub fn validate_database_name(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 63
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        anyhow::bail!(
            "indica un nombre PostgreSQL de hasta 63 letras, números, guiones o guiones bajos"
        );
    }
    Ok(())
}

pub fn parse_tenant_database(value: &str) -> Result<String, String> {
    if validate_database_name(value).is_err()
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "postgres"
                | "template0"
                | "template1"
                | "superset"
                | "techgrow_gastro_db"
                | "techgrow_empresarial_db"
        )
    {
        return Err("selecciona una base de datos del tenant, por ejemplo techgrow".into());
    }
    Ok(value.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_without_seed_does_not_open_a_missing_archive() {
        let storage = tempfile::tempdir().unwrap();
        let config = DatabaseConfig {
            seed_file: Some(storage.path().join("missing.tar")),
            ..Default::default()
        };
        let arguments = UpArgs::default();
        let plan = DatabasePlan::with_storage(
            storage.path(),
            &config,
            &arguments,
            false,
            false,
            storage.path().into(),
        )
        .unwrap();
        assert!(plan.source_description().is_none());
        assert!(DatabasePlan::with_storage(
            storage.path(),
            &config,
            &arguments,
            true,
            false,
            storage.path().into()
        )
        .is_err());
    }

    #[test]
    fn restore_includes_all_project_tables_and_keeps_the_new_flyway_history() {
        let index = "\
            ; Archive created\n\
            34; 1259 16712 TABLE public proponente postgres\n\
            97; 0 16712 TABLE DATA public proponente postgres\n\
            98; 0 16719 TABLE DATA public flyway_schema_history postgres\n\
            99; 0 0 SEQUENCE SET public proponente_id_seq postgres\n\
            100; 0 16723 TABLE DATA public inventario_kardex_2026_12 postgres\n\
            101; 0 16730 TABLE DATA billing factura postgres\n\
            102; 0 16732 MATERIALIZED VIEW DATA billing saldo postgres\n";
        let entries = parse_archive_entries(index).unwrap();
        assert_eq!(
            entries.tables,
            [
                r#""public"."proponente""#,
                r#""public"."inventario_kardex_2026_12""#,
                r#""billing"."factura""#,
            ]
        );
        assert!(entries.restore_list.contains("97;"));
        assert!(entries.restore_list.contains("99;"));
        assert!(entries.restore_list.contains("102;"));
        assert!(!entries.restore_list.contains("98;"));
        assert!(!entries.restore_list.contains("34;"));
    }

    #[test]
    fn copy_header_keeps_the_dump_column_list() {
        let header = parse_copy_header(
            "COPY public.item_menu (id, tipo_item, impuesto_id, destacado) FROM stdin;",
        )
        .unwrap();
        assert_eq!(header.0, "public");
        assert_eq!(header.1, "item_menu");
        assert_eq!(header.2, ["id", "tipo_item", "impuesto_id", "destacado"]);
        assert!(parse_copy_header("1	RECETA	HAMB").is_none());
    }

    #[test]
    fn url_is_private_and_cached_seed_is_used_without_an_override() {
        let storage = tempfile::tempdir().unwrap();
        let cached = storage.path().join("tenant-seed.tar");
        fs::write(&cached, "cache fixture").unwrap();
        let config = DatabaseConfig::default();
        let mut args = UpArgs {
            backup_url: Some("https://ejemplo.com/download?token=secreto".into()),
            backup_container: Some("otro-postgres".into()),
            ..Default::default()
        };
        let plan = DatabasePlan::with_storage(
            storage.path(),
            &config,
            &args,
            true,
            true,
            storage.path().into(),
        )
        .unwrap();
        assert!(matches!(plan.source, Some(SeedSource::Download(_))));
        assert!(!plan.source_description().unwrap().contains("secreto"));
        assert_eq!(plan.destination(), "otro-postgres/techgrow");

        args.backup_url = None;
        let plan = DatabasePlan::with_storage(
            storage.path(),
            &config,
            &args,
            true,
            true,
            storage.path().into(),
        )
        .unwrap();
        assert!(matches!(plan.source, Some(SeedSource::File(path)) if path == cached));
    }
}

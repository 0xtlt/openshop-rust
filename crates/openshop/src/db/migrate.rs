//! Client-owned SQL migrations in `./migrations`.
//!
//! The framework ships its schema as embedded SQL. `migrate generate` copies the
//! parts a project does not have yet into `./migrations`, and writes the
//! statements that bring the application tables in line with the models. Both
//! are reviewed and committed like any other migration; `migrate` applies
//! pending files in file-name order. Development and tests push the schema
//! directly instead.
//!
//! The models as of the last generated migration are recorded next to the
//! migrations, in `schema.snapshot.json`. The next generation compares the
//! models with it, so it needs no database.

use std::path::{Path, PathBuf};

use crate::Timestamp;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use sqlx::{Executor, PgPool};

use super::diff::{self, SNAPSHOT_FILE, SchemaSnapshot};
use super::model::Table;

pub const MIGRATIONS_DIR: &str = "migrations";
const MIGRATIONS_TABLE: &str = "__openshop_migrations";
const FRAMEWORK_MARKER: &str = "-- openshop:framework ";

/// A schema change shipped with the framework.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameworkMigration {
    /// Stable identifier recorded in the generated file.
    pub id: &'static str,
    /// File-name suffix of the generated migration.
    pub name: &'static str,
    pub sql: &'static str,
}

pub const FRAMEWORK_MIGRATIONS: &[FrameworkMigration] = &[
    FrameworkMigration {
        id: "0001_openshop_init",
        name: "openshop_init",
        sql: include_str!("../../migrations/0001_openshop_init.sql"),
    },
    FrameworkMigration {
        id: "0002_openshop_queue_indexes",
        name: "openshop_queue_indexes",
        sql: include_str!("../../migrations/0002_openshop_queue_indexes.sql"),
    },
    FrameworkMigration {
        id: "0003_openshop_cron_ticks",
        name: "openshop_cron_ticks",
        sql: include_str!("../../migrations/0003_openshop_cron_ticks.sql"),
    },
    FrameworkMigration {
        id: "0004_openshop_logs_indexes",
        name: "openshop_logs_indexes",
        sql: include_str!("../../migrations/0004_openshop_logs_indexes.sql"),
    },
    FrameworkMigration {
        id: "0005_openshop_run_lease",
        name: "openshop_run_lease",
        sql: include_str!("../../migrations/0005_openshop_run_lease.sql"),
    },
    FrameworkMigration {
        id: "0006_openshop_drop_flow_runs_status_index",
        name: "openshop_drop_flow_runs_status_index",
        sql: include_str!("../../migrations/0006_openshop_drop_flow_runs_status_index.sql"),
    },
    FrameworkMigration {
        id: "0007_openshop_run_concurrency_key",
        name: "openshop_run_concurrency_key",
        sql: include_str!("../../migrations/0007_openshop_run_concurrency_key.sql"),
    },
    FrameworkMigration {
        id: "0008_openshop_run_parent_index",
        name: "openshop_run_parent_index",
        sql: include_str!("../../migrations/0008_openshop_run_parent_index.sql"),
    },
    FrameworkMigration {
        id: "0009_openshop_installation_token_expiry",
        name: "openshop_installation_token_expiry",
        sql: include_str!("../../migrations/0009_openshop_installation_token_expiry.sql"),
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    /// File name without the `.sql` extension.
    pub tag: String,
    pub path: PathBuf,
    pub sql: String,
    pub checksum: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationStatus {
    pub folder: Option<PathBuf>,
    pub applied: Vec<String>,
    pub pending: Vec<String>,
}

fn checksum(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.as_bytes()))
}

fn sql_file_names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_file())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with(".sql") && !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// `./migrations` when it contains at least one SQL file.
pub fn resolve_client_migrations_folder(cwd: &Path) -> Option<PathBuf> {
    let folder = cwd.join(MIGRATIONS_DIR);
    (!sql_file_names(&folder).is_empty()).then_some(folder)
}

pub fn read_migration_files(folder: &Path) -> Result<Vec<MigrationFile>> {
    sql_file_names(folder)
        .into_iter()
        .map(|name| {
            let path = folder.join(&name);
            let sql = std::fs::read_to_string(&path)
                .with_context(|| format!("[openshop] Failed to read migration {}", path.display()))?;
            Ok(MigrationFile {
                tag: name.trim_end_matches(".sql").to_string(),
                checksum: checksum(&sql),
                path,
                sql,
            })
        })
        .collect()
}

const MIGRATION_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtext('openshop:migrate'))";

async fn ensure_migrations_table(pool: &PgPool) -> Result<()> {
    // `CREATE TABLE IF NOT EXISTS` fails when two sessions create the table at
    // the same time, so concurrent migrators create it under the migration lock.
    let mut tx = pool.begin().await?;
    sqlx::query(MIGRATION_LOCK).execute(&mut *tx).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE IF NOT EXISTS {MIGRATIONS_TABLE} (\
           tag text PRIMARY KEY, \
           checksum text NOT NULL, \
           applied_at timestamp with time zone DEFAULT now() NOT NULL\
         )"
    )))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn applied_migrations(pool: &PgPool) -> Result<Vec<(String, String)>> {
    ensure_migrations_table(pool).await?;
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT tag, checksum FROM {MIGRATIONS_TABLE} ORDER BY tag"
    )))
    .fetch_all(pool)
    .await?)
}

fn assert_unmodified(file: &MigrationFile, applied: &[(String, String)]) -> Result<bool> {
    match applied.iter().find(|(tag, _)| *tag == file.tag) {
        Some((_, recorded)) if *recorded != file.checksum => bail!(
            "[openshop] Migration \"{}\" was modified after it was applied. Restore it and add a new migration instead.",
            file.tag
        ),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

pub async fn get_client_migration_status(pool: &PgPool, cwd: &Path) -> Result<MigrationStatus> {
    let Some(folder) = resolve_client_migrations_folder(cwd) else {
        return Ok(MigrationStatus::default());
    };

    let applied = applied_migrations(pool).await?;
    let mut status = MigrationStatus {
        folder: Some(folder.clone()),
        ..Default::default()
    };
    for file in read_migration_files(&folder)? {
        if applied.iter().any(|(tag, _)| *tag == file.tag) {
            status.applied.push(file.tag);
        } else {
            status.pending.push(file.tag);
        }
    }
    Ok(status)
}

/// Refuses to go on while `./migrations` holds a migration the database has not
/// applied, or lacks part of the framework schema. The processes that serve and
/// run flows start with it: against a schema that is behind, they fail at the
/// first statement that needs what is missing, or worse.
///
/// Without a `./migrations` folder there is nothing to compare the database
/// with, and it passes. It reads the database and writes nothing.
pub async fn assert_migrated(pool: &PgPool, cwd: &Path) -> Result<()> {
    let Some(folder) = resolve_client_migrations_folder(cwd) else {
        return Ok(());
    };
    let files = read_migration_files(&folder)?;
    if !missing_framework_migrations(&files).is_empty() {
        bail!(
            "[openshop] Not starting: the current OpenShop schema is not covered by ./migrations. {GENERATE_THEN_MIGRATE}"
        );
    }

    let applied: Vec<(String,)> =
        match sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT tag FROM {MIGRATIONS_TABLE}")))
            .fetch_all(pool)
            .await
        {
            Ok(applied) => applied,
            // `undefined_table`: no migration was ever applied.
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42P01") => Vec::new(),
            Err(error) => return Err(error.into()),
        };
    let pending: Vec<&str> = files
        .iter()
        .map(|file| file.tag.as_str())
        .filter(|tag| !applied.iter().any(|(applied,)| applied == tag))
        .collect();
    if !pending.is_empty() {
        bail!(
            "[openshop] Not starting: {} migration{} not applied ({}). Run `migrate` first.",
            pending.len(),
            if pending.len() == 1 { " is" } else { "s are" },
            pending.join(", ")
        );
    }
    Ok(())
}

const NO_MIGRATIONS: &str = "[openshop] No client migrations found in ./migrations. Run `openshop migrate generate`, review the generated SQL, then run `openshop migrate`.";

/// Applies pending migrations, each in its own transaction. Returns the applied tags.
pub async fn migrate_schema(pool: &PgPool, cwd: &Path) -> Result<Vec<String>> {
    let Some(folder) = resolve_client_migrations_folder(cwd) else {
        bail!(NO_MIGRATIONS);
    };
    let files = read_migration_files(&folder)?;
    ensure_migrations_table(pool).await?;

    let mut newly_applied = Vec::new();
    for file in files {
        let mut tx = pool.begin().await?;
        // Serialize concurrent migrators (several replicas deploying at once).
        sqlx::query(MIGRATION_LOCK).execute(&mut *tx).await?;
        let applied: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT tag, checksum FROM {MIGRATIONS_TABLE} WHERE tag = $1"
        )))
        .bind(&file.tag)
        .fetch_all(&mut *tx)
        .await?;
        if assert_unmodified(&file, &applied)? {
            continue;
        }

        // Called through `Executor` so that the future of this function stays `Send`.
        (&mut *tx)
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(&*file.sql)))
            .await
            .with_context(|| format!("[openshop] Migration \"{}\" failed", file.tag))?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {MIGRATIONS_TABLE} (tag, checksum) VALUES ($1, $2)"
        )))
        .bind(&file.tag)
        .bind(&file.checksum)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        newly_applied.push(file.tag);
    }

    Ok(newly_applied)
}

fn covered_framework_ids(files: &[MigrationFile]) -> Vec<String> {
    files
        .iter()
        .flat_map(|file| file.sql.lines())
        .filter_map(|line| line.trim().strip_prefix(FRAMEWORK_MARKER))
        .map(|id| id.trim().to_string())
        .collect()
}

fn missing_framework_migrations(files: &[MigrationFile]) -> Vec<&'static FrameworkMigration> {
    let covered = covered_framework_ids(files);
    FRAMEWORK_MIGRATIONS
        .iter()
        .filter(|migration| !covered.iter().any(|id| id == migration.id))
        .collect()
}

fn sanitize_name(name: &str) -> String {
    let sanitized: String = name
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('_').to_string();
    if sanitized.is_empty() {
        "migration".to_string()
    } else {
        sanitized
    }
}

const GENERATE_THEN_MIGRATE: &str =
    "Run `openshop migrate generate`, review and commit the generated SQL, then run `openshop migrate`.";

/// What `migrate generate` wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeneratedMigrations {
    /// The migration files, in the order they apply.
    pub files: Vec<PathBuf>,
    /// The statements of the model migration that deserve a second look.
    pub warnings: Vec<String>,
    /// The schema snapshot, when it was created or changed.
    pub snapshot: Option<PathBuf>,
}

/// Writes the migrations a project is missing:
///
/// - the framework schema it does not cover yet;
/// - the statements that take the application tables from the schema snapshot
///   to `models`: created and dropped tables, added, dropped, renamed and
///   altered columns, indexes and foreign keys;
/// - an empty migration when `--name=<name>` is given and nothing changed.
///
/// The snapshot is then updated to `models`: pass every model of the
/// application, since a recorded table without a model is dropped.
///
/// A migration that drops a table or a column, or converts a column in a way
/// that can lose values, is refused unless `--allow-destructive` is given.
pub fn generate_migrations(
    cwd: &Path,
    args: &[String],
    production: bool,
    models: &[Table],
) -> Result<GeneratedMigrations> {
    let allow_production = args.iter().any(|arg| arg == "--allow-generate-in-production");
    if production && !allow_production {
        bail!(
            "[openshop] Refusing to generate migrations in production. Generate migrations locally, commit them, then run `openshop migrate` during deploy."
        );
    }

    let allow_destructive = args.iter().any(|arg| arg == "--allow-destructive");
    let name = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--name="))
        .map(sanitize_name);

    let folder = cwd.join(MIGRATIONS_DIR);
    let files = read_migration_files(&folder)?;
    let missing = missing_framework_migrations(&files);
    // Without a recorded snapshot, every model is new.
    let recorded = SchemaSnapshot::read(&folder)?;
    let previous = recorded.clone().unwrap_or_else(|| SchemaSnapshot::of(&[]));
    let changes = diff::diff(&previous, models);
    let destructive = diff::destructive(&changes);
    if !allow_destructive && !destructive.is_empty() {
        let statements: String = destructive.iter().map(|change| format!("\n  - {change}")).collect();
        bail!(
            "[openshop] Refusing to generate a migration that loses data:{statements}\n\
             If a column or a table was renamed, declare it with `renamed_from`. \
             Otherwise pass `--allow-destructive` to generate it anyway."
        );
    }
    // A project without models and without snapshot does not get one.
    let new_snapshot = (recorded.is_some() || !models.is_empty())
        .then(|| SchemaSnapshot::of(models).to_json())
        .filter(|json| recorded.is_none() || *json != previous.to_json());

    let mut generated = GeneratedMigrations::default();
    if missing.is_empty() && changes.is_empty() && name.is_none() && new_snapshot.is_none() {
        return Ok(generated);
    }
    std::fs::create_dir_all(&folder)?;

    let mut timestamp = Timestamp::now();
    let mut next_path = |suffix: &str| loop {
        let prefix = timestamp.strftime("%Y%m%d%H%M%S").to_string();
        timestamp += jiff::SignedDuration::from_secs(1);
        if !files.iter().any(|file| file.tag.starts_with(&prefix)) {
            break folder.join(format!("{prefix}_{suffix}.sql"));
        }
    };

    for migration in missing {
        let path = next_path(migration.name);
        std::fs::write(
            &path,
            format!(
                "{FRAMEWORK_MARKER}{}\n-- Generated by `openshop migrate generate`. Review before applying.\n\n{}",
                migration.id, migration.sql
            ),
        )?;
        generated.files.push(path);
    }
    if !changes.is_empty() {
        let name = name.unwrap_or_else(|| "models".to_string());
        let path = next_path(&name);
        std::fs::write(
            &path,
            format!(
                "-- {name}\n-- Generated by `openshop migrate generate`. Review before applying.\n\n{}",
                diff::render(&changes)
            ),
        )?;
        generated.files.push(path);
        generated.warnings = changes.iter().filter_map(|change| change.warning.clone()).collect();
    } else if let Some(name) = name {
        let path = next_path(&name);
        std::fs::write(&path, format!("-- {name}\n-- Write your schema changes below.\n"))?;
        generated.files.push(path);
    }
    if let Some(json) = new_snapshot {
        let path = folder.join(SNAPSHOT_FILE);
        std::fs::write(&path, json)?;
        generated.snapshot = Some(path);
    }
    Ok(generated)
}

/// Fails when the migration files do not cover the framework schema, or when
/// `models` changed since the last generated migration.
pub fn check_migrations(cwd: &Path, models: &[Table]) -> Result<()> {
    let folder = cwd.join(MIGRATIONS_DIR);
    let files = read_migration_files(&folder)?;
    if !missing_framework_migrations(&files).is_empty() {
        bail!("[openshop] The current OpenShop schema is not covered by ./migrations. {GENERATE_THEN_MIGRATE}");
    }

    let previous = SchemaSnapshot::read(&folder)?.unwrap_or_else(|| SchemaSnapshot::of(&[]));
    let pending = diff::diff(&previous, models);
    if pending.is_empty() {
        return Ok(());
    }
    let changes: Vec<String> = diff::summarize(&pending)
        .into_iter()
        .map(|change| format!("\n  - {change}"))
        .collect();
    bail!(
        "[openshop] The models changed since the last generated migration:{}\n{GENERATE_THEN_MIGRATE}",
        changes.concat()
    );
}

/// Creates the framework tables and application models directly, without
/// migration history. For development and tests only.
pub async fn push_schema(pool: &PgPool, models: &[Table], production: bool) -> Result<()> {
    if production {
        bail!("[openshop] Refusing to push the schema in production. Run `openshop migrate` before starting OpenShop.");
    }
    for migration in FRAMEWORK_MIGRATIONS {
        sqlx::raw_sql(migration.sql).execute(pool).await?;
    }
    if models.is_empty() {
        return Ok(());
    }

    // Every table, then what a table created by an earlier push lacks, then
    // the foreign keys, which need every table whatever the order of the models.
    let mut steps: Vec<PushStep> = Vec::new();
    for model in models {
        steps.push(PushStep::required(model.create_table_sql()));
        for column in model.columns() {
            steps.push(PushStep::addition(
                model,
                format!("the column {}", column.name),
                column.add_sql(&model.table),
            ));
        }
        for index in model.indexes() {
            steps.push(PushStep::addition(
                model,
                format!("the index {}", index.name),
                index.create_sql(&model.table),
            ));
        }
    }
    for model in models {
        for foreign_key in model.foreign_keys() {
            steps.push(PushStep::addition(
                model,
                format!("the foreign key {}", foreign_key.name(&model.table)),
                foreign_key.add_if_missing_sql(&model.table),
            ));
        }
    }

    // A fresh database, or one that is up to date, takes everything in one round trip.
    let together: Vec<&str> = steps.iter().map(|step| step.sql.as_str()).collect();
    if sqlx::raw_sql(sqlx::AssertSqlSafe(&*together.join("\n")))
        .execute(pool)
        .await
        .is_ok()
    {
        return Ok(());
    }
    // Something cannot be added to an existing table: apply the rest, and say what is left to a migration.
    for step in steps {
        match (
            sqlx::raw_sql(sqlx::AssertSqlSafe(&*step.sql)).execute(pool).await,
            step.addition,
        ) {
            (Ok(_), _) => {}
            (Err(error), None) => return Err(error.into()),
            (Err(error), Some((table, what))) => tracing::warn!(
                "[openshop] Could not add {what} to {table}: {error}. Generate and apply a migration, or reset the development database."
            ),
        }
    }
    Ok(())
}

/// One statement of the development push.
struct PushStep {
    sql: String,
    /// The table and what the statement adds to it, when failing to add it is not fatal.
    addition: Option<(String, String)>,
}

impl PushStep {
    fn required(sql: String) -> Self {
        Self { sql, addition: None }
    }

    fn addition(model: &Table, what: String, sql: String) -> Self {
        Self {
            sql,
            addition: Some((model.table.clone(), what)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ColumnDef;
    use crate::db::model::conventional;

    /// Generates for an application without models and returns the files.
    fn generate_framework(dir: &Path, args: &[String], production: bool) -> Result<Vec<PathBuf>> {
        Ok(generate_migrations(dir, args, production, &[])?.files)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openshop-migrate-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn has_no_folder_until_a_migration_exists() {
        let dir = temp_dir("empty");
        assert_eq!(resolve_client_migrations_folder(&dir), None);
        std::fs::create_dir_all(dir.join(MIGRATIONS_DIR)).unwrap();
        assert_eq!(resolve_client_migrations_folder(&dir), None);
        std::fs::write(dir.join(MIGRATIONS_DIR).join("0001_a.sql"), "SELECT 1;").unwrap();
        assert_eq!(resolve_client_migrations_folder(&dir), Some(dir.join(MIGRATIONS_DIR)));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn generates_the_framework_schema_once() {
        let dir = temp_dir("generate");
        assert!(check_migrations(&dir, &[]).is_err());

        let created = generate_framework(&dir, &[], false).unwrap();
        assert_eq!(created.len(), FRAMEWORK_MIGRATIONS.len());
        let content = std::fs::read_to_string(&created[0]).unwrap();
        assert!(content.starts_with("-- openshop:framework 0001_openshop_init\n"));
        assert!(content.contains("CREATE TABLE IF NOT EXISTS flow_runs"));
        assert!(
            created[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("_openshop_init.sql")
        );

        check_migrations(&dir, &[]).unwrap();
        assert!(generate_framework(&dir, &[], false).unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn generates_the_framework_migrations_a_project_lacks() {
        // As `openshop init` wrote it when the first migration was the only one.
        let dir = temp_dir("upgrade");
        let folder = dir.join(MIGRATIONS_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        let init = &FRAMEWORK_MIGRATIONS[0];
        std::fs::write(
            folder.join("20260101000000_openshop_init.sql"),
            format!("{FRAMEWORK_MARKER}{}\n\n{}", init.id, init.sql),
        )
        .unwrap();
        assert!(check_migrations(&dir, &[]).is_err());

        let created = generate_framework(&dir, &[], false).unwrap();
        assert_eq!(created.len(), FRAMEWORK_MIGRATIONS.len() - 1);
        assert!(file_name(&created[0]).ends_with("_openshop_queue_indexes.sql"));
        let content = std::fs::read_to_string(&created[0]).unwrap();
        assert!(content.starts_with("-- openshop:framework 0002_openshop_queue_indexes\n"));
        assert!(content.contains("CREATE INDEX IF NOT EXISTS flow_runs_claimable_idx"));
        assert!(!content.contains("CREATE TABLE"));

        check_migrations(&dir, &[]).unwrap();
        assert!(generate_framework(&dir, &[], false).unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn generates_named_empty_migrations_in_order() {
        let dir = temp_dir("named");
        let created = generate_framework(&dir, &["--name=Add Reviews!".to_string()], false).unwrap();
        assert_eq!(created.len(), FRAMEWORK_MIGRATIONS.len() + 1);
        let names: Vec<String> = created.iter().map(|path| file_name(path)).collect();
        assert!(names.last().unwrap().ends_with("_add_reviews.sql"));
        assert!(names.is_sorted());

        let files = read_migration_files(&dir.join(MIGRATIONS_DIR)).unwrap();
        assert_eq!(files.len(), created.len());
        assert_eq!(files[0].tag, names[0].trim_end_matches(".sql"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn generates_tables_for_models_without_a_migration() {
        let dir = temp_dir("models");
        let models = [
            conventional("reviews").with_column(ColumnDef::new("rating", "integer")),
            Table::new("review_votes")
                .with_column(ColumnDef::id())
                .with_column(ColumnDef::new("value", "integer")),
        ];
        generate_framework(&dir, &[], false).unwrap();
        let error = check_migrations(&dir, &models).unwrap_err().to_string();
        assert!(
            error.contains(
                "\n  - CREATE TABLE IF NOT EXISTS \"reviews\"\n  - CREATE TABLE IF NOT EXISTS \"review_votes\"\n"
            ),
            "{error}"
        );

        let created = generate(&dir, &models).files;
        assert_eq!(created.len(), 1);
        assert!(created[0].to_string_lossy().ends_with("_models.sql"));
        let sql = std::fs::read_to_string(&created[0]).unwrap();
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS \"reviews\""));
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS \"review_votes\""));

        check_migrations(&dir, &models).unwrap();
        assert!(generate(&dir, &models).files.is_empty());

        // Once the models are recorded, a new one is created whatever the migrations contain.
        std::fs::write(
            dir.join(MIGRATIONS_DIR).join("99990101000000_orders.sql"),
            "create table orders (id uuid);",
        )
        .unwrap();
        let mut more = models.to_vec();
        more.extend([conventional("orders"), conventional("order_lines")]);
        let created = generate_migrations(&dir, &["--name=orders".to_string()], false, &more)
            .unwrap()
            .files;
        assert_eq!(created.len(), 1);
        let sql = std::fs::read_to_string(&created[0]).unwrap();
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS \"orders\""), "{sql}");
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS \"order_lines\""), "{sql}");
        assert!(!sql.contains("\"reviews\""), "{sql}");
        std::fs::remove_dir_all(dir).ok();
    }

    const ALLOW_DESTRUCTIVE: &str = "--allow-destructive";

    fn folder_listing(dir: &Path) -> Vec<String> {
        sql_file_names(&dir.join(MIGRATIONS_DIR))
    }

    #[test]
    fn refuses_a_migration_that_loses_data_without_the_flag() {
        let dir = temp_dir("destructive");
        let folder = dir.join(MIGRATIONS_DIR);
        let wide = conventional("reviews")
            .with_column(ColumnDef::new("rating", "integer"))
            .with_column(ColumnDef::new("legacy", "text").nullable(true));
        let votes = conventional("votes");
        generate(&dir, &[wide.clone(), votes.clone()]);
        let files = folder_listing(&dir);
        let snapshot = std::fs::read_to_string(folder.join(SNAPSHOT_FILE)).unwrap();

        // A column and a table that are gone, and a conversion that can truncate.
        let narrow = conventional("reviews").with_column(ColumnDef::new("rating", "smallint"));
        let error = generate_migrations(&dir, &[], false, std::slice::from_ref(&narrow))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "[openshop] Refusing to generate a migration that loses data:\n  \
             - ALTER TABLE \"reviews\" ALTER COLUMN \"rating\" TYPE smallint USING \"rating\"::smallint: \
             converts the values of reviews.rating from integer to smallint. Check that the cast is the one you want.\n  \
             - ALTER TABLE \"reviews\" DROP COLUMN IF EXISTS \"legacy\": drops reviews.legacy and its data.\n  \
             - DROP TABLE IF EXISTS \"votes\": drops the table votes and its data.\n\
             If a column or a table was renamed, declare it with `renamed_from`. \
             Otherwise pass `--allow-destructive` to generate it anyway."
        );
        // Nothing was written, nor recorded.
        assert_eq!(folder_listing(&dir), files);
        assert_eq!(std::fs::read_to_string(folder.join(SNAPSHOT_FILE)).unwrap(), snapshot);

        let allowed = generate_migrations(&dir, &[ALLOW_DESTRUCTIVE.to_string()], false, &[narrow]).unwrap();
        assert_eq!(allowed.files.len(), 1);
        assert_eq!(allowed.warnings.len(), 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn generates_what_does_not_lose_data_without_the_flag() {
        let dir = temp_dir("not-destructive");
        let reviews = conventional("reviews")
            .with_column(ColumnDef::new("rating", "integer"))
            .with_column(ColumnDef::new("note", "text").nullable(true))
            .index("reviews_rating_idx", &["rating"]);
        generate(&dir, std::slice::from_ref(&reviews));

        // Wider type, tighter or looser nullability, another index, a renamed column and a new table.
        let next = conventional("reviews")
            .with_column(ColumnDef::new("rating", "bigint"))
            .with_column(ColumnDef::new("remark", "text").renamed_from("note"))
            .index("reviews_remark_idx", &["remark"]);
        let created = generate(&dir, &[next, conventional("votes")]);
        assert_eq!(created.files.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    fn generate(dir: &Path, models: &[Table]) -> GeneratedMigrations {
        generate_migrations(dir, &[], false, models).unwrap()
    }

    fn file_name(path: &Path) -> String {
        path.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn records_the_models_and_generates_what_changed_since() {
        let dir = temp_dir("diff");
        let folder = dir.join(MIGRATIONS_DIR);
        let reviews = conventional("reviews").with_column(ColumnDef::new("rating", "integer"));

        // The first generation creates the table and records the models.
        let first = generate(&dir, std::slice::from_ref(&reviews));
        assert_eq!(first.files.len(), FRAMEWORK_MIGRATIONS.len() + 1);
        assert!(file_name(first.files.last().unwrap()).ends_with("_models.sql"));
        assert_eq!(first.snapshot, Some(folder.join(SNAPSHOT_FILE)));
        assert!(first.warnings.is_empty());
        let snapshot = SchemaSnapshot::read(&folder).unwrap().unwrap();
        assert_eq!(snapshot.tables.len(), 1);
        assert_eq!(snapshot.tables[0].table, "reviews");
        check_migrations(&dir, std::slice::from_ref(&reviews)).unwrap();

        // Nothing changed: nothing is written.
        assert_eq!(
            generate(&dir, std::slice::from_ref(&reviews)),
            GeneratedMigrations::default()
        );

        // A changed model is refused by `check` until a migration covers it.
        let changed = conventional("reviews")
            .with_column(ColumnDef::new("rating", "integer"))
            .with_column(ColumnDef::new("note", "text").nullable(true))
            .with_column(ColumnDef::new("author", "text"))
            .index("reviews_shop_idx", &["shop"]);
        let error = check_migrations(&dir, std::slice::from_ref(&changed)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "[openshop] The models changed since the last generated migration:\n  \
             - ALTER TABLE \"reviews\" ADD COLUMN IF NOT EXISTS \"note\" text\n  \
             - ALTER TABLE \"reviews\" ADD COLUMN IF NOT EXISTS \"author\" text NOT NULL\n  \
             - CREATE INDEX IF NOT EXISTS \"reviews_shop_idx\" ON \"reviews\" (\"shop\")\n\
             Run `openshop migrate generate`, review and commit the generated SQL, then run `openshop migrate`."
        );

        let second = generate_migrations(
            &dir,
            &["--name=review notes".to_string()],
            false,
            std::slice::from_ref(&changed),
        )
        .unwrap();
        assert_eq!(second.files.len(), 1);
        assert!(file_name(&second.files[0]).ends_with("_review_notes.sql"));
        assert_eq!(second.snapshot, Some(folder.join(SNAPSHOT_FILE)));
        assert_eq!(
            second.warnings,
            [
                "fails if reviews already has rows: author is NOT NULL without a default. Give it a default, or add it as nullable and backfill it first."
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&second.files[0]).unwrap(),
            "-- review_notes\n\
             -- Generated by `openshop migrate generate`. Review before applying.\n\
             \n\
             ALTER TABLE \"reviews\" ADD COLUMN IF NOT EXISTS \"note\" text;\n\
             \n\
             -- WARNING: fails if reviews already has rows: author is NOT NULL without a default. Give it a default, or add it as nullable and backfill it first.\n\
             ALTER TABLE \"reviews\" ADD COLUMN IF NOT EXISTS \"author\" text NOT NULL;\n\
             \n\
             CREATE INDEX IF NOT EXISTS \"reviews_shop_idx\" ON \"reviews\" (\"shop\");\n"
        );
        check_migrations(&dir, std::slice::from_ref(&changed)).unwrap();
        assert_eq!(
            generate(&dir, std::slice::from_ref(&changed)),
            GeneratedMigrations::default()
        );

        // A model that is no longer registered has its table dropped, once that is allowed.
        let error = generate_migrations(&dir, &[], false, &[]).unwrap_err().to_string();
        assert!(error.contains("drops the table reviews and its data."), "{error}");
        let third = generate_migrations(&dir, &[ALLOW_DESTRUCTIVE.to_string()], false, &[]).unwrap();
        assert_eq!(third.warnings, ["drops the table reviews and its data."]);
        assert!(
            std::fs::read_to_string(&third.files[0])
                .unwrap()
                .contains("DROP TABLE IF EXISTS \"reviews\";")
        );
        assert!(SchemaSnapshot::read(&folder).unwrap().unwrap().tables.is_empty());

        // Registered again, it is created again: the earlier migrations do not count.
        let fourth = generate(&dir, std::slice::from_ref(&reviews));
        assert!(
            std::fs::read_to_string(&fourth.files[0])
                .unwrap()
                .contains("CREATE TABLE IF NOT EXISTS \"reviews\"")
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_project_without_a_snapshot_creates_every_model() {
        let dir = temp_dir("no-snapshot");
        let folder = dir.join(MIGRATIONS_DIR);
        generate_framework(&dir, &[], false).unwrap();
        let reviews = conventional("reviews").with_column(ColumnDef::new("rating", "integer"));

        let generated = generate(&dir, std::slice::from_ref(&reviews));
        let [path] = &generated.files[..] else {
            panic!("{:?}", generated.files)
        };
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("CREATE TABLE IF NOT EXISTS \"reviews\"")
        );
        assert_eq!(generated.snapshot, Some(folder.join(SNAPSHOT_FILE)));
        check_migrations(&dir, &[reviews]).unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_damaged_snapshot_is_reported() {
        let dir = temp_dir("damaged");
        let folder = dir.join(MIGRATIONS_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(SNAPSHOT_FILE);

        std::fs::write(&path, "{").unwrap();
        let error = generate_migrations(&dir, &[], false, &[]).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "[openshop] {} is not a schema snapshot. Restore it from version control.",
                path.display()
            )
        );

        std::fs::write(&path, r#"{ "version": 2, "tables": [] }"#).unwrap();
        let error = generate_migrations(&dir, &[], false, &[]).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "[openshop] {} has version 2, and this version of OpenShop reads version 1.",
                path.display()
            )
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn refuses_to_generate_in_production_without_the_flag() {
        let dir = temp_dir("production");
        let error = generate_framework(&dir, &[], true).unwrap_err().to_string();
        assert!(error.contains("Refusing to generate migrations in production"));
        let created = generate_framework(&dir, &["--allow-generate-in-production".to_string()], true).unwrap();
        assert_eq!(created.len(), FRAMEWORK_MIGRATIONS.len());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn detects_modified_applied_migrations() {
        let file = MigrationFile {
            tag: "0001_a".into(),
            path: PathBuf::from("0001_a.sql"),
            sql: "SELECT 2;".into(),
            checksum: checksum("SELECT 2;"),
        };
        assert!(!assert_unmodified(&file, &[]).unwrap());
        assert!(assert_unmodified(&file, &[("0001_a".into(), checksum("SELECT 2;"))]).unwrap());
        let error = assert_unmodified(&file, &[("0001_a".into(), checksum("SELECT 1;"))]).unwrap_err();
        assert!(error.to_string().contains("was modified after it was applied"));
    }
}

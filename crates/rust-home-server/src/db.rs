use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::time::Duration;

use sqlx::PgPool;
use sqlx::error::BoxDynError;
use sqlx::migrate::{MigrateError, Migration, MigrationSource, Migrator};
use sqlx::postgres::PgPoolOptions;

/// Core schema migrations embedded in `rust-home-server`.
pub static CORE_MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug)]
struct MergedMigrationSource(Vec<Migration>);

impl MigrationSource<'static> for MergedMigrationSource {
    fn resolve(
        self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Migration>, BoxDynError>> + Send + 'static>,
    > {
        Box::pin(async move { Ok(self.0) })
    }
}

/// Connect a PostgreSQL pool with the crate's standard sizing and acquire timeout.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await
}

/// Combine core migrations (excluding any explicitly listed legacy-covered
/// `skip_core_versions`) with an application's own migrations into a single
/// strict SQLx `Migrator`.
///
/// Rejects duplicate migration versions before touching Postgres and keeps
/// SQLx's lock, missing-version check, and SHA-384 checksum validation intact.
pub async fn merge_migrators(
    core: &Migrator,
    app: &Migrator,
    skip_core_versions: &[i64],
) -> Result<Migrator, MigrateError> {
    for &skip in skip_core_versions {
        if !core.iter().any(|m| m.version == skip) {
            return Err(MigrateError::Source(Box::new(io::Error::new(
                ErrorKind::InvalidInput,
                format!("unknown core migration version {skip} in skip_core_versions"),
            ))));
        }
    }

    let mut merged: Vec<Migration> =
        Vec::with_capacity(core.migrations.len() + app.migrations.len());
    let mut core_versions: HashMap<i64, String> = HashMap::new();
    let mut seen: HashMap<(i64, bool), String> = HashMap::new();

    for migration in core.iter() {
        if skip_core_versions.contains(&migration.version) {
            continue;
        }
        let is_down = migration.migration_type.is_down_migration();
        if let Some(prev) = seen.insert(
            (migration.version, is_down),
            format!("core:{}", migration.description),
        ) {
            return Err(MigrateError::Source(Box::new(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "duplicate migration version {} ({prev} and core:{})",
                    migration.version, migration.description
                ),
            ))));
        }
        core_versions
            .entry(migration.version)
            .or_insert_with(|| format!("core:{}", migration.description));
        merged.push(migration.clone());
    }

    for migration in app.iter() {
        if let Some(prev) = core_versions.get(&migration.version) {
            return Err(MigrateError::Source(Box::new(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "duplicate migration version {} ({prev} and app:{})",
                    migration.version, migration.description
                ),
            ))));
        }
        let is_down = migration.migration_type.is_down_migration();
        if let Some(prev) = seen.insert(
            (migration.version, is_down),
            format!("app:{}", migration.description),
        ) {
            return Err(MigrateError::Source(Box::new(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "duplicate migration version {} ({prev} and app:{})",
                    migration.version, migration.description
                ),
            ))));
        }
        merged.push(migration.clone());
    }

    merged.sort_by_key(|m| m.version);
    Migrator::new(MergedMigrationSource(merged)).await
}

/// Run core migrations combined with app-specific migrations in one locked pass.
///
/// Pass `&[]` for `skip_core_versions` on new apps. Older apps migrating from
/// legacy sequential filenames (`0001_...`) can retain those applied files in
/// `app` and pass the equivalent timestamped core versions in
/// `skip_core_versions` so SQLx preserves existing `_sqlx_migrations` history.
pub async fn migrate(
    pool: &PgPool,
    app: &Migrator,
    skip_core_versions: &[i64],
) -> Result<(), MigrateError> {
    let migrator = merge_migrators(&CORE_MIGRATOR, app, skip_core_versions).await?;
    migrator.run(pool).await
}

/// Connect and run only the embedded core migrations.
pub async fn connect_and_migrate(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let pool = connect(database_url).await?;
    CORE_MIGRATOR.run(&pool).await?;
    Ok(pool)
}

/// Connect and run combined core + app migrations.
pub async fn connect_and_migrate_with(
    database_url: &str,
    app: &Migrator,
    skip_core_versions: &[i64],
) -> Result<PgPool, sqlx::Error> {
    let pool = connect(database_url).await?;
    migrate(&pool, app, skip_core_versions).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sqlx::migrate::MigrationType;

    use super::*;

    fn fake_migrator(items: &[(i64, &'static str, &'static str)]) -> Migrator {
        let migrations: Vec<Migration> = items
            .iter()
            .map(|&(version, desc, sql)| {
                Migration::new(
                    version,
                    Cow::Borrowed(desc),
                    MigrationType::Simple,
                    Cow::Borrowed(sql),
                    false,
                )
            })
            .collect();
        Migrator {
            migrations: Cow::Owned(migrations),
            ignore_missing: false,
            locking: true,
            no_tx: false,
        }
    }

    #[tokio::test]
    async fn merge_migrators_sorts_and_skips_explicit_core_versions() {
        let core = fake_migrator(&[
            (20261122024740, "auth", "SELECT 1;"),
            (20261205024407, "push", "SELECT 2;"),
        ]);
        let app = fake_migrator(&[
            (1, "legacy_auth", "SELECT 1;"),
            (20261201000000, "items", "SELECT 3;"),
        ]);

        let merged = merge_migrators(&core, &app, &[20261122024740])
            .await
            .expect("merge succeeds");
        let versions: Vec<i64> = merged.iter().map(|m| m.version).collect();
        assert_eq!(versions, vec![1, 20261201000000, 20261205024407]);
        assert!(!merged.ignore_missing);
    }

    #[tokio::test]
    async fn merge_migrators_rejects_duplicate_versions() {
        let core = fake_migrator(&[(20261122024740, "auth", "SELECT 1;")]);
        let app = fake_migrator(&[(20261122024740, "auth_copy", "SELECT 1;")]);

        let err = merge_migrators(&core, &app, &[])
            .await
            .expect_err("duplicate version must fail");
        assert!(
            err.to_string()
                .contains("duplicate migration version 20261122024740"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn merge_migrators_rejects_unknown_skip_core_version() {
        let core = fake_migrator(&[(20261122024740, "auth", "SELECT 1;")]);
        let app = fake_migrator(&[]);

        let err = merge_migrators(&core, &app, &[99999999999999])
            .await
            .expect_err("typo in skip_core_versions must fail");
        assert!(
            err.to_string()
                .contains("unknown core migration version 99999999999999"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn merge_migrators_allows_reversible_up_down_pairs_within_app() {
        let core = fake_migrator(&[(20261122024740, "auth", "SELECT 1;")]);
        let app = Migrator {
            migrations: Cow::Owned(vec![
                Migration::new(
                    20261206000000,
                    Cow::Borrowed("add_items"),
                    MigrationType::ReversibleUp,
                    Cow::Borrowed("CREATE TABLE items (id INT);"),
                    false,
                ),
                Migration::new(
                    20261206000000,
                    Cow::Borrowed("add_items"),
                    MigrationType::ReversibleDown,
                    Cow::Borrowed("DROP TABLE items;"),
                    false,
                ),
            ]),
            ignore_missing: false,
            locking: true,
            no_tx: false,
        };

        let merged = merge_migrators(&core, &app, &[])
            .await
            .expect("reversible up/down pair within app must succeed");
        assert_eq!(merged.iter().count(), 3);
    }
}

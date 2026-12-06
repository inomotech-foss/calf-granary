//! Schema migrations, read from a directory at runtime.
//!
//! The files are named `NNNN_name.sql`. Versions start at 1 and have no gaps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use tokio_postgres::{Client, GenericClient, Transaction};

/// The advisory lock that serializes concurrent migration runs.
const LOCK: i64 = 0x0067_7261_6E61_7279;

/// Creates the ledger of applied migrations.
const CREATE_LEDGER: &str = "CREATE TABLE IF NOT EXISTS schema_migration (
    version integer PRIMARY KEY,
    name text NOT NULL,
    sql text NOT NULL,
    applied_at timestamptz NOT NULL DEFAULT now()
)";

/// A schema migration.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Migration {
    /// Position in the sequence, starting at 1.
    version: i32,
    /// Name from the file name, without the version and extension.
    name: String,
    /// The SQL that the migration runs.
    sql: String,
}

impl Migration {
    /// Reads a migration file, or returns `None` for a file without the
    /// `.sql` extension.
    fn read(path: &Path) -> Result<Option<Self>, MigrationError> {
        if path.extension().is_none_or(|extension| extension != "sql") {
            return Ok(None);
        }
        let (version, name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(Self::parse_stem)
            .ok_or_else(|| MigrationError::FileName {
                path: path.to_owned(),
            })?;
        let sql = fs::read_to_string(path).map_err(|source| MigrationError::Read {
            path: path.to_owned(),
            source,
        })?;
        Ok(Some(Self {
            version,
            name: name.to_owned(),
            sql,
        }))
    }

    /// Splits a file stem like `0001_types` into its version and name.
    fn parse_stem(stem: &str) -> Option<(i32, &str)> {
        let (version, name) = stem.split_once('_')?;
        if name.is_empty() || !version.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some((version.parse().ok()?, name))
    }

    /// Runs the migration and records it in the ledger.
    async fn apply(&self, transaction: &Transaction<'_>) -> Result<(), MigrationError> {
        transaction
            .batch_execute(&self.sql)
            .await
            .map_err(|source| MigrationError::Apply {
                version: self.version,
                source,
            })?;
        transaction
            .execute(
                "INSERT INTO schema_migration (version, name, sql) VALUES ($1, $2, $3)",
                &[&self.version, &self.name, &self.sql],
            )
            .await
            .map_err(MigrationError::Ledger)?;
        tracing::info!(
            version = self.version,
            name = self.name,
            "applied migration"
        );
        Ok(())
    }
}

/// Migrations ordered by version, numbered from 1 without gaps.
#[derive(Debug)]
pub(crate) struct Migrations(BTreeMap<i32, Migration>);

impl Migrations {
    /// Reads every `.sql` file of the directory.
    pub(crate) fn load(directory: &Path) -> Result<Self, MigrationError> {
        let read_error = |source| MigrationError::Read {
            path: directory.to_owned(),
            source,
        };
        let mut migrations = Vec::new();
        for entry in fs::read_dir(directory).map_err(read_error)? {
            if let Some(migration) = Migration::read(&entry.map_err(read_error)?.path())? {
                migrations.push(migration);
            }
        }
        if migrations.is_empty() {
            return Err(MigrationError::Empty {
                path: directory.to_owned(),
            });
        }
        Self::new(migrations)
    }

    /// Orders the migrations and checks that the versions have no gaps.
    fn new(migrations: impl IntoIterator<Item = Migration>) -> Result<Self, MigrationError> {
        let mut by_version = BTreeMap::new();
        for migration in migrations {
            let version = migration.version;
            if by_version.insert(version, migration).is_some() {
                return Err(MigrationError::Duplicate { version });
            }
        }
        for (expected, &version) in (1..).zip(by_version.keys()) {
            if version != expected {
                return Err(MigrationError::Missing { version: expected });
            }
        }
        Ok(Self(by_version))
    }

    /// Applies the pending migrations and returns how many there were.
    ///
    /// The pending migrations run in one transaction with an advisory lock.
    /// Concurrent runs wait for each other, and a failure leaves the schema
    /// as it was. Fails if the database has migrations from a newer release.
    pub(crate) async fn migrate(&self, client: &mut Client) -> Result<usize, MigrationError> {
        let transaction = client.transaction().await.map_err(MigrationError::Ledger)?;
        transaction
            .execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK])
            .await
            .map_err(MigrationError::Ledger)?;
        transaction
            .batch_execute(CREATE_LEDGER)
            .await
            .map_err(MigrationError::Ledger)?;
        let applied = Applied::read(&transaction).await?;
        let plan = Plan::new(self, &applied)?;
        if let Some(&version) = plan.unknown.first() {
            return Err(MigrationError::Unknown { version });
        }
        for migration in &plan.pending {
            migration.apply(&transaction).await?;
        }
        transaction.commit().await.map_err(MigrationError::Ledger)?;
        Ok(plan.pending.len())
    }

    /// Checks that every migration was applied.
    ///
    /// Migrations from a newer release are allowed. The previous release can
    /// then run while a new one rolls out.
    pub(crate) async fn verify(&self, client: &Client) -> Result<(), MigrationError> {
        let applied = Applied::read(client).await?;
        let plan = Plan::new(self, &applied)?;
        if !plan.pending.is_empty() {
            return Err(MigrationError::Pending {
                count: plan.pending.len(),
            });
        }
        for version in plan.unknown {
            tracing::warn!(version, "the database has a migration from a newer release");
        }
        Ok(())
    }
}

/// A migration as recorded in the ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Applied {
    /// Position in the sequence.
    version: i32,
    /// Name recorded when the migration was applied.
    name: String,
    /// SQL recorded when the migration was applied.
    sql: String,
}

impl Applied {
    /// Reads the ledger. A missing ledger means that nothing was applied.
    async fn read<C: GenericClient + Sync>(client: &C) -> Result<Vec<Self>, MigrationError> {
        let exists: bool = client
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])
            .await
            .and_then(|row| row.try_get(0))
            .map_err(MigrationError::Ledger)?;
        if !exists {
            return Ok(Vec::new());
        }
        let rows = client
            .query("SELECT version, name, sql FROM schema_migration", &[])
            .await
            .map_err(MigrationError::Ledger)?;
        rows.iter()
            .map(|row| {
                Ok(Self {
                    version: row.try_get("version")?,
                    name: row.try_get("name")?,
                    sql: row.try_get("sql")?,
                })
            })
            .collect::<Result<_, _>>()
            .map_err(MigrationError::Ledger)
    }
}

/// How the migrations relate to the ledger.
#[derive(Debug, PartialEq, Eq)]
struct Plan<'a> {
    /// Migrations that the ledger doesn't list, in order.
    pending: Vec<&'a Migration>,
    /// Applied migrations that the directory doesn't have, in order.
    unknown: Vec<i32>,
}

impl<'a> Plan<'a> {
    /// Compares the migrations with the ledger.
    ///
    /// Fails if the ledger lists a migration that differs from its file.
    fn new(migrations: &'a Migrations, applied: &[Applied]) -> Result<Self, MigrationError> {
        let mut known: BTreeMap<i32, &Migration> = migrations
            .0
            .iter()
            .map(|(&version, migration)| (version, migration))
            .collect();
        let mut unknown = Vec::new();
        for record in applied {
            match known.remove(&record.version) {
                Some(migration) if migration.name == record.name && migration.sql == record.sql => {
                }
                Some(_) => {
                    return Err(MigrationError::Modified {
                        version: record.version,
                    });
                }
                None => unknown.push(record.version),
            }
        }
        unknown.sort_unstable();
        Ok(Self {
            pending: known.into_values().collect(),
            unknown,
        })
    }
}

/// Errors from applying or verifying migrations.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MigrationError {
    /// A migration failed.
    #[error("failed to apply migration {version}")]
    Apply {
        /// The migration that failed.
        version: i32,
        /// The error from Postgres.
        #[source]
        source: tokio_postgres::Error,
    },
    /// More than one file has the version.
    #[error("two migrations have version {version}")]
    Duplicate {
        /// The version.
        version: i32,
    },
    /// The directory has no migrations.
    #[error("no migrations in {path}")]
    Empty {
        /// The directory.
        path: PathBuf,
    },
    /// A `.sql` file isn't named like a migration.
    #[error("the migration file {path} isn't named NNNN_name.sql")]
    FileName {
        /// The file.
        path: PathBuf,
    },
    /// Reading or writing the ledger failed.
    #[error("failed to access the migration ledger")]
    Ledger(#[source] tokio_postgres::Error),
    /// The version after the last one, or between two others, is missing.
    #[error("migration {version} is missing")]
    Missing {
        /// The missing version.
        version: i32,
    },
    /// An applied migration differs from its file.
    #[error("applied migration {version} differs from its file")]
    Modified {
        /// The migration that differs.
        version: i32,
    },
    /// Migrations are waiting to be applied.
    #[error("pending migrations: {count}")]
    Pending {
        /// How many migrations are pending.
        count: usize,
    },
    /// Reading a migration file or the directory failed.
    #[error("failed to read {path}")]
    Read {
        /// The file or directory.
        path: PathBuf,
        /// The error from reading.
        #[source]
        source: io::Error,
    },
    /// The database has a migration that the directory doesn't have.
    #[error("the database has migration {version}, which is unknown")]
    Unknown {
        /// The unknown migration.
        version: i32,
    },
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    fn migration(version: i32, name: &str) -> Migration {
        Migration {
            version,
            name: name.to_owned(),
            sql: format!("SELECT {version}"),
        }
    }

    fn applied(migration: &Migration) -> Applied {
        Applied {
            version: migration.version,
            name: migration.name.clone(),
            sql: migration.sql.clone(),
        }
    }

    #[test]
    fn loads_the_migrations_directory() {
        let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
        let migrations = Migrations::load(&manifest_dir.join("migrations")).unwrap();
        assert_eq!(
            migrations
                .0
                .get(&1)
                .map(|migration| migration.name.as_str()),
            Some("types"),
            "the first migration creates the types"
        );
    }

    #[test]
    fn parses_file_stems() {
        assert_eq!(Migration::parse_stem("0001_types"), Some((1, "types")));
        assert_eq!(
            Migration::parse_stem("0012_two_words"),
            Some((12, "two_words"))
        );
        for stem in [
            "types",
            "0001",
            "0001_",
            "_types",
            "x001_types",
            "-001_types",
        ] {
            assert_eq!(Migration::parse_stem(stem), None, "{stem:?} is invalid");
        }
    }

    #[test]
    fn rejects_gaps_and_duplicates() {
        assert!(
            matches!(
                Migrations::new([migration(1, "first"), migration(3, "third")]),
                Err(MigrationError::Missing { version: 2 })
            ),
            "a gap is rejected"
        );
        assert!(
            matches!(
                Migrations::new([migration(2, "second")]),
                Err(MigrationError::Missing { version: 1 })
            ),
            "versions start at 1"
        );
        assert!(
            matches!(
                Migrations::new([migration(1, "first"), migration(1, "again")]),
                Err(MigrationError::Duplicate { version: 1 })
            ),
            "a duplicate is rejected"
        );
    }

    #[test]
    fn plan_lists_pending() {
        let migrations = Migrations::new([migration(1, "first"), migration(2, "second")]).unwrap();
        let plan = Plan::new(&migrations, &[applied(&migration(1, "first"))]).unwrap();
        assert_eq!(
            plan.pending,
            [&migration(2, "second")],
            "only the second migration is pending"
        );
        assert!(plan.unknown.is_empty(), "every applied migration is known");
    }

    #[test]
    fn plan_lists_unknown() {
        let migrations = Migrations::new([migration(1, "first")]).unwrap();
        let ledger = [
            applied(&migration(2, "second")),
            applied(&migration(1, "first")),
        ];
        let plan = Plan::new(&migrations, &ledger).unwrap();
        assert!(plan.pending.is_empty(), "nothing is pending");
        assert_eq!(plan.unknown, [2], "the second migration is unknown");
    }

    #[test]
    fn plan_rejects_modified() {
        let migrations = Migrations::new([migration(1, "first"), migration(2, "second")]).unwrap();
        let mut record = applied(&migration(1, "first"));
        record.sql = "SELECT 3".to_owned();
        assert!(
            matches!(
                Plan::new(&migrations, &[record]),
                Err(MigrationError::Modified { version: 1 })
            ),
            "a changed migration is rejected"
        );
    }
}

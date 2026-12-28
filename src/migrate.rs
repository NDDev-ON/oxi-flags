//! The schema of the flags, and who may use its table.
//!
//! The crate brings its own table: a project calls [`migrate`] where it migrates its own
//! database, with the role that owns its tables. The schema `flags` keeps a journal of its own, so
//! the numbers of these migrations never meet the numbers of the project.

use std::borrow::Cow;

use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::{Connection as _, PgConnection, SqlSafeStr as _};

use crate::error::FlagsError;
use crate::table;

/// The schema that holds the table of the changes and the journal of its migrations.
pub const SCHEMA: &str = "flags";

/// The journal of the migrations of this crate.
const JOURNAL: &str = "flags._sqlx_migrations";

/// Who may use the table of the flags.
///
/// The crate fixes no role name. A project names here the roles of its programs: a reader for
/// every program that asks for flags, a writer for the one that runs the commands. A writer adds
/// rows and names neither their number nor their time. Rights are added and never taken away by a
/// migration; taking one away is a statement of an operator.
///
/// ```
/// let access = oxi_flags::migrate::Access::new()
///     .reader("product_app")
///     .writer("product_sys");
/// assert_eq!(access.readers(), ["product_app"]);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Access {
    readers: Vec<String>,
    writers: Vec<String>,
}

impl Access {
    /// Nobody yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// And this role may read the changes.
    #[must_use]
    pub fn reader(mut self, role: impl Into<String>) -> Self {
        self.readers.push(role.into());
        self
    }

    /// And this role may read the changes and add one.
    #[must_use]
    pub fn writer(mut self, role: impl Into<String>) -> Self {
        self.writers.push(role.into());
        self
    }

    /// The roles that may read the changes.
    #[must_use]
    pub fn readers(&self) -> &[String] {
        &self.readers
    }

    /// The roles that may read the changes and add one.
    #[must_use]
    pub fn writers(&self) -> &[String] {
        &self.writers
    }
}

/// Brings the schema of the flags up to date and grants the named roles their rights.
///
/// Running it again changes nothing, and two programs may run it at once. A release that does not
/// know a newer migration still runs and still starts: two releases share one table while one
/// replaces the other.
pub async fn migrate(connection: &mut PgConnection, access: &Access) -> Result<(), FlagsError> {
    // Fix search_path while sqlx runs its advisory lock and migrations, then restore the caller's
    // session search_path on both success and error.
    let previous_search_path: String =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
            .fetch_one(&mut *connection)
            .await?;
    table::fix_search_path(&mut *connection).await?;

    // `run_direct` and not `run`: with `run` the future of this function cannot be sent to another
    // thread, so a program could not migrate inside a task it spawned. sqlx keeps this second
    // entry for exactly that reason.
    let migrated = migrator().run_direct(None, &mut *connection, false).await;
    let restored = sqlx::query("SELECT pg_catalog.set_config('search_path', $1, false)")
        .bind(&previous_search_path)
        .execute(&mut *connection)
        .await;
    migrated?;
    restored?;

    // The migrator of sqlx gives its lock back before this point, and two grants on one table at
    // the same moment can fail. So the grants of all programs wait for each other.
    let mut transaction = connection.begin().await?;
    let granted: Result<(), sqlx::Error> = async {
        table::fix_local_search_path(&mut transaction).await?;
        table::lock_grants(&mut transaction).await?;
        for reader in &access.readers {
            sqlx::query("SELECT flags.grant_reader($1::name)")
                .bind(reader)
                .execute(&mut *transaction)
                .await?;
        }
        for writer in &access.writers {
            sqlx::query("SELECT flags.grant_writer($1::name)")
                .bind(writer)
                .execute(&mut *transaction)
                .await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = granted {
        let _ = transaction.rollback().await;
        return Err(FlagsError::from(error));
    }
    transaction.commit().await?;
    Ok(())
}

fn migrator() -> Migrator {
    let mut migrator = Migrator::with_migrations(vec![Migration::new(
        1,
        Cow::Borrowed("changes"),
        MigrationType::Simple,
        include_str!("../migrations/0001_changes.sql").into_sql_str(),
        false,
    )]);
    migrator.create_schema(SCHEMA);
    migrator.dangerous_set_table_name(JOURNAL);
    migrator.set_ignore_missing(true);
    migrator
}

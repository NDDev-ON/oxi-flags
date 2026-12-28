//! The schema: bringing it up twice, two releases on one table, and who may connect as a reader.

use oxi_flags::changes::ValueSource;
use oxi_flags::migrate::{Access, SCHEMA, migrate};
use oxi_flags::{FlagStore, FlagValue, FlagsError, StoreOptions};
use sqlx::Connection as _;
use sqlx::PgConnection;

use crate::support::{ARRIVAL_LIMIT, Login, Postgres, READER_ROLE, TestResult, wait_for};
use crate::typed::ProjectFlags;
use crate::{changes, keys, request, set};

/// Behaviour 11, first half: migrating twice changes nothing.
#[tokio::test]
async fn migrating_twice_changes_nothing() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let before = set(&postgres, "orders.page-size", "20").await?;

    postgres.migrate().await?;
    postgres.migrate().await?;

    let mut migrator = postgres.connect(Login::Migrator).await?;
    let journal: Vec<(i64, String, bool)> =
        sqlx::query_as("SELECT version, description, success FROM flags._sqlx_migrations")
            .fetch_all(&mut migrator)
            .await?;
    assert_eq!(journal, [(1, "changes".to_owned(), true)]);
    let schemas: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname = $1")
            .bind(SCHEMA)
            .fetch_one(&mut migrator)
            .await?;
    assert_eq!(schemas, 1);
    // The journal of this crate is its own: nothing of it stands in the schema of the project.
    let foreign_journal: Option<String> =
        sqlx::query_scalar("SELECT pg_catalog.to_regclass('public._sqlx_migrations')::text")
            .fetch_one(&mut migrator)
            .await?;
    assert_eq!(foreign_journal, None);
    migrator.close().await?;

    // The record is as it was.
    let mut sys = postgres.connect(Login::Sys).await?;
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.last_change, before.change);
    assert_eq!(listing.keys[3].value, FlagValue::Integer(20));
    assert_eq!(listing.keys[3].source, ValueSource::Stored);
    sys.close().await?;

    // The rights are as they were: the API still reads, the worker still adds.
    let mut app = postgres.connect(Login::App).await?;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM flags.changes")
        .fetch_one(&mut app)
        .await?;
    app.close().await?;
    assert_eq!(seen, 1);
    let after = set(&postgres, "orders.page-size", "30").await?;
    assert_eq!(after.old, Some(FlagValue::Integer(20)));
    Ok(())
}

/// What a later release of this crate could have done to the table: one more migration in the
/// journal, a new column, values per client allowed and one of them stored.
async fn make_the_table_newer(postgres: &Postgres) -> TestResult {
    let mut migrator = postgres.connect(Login::Migrator).await?;
    for statement in [
        "INSERT INTO flags._sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (2, 'values per client', true, '\\x00', 0)",
        "ALTER TABLE flags.changes ADD COLUMN note TEXT",
        // A writer has its right column by column, so the later release grants the new one.
        "GRANT INSERT (note) ON flags.changes TO test_sys",
        "ALTER TABLE flags.changes DROP CONSTRAINT changes_subject_whole_product",
    ] {
        sqlx::query(statement).execute(&mut migrator).await?;
    }
    migrator.close().await?;
    let mut sys = postgres.connect(Login::Sys).await?;
    sqlx::query(
        "INSERT INTO flags.changes
                (flag_key, subject, value, actor, request_id, action, changed_by, reason, note)
         VALUES ('orders.page-size', 'a-client', '400', 'system:worker', 'later-release', 'flags.set',
                 'agent:later-release', 'a value for one client', 'new column')",
    )
    .execute(&mut sys)
    .await?;
    sys.close().await?;
    Ok(())
}

/// Behaviour 11, second half, the side of the table: the migration and the commands of an older
/// release go on beside a newer one. Blue and green share one database while one replaces the
/// other.
#[tokio::test]
async fn an_older_release_migrates_and_changes_on_a_newer_table() -> TestResult {
    let postgres = Postgres::migrated().await?;
    set(&postgres, "orders.page-size", "20").await?;
    make_the_table_newer(&postgres).await?;

    // The migration of this release runs and leaves the newer entry alone.
    postgres.migrate().await?;
    let mut migrator = postgres.connect(Login::Migrator).await?;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM flags._sqlx_migrations ORDER BY version")
            .fetch_all(&mut migrator)
            .await?;
    migrator.close().await?;
    assert_eq!(versions, [1, 2]);

    // It changes a key, and what it replaces is the value of the whole product, not the newer
    // row of one client.
    let mut sys = postgres.connect(Login::Sys).await?;
    let change = request("orders.page-size", Some("30"))?;
    let applied = changes::change(&mut sys, &keys()?, &change).await?;
    assert_eq!(applied.old, Some(FlagValue::Integer(20)));
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.keys[3].value, FlagValue::Integer(30));
    assert!(listing.misfits.is_empty());
    let history = changes::history(&mut sys, Some("orders.page-size"), 10).await?;
    assert_eq!(
        history.changes.len(),
        2,
        "the value of one client is no change of the product"
    );
    sys.close().await?;
    Ok(())
}

/// A role that does not exist is an error of the migration, not a silent gap.
#[tokio::test]
async fn a_role_that_does_not_exist_is_an_error_of_the_migration() -> TestResult {
    let postgres = Postgres::start().await?;
    let mut migrator = postgres.connect(Login::Migrator).await?;
    let unknown = Access::new().reader("no_such_role");
    let error = migrate(&mut migrator, &unknown)
        .await
        .err()
        .ok_or("an unknown role was granted")?;
    assert_eq!(error.code(), "flags.database");
    migrator.close().await?;
    Ok(())
}

/// Behaviour 11, second half, the side of the program: an older release starts on a newer table
/// and goes on reading it.
#[tokio::test]
async fn an_older_release_starts_on_a_newer_table() -> TestResult {
    let postgres = Postgres::migrated().await?;
    set(&postgres, "orders.page-size", "20").await?;
    make_the_table_newer(&postgres).await?;

    // This release starts, reads the value of the whole product and does not take the value of
    // one client for it.
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    assert_eq!(flags.product().orders_page_size().await, 20);
    assert!(flags.store().state().misfits.is_empty());

    let applied = set(&postgres, "orders.page-size", "30").await?;
    wait_for(flags.store(), "the change", ARRIVAL_LIMIT, |state| {
        state.last_change >= applied.change
    })
    .await?;
    assert_eq!(flags.product().orders_page_size().await, 30);

    flags.store().shutdown().await;
    Ok(())
}

/// The crate fixes no role name: the migration grants to the roles its caller names, and a login
/// that has no right on any table reads through the role it takes.
#[tokio::test]
async fn a_login_without_rights_reads_through_the_role_it_takes() -> TestResult {
    let postgres = Postgres::migrated().await?;
    set(&postgres, "api.accept-writes", "false").await?;
    let bare = postgres.address_of(Login::Bare);

    // Without the role the login reads nothing, and the start fails.
    let without_role = ProjectFlags::connect(StoreOptions::new(&bare)).await;
    assert_eq!(
        without_role.err().map(|error| error.code()),
        Some("flags.database")
    );

    let flags = ProjectFlags::connect(StoreOptions::new(&bare).with_role(READER_ROLE)).await?;
    assert!(!flags.product().api_accept_writes().await);
    let on = set(&postgres, "api.accept-writes", "true").await?;
    wait_for(flags.store(), "the change", ARRIVAL_LIMIT, |state| {
        state.last_change >= on.change
    })
    .await?;
    assert!(flags.product().api_accept_writes().await);
    flags.store().shutdown().await;
    Ok(())
}

/// A program that reads the flags must not be able to change them: the connection of the worker,
/// of the owner or of a superuser is refused as a reader.
#[tokio::test]
async fn a_connection_that_may_write_is_refused_as_a_reader() -> TestResult {
    let postgres = Postgres::migrated().await?;
    for login in [Login::Sys, Login::Migrator, Login::Bootstrap] {
        let options = StoreOptions::new(postgres.address_of(login));
        match FlagStore::connect(keys()?, options).await {
            Err(FlagsError::ReaderMayWrite { role }) => assert_eq!(role, login.name()),
            other => return Err(format!("{login:?} as a reader gave {other:?}").into()),
        }
    }

    // Taking the reading role does not hide what the login itself may do.
    postgres
        .as_bootstrap(format!(
            "GRANT {READER_ROLE} TO {} WITH INHERIT FALSE, SET TRUE",
            Login::Sys.name()
        ))
        .await?;
    let options = StoreOptions::new(postgres.address_of(Login::Sys)).with_role(READER_ROLE);
    match FlagStore::connect(keys()?, options).await {
        Err(FlagsError::ReaderMayWrite { role }) => assert_eq!(role, Login::Sys.name()),
        other => return Err(format!("the worker under the reading role gave {other:?}").into()),
    }
    Ok(())
}

/// Two programs may bring the schema up at the same moment: a blue and a green release start
/// together. Their grants wait for each other, so neither fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_programs_may_migrate_at_once() -> TestResult {
    let postgres = Postgres::start().await?;
    let mut migrating = Vec::new();
    for _ in 0..8 {
        let address = postgres.address_of(Login::Migrator);
        migrating.push(tokio::spawn(async move {
            let mut migrator = PgConnection::connect(&address).await?;
            // Each one grants, again and again, what the others grant at the same moment.
            for _ in 0..5 {
                migrate(&mut migrator, &Postgres::access()).await?;
            }
            migrator.close().await?;
            TestResult::Ok(())
        }));
    }
    for migration in migrating {
        migration.await??;
    }

    let applied = set(&postgres, "orders.page-size", "20").await?;
    assert_eq!(applied.change, 1);
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    assert_eq!(flags.product().orders_page_size().await, 20);
    flags.store().shutdown().await;
    Ok(())
}

/// A role can have a search path of its own, with a schema before the one of the system. The
/// store fixes where its statements look, so nothing of such a schema stands in for an operator
/// or a function of PostgreSQL in the reading.
#[tokio::test]
async fn a_search_path_of_the_role_does_not_bend_the_reading() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let applied = set(&postgres, "orders.page-size", "20").await?;

    // An `=` for texts that is never true, in a schema that the role of the API searches first.
    let app = Login::App.name();
    for statement in [
        "CREATE SCHEMA bent".to_owned(),
        "CREATE FUNCTION bent.never(text, text) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT false'".to_owned(),
        "CREATE OPERATOR bent.= (LEFTARG = text, RIGHTARG = text, FUNCTION = bent.never)".to_owned(),
        format!("GRANT USAGE ON SCHEMA bent TO {app}"),
        format!("ALTER ROLE {app} SET search_path = bent, pg_catalog"),
    ] {
        postgres.as_bootstrap(statement).await?;
    }

    // The path does bend a statement that takes no care: the same comparison is false here.
    let mut careless = postgres.connect(Login::App).await?;
    let equal: bool = sqlx::query_scalar("SELECT 'a'::text = 'a'::text")
        .fetch_one(&mut careless)
        .await?;
    careless.close().await?;
    assert!(
        !equal,
        "the search path of the role did not take effect, so the test proves nothing"
    );

    let flags = ProjectFlags::connect(postgres.reader()).await?;
    assert_eq!(flags.store().state().last_change, applied.change);
    assert_eq!(flags.product().orders_page_size().await, 20);
    flags.store().shutdown().await;
    Ok(())
}

/// The two columns of free text carry the mark of personal data, in the form every table of a
/// project uses, and no other column of the table has a comment.
#[tokio::test]
async fn the_free_text_columns_carry_the_mark_of_personal_data() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut migrator = postgres.connect(Login::Migrator).await?;
    let marks: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.attname::text, d.description
         FROM pg_catalog.pg_attribute AS a
         JOIN pg_catalog.pg_description AS d ON d.objoid = a.attrelid AND d.objsubid = a.attnum
         WHERE a.attrelid = 'flags.changes'::regclass
         ORDER BY a.attname",
    )
    .fetch_all(&mut migrator)
    .await?;
    migrator.close().await?;
    assert_eq!(
        marks,
        [
            ("changed_by".to_owned(), "personal: free_text".to_owned()),
            ("reason".to_owned(), "personal: free_text".to_owned()),
        ]
    );
    Ok(())
}

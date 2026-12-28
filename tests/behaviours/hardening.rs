//! Hardening regression tests for transaction safety, privilege checks, SQL constraints,
//! snapshot atomicity, search_path isolation, codegen guards, and bounded shutdown.

use std::time::{Duration, Instant};

use oxi_flags::changes::{self, Author, ChangeRequest};
use oxi_flags::migrate::{Access, migrate};
use oxi_flags::{Catalogue, CatalogueError, FlagStore, FlagsError, StoreOptions};
use sqlx::Connection as _;

use crate::support::{Line, Login, Postgres, READER_ROLE, TestResult};
use crate::{cause, keys, request, set};

/// H1: Early errors inside `changes::change` (CAS mismatch, unknown-key unset) and `migrate`
/// must flush `ROLLBACK` immediately so the advisory lock is never leaked on an idle connection.
#[tokio::test]
async fn early_errors_release_advisory_locks_on_idle_connections() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys_a = postgres.connect(Login::Sys).await?;
    let mut sys_b = postgres.connect(Login::Sys).await?;
    let catalogue = keys()?;

    // 1. Trigger CAS Expectation error on sys_a and keep sys_a open and idle.
    let stale_req = request("api.accept-writes", Some("false"))?
        .expecting(catalogue.value_from_text("api.accept-writes", "false")?);
    let err = changes::change(&mut sys_a, &catalogue, &stale_req)
        .await
        .err()
        .ok_or("expected Expectation mismatch")?;
    assert!(matches!(err, FlagsError::Expectation { .. }), "{err:?}");

    // sys_b must acquire the advisory lock and commit immediately without timing out.
    let applied = tokio::time::timeout(
        Duration::from_secs(2),
        changes::change(
            &mut sys_b,
            &catalogue,
            &request("api.accept-writes", Some("false"))?,
        ),
    )
    .await??;
    assert_eq!(applied.change, 1);

    // 2. Trigger unknown-key unset error on sys_a and keep sys_a idle.
    let unknown_unset = ChangeRequest::unset(
        "ghost.removed-key",
        &cause()?,
        Author::new("agent:test"),
        "unset unknown key",
    );
    let err = changes::change(&mut sys_a, &catalogue, &unknown_unset)
        .await
        .err()
        .ok_or("expected unknown key error")?;
    assert!(matches!(err, FlagsError::Value(_)), "{err:?}");

    let second = tokio::time::timeout(
        Duration::from_secs(2),
        changes::change(
            &mut sys_b,
            &catalogue,
            &request("orders.page-size", Some("25"))?,
        ),
    )
    .await??;
    assert_eq!(second.change, 2);

    // 3. Trigger grant failure in migrate() on mig_a and verify mig_b is not blocked.
    let mut mig_a = postgres.connect(Login::Migrator).await?;
    let mut mig_b = postgres.connect(Login::Migrator).await?;
    let bad_access = Access::new().reader("role_that_does_not_exist_for_h1");
    assert!(migrate(&mut mig_a, &bad_access).await.is_err());

    tokio::time::timeout(
        Duration::from_secs(2),
        migrate(&mut mig_b, &Postgres::access()),
    )
    .await??;

    sys_a.close().await?;
    sys_b.close().await?;
    mig_a.close().await?;
    mig_b.close().await?;
    Ok(())
}

/// H2: FlagStore must refuse readers that can reach write, owner, trigger, schema-create, or
/// sequence-update privileges via SET ROLE, ADMIN OPTION, direct grants, or ownership.
#[tokio::test]
async fn reader_privilege_guard_blocks_set_role_admin_owner_trigger_and_sequence() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;

    // 1. NOINHERIT + SET TRUE membership into writer (`Login::Sys`) on `Login::Bare`.
    postgres
        .as_bootstrap(format!(
            "GRANT {} TO {} WITH INHERIT FALSE, SET TRUE",
            Login::Sys.name(),
            Login::Bare.name()
        ))
        .await?;
    let opts = StoreOptions::new(postgres.address_of(Login::Bare)).with_role(READER_ROLE);
    assert!(
        matches!(
            FlagStore::connect(catalogue.clone(), opts).await,
            Err(FlagsError::ReaderMayWrite { .. })
        ),
        "SET ROLE reachability to writer must be refused"
    );
    postgres
        .as_bootstrap(format!(
            "REVOKE {} FROM {}",
            Login::Sys.name(),
            Login::Bare.name()
        ))
        .await?;

    // 2. ADMIN OPTION membership into writer without SET/INHERIT.
    postgres
        .as_bootstrap(format!(
            "GRANT {} TO {} WITH INHERIT FALSE, SET FALSE, ADMIN TRUE",
            Login::Sys.name(),
            Login::Bare.name()
        ))
        .await?;
    let opts = StoreOptions::new(postgres.address_of(Login::Bare)).with_role(READER_ROLE);
    assert!(
        matches!(
            FlagStore::connect(catalogue.clone(), opts).await,
            Err(FlagsError::ReaderMayWrite { .. })
        ),
        "ADMIN OPTION reachability to writer must be refused"
    );
    postgres
        .as_bootstrap(format!(
            "REVOKE {} FROM {}",
            Login::Sys.name(),
            Login::Bare.name()
        ))
        .await?;

    // 3. TRIGGER privilege on flags.changes.
    postgres
        .as_bootstrap(format!(
            "GRANT TRIGGER ON flags.changes TO {}",
            Login::App.name()
        ))
        .await?;
    assert!(
        matches!(
            FlagStore::connect(catalogue.clone(), postgres.reader()).await,
            Err(FlagsError::ReaderMayWrite { .. })
        ),
        "TRIGGER privilege on flags.changes must be refused"
    );
    postgres
        .as_bootstrap(format!(
            "REVOKE TRIGGER ON flags.changes FROM {}",
            Login::App.name()
        ))
        .await?;

    // 4. UPDATE privilege on the identity sequence.
    postgres
        .as_bootstrap(format!(
            "GRANT UPDATE ON SEQUENCE flags.changes_id_seq TO {}",
            Login::App.name()
        ))
        .await?;
    assert!(
        matches!(
            FlagStore::connect(catalogue.clone(), postgres.reader()).await,
            Err(FlagsError::ReaderMayWrite { .. })
        ),
        "sequence UPDATE privilege must be refused"
    );
    postgres
        .as_bootstrap(format!(
            "REVOKE UPDATE ON SEQUENCE flags.changes_id_seq FROM {}",
            Login::App.name()
        ))
        .await?;

    // 5. Self-revoked table owner (Login::Migrator owns flags.changes even after REVOKE ALL).
    postgres
        .as_bootstrap(format!(
            "REVOKE ALL ON flags.changes FROM {}",
            Login::Migrator.name()
        ))
        .await?;
    assert!(
        matches!(
            FlagStore::connect(
                catalogue.clone(),
                StoreOptions::new(postgres.address_of(Login::Migrator))
            )
            .await,
            Err(FlagsError::ReaderMayWrite { .. })
        ),
        "table owner must remain refused even with revoked DML grants"
    );

    // 6. Clean reader still connects cleanly.
    let store = FlagStore::connect(catalogue, postgres.reader()).await?;
    store.shutdown().await;
    Ok(())
}

/// M1: Space-padded oversized strings and tab/newline-only strings must fail SQL constraints.
#[tokio::test]
async fn padded_and_tab_only_changed_by_and_reason_are_refused() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;
    let catalogue = keys()?;
    let value = catalogue.value_from_text("api.accept-writes", "false")?;

    let padded_author = format!("abc{}", " ".repeat(250));
    let req = ChangeRequest::set(
        "api.accept-writes",
        value.clone(),
        &cause()?,
        Author::new(padded_author),
        "valid reason",
    );
    assert!(matches!(
        changes::change(&mut sys, &catalogue, &req).await,
        Err(FlagsError::ChangeRefused { .. })
    ));

    let tab_author = "\t\t\t";
    let req = ChangeRequest::set(
        "api.accept-writes",
        value.clone(),
        &cause()?,
        Author::new(tab_author),
        "valid reason",
    );
    assert!(matches!(
        changes::change(&mut sys, &catalogue, &req).await,
        Err(FlagsError::ChangeRefused { .. })
    ));

    let padded_reason = format!("ok!{}", " ".repeat(550));
    let req = ChangeRequest::set(
        "api.accept-writes",
        value.clone(),
        &cause()?,
        Author::new("agent:test"),
        padded_reason,
    );
    assert!(matches!(
        changes::change(&mut sys, &catalogue, &req).await,
        Err(FlagsError::ChangeRefused { .. })
    ));

    let newline_reason = "\n\n\n";
    let req = ChangeRequest::set(
        "api.accept-writes",
        value,
        &cause()?,
        Author::new("agent:test"),
        newline_reason,
    );
    assert!(matches!(
        changes::change(&mut sys, &catalogue, &req).await,
        Err(FlagsError::ChangeRefused { .. })
    ));

    sys.close().await?;
    Ok(())
}

/// M2 & M3: list/history/migrate remain consistent and immune to poisoned role search_path.
#[tokio::test]
async fn list_history_and_migrate_resist_poisoned_search_path() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let applied = set(&postgres, "orders.page-size", "42").await?;

    let sys_name = Login::Sys.name();
    let mig_name = Login::Migrator.name();
    for stmt in [
        "CREATE SCHEMA bent_ops".to_owned(),
        "CREATE FUNCTION bent_ops.never(text, text) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT false'".to_owned(),
        "CREATE OPERATOR bent_ops.= (LEFTARG = text, RIGHTARG = text, FUNCTION = bent_ops.never)".to_owned(),
        format!("GRANT USAGE ON SCHEMA bent_ops TO {sys_name}, {mig_name}"),
        format!("ALTER ROLE {sys_name} SET search_path = bent_ops, pg_catalog"),
        format!("ALTER ROLE {mig_name} SET search_path = bent_ops, pg_catalog"),
    ] {
        postgres.as_bootstrap(stmt).await?;
    }

    let mut mig = postgres.connect(Login::Migrator).await?;
    migrate(&mut mig, &Postgres::access()).await?;
    let restored: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(&mut mig)
        .await?;
    assert!(
        restored.contains("bent_ops"),
        "migrate() should restore caller search_path, got: {restored}"
    );
    mig.close().await?;

    let mut sys = postgres.connect(Login::Sys).await?;
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.last_change, applied.change);
    let page_size = listing
        .keys
        .iter()
        .find(|k| k.key == "orders.page-size")
        .ok_or("missing key")?;
    assert_eq!(page_size.value.to_string(), "42");

    let hist = changes::history(&mut sys, Some("orders.page-size"), 10).await?;
    assert_eq!(hist.changes.len(), 1);
    assert_eq!(hist.changes[0].change, applied.change);

    // R1: list() and history() also succeed inside an existing caller transaction and restore search_path.
    let mut outer = sys.begin().await?;
    let tx_listing = changes::list(&mut outer, &keys()?).await?;
    assert_eq!(tx_listing.last_change, applied.change);
    let tx_hist = changes::history(&mut outer, Some("orders.page-size"), 10).await?;
    assert_eq!(tx_hist.changes.len(), 1);
    let outer_path: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(&mut *outer)
        .await?;
    assert!(
        outer_path.contains("bent_ops"),
        "caller tx search_path must be restored, got: {outer_path}"
    );
    outer.rollback().await?;

    sys.close().await?;
    Ok(())
}

/// M4 & L3: Reject nested CommonMark doctest blocks, clippy-conflicting key prefixes, and zero start_timeout.
#[tokio::test]
async fn catalogue_codegen_guards_and_zero_start_timeout() -> TestResult {
    for bad_desc in [
        "> ```\n> panic!();\n> ```",
        ">     panic!();",
        "-     panic!();",
        "1.     panic!();",
    ] {
        let json = serde_json::json!({
            "flags": {
                "api.safe-flag": {
                    "flagType": "boolean",
                    "defaultValue": false,
                    "description": bad_desc,
                    "owner": "apps/api"
                }
            }
        })
        .to_string();
        assert!(
            matches!(
                Catalogue::parse(&json),
                Err(CatalogueError::Text {
                    field: "description",
                    ..
                })
            ),
            "expected rejection for description: {bad_desc:?}"
        );
    }

    for bad_key in ["into.maintenance", "from.cache"] {
        let json = serde_json::json!({
            "flags": {
                bad_key: {
                    "flagType": "boolean",
                    "defaultValue": false,
                    "description": "Valid plain text.",
                    "owner": "apps/api"
                }
            }
        })
        .to_string();
        assert!(
            matches!(
                Catalogue::parse(&json),
                Err(CatalogueError::Text { field: "name", .. })
            ),
            "expected rejection for key: {bad_key}"
        );
    }

    let opts = StoreOptions::new("postgres://user:pass@127.0.0.1:5432/db")
        .with_start_timeout(Duration::ZERO);
    assert!(matches!(
        FlagStore::connect(keys()?, opts).await,
        Err(FlagsError::Options(_))
    ));
    Ok(())
}

/// L1: FlagStore::shutdown() must return promptly even when PostgreSQL is silently hanging.
#[tokio::test]
async fn shutdown_completes_promptly_during_silent_outage() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let line = Line::to(&postgres).await?;
    let options = StoreOptions::new(line.address_of(&postgres, Login::App))
        .with_refresh_interval(Duration::from_millis(100))
        .with_read_timeout(Duration::from_secs(10));
    let store = FlagStore::connect(keys()?, options).await?;

    line.go_silent();
    // Allow refresh loop to enter reader.read() against the silent proxy.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), store.shutdown()).await?;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown took {:?} during silent outage",
        started.elapsed()
    );
    Ok(())
}

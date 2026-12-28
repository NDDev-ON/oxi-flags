//! Rows that the key file of a program does not take.

use oxi_flags::changes::{ACTION_SET, ValueSource};
use oxi_flags::{FlagValue, REFRESH_INTERVAL};
use serde_json::json;
use sqlx::{Connection as _, PgConnection};

use crate::support::{ARRIVAL_LIMIT, EventNames, Login, Postgres, TestResult, wait_for};
use crate::typed::ProjectFlags;
use crate::typed::values::OrdersConfirmation;
use crate::{TEST_ACTOR, TEST_AUTHOR, TEST_REASON, TEST_REQUEST, changes, keys, set};

/// Adds a row past the checks of the crate, as another release or a statement by hand could.
async fn insert_row(sys: &mut PgConnection, key: &str, value: &str) -> TestResult<i64> {
    let change = sqlx::query_scalar(
        "INSERT INTO flags.changes (flag_key, value, actor, request_id, action, changed_by, reason)
         VALUES ($1, $2::jsonb, $3, $4, $5, $6, $7)
         RETURNING id",
    )
    .bind(key)
    .bind(value)
    .bind(TEST_ACTOR)
    .bind(TEST_REQUEST)
    .bind(ACTION_SET.as_str())
    .bind(TEST_AUTHOR)
    .bind(TEST_REASON)
    .fetch_one(sys)
    .await?;
    Ok(change)
}

/// The table itself takes no value that could never be a flag.
#[tokio::test]
async fn the_table_takes_no_structure_and_no_value_per_client() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;

    let check_of = |refused: TestResult<i64>| {
        let error = refused.err()?;
        let database = error.downcast_ref::<sqlx::Error>()?.as_database_error()?;
        database.constraint().map(str::to_owned)
    };
    for structure in [r#"{"mode": "auto"}"#, "[1, 2]", "null"] {
        let refused = insert_row(&mut sys, "orders.confirmation", structure).await;
        assert_eq!(
            check_of(refused).as_deref(),
            Some("changes_value_plain"),
            "the table took {structure}"
        );
    }
    // Every program keeps every newest value in memory, so the table takes no value and no key
    // without an end.
    let long_text = format!("\"{}\"", "a".repeat(999));
    let refused = insert_row(&mut sys, "orders.confirmation", &long_text).await;
    assert_eq!(check_of(refused).as_deref(), Some("changes_value_length"));
    let refused = insert_row(&mut sys, &"k".repeat(201), "true").await;
    assert_eq!(
        check_of(refused).as_deref(),
        Some("changes_flag_key_length")
    );
    let per_client = sqlx::query(
        "INSERT INTO flags.changes
                (flag_key, subject, value, actor, request_id, action, changed_by, reason)
         VALUES ('orders.page-size', 'a-client', '20', $1, $2, $3, $4, $5)",
    )
    .bind(TEST_ACTOR)
    .bind(TEST_REQUEST)
    .bind(ACTION_SET.as_str())
    .bind(TEST_AUTHOR)
    .bind(TEST_REASON)
    .execute(&mut sys)
    .await;
    let refused = per_client
        .err()
        .ok_or("the table took a value for one client")?;
    assert_eq!(
        refused
            .as_database_error()
            .and_then(|error| error.constraint()),
        Some("changes_subject_whole_product")
    );

    sys.close().await?;
    Ok(())
}

/// The list of the commands names every row that fits no key, with the reason, and shows the
/// default as the value that holds.
#[tokio::test]
async fn the_list_names_the_rows_that_do_not_fit() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;
    let another_type = insert_row(&mut sys, "orders.page-size", r#""many""#).await?;
    let unknown = insert_row(&mut sys, "orders.left-the-file", "true").await?;

    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.last_change, unknown);
    assert_eq!(
        serde_json::to_value(&listing.misfits)?,
        json!([
            {
                "change": unknown,
                "key": "orders.left-the-file",
                "value": true,
                "code": "flags.unknown_key",
                "detail": "the key `orders.left-the-file` is not in the key file"
            },
            {
                "change": another_type,
                "key": "orders.page-size",
                "value": "many",
                "code": "flags.wrong_type",
                "detail": "the key `orders.page-size` takes a value of the type integer, and `\"many\"` is none"
            }
        ])
    );
    let page_size = &listing.keys[3];
    assert_eq!(page_size.value, FlagValue::Integer(50));
    assert_eq!(page_size.source, ValueSource::Default);
    assert_eq!(
        page_size.changed.as_ref().map(|last| last.change),
        Some(another_type),
        "the row that is not applied is still the last change of its key"
    );

    // A value that fits replaces the row that did not, and the key is no longer named.
    let fits = set(&postgres, "orders.page-size", "20").await?;
    assert_eq!(
        fits.old,
        Some(FlagValue::Integer(50)),
        "the default held before"
    );
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.misfits.len(), 1);
    assert_eq!(listing.misfits[0].key, "orders.left-the-file");

    sys.close().await?;
    Ok(())
}

/// Behaviour 7: a stored row that does not fit: default value and one warning.
#[tokio::test]
async fn a_stored_row_that_does_not_fit_gives_the_default_and_one_warning() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;
    let another_type = insert_row(&mut sys, "orders.page-size", r#""many""#).await?;
    let outside = insert_row(&mut sys, "orders.discount-share", "7").await?;
    let unknown = insert_row(&mut sys, "orders.left-the-file", "true").await?;
    let unlisted = insert_row(&mut sys, "orders.confirmation", r#""later""#).await?;

    let (events, _recording) = EventNames::record();
    let flags = ProjectFlags::connect(postgres.reader()).await?;

    // None of the rows is applied: every key answers the default of the key file.
    assert_eq!(flags.product().orders_page_size().await, 50);
    assert_eq!(
        flags.product().orders_discount_share().await.to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(
        flags.product().orders_confirmation().await,
        OrdersConfirmation::Manual
    );

    // The store names every one of them.
    let state = flags.store().state();
    let named: Vec<_> = state
        .misfits
        .iter()
        .map(|misfit| (misfit.change, misfit.key.as_str(), misfit.problem.code()))
        .collect();
    assert_eq!(
        named,
        [
            (unlisted, "orders.confirmation", "flags.outside_limits"),
            (outside, "orders.discount-share", "flags.outside_limits"),
            (unknown, "orders.left-the-file", "flags.unknown_key"),
            (another_type, "orders.page-size", "flags.wrong_type"),
        ]
    );
    // Three keys of this release are back at their default: that is said loudly. One row is of a
    // key that this release does not have, as happens while two releases run side by side.
    assert_eq!(
        (
            events.count("flags.misfit"),
            events.count("flags.unknown_key")
        ),
        (3, 1),
        "one line for each row at the start"
    );

    // The same rows are read again every interval, and are not warned about again.
    tokio::time::sleep(REFRESH_INTERVAL.saturating_mul(2) + REFRESH_INTERVAL / 2).await;
    assert_eq!(
        (
            events.count("flags.misfit"),
            events.count("flags.unknown_key")
        ),
        (3, 1),
        "a row is named once, not at every reading"
    );

    // A new row that does not fit is one more warning, and still not applied.
    let later = insert_row(&mut sys, "api.accept-writes", "0").await?;
    wait_for(flags.store(), "the new row", ARRIVAL_LIMIT, |state| {
        state.last_change >= later
    })
    .await?;
    assert_eq!(events.count("flags.misfit"), 4);
    assert!(flags.product().api_accept_writes().await);

    // The store and the list of the commands name the same rows.
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.misfits, flags.store().state().misfits);

    sys.close().await?;
    flags.store().shutdown().await;
    Ok(())
}

/// One stored value that this program cannot read is the fault of its key and of nothing else:
/// every program still starts and reads all other keys, and a change of the key repairs it.
#[tokio::test]
async fn a_value_that_cannot_be_read_stops_no_program_and_a_change_repairs_it() -> TestResult {
    let postgres = Postgres::migrated().await?;
    set(&postgres, "api.accept-writes", "false").await?;
    // A number that PostgreSQL takes as JSON and that is beyond the range of a JSON reader.
    let mut sys = postgres.connect(Login::Sys).await?;
    let too_large = insert_row(&mut sys, "orders.page-size", "1e400").await?;

    let (events, _recording) = EventNames::record();
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    assert!(
        !flags.product().api_accept_writes().await,
        "the other keys are read"
    );
    assert_eq!(flags.product().orders_page_size().await, 50);
    let state = flags.store().state();
    assert_eq!(state.last_change, too_large);
    assert_eq!(state.misfits.len(), 1);
    assert_eq!(state.misfits[0].problem.code(), "flags.unreadable_value");
    assert_eq!(events.count("flags.misfit"), 1);

    // The commands still work: the list names the row, the history shows it as its text.
    let listing = changes::list(&mut sys, &keys()?).await?;
    assert_eq!(listing.misfits, state.misfits);
    let history = changes::history(&mut sys, Some("orders.page-size"), 10).await?;
    assert_eq!(
        history.changes[0]
            .value
            .as_ref()
            .and_then(|value| value.as_str())
            .map(str::len),
        Some(401)
    );

    // A change of the key repairs it, and what held before was the default.
    let repaired = set(&postgres, "orders.page-size", "20").await?;
    assert_eq!(repaired.old, Some(FlagValue::Integer(50)));
    wait_for(flags.store(), "the repair", ARRIVAL_LIMIT, |state| {
        state.last_change >= repaired.change
    })
    .await?;
    assert_eq!(flags.product().orders_page_size().await, 20);
    assert!(flags.store().state().misfits.is_empty());

    sys.close().await?;
    flags.store().shutdown().await;
    Ok(())
}

//! Changing: what is refused, who may do what to the table, and what the record shows.

use oxi_flags::changes::{
    ACTION_SET, ACTION_UNSET, Author, CHANGE_WAIT, ChangeRequest, HISTORY_LIMIT_MAX, ValueSource,
};
use oxi_flags::{
    CauseSettings, FlagAction, FlagActor, FlagCause, FlagRequestId, FlagType, FlagValue,
    FlagsError, FlagsErrorKind,
};
use serde_json::json;
use sqlx::{Connection as _, PgConnection};
use uuid::Uuid;

use crate::support::{Line, Login, Postgres, TestResult};
use crate::{
    TEST_ACTOR, TEST_AUTHOR, TEST_REASON, TEST_REQUEST, cause, changes, keys, request, set,
};

async fn stored_rows(postgres: &Postgres) -> TestResult<i64> {
    let mut bootstrap = postgres.connect(Login::Bootstrap).await?;
    let rows = sqlx::query_scalar("SELECT count(*) FROM flags.changes")
        .fetch_one(&mut bootstrap)
        .await?;
    bootstrap.close().await?;
    Ok(rows)
}

/// The code PostgreSQL gave when it refused a statement.
async fn refusal_of(connection: &mut PgConnection, statement: &'static str) -> Option<String> {
    let error = sqlx::query(statement).execute(connection).await.err()?;
    Some(error.as_database_error()?.code()?.into_owned())
}

/// Adds a row by hand whose actor, request and action have these lengths. None: the table took
/// it. Otherwise the name of the check that refused it.
async fn sizes_taken(
    sys: &mut PgConnection,
    actor: usize,
    request: usize,
    action: usize,
) -> Option<String> {
    let length = |characters: usize| i32::try_from(characters).unwrap_or(i32::MAX);
    let refused = sqlx::query(
        "INSERT INTO flags.changes (flag_key, actor, request_id, action, changed_by, reason)
         VALUES ('api.accept-writes', repeat('a', $1), repeat('r', $2), repeat('c', $3),
                 'agent:by-hand', 'a test of the sizes')",
    )
    .bind(length(actor))
    .bind(length(request))
    .bind(length(action))
    .execute(sys)
    .await
    .err()?;
    let check = refused.as_database_error()?.constraint()?;
    Some(check.to_owned())
}

/// A change of `api.accept-writes` with this cause, this author and this reason.
fn switch_off(cause: &FlagCause, author: &str, reason: &str) -> ChangeRequest {
    ChangeRequest::set(
        "api.accept-writes",
        FlagValue::Boolean(false),
        cause,
        Author::new(author),
        reason,
    )
}

/// Behaviour 6: unknown key, wrong type, value outside the limits, missing author or reason:
/// refused, nothing stored.
#[tokio::test]
async fn a_change_that_does_not_fit_is_refused_and_nothing_is_stored() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    // What an operator types is refused before a statement is sent.
    assert_eq!(
        catalogue
            .value_from_text("orders.no-such-key", "1")
            .unwrap_err()
            .code(),
        "flags.unknown_key"
    );
    assert_eq!(
        catalogue
            .value_from_text("api.accept-writes", "off")
            .unwrap_err()
            .code(),
        "flags.wrong_type"
    );
    assert_eq!(
        catalogue
            .value_from_text("orders.page-size", "501")
            .unwrap_err()
            .code(),
        "flags.outside_limits"
    );

    // A caller that makes the request itself is refused the same way.
    let cause = cause()?;
    let author = || Author::new(TEST_AUTHOR);
    let made =
        |key: &str, value: FlagValue| ChangeRequest::set(key, value, &cause, author(), TEST_REASON);
    for (refused, code, kind) in [
        (
            made("orders.no-such-key", FlagValue::Boolean(false)),
            "flags.unknown_key",
            FlagsErrorKind::NotFound,
        ),
        (
            ChangeRequest::unset("orders.no-such-key", &cause, author(), TEST_REASON),
            "flags.unknown_key",
            FlagsErrorKind::NotFound,
        ),
        (
            made("api.accept-writes", FlagValue::Integer(0)),
            "flags.wrong_type",
            FlagsErrorKind::InvalidInput,
        ),
        (
            made("orders.page-size", FlagValue::Integer(501)),
            "flags.outside_limits",
            FlagsErrorKind::InvalidInput,
        ),
        (
            made("orders.confirmation", FlagValue::String("later".to_owned())),
            "flags.outside_limits",
            FlagsErrorKind::InvalidInput,
        ),
        (
            made("orders.discount-share", FlagValue::Float(f64::NAN)),
            "flags.wrong_type",
            FlagsErrorKind::InvalidInput,
        ),
        (
            made("orders.page-size", FlagValue::Integer(20)).expecting(FlagValue::Boolean(true)),
            "flags.wrong_type",
            FlagsErrorKind::InvalidInput,
        ),
    ] {
        let error = changes::change(&mut sys, &catalogue, &refused)
            .await
            .unwrap_err();
        assert_eq!(error.code(), code, "{refused:?}: {error}");
        assert_eq!(error.kind(), kind, "{refused:?}: {error}");
        assert_eq!(
            error.params().get("key"),
            Some(&json!(refused.key())),
            "{error}"
        );
    }

    // Author and reason are limited by the table itself, so the table refuses them.
    for (author, reason, field) in [
        ("", TEST_REASON, "changed_by"),
        ("   ", TEST_REASON, "changed_by"),
        ("ab", TEST_REASON, "changed_by"),
        (&*"a".repeat(201), TEST_REASON, "changed_by"),
        (TEST_AUTHOR, "", "reason"),
        (TEST_AUTHOR, "no", "reason"),
        (TEST_AUTHOR, &*"r".repeat(501), "reason"),
    ] {
        let nameless = switch_off(&cause, author, reason);
        let error = changes::change(&mut sys, &catalogue, &nameless)
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            "flags.change_refused",
            "{author:?} {reason:?}: {error}"
        );
        assert_eq!(error.kind(), FlagsErrorKind::InvalidInput);
        assert_eq!(error.params().get("field"), Some(&json!(field)), "{error}");
        // The limits stand in the table alone, and the refusal quotes them from there.
        let allowed = if field == "changed_by" { "200" } else { "500" };
        match &error {
            FlagsError::ChangeRefused { detail, .. } => assert!(
                detail.contains("the table allows") && detail.contains(allowed),
                "{detail}"
            ),
            other => return Err(format!("the table refused with {other:?}").into()),
        }
    }

    assert_eq!(
        stored_rows(&postgres).await?,
        0,
        "a refused change left a row"
    );

    // The longest author and the longest reason the table takes are taken.
    let longest = switch_off(&cause, &"a".repeat(200), &"r".repeat(500));
    changes::change(&mut sys, &catalogue, &longest).await?;
    assert_eq!(stored_rows(&postgres).await?, 1);

    sys.close().await?;
    Ok(())
}

/// Every change records who wrote it, because of which request, and what it did; the history and
/// the list show all three.
#[tokio::test]
async fn every_change_records_its_cause() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    // Each caller comes with the cause of its own work. The change keeps who and which request,
    // and names what it does itself.
    let night = FlagCause::new(
        FlagActor::system("worker")?,
        FlagRequestId::parse("night-watch-0412")?,
        FlagAction::parse("night.repair")?,
    );
    let morning = FlagCause::new(
        FlagActor::system("schedule")?,
        FlagRequestId::parse("schedule-0413")?,
        FlagAction::parse("morning.rounds")?,
    );
    let first = switch_off(&night, "agent:night-watch", "repairing double orders, #412");
    assert_eq!(first.cause().action(), &ACTION_SET);
    assert_eq!(first.cause().actor(), night.actor());
    assert_eq!(first.cause().request_id(), night.request_id());
    let second = ChangeRequest::unset(
        "api.accept-writes",
        &morning,
        Author::new("agent:morning-shift"),
        "repaired, #412",
    );
    assert_eq!(second.cause().action(), &ACTION_UNSET);
    changes::change(&mut sys, &catalogue, &first).await?;
    let unset = changes::change(&mut sys, &catalogue, &second).await?;

    let history = changes::history(&mut sys, Some("api.accept-writes"), 10)
        .await?
        .changes;
    let causes: Vec<_> = history
        .iter()
        .map(|record| {
            (
                record.actor.as_str(),
                record.request_id.as_str(),
                record.action.as_str(),
                record.changed_by.as_str(),
            )
        })
        .collect();
    assert_eq!(
        causes,
        [
            (
                "system:schedule",
                "schedule-0413",
                "flags.unset",
                "agent:morning-shift"
            ),
            (
                "system:worker",
                "night-watch-0412",
                "flags.set",
                "agent:night-watch"
            ),
        ]
    );

    let listing = changes::list(&mut sys, &catalogue).await?;
    let last = listing.keys[0]
        .changed
        .as_ref()
        .ok_or("the changed key has no last change")?;
    assert_eq!(last.change, unset.change);
    assert_eq!(
        (
            last.actor.as_str(),
            last.request_id.as_str(),
            last.action.as_str()
        ),
        ("system:schedule", "schedule-0413", "flags.unset")
    );
    assert_eq!(
        serde_json::to_value(&history[1])?,
        json!({
            "change": history[1].change,
            "key": "api.accept-writes",
            "value": false,
            "previous": null,
            "actor": "system:worker",
            "request_id": "night-watch-0412",
            "action": "flags.set",
            "changed_by": "agent:night-watch",
            "reason": "repairing double orders, #412",
            "changed_at": history[1].changed_at
        })
    );

    sys.close().await?;
    Ok(())
}

/// No change is stored without its cause: the table itself refuses a row that names no actor, no
/// request or no action, and one whose text is longer than the table takes.
#[tokio::test]
async fn the_table_takes_no_change_without_its_cause() -> TestResult {
    const NOT_NULL: &str = "23502";
    const CHECK: &str = "23514";

    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    // Validated cause types let no empty and no endless text through, so a caller of this crate
    // cannot get here. A statement by hand can, and the table holds it to the same.
    for (statement, code) in [
        (
            "INSERT INTO flags.changes (flag_key, request_id, action, changed_by, reason)
             VALUES ('api.accept-writes', 'by-hand', 'flags.unset', 'agent:by-hand', 'no actor')",
            NOT_NULL,
        ),
        (
            "INSERT INTO flags.changes (flag_key, actor, action, changed_by, reason)
             VALUES ('api.accept-writes', 'system:worker', 'flags.unset', 'agent:by-hand', 'no request')",
            NOT_NULL,
        ),
        (
            "INSERT INTO flags.changes (flag_key, actor, request_id, changed_by, reason)
             VALUES ('api.accept-writes', 'system:worker', 'by-hand', 'agent:by-hand', 'no action')",
            NOT_NULL,
        ),
        (
            "INSERT INTO flags.changes (flag_key, actor, request_id, action, changed_by, reason)
             VALUES ('api.accept-writes', 'system:worker', 'by-hand', '', 'agent:by-hand', 'an empty action')",
            CHECK,
        ),
        (
            "INSERT INTO flags.changes (flag_key, actor, request_id, action, changed_by, reason)
             VALUES ('api.accept-writes', 'system:worker', 'by-hand', repeat('a', 65), 'agent:by-hand', 'a long action')",
            CHECK,
        ),
    ] {
        assert_eq!(
            refusal_of(&mut sys, statement).await.as_deref(),
            Some(code),
            "{statement}"
        );
    }
    assert_eq!(
        stored_rows(&postgres).await?,
        0,
        "a change without its cause left a row"
    );

    // The table holds exactly the longest text allowed by `FlagCause` constants: a text of that
    // length is taken, and one character more is refused by the check of its column.
    let (actor, request, action) = (
        FlagCause::MAX_ACTOR_LEN,
        FlagCause::MAX_REQUEST_ID_LEN,
        FlagCause::MAX_ACTION_LEN,
    );
    assert_eq!(sizes_taken(&mut sys, actor, request, action).await, None);
    assert_eq!(
        sizes_taken(&mut sys, actor + 1, request, action)
            .await
            .as_deref(),
        Some("changes_actor_length")
    );
    assert_eq!(
        sizes_taken(&mut sys, actor, request + 1, action)
            .await
            .as_deref(),
        Some("changes_request_id_length")
    );
    assert_eq!(
        sizes_taken(&mut sys, actor, request, action + 1)
            .await
            .as_deref(),
        Some("changes_action_length")
    );

    // Longest validated actors and request ids go through cleanly.
    let longest_request = FlagRequestId::parse(&"r".repeat(FlagRequestId::MAX_LENGTH))?;
    let longest_system = FlagActor::system(&"w".repeat(32))?;
    let longest_actor = FlagActor::parse(&"a".repeat(FlagActor::MAX_LENGTH))?;
    for actor in [
        FlagActor::person(Uuid::now_v7())?,
        longest_system,
        longest_actor,
    ] {
        let longest = FlagCause::new(
            actor,
            longest_request.clone(),
            FlagAction::parse("tests.change")?,
        );
        changes::change(
            &mut sys,
            &catalogue,
            &switch_off(&longest, TEST_AUTHOR, TEST_REASON),
        )
        .await?;
    }
    assert_eq!(stored_rows(&postgres).await?, 4);

    sys.close().await?;
    Ok(())
}

/// While a change runs, its cause stands in the settings of the transaction, where an action log
/// trigger that tracks this table reads it. After the change the connection holds none of it.
#[tokio::test]
async fn the_cause_of_a_change_stands_in_the_settings_of_its_transaction() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;

    // What an action log does, reduced to its reading of the settings: a trigger on the table
    // that notes what the transaction says about its cause.
    let mut migrator = postgres.connect(Login::Migrator).await?;
    let note = format!(
        "CREATE FUNCTION probe.note() RETURNS trigger
             LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp
         AS $$
         BEGIN
             INSERT INTO probe.seen VALUES (
                 nullif(current_setting('{}', true), ''),
                 nullif(current_setting('{}', true), ''),
                 nullif(current_setting('{}', true), ''),
                 nullif(current_setting('audit.actor', true), '')
             );
             RETURN NULL;
         END
         $$",
        FlagCause::DEFAULT_ACTOR_SETTING,
        FlagCause::DEFAULT_REQUEST_ID_SETTING,
        FlagCause::DEFAULT_ACTION_SETTING,
    );
    for statement in [
        "CREATE SCHEMA probe".to_owned(),
        "CREATE TABLE probe.seen (actor TEXT, request_id TEXT, action TEXT, custom_actor TEXT)"
            .to_owned(),
        note,
        "CREATE TRIGGER note_the_cause AFTER INSERT ON flags.changes
             FOR EACH ROW EXECUTE FUNCTION probe.note()"
            .to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut migrator)
            .await?;
    }

    let mut sys = postgres.connect(Login::Sys).await?;
    changes::change(
        &mut sys,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await?;
    changes::change(&mut sys, &catalogue, &request("api.accept-writes", None)?).await?;

    // Custom GUC setting names are also honoured on the write transaction.
    let custom_settings = CauseSettings::new("audit.actor", "audit.request_id", "audit.action")?;
    let custom_cause = cause()?.with_settings(custom_settings);
    changes::change(
        &mut sys,
        &catalogue,
        &switch_off(&custom_cause, TEST_AUTHOR, TEST_REASON),
    )
    .await?;

    type SeenCause = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let seen: Vec<SeenCause> =
        sqlx::query_as("SELECT actor, request_id, action, custom_actor FROM probe.seen")
            .fetch_all(&mut migrator)
            .await?;
    migrator.close().await?;
    let default_row = |action: &str| {
        (
            Some(TEST_ACTOR.to_owned()),
            Some(TEST_REQUEST.to_owned()),
            Some(action.to_owned()),
            None,
        )
    };
    assert_eq!(
        seen,
        [
            default_row(ACTION_SET.as_str()),
            default_row(ACTION_UNSET.as_str()),
            (None, None, None, Some(TEST_ACTOR.to_owned())),
        ]
    );

    // The settings ended with each transaction: the next work on this connection names its own.
    let left: Option<String> = sqlx::query_scalar(
        "SELECT nullif(concat(
             current_setting($1, true), current_setting($2, true), current_setting($3, true),
             current_setting('audit.actor', true)
         ), '')",
    )
    .bind(FlagCause::DEFAULT_ACTOR_SETTING)
    .bind(FlagCause::DEFAULT_REQUEST_ID_SETTING)
    .bind(FlagCause::DEFAULT_ACTION_SETTING)
    .fetch_one(&mut sys)
    .await?;
    assert_eq!(left, None);

    sys.close().await?;
    Ok(())
}

/// Behaviour 8: the reader cannot add, and no role can change or delete.
#[tokio::test]
async fn the_reader_cannot_add_and_nobody_rewrites_the_record() -> TestResult {
    const PERMISSION_DENIED: &str = "42501";
    const REFUSED_BY_THE_TABLE: &str = "23001";
    const INSERT: &str =
        "INSERT INTO flags.changes (flag_key, value, actor, request_id, action, changed_by, reason)
         VALUES ('api.accept-writes', 'true', 'system:intruder', 'forged', 'flags.set',
                 'agent:intruder', 'a forged change')";
    const UPDATE: &str = "UPDATE flags.changes SET value = 'true'";
    const DELETE: &str = "DELETE FROM flags.changes";
    const TRUNCATE: &str = "TRUNCATE flags.changes";

    let postgres = Postgres::migrated().await?;
    set(&postgres, "api.accept-writes", "false").await?;

    // The API reads and does nothing else.
    let mut app = postgres.connect(Login::App).await?;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM flags.changes")
        .fetch_one(&mut app)
        .await?;
    assert_eq!(seen, 1);
    for statement in [INSERT, UPDATE, DELETE, TRUNCATE] {
        assert_eq!(
            refusal_of(&mut app, statement).await.as_deref(),
            Some(PERMISSION_DENIED),
            "the reader: {statement}"
        );
    }
    // It cannot hand itself the right either.
    assert_eq!(
        refusal_of(&mut app, "SELECT flags.grant_writer('test_app')")
            .await
            .as_deref(),
        Some(PERMISSION_DENIED)
    );
    assert_eq!(
        refusal_of(&mut app, "SELECT count(*) FROM flags._sqlx_migrations")
            .await
            .as_deref(),
        Some(PERMISSION_DENIED),
        "the journal of the migrations is not for a program"
    );
    app.close().await?;

    // The worker adds and rewrites nothing.
    let mut sys = postgres.connect(Login::Sys).await?;
    for statement in [UPDATE, DELETE, TRUNCATE] {
        assert_eq!(
            refusal_of(&mut sys, statement).await.as_deref(),
            Some(PERMISSION_DENIED),
            "the writer: {statement}"
        );
    }
    sys.close().await?;

    // The owner of the table and a superuser have every right, and the table still refuses.
    for login in [Login::Migrator, Login::Bootstrap] {
        let mut owner = postgres.connect(login).await?;
        for statement in [UPDATE, DELETE, TRUNCATE] {
            assert_eq!(
                refusal_of(&mut owner, statement).await.as_deref(),
                Some(REFUSED_BY_THE_TABLE),
                "{login:?}: {statement}"
            );
        }
        owner.close().await?;
    }

    // The record is as it was.
    let mut bootstrap = postgres.connect(Login::Bootstrap).await?;
    let record: Vec<(String, String, String)> =
        sqlx::query_as("SELECT flag_key, value::text, changed_by FROM flags.changes")
            .fetch_all(&mut bootstrap)
            .await?;
    bootstrap.close().await?;
    assert_eq!(
        record,
        [(
            "api.accept-writes".to_owned(),
            "false".to_owned(),
            TEST_AUTHOR.to_owned()
        )]
    );
    Ok(())
}

/// A caller that decided on what it saw is refused when another change came first.
#[tokio::test]
async fn an_expected_value_refuses_a_change_that_lost_the_race() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    // Both agents saw the default 50. The first one is faster.
    let first = request("orders.page-size", Some("20"))?.expecting(FlagValue::Integer(50));
    let second = request("orders.page-size", Some("100"))?;

    let applied = changes::change(&mut sys, &catalogue, &first).await?;
    assert_eq!(
        (applied.old, applied.new),
        (Some(FlagValue::Integer(50)), Some(FlagValue::Integer(20)))
    );

    let lost = second.clone().expecting(FlagValue::Integer(50));
    let error = changes::change(&mut sys, &catalogue, &lost)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "flags.expectation_failed");
    assert_eq!(error.kind(), FlagsErrorKind::Conflict);
    assert_eq!(
        error.to_string(),
        "`orders.page-size` is `20` and not `50`: another change came first"
    );
    assert_eq!(
        serde_json::Value::Object(error.params()),
        json!({ "key": "orders.page-size", "expected": "50", "actual": "20" })
    );
    assert_eq!(
        stored_rows(&postgres).await?,
        1,
        "the refused change left no row"
    );

    // With the value it now has, the second agent may go on.
    let informed = second.expecting(FlagValue::Integer(20));
    let applied = changes::change(&mut sys, &catalogue, &informed).await?;
    assert_eq!(
        (applied.old, applied.new),
        (Some(FlagValue::Integer(20)), Some(FlagValue::Integer(100)))
    );

    sys.close().await?;
    Ok(())
}

/// Taking a value away gives the default back, and the history shows old and new of every change.
#[tokio::test]
async fn unset_gives_the_default_back_and_the_history_shows_old_and_new() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    let set_20 = set(&postgres, "orders.page-size", "20").await?;
    let off = set(&postgres, "api.accept-writes", "false").await?;
    let set_100 = set(&postgres, "orders.page-size", "100").await?;
    let unset = changes::change(&mut sys, &catalogue, &request("orders.page-size", None)?).await?;
    assert_eq!(
        (unset.old, unset.new),
        (Some(FlagValue::Integer(100)), Some(FlagValue::Integer(50)))
    );

    let of_the_key = changes::history(&mut sys, Some("orders.page-size"), 10)
        .await?
        .changes;
    let shown: Vec<_> = of_the_key
        .iter()
        .map(|record| (record.change, record.previous.clone(), record.value.clone()))
        .collect();
    assert_eq!(
        shown,
        [
            (unset.change, Some(json!(100)), None),
            (set_100.change, Some(json!(20)), Some(json!(100))),
            (set_20.change, None, Some(json!(20))),
        ],
        "newest first, each with the value before it"
    );
    assert!(of_the_key.iter().all(|record| {
        record.key == "orders.page-size"
            && record.changed_by == TEST_AUTHOR
            && record.reason == TEST_REASON
    }));

    let of_all = changes::history(&mut sys, None, 10).await?;
    assert_eq!(of_all.limit, 10);
    assert_eq!(
        of_all
            .changes
            .iter()
            .map(|record| record.change)
            .collect::<Vec<_>>(),
        [unset.change, set_100.change, off.change, set_20.change]
    );
    let newest_two = changes::history(&mut sys, None, 2).await?.changes;
    assert_eq!(newest_two.len(), 2);
    assert_eq!(newest_two[0].change, unset.change);
    // A limit beyond the most one call gives is that most, and the answer says so.
    let beyond = changes::history(&mut sys, None, u32::MAX).await?;
    assert_eq!(beyond.limit, HISTORY_LIMIT_MAX);
    assert_eq!(beyond.changes.len(), 4);

    sys.close().await?;
    Ok(())
}

/// The list names every key of the key file with the value that holds and its last change.
#[tokio::test]
async fn the_list_names_every_key_with_its_value_and_its_last_change() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    let off = set(&postgres, "api.accept-writes", "false").await?;
    set(&postgres, "orders.page-size", "20").await?;
    let unset = changes::change(&mut sys, &catalogue, &request("orders.page-size", None)?).await?;

    let listing = changes::list(&mut sys, &catalogue).await?;
    assert_eq!(listing.last_change, unset.change);
    assert!(listing.misfits.is_empty());
    assert_eq!(
        listing
            .keys
            .iter()
            .map(|key| key.key.as_str())
            .collect::<Vec<_>>(),
        [
            "api.accept-writes",
            "orders.confirmation",
            "orders.discount-share",
            "orders.page-size"
        ]
    );

    let writes = &listing.keys[0];
    assert_eq!(writes.flag_type, FlagType::Boolean);
    assert_eq!(writes.value, FlagValue::Boolean(false));
    assert_eq!(writes.source, ValueSource::Stored);
    assert_eq!(writes.default, FlagValue::Boolean(true));
    assert_eq!(writes.owner, "apps/api");
    let last = writes
        .changed
        .as_ref()
        .ok_or("the changed key has no last change")?;
    assert_eq!(
        (last.change, last.changed_by.as_str()),
        (off.change, TEST_AUTHOR)
    );
    assert_eq!(last.changed_at, off.changed_at);

    let never_changed = &listing.keys[1];
    assert_eq!(never_changed.source, ValueSource::Default);
    assert_eq!(never_changed.changed, None);
    assert_eq!(listing.keys[2].remove_with.as_deref(), Some("#412"));

    let unset_again = &listing.keys[3];
    assert_eq!(unset_again.value, FlagValue::Integer(50));
    assert_eq!(unset_again.source, ValueSource::Default);
    assert_eq!(
        unset_again.changed.as_ref().map(|last| last.change),
        Some(unset.change),
        "the row that gave the default back is still the last change"
    );

    sys.close().await?;
    Ok(())
}

/// The writer adds a row and names neither its number nor its time. A row with a number of its
/// own choosing would hold its key for good: every later change would get a smaller number.
#[tokio::test]
async fn the_writer_names_neither_the_number_nor_the_time_of_a_change() -> TestResult {
    const PERMISSION_DENIED: &str = "42501";

    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;

    for statement in [
        "INSERT INTO flags.changes
                (id, flag_key, value, actor, request_id, action, changed_by, reason)
         OVERRIDING SYSTEM VALUE
         VALUES (9223372036854775807, 'api.accept-writes', 'false', 'system:worker', 'copied',
                 'flags.set', 'agent:copy', 'a row copied with its number')",
        "INSERT INTO flags.changes
                (flag_key, value, actor, request_id, action, changed_by, reason, changed_at)
         VALUES ('api.accept-writes', 'false', 'system:worker', 'copied', 'flags.set',
                 'agent:copy', 'a row with a time of its own', '2001-01-01T00:00:00Z')",
    ] {
        assert_eq!(
            refusal_of(&mut sys, statement).await.as_deref(),
            Some(PERMISSION_DENIED),
            "{statement}"
        );
    }
    assert_eq!(stored_rows(&postgres).await?, 0);

    // What the crate itself writes goes through, and the table gives number and time.
    let before = chrono::Utc::now();
    let applied = set(&postgres, "api.accept-writes", "false").await?;
    assert_eq!(applied.change, 1);
    assert!(applied.changed_at >= before - chrono::Duration::seconds(5));

    sys.close().await?;
    Ok(())
}

/// The time of a change is the moment it was written. Two rows of one transaction have two times;
/// with the start of the transaction as the time, a change that waited for another one would
/// carry the earlier time.
#[tokio::test]
async fn the_time_of_a_change_is_the_moment_it_was_written() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;

    let mut transaction = sys.begin().await?;
    for reason in ["the first row", "the second row"] {
        sqlx::query(
            "INSERT INTO flags.changes (flag_key, value, actor, request_id, action, changed_by, reason)
             VALUES ('api.accept-writes', 'false', $1, $2, $3, $4, $5)",
        )
        .bind(TEST_ACTOR)
        .bind(TEST_REQUEST)
        .bind(ACTION_SET.as_str())
        .bind(TEST_AUTHOR)
        .bind(reason)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("SELECT pg_sleep(0.05)")
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;

    let times: Vec<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT changed_at FROM flags.changes ORDER BY id")
            .fetch_all(&mut sys)
            .await?;
    assert_eq!(times.len(), 2);
    assert!(
        times[1] > times[0],
        "the second row was written later and says {:?} after {:?}",
        times[1],
        times[0]
    );

    sys.close().await?;
    Ok(())
}

/// A change commits by itself. Inside a transaction of its caller it would be reported before it
/// is recorded, and every other change would wait for that transaction.
#[tokio::test]
async fn a_change_inside_a_transaction_of_its_caller_is_refused() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;

    let mut transaction = sys.begin().await?;
    let inside = changes::change(
        &mut transaction,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await;
    assert_eq!(
        inside.err().map(|error| error.code()),
        Some("flags.inside_transaction")
    );
    transaction.rollback().await?;
    assert_eq!(stored_rows(&postgres).await?, 0);

    // On the same connection, outside the transaction, the change goes through.
    changes::change(
        &mut sys,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await?;
    assert_eq!(stored_rows(&postgres).await?, 1);

    sys.close().await?;
    Ok(())
}

/// A change does not wait without an end for somebody who holds the table: it gives up after its
/// limit and says that it was busy, so an urgent change is not stuck behind a slow one.
#[tokio::test]
async fn a_change_that_waits_too_long_gives_up_and_says_so() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;

    // Somebody holds the table: its owner, in a transaction that does not end.
    let mut migrator = postgres.connect(Login::Migrator).await?;
    let mut holding = migrator.begin().await?;
    sqlx::query("LOCK TABLE flags.changes IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holding)
        .await?;

    let mut sys = postgres.connect(Login::Sys).await?;
    let started = std::time::Instant::now();
    let waiting = changes::change(
        &mut sys,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await;
    let waited = started.elapsed();
    match waiting {
        Err(FlagsError::Busy { waited: limit }) => assert_eq!(limit, CHANGE_WAIT),
        other => return Err(format!("a change behind a held table gave {other:?}").into()),
    }
    assert!(
        waited >= CHANGE_WAIT && waited < CHANGE_WAIT.saturating_mul(2),
        "it gave up after {waited:?}"
    );

    // When the table is free again, the same change goes through on the same connection.
    holding.rollback().await?;
    changes::change(
        &mut sys,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await?;

    sys.close().await?;
    migrator.close().await?;
    Ok(())
}

/// A commit whose answer never comes is not reported as a failure like any other: the change may
/// be recorded, and the error says to read the history before a repeat.
#[tokio::test]
async fn a_commit_without_an_answer_is_reported_as_unconfirmed() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let line = Line::to(&postgres).await?;
    let mut sys = PgConnection::connect(&line.address_of(&postgres, Login::Sys)).await?;

    line.cut_at_the_commit();
    let error = changes::change(
        &mut sys,
        &catalogue,
        &request("api.accept-writes", Some("false"))?,
    )
    .await
    .err()
    .ok_or("a change whose commit got no answer was reported as done")?;
    assert_eq!(error.code(), "flags.unconfirmed", "{error}");
    assert_eq!(error.kind(), FlagsErrorKind::Timeout);
    assert_eq!(error.params().get("key"), Some(&json!("api.accept-writes")));
    assert!(error.to_string().contains("read the history"), "{error}");

    // The server did get the commit: the history, read as the error says, shows the change.
    let mut direct = postgres.connect(Login::Sys).await?;
    let history = changes::history(&mut direct, Some("api.accept-writes"), 10).await?;
    assert_eq!(history.changes.len(), 1);
    assert_eq!(history.changes[0].value, Some(json!(false)));
    direct.close().await?;
    Ok(())
}

/// A key that has left the key file can be put to rest: `unset` takes it while the table holds a
/// value for it. Without that, its value would be named as not applied at every start of every
/// program, and would hold at once if a later release used the name again.
#[tokio::test]
async fn a_key_that_left_the_key_file_can_be_put_to_rest() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let catalogue = keys()?;
    let mut sys = postgres.connect(Login::Sys).await?;
    sqlx::query(
        "INSERT INTO flags.changes (flag_key, value, actor, request_id, action, changed_by, reason)
         VALUES ('orders.left-the-file', 'true', $1, $2, $3, $4, 'a value of an earlier release')",
    )
    .bind(TEST_ACTOR)
    .bind(TEST_REQUEST)
    .bind(ACTION_SET.as_str())
    .bind(TEST_AUTHOR)
    .execute(&mut sys)
    .await?;
    assert_eq!(changes::list(&mut sys, &catalogue).await?.misfits.len(), 1);

    // No value can be given to such a key, and none expected of it: nothing says its type.
    let cause = cause()?;
    let author = || Author::new(TEST_AUTHOR);
    let given = ChangeRequest::set(
        "orders.left-the-file",
        FlagValue::Boolean(false),
        &cause,
        author(),
        TEST_REASON,
    );
    let expecting = ChangeRequest::unset("orders.left-the-file", &cause, author(), TEST_REASON)
        .expecting(FlagValue::Boolean(true));
    for refused in [given, expecting] {
        let error = changes::change(&mut sys, &catalogue, &refused)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "flags.unknown_key", "{refused:?}");
    }

    let rest = ChangeRequest::unset("orders.left-the-file", &cause, author(), TEST_REASON);
    let applied = changes::change(&mut sys, &catalogue, &rest).await?;
    assert_eq!(
        (applied.old, applied.new),
        (None, None),
        "the key holds nothing in this program, before and after"
    );
    assert!(
        changes::list(&mut sys, &catalogue)
            .await?
            .misfits
            .is_empty()
    );

    // Now nothing is stored for it, so there is nothing left to take away.
    let again = changes::change(&mut sys, &catalogue, &rest)
        .await
        .unwrap_err();
    assert_eq!(again.code(), "flags.unknown_key");

    sys.close().await?;
    Ok(())
}

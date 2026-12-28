//! Outages: the table cannot be read while a program runs, or when it starts.

use std::time::Duration;

use chrono::Utc;
use oxi_flags::provider::REASON_STALE;
use oxi_flags::provider::open_feature::provider::{FeatureProvider as _, ProviderStatus};
use oxi_flags::provider::open_feature::{EvaluationReason, OpenFeature};
use oxi_flags::{APPLICATION_NAME, FlagStore, FlagsError, StoreOptions};

use crate::support::{
    ARRIVAL_LIMIT, EventNames, Line, Login, OUTAGE_LIMIT, Postgres, SHORT_READ_TIMEOUT, TestResult,
    wait_for,
};
use crate::typed::ProjectFlags;
use crate::{keys, set};

/// What the official client says about the key the outage tests switch off.
async fn reason_of_accept_writes(
    store: &FlagStore,
) -> TestResult<(bool, Option<EvaluationReason>)> {
    let mut api = OpenFeature::default();
    api.set_provider(store.provider()).await;
    let details = api
        .create_client()
        .get_bool_details("api.accept-writes", None, None)
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok((details.value, details.reason))
}

/// Behaviour 4: the database goes away: values stay, state is stale. It returns: the next change
/// arrives. Here nothing is refused and nothing answers: the line to the server swallows every
/// byte, as a frozen server or a broken network does.
#[tokio::test]
async fn while_the_database_does_not_answer_the_values_stay_and_the_state_is_stale() -> TestResult {
    /// The store of this test says again after this time that it cannot read.
    const REMINDER: Duration = Duration::from_secs(2);

    let postgres = Postgres::migrated().await?;
    let line = Line::to(&postgres).await?;
    let (events, _recording) = EventNames::record();
    let options = StoreOptions::new(line.address_of(&postgres, Login::App))
        .with_read_timeout(SHORT_READ_TIMEOUT)
        .with_stale_reminder(REMINDER);
    let flags = ProjectFlags::connect(options).await?;

    let off = set(&postgres, "api.accept-writes", "false").await?;
    wait_for(flags.store(), "the change", ARRIVAL_LIMIT, |state| {
        state.last_change >= off.change
    })
    .await?;
    assert_eq!(
        reason_of_accept_writes(flags.store()).await?,
        (false, Some(EvaluationReason::Static))
    );

    line.go_silent();
    let silent_since = Utc::now();
    let stale = wait_for(flags.store(), "the stale state", OUTAGE_LIMIT, |state| {
        state.stale
    })
    .await?;
    assert_eq!(stale.last_change, off.change, "the last known number stays");
    assert!(
        !flags.product().api_accept_writes().await,
        "what was switched off must not come back on while the table cannot be read"
    );
    assert_eq!(
        reason_of_accept_writes(flags.store()).await?,
        (
            false,
            Some(EvaluationReason::Other(REASON_STALE.to_owned()))
        )
    );
    assert_eq!(flags.store().provider().status(), ProviderStatus::STALE);
    // A key nobody changed answers its default, and says that it may be out of date too.
    assert_eq!(flags.product().orders_page_size().await, 50);

    // The state says since when the values are old, and the store says again that it cannot read.
    assert!(
        stale.read_at <= silent_since,
        "the last good reading is from before the outage"
    );
    tokio::time::timeout(OUTAGE_LIMIT.saturating_mul(2), async {
        while events.count("flags.stale") < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| "the store did not say a second time that it cannot read")?;
    let later = flags.store().state();
    assert!(later.stale);
    assert_eq!(
        later.read_at, stale.read_at,
        "no reading came back, so its time stands"
    );

    line.pass_again();
    let size = set(&postgres, "orders.page-size", "77").await?;
    let fresh = wait_for(
        flags.store(),
        "the change after the outage",
        OUTAGE_LIMIT,
        |state| !state.stale && state.last_change >= size.change,
    )
    .await?;
    assert_eq!(fresh.last_change, size.change);
    assert!(fresh.read_at > silent_since);
    assert_eq!(flags.product().orders_page_size().await, 77);
    assert!(!flags.product().api_accept_writes().await);
    assert_eq!(flags.store().provider().status(), ProviderStatus::Ready);
    assert_eq!(
        events.count("flags.fresh"),
        1,
        "one line when the reading came back"
    );

    flags.store().shutdown().await;
    Ok(())
}

/// Behaviour 4 again, the other way a database goes away: it cuts the connection and refuses a
/// new one.
#[tokio::test]
async fn while_the_database_refuses_the_connection_the_values_stay_and_the_state_is_stale()
-> TestResult {
    let postgres = Postgres::migrated().await?;
    let (events, _recording) = EventNames::record();
    let flags = ProjectFlags::connect(postgres.reader()).await?;

    let off = set(&postgres, "api.accept-writes", "false").await?;
    wait_for(flags.store(), "the change", ARRIVAL_LIMIT, |state| {
        state.last_change >= off.change
    })
    .await?;

    postgres
        .as_bootstrap(format!("ALTER ROLE {} NOLOGIN", Login::App.name()))
        .await?;
    postgres
        .as_bootstrap(format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = '{APPLICATION_NAME}'"
        ))
        .await?;
    wait_for(flags.store(), "the stale state", OUTAGE_LIMIT, |state| {
        state.stale
    })
    .await?;
    assert!(!flags.product().api_accept_writes().await);

    // Changes go on while this program cannot read; it has all of them when it reads again.
    set(&postgres, "orders.page-size", "33").await?;
    let on = set(&postgres, "api.accept-writes", "true").await?;
    assert!(
        !flags.product().api_accept_writes().await,
        "nothing is guessed during the outage"
    );

    postgres
        .as_bootstrap(format!("ALTER ROLE {} LOGIN", Login::App.name()))
        .await?;
    wait_for(
        flags.store(),
        "the changes of the outage",
        OUTAGE_LIMIT,
        |state| !state.stale && state.last_change >= on.change,
    )
    .await?;
    assert!(flags.product().api_accept_writes().await);
    assert_eq!(flags.product().orders_page_size().await, 33);

    // The outage was short: one line when the reading failed, one when it came back.
    assert_eq!(events.count("flags.stale"), 1);
    assert_eq!(events.count("flags.fresh"), 1);

    flags.store().shutdown().await;
    Ok(())
}

/// Behaviour 5: no database at the start: `connect` fails, and its code says which kind of
/// failure it was, so a caller knows whether the same call can help later.
#[tokio::test]
async fn without_a_database_the_start_fails() -> TestResult {
    let postgres = Postgres::migrated().await?;
    set(&postgres, "api.accept-writes", "false").await?;
    let line = Line::to(&postgres).await?;
    let over_the_line = line.address_of(&postgres, Login::App);

    // The server does not answer: the start gives up after its limit and says so.
    line.go_silent();
    let limit = Duration::from_secs(1);
    let silent = FlagStore::connect(
        keys()?,
        StoreOptions::new(&over_the_line).with_start_timeout(limit),
    )
    .await;
    match silent {
        Err(FlagsError::StartTimeout { limit: reported }) => assert_eq!(reported, limit),
        other => return Err(format!("a start without an answer gave {other:?}").into()),
    }

    // Nothing listens at the address: the database cannot be reached, and a later call can help.
    line.take_down().await;
    let unreachable = ProjectFlags::connect(StoreOptions::new(&over_the_line)).await;
    assert_eq!(
        unreachable.err().map(|error| error.code()),
        Some("flags.unavailable")
    );

    // The server answers and refuses the login: no later call helps until somebody repairs it.
    postgres
        .as_bootstrap(format!("ALTER ROLE {} NOLOGIN", Login::App.name()))
        .await?;
    let refused = ProjectFlags::connect(postgres.reader()).await;
    assert_eq!(
        refused.err().map(|error| error.code()),
        Some("flags.database")
    );
    Ok(())
}

/// A program does not start on a database that has no table of the flags yet.
#[tokio::test]
async fn without_the_table_the_start_fails() -> TestResult {
    let postgres = Postgres::start().await?;
    let unmigrated = ProjectFlags::connect(postgres.reader()).await;
    assert_eq!(
        unmigrated.err().map(|error| error.code()),
        Some("flags.database")
    );
    Ok(())
}

/// A reading that would never happen, or never be given time, is no option of a store.
#[tokio::test]
async fn a_store_that_would_never_read_again_does_not_start() -> TestResult {
    let postgres = Postgres::migrated().await?;
    for options in [
        postgres.reader().with_refresh_interval(Duration::ZERO),
        postgres.reader().with_read_timeout(Duration::ZERO),
    ] {
        let endless = FlagStore::connect(keys()?, options).await;
        assert_eq!(
            endless.err().map(|error| error.code()),
            Some("flags.options")
        );
    }
    Ok(())
}

/// A right given by mistake does not cut a running program off from the changes: it warns and
/// goes on reading. A program that starts with that right is still refused.
#[tokio::test]
async fn a_right_given_by_mistake_does_not_cut_a_running_program_off() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let (events, _recording) = EventNames::record();
    let flags = ProjectFlags::connect(postgres.reader()).await?;

    // Somebody grants the reader too much, and the database loses the connection at night.
    postgres
        .as_bootstrap(format!(
            "GRANT INSERT (flag_key) ON flags.changes TO {}",
            Login::App.name()
        ))
        .await?;
    postgres
        .as_bootstrap(format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = '{APPLICATION_NAME}'"
        ))
        .await?;

    // The switch still works: a change made now reaches the running program.
    let off = set(&postgres, "api.accept-writes", "false").await?;
    wait_for(
        flags.store(),
        "a change after the reconnect",
        OUTAGE_LIMIT,
        |state| !state.stale && state.last_change >= off.change,
    )
    .await?;
    assert!(!flags.product().api_accept_writes().await);
    assert_eq!(
        events.count("flags.reader_may_write"),
        1,
        "the running program says loudly that it may now write"
    );

    // A program that starts now is refused, as before.
    match FlagStore::connect(keys()?, postgres.reader()).await {
        Err(FlagsError::ReaderMayWrite { role }) => assert_eq!(role, Login::App.name()),
        other => return Err(format!("a start with the right to write gave {other:?}").into()),
    }

    flags.store().shutdown().await;
    Ok(())
}

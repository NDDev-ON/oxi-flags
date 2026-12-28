//! Reading: through the official client, in two programs at once, after a late start, and after
//! many changes at once.

use std::time::Instant;

use oxi_flags::provider::open_feature::provider::{FeatureProvider as _, ProviderStatus};
use oxi_flags::provider::open_feature::{
    EvaluationContext, EvaluationErrorCode, EvaluationReason, FlagMetadataValue, OpenFeature,
    StructValue,
};
use oxi_flags::provider::{METADATA_CHANGE, PROVIDER_NAME, REASON_STALE};
use oxi_flags::{APPLICATION_NAME, FlagValue, REFRESH_INTERVAL, TenantKey};
use sqlx::{Connection as _, Row as _};

use crate::support::{ARRIVAL_LIMIT, EventNames, Login, Postgres, TestResult, wait_for};
use crate::typed::ProjectFlags;
use crate::typed::values::OrdersConfirmation;
use crate::{Applied, changes, keys, request, set};

/// Behaviour 1: the official client reads each type through our provider.
#[tokio::test]
async fn the_official_client_reads_each_type_through_our_provider() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let flags = ProjectFlags::connect(postgres.reader()).await?;

    // An API of the SDK that this test owns, with the provider of the store.
    let mut api = OpenFeature::default();
    api.set_provider(flags.store().provider()).await;
    assert_eq!(api.provider_metadata().await.name, PROVIDER_NAME);
    let client = api.create_client();

    // Nothing is stored: every key answers the default of the key file.
    assert_eq!(
        client.get_bool_value("api.accept-writes", None, None).await,
        Ok(true)
    );
    assert_eq!(
        client.get_int_value("orders.page-size", None, None).await,
        Ok(50)
    );
    assert_eq!(
        client
            .get_float_value("orders.discount-share", None, None)
            .await,
        Ok(0.0)
    );
    assert_eq!(
        client
            .get_string_value("orders.confirmation", None, None)
            .await,
        Ok("manual".to_owned())
    );
    let untouched = client
        .get_bool_details("api.accept-writes", None, None)
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(untouched.reason, Some(EvaluationReason::Default));
    assert!(untouched.flag_metadata.values.is_empty());

    set(&postgres, "api.accept-writes", "false").await?;
    set(&postgres, "orders.page-size", "20").await?;
    set(&postgres, "orders.discount-share", "0.25").await?;
    let last = set(&postgres, "orders.confirmation", "auto").await?;
    wait_for(flags.store(), "the four changes", ARRIVAL_LIMIT, |state| {
        state.last_change >= last.change
    })
    .await?;

    assert_eq!(
        client.get_bool_value("api.accept-writes", None, None).await,
        Ok(false)
    );
    assert_eq!(
        client.get_int_value("orders.page-size", None, None).await,
        Ok(20)
    );
    assert_eq!(
        client
            .get_float_value("orders.discount-share", None, None)
            .await,
        Ok(0.25)
    );
    assert_eq!(
        client
            .get_string_value("orders.confirmation", None, None)
            .await,
        Ok("auto".to_owned())
    );
    let stored = client
        .get_string_details("orders.confirmation", None, None)
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(stored.reason, Some(EvaluationReason::Static));
    assert_eq!(
        stored.flag_metadata.values.get(METADATA_CHANGE),
        Some(&FlagMetadataValue::Int(last.change)),
        "the answer names the change it comes from"
    );

    // The errors are those of the standard.
    let unknown = client
        .get_bool_value("orders.no-such-key", None, None)
        .await;
    assert_eq!(
        unknown.map_err(|error| error.code),
        Err(EvaluationErrorCode::FlagNotFound)
    );
    let another_type = client.get_bool_value("orders.page-size", None, None).await;
    assert_eq!(
        another_type.map_err(|error| error.code),
        Err(EvaluationErrorCode::TypeMismatch)
    );
    let structure = client
        .get_struct_value::<StructValue>("orders.confirmation", None, None)
        .await;
    assert_eq!(
        structure.map(|_| ()).map_err(|error| error.code),
        Err(EvaluationErrorCode::TypeMismatch)
    );

    // A store that ended reads no more. Its provider still answers, and says that the answer may
    // be out of date.
    flags.store().shutdown().await;
    assert!(flags.store().state().stale);
    let after_the_end = client
        .get_bool_details("api.accept-writes", None, None)
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(!after_the_end.value);
    assert_eq!(
        after_the_end.reason,
        Some(EvaluationReason::Other(REASON_STALE.to_owned()))
    );
    Ok(())
}

/// The typed methods of a project answer the same values, for the product and for a client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_typed_methods_answer_for_the_product_and_for_a_client() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    let tenant = TenantKey::new_v7();

    assert_eq!(flags.product().tenant(), None);
    assert_eq!(flags.for_tenant(tenant).tenant(), Some(tenant));
    assert!(flags.product().api_accept_writes().await);
    assert_eq!(flags.product().orders_page_size().await, 50);
    assert_eq!(
        flags.product().orders_discount_share().await.to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(
        flags.product().orders_confirmation().await,
        OrdersConfirmation::Manual
    );
    assert_eq!(flags.store().catalogue().len(), 4);

    set(&postgres, "api.accept-writes", "false").await?;
    set(&postgres, "orders.page-size", "20").await?;
    set(&postgres, "orders.discount-share", "0.25").await?;
    let last = set(&postgres, "orders.confirmation", "auto").await?;
    wait_for(flags.store(), "the four changes", ARRIVAL_LIMIT, |state| {
        state.last_change >= last.change
    })
    .await?;

    for view in [flags.product(), flags.for_tenant(tenant)] {
        assert!(!view.api_accept_writes().await);
        assert_eq!(view.orders_page_size().await, 20);
        assert_eq!(
            view.orders_discount_share().await.to_bits(),
            0.25_f64.to_bits()
        );
        let confirmation = view.orders_confirmation().await;
        assert_eq!(confirmation, OrdersConfirmation::Auto);
        assert_eq!(confirmation.as_str(), "auto");
    }

    // A server asks from many tasks at once: the flags go into another task, and so do the
    // answers that are still on their way.
    let shared = flags.clone();
    let from_another_task = tokio::spawn(async move {
        (
            shared.product().api_accept_writes().await,
            shared.for_tenant(tenant).orders_page_size().await,
        )
    });
    assert_eq!(from_another_task.await?, (false, 20));

    // The client is named in the way of the standard: an official client with the same context
    // gets the same answer.
    let mut api = OpenFeature::default();
    api.set_provider(flags.store().provider()).await;
    let context = EvaluationContext::default().with_targeting_key(tenant.to_string());
    assert_eq!(
        api.create_client()
            .get_int_value("orders.page-size", Some(&context), None)
            .await,
        Ok(20)
    );

    flags.store().shutdown().await;
    Ok(())
}

/// Behaviour 2: two running stores see a change without a restart, within about two seconds:
/// after at most the wait between two readings and the time of one reading.
#[tokio::test]
async fn two_running_programs_see_a_change_without_a_restart() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let api = ProjectFlags::connect(postgres.reader()).await?;
    let worker = ProjectFlags::connect(postgres.reader()).await?;
    assert!(api.product().api_accept_writes().await);
    assert!(worker.product().api_accept_writes().await);

    let applied = set(&postgres, "api.accept-writes", "false").await?;
    let changed_at = Instant::now();
    assert_eq!(applied.old, Some(FlagValue::Boolean(true)));
    assert_eq!(applied.new, Some(FlagValue::Boolean(false)));

    for program in [&api, &worker] {
        wait_for(program.store(), "the change", ARRIVAL_LIMIT, |state| {
            state.last_change >= applied.change
        })
        .await?;
        assert!(!program.product().api_accept_writes().await);
    }
    assert!(
        changed_at.elapsed() <= ARRIVAL_LIMIT,
        "both programs had the change after {:?}; they read every {REFRESH_INTERVAL:?}",
        changed_at.elapsed()
    );

    api.store().shutdown().await;
    worker.store().shutdown().await;
    Ok(())
}

/// Behaviour 3: a store that starts after ten changes has the current values.
#[tokio::test]
async fn a_program_that_starts_after_ten_changes_has_the_current_values() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut last_change = 0;
    for size in 1..=8 {
        last_change = set(&postgres, "orders.page-size", &size.to_string())
            .await?
            .change;
    }
    set(&postgres, "api.accept-writes", "false").await?;
    // The tenth change takes a stored value away again.
    let mut sys = postgres.connect(Login::Sys).await?;
    let unset = request("api.accept-writes", None)?;
    let tenth = changes::change(&mut sys, &keys()?, &unset).await?;
    sys.close().await?;
    assert_eq!(tenth.change, last_change + 2);

    let late = ProjectFlags::connect(postgres.reader()).await?;
    // No waiting: the first reading is the start.
    assert_eq!(late.store().state().last_change, tenth.change);
    assert_eq!(late.product().orders_page_size().await, 8);
    assert!(
        late.product().api_accept_writes().await,
        "the unset key is back at its default"
    );

    late.store().shutdown().await;
    Ok(())
}

/// Behaviour 9: twenty parallel changes, and every reader ends with the newest row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_twenty_changes_at_once_every_reader_has_the_newest_row() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let first = ProjectFlags::connect(postgres.reader()).await?;
    let second = ProjectFlags::connect(postgres.reader()).await?;

    let mut writers = Vec::new();
    for size in 101..=120 {
        writers.push(tokio::spawn(set_page_size(
            postgres.address_of(Login::Sys),
            size,
        )));
    }
    let mut applied = Vec::new();
    for writer in writers {
        applied.push(writer.await??);
    }
    applied.sort_by_key(|change| change.change);

    // The changes ran one after the other: each replaced the value of the one before it.
    assert_eq!(applied.len(), 20);
    assert_eq!(applied[0].old, Some(FlagValue::Integer(50)));
    for pair in applied.windows(2) {
        assert_eq!(pair[1].change, pair[0].change + 1);
        assert_eq!(pair[1].old, pair[0].new, "change {}", pair[1].change);
    }

    let mut bootstrap = postgres.connect(Login::Bootstrap).await?;
    let newest =
        sqlx::query("SELECT id, value::text AS value FROM flags.changes ORDER BY id DESC LIMIT 1")
            .fetch_one(&mut bootstrap)
            .await?;
    bootstrap.close().await?;
    let newest_change: i64 = newest.try_get("id")?;
    let newest_size: i64 = newest.try_get::<String, _>("value")?.parse()?;
    assert_eq!(applied[19].change, newest_change);
    assert_eq!(applied[19].new, Some(FlagValue::Integer(newest_size)));

    for program in [&first, &second] {
        wait_for(
            program.store(),
            "the newest change",
            ARRIVAL_LIMIT,
            |state| state.last_change >= newest_change,
        )
        .await?;
        assert_eq!(program.product().orders_page_size().await, newest_size);
        assert_eq!(program.store().state().last_change, newest_change);
    }

    first.store().shutdown().await;
    second.store().shutdown().await;
    Ok(())
}

/// One of the parallel changes: a connection of its own, as one worker among several has.
async fn set_page_size(sys_address: String, size: i64) -> TestResult<Applied> {
    let mut sys = sqlx::PgConnection::connect(&sys_address).await?;
    let change = request("orders.page-size", Some(&size.to_string()))?;
    let applied = changes::change(&mut sys, &keys()?, &change).await?;
    sys.close().await?;
    Ok(applied)
}

/// How many reading connections of this crate the server has.
async fn reading_connections(postgres: &Postgres) -> TestResult<i64> {
    let mut bootstrap = postgres.connect(Login::Bootstrap).await?;
    let count =
        sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name = $1")
            .bind(APPLICATION_NAME)
            .fetch_one(&mut bootstrap)
            .await?;
    bootstrap.close().await?;
    Ok(count)
}

/// A store whose reading is gone never gives old answers as fresh ones. The way there that an
/// agent takes by accident: `connect` on a runtime that lives only for the start, and the serving
/// on another one.
#[test]
fn a_store_whose_runtime_went_away_says_that_its_values_may_be_old() -> TestResult {
    let starting = tokio::runtime::Runtime::new()?;
    let (postgres, flags) = starting.block_on(async {
        let postgres = Postgres::migrated().await?;
        set(&postgres, "api.accept-writes", "false").await?;
        let flags = ProjectFlags::connect(postgres.reader()).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((postgres, flags))
    })?;
    let while_it_read = flags.store().state();
    assert!(!while_it_read.stale);

    // The runtime of the start ends, and the reading of the store ends with it.
    drop(starting);
    let after = flags.store().state();
    assert!(
        after.stale,
        "the reading is gone and the state says fresh: {after:?}"
    );
    assert_eq!(after.last_change, while_it_read.last_change);
    assert_eq!(flags.store().provider().status(), ProviderStatus::STALE);

    // The values stay as they were, and every answer says that it may be out of date.
    let serving = tokio::runtime::Runtime::new()?;
    serving.block_on(async {
        assert!(!flags.product().api_accept_writes().await);
        let mut api = OpenFeature::default();
        api.set_provider(flags.store().provider()).await;
        let details = api
            .create_client()
            .get_bool_details("api.accept-writes", None, None)
            .await
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(
            details.reason,
            Some(EvaluationReason::Other(REASON_STALE.to_owned()))
        );
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })?;
    drop(postgres);
    Ok(())
}

/// A store that is dropped without `shutdown` ends its reading and closes its connection, and
/// whoever waits for its news learns that none will come.
#[tokio::test]
async fn a_store_that_is_dropped_ends_its_reading() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    let mut news = flags.store().watch();
    assert_eq!(reading_connections(&postgres).await?, 1);

    // A change comes as news, without the waiter asking again and again.
    let applied = set(&postgres, "api.accept-writes", "false").await?;
    let state = tokio::time::timeout(ARRIVAL_LIMIT, news.next())
        .await?
        .ok_or("the store ended while it was held")?;
    assert_eq!(state.last_change, applied.change);
    assert!(!state.stale);

    drop(flags);
    // The last news says that the values are no longer read, and then there is no more.
    let last = tokio::time::timeout(ARRIVAL_LIMIT, news.next()).await?;
    assert!(last.is_some_and(|state| state.stale));
    assert_eq!(
        tokio::time::timeout(ARRIVAL_LIMIT, news.next()).await?,
        None
    );

    let closed = tokio::time::timeout(ARRIVAL_LIMIT, async {
        while reading_connections(&postgres).await? > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        TestResult::Ok(())
    })
    .await;
    assert!(
        matches!(closed, Ok(Ok(()))),
        "the reading connection of a dropped store stayed open"
    );
    Ok(())
}

/// A key that the store does not know answers the default it was declared with, and the store
/// says so once for each such key. The generated code cannot get there; a key declared by hand
/// can.
#[tokio::test]
async fn a_key_without_an_answer_holds_its_declared_default_and_is_named_once() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let (events, _recording) = EventNames::record();
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    let view = flags.store().product();

    let by_hand = oxi_flags::Key::declared("orders.declared-by-hand", true);
    let another = oxi_flags::Key::declared("orders.another-by-hand", 7_i64);
    assert_eq!(by_hand.name(), "orders.declared-by-hand");
    for _ in 0..3 {
        assert!(view.boolean(&by_hand).await);
        assert_eq!(view.integer(&another).await, 7);
    }
    assert_eq!(
        events.count("flags.fallback"),
        2,
        "one line for each key, however often it is asked"
    );

    flags.store().shutdown().await;
    Ok(())
}

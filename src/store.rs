//! The store of a running program: all values in memory, read again from the table.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use open_feature::{Client, EvaluationContext, EvaluationError, OpenFeature};
use serde::Serialize;
use sqlx::postgres::PgConnectOptions;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::catalogue::Catalogue;
use crate::cause::TenantKey;
use crate::error::FlagsError;
use crate::provider::FlagsProvider;
use crate::refresh::{self, Feed, Pace, Reader};
use crate::snapshot::{Misfit, Snapshot};

/// How long a program waits between two readings of the table.
///
/// A change that is committed reaches a running program after at most this wait and the time of
/// one reading: "within about two seconds".
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// How long one reading may take, with a new connection when the old one was lost. A reading
/// that takes longer is given up, and the values count as possibly out of date.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the first reading may take before the start fails.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a store that cannot read the table says so again, with the age of its values.
pub const STALE_REMINDER: Duration = Duration::from_secs(300);

/// A key of the key file with its default, as the generated code of a project declares it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key<T> {
    name: &'static str,
    default: T,
}

impl<T> Key<T> {
    /// Declares a key. Only the code that the generator of this crate writes calls this: a key
    /// declared by hand is in no key file, so the store does not know it and answers its default.
    #[doc(hidden)]
    #[must_use]
    pub const fn declared(name: &'static str, default: T) -> Self {
        Self { name, default }
    }

    /// The name of the key.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

/// How a store connects and how often it reads.
#[derive(Clone)]
pub struct StoreOptions {
    database_url: String,
    role: Option<String>,
    refresh_interval: Duration,
    read_timeout: Duration,
    start_timeout: Duration,
    stale_reminder: Duration,
}

impl StoreOptions {
    /// Options for the database at this address. The login must be able to read the table of the
    /// flags, itself or through the role of [`with_role`](Self::with_role), and must not be able
    /// to change it.
    ///
    /// The address leads to the server itself. The connection takes its role and a read-only mode
    /// for its whole session, which a pooler that shares server connections between transactions
    /// would lose or hand to another program.
    #[must_use]
    pub fn new(database_url: impl Into<String>) -> Self {
        Self {
            database_url: database_url.into(),
            role: None,
            refresh_interval: REFRESH_INTERVAL,
            read_timeout: READ_TIMEOUT,
            start_timeout: START_TIMEOUT,
            stale_reminder: STALE_REMINDER,
        }
    }

    /// The role the reading connection takes after it has logged in, for a login that has no
    /// right on any table itself.
    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    /// Another wait between two readings than [`REFRESH_INTERVAL`].
    #[must_use]
    pub const fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval;
        self
    }

    /// Another limit for one reading than [`READ_TIMEOUT`].
    #[must_use]
    pub const fn with_read_timeout(mut self, limit: Duration) -> Self {
        self.read_timeout = limit;
        self
    }

    /// Another limit for the first reading than [`START_TIMEOUT`].
    #[must_use]
    pub const fn with_start_timeout(mut self, limit: Duration) -> Self {
        self.start_timeout = limit;
        self
    }

    /// Another time than [`STALE_REMINDER`] after which a store that cannot read says so again.
    #[must_use]
    pub const fn with_stale_reminder(mut self, every: Duration) -> Self {
        self.stale_reminder = every;
        self
    }
}

impl fmt::Debug for StoreOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The address holds a password, so it never reaches a log line.
        f.debug_struct("StoreOptions")
            .field("role", &self.role)
            .field("refresh_interval", &self.refresh_interval)
            .field("read_timeout", &self.read_timeout)
            .field("start_timeout", &self.start_timeout)
            .field("stale_reminder", &self.stale_reminder)
            .finish_non_exhaustive()
    }
}

/// What a store knows about the table right now.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct StoreState {
    /// The number of the last change the store has read. A caller that made a change waits for
    /// its number here to know that this program has it.
    pub last_change: i64,
    /// The values may be out of date. The last reading failed, or the reading has ended, or no
    /// reading came back for longer than a healthy store ever waits. The values are the last
    /// known ones.
    pub stale: bool,
    /// When the table was last read. With `stale` it says for how long the values have been old.
    pub read_at: DateTime<Utc>,
    /// Rows that the key file of this program does not take.
    pub misfits: Vec<Misfit>,
}

impl StoreState {
    fn of(feed: &Feed) -> Self {
        let current = feed.current();
        Self {
            last_change: current.snapshot.last_change(),
            stale: current.stale,
            read_at: current.read_at,
            misfits: current.snapshot.misfits().to_vec(),
        }
    }
}

/// The news of a store, for code that waits for a change instead of asking again and again.
#[derive(Debug, Clone)]
pub struct StateChanges {
    feed: Feed,
    snapshots: watch::Receiver<Arc<Snapshot>>,
}

impl StateChanges {
    /// Waits until the store knows something new and gives its state. None: the reading of the
    /// store has ended, and nothing new will come.
    pub async fn next(&mut self) -> Option<StoreState> {
        self.snapshots.changed().await.ok()?;
        Some(StoreState::of(&self.feed))
    }
}

struct Inner {
    catalogue: Arc<Catalogue>,
    feed: Feed,
    #[cfg(feature = "sdk")]
    provider: FlagsProvider,
    client: Client,
    // The client reads the provider through the registry of this instance.
    _api: OpenFeature,
    stop: watch::Sender<bool>,
    reading: Mutex<Option<JoinHandle<()>>>,
    fallbacks_reported: Mutex<HashSet<&'static str>>,
}

/// The flags of one running program.
///
/// It keeps every value in memory and reads the table again every [`REFRESH_INTERVAL`], so asking
/// for a flag never touches the database. Cloning is cheap and gives the same store.
///
/// The reading runs as a task of the runtime that [`FlagStore::connect`] was called on, so the
/// store belongs on the runtime that serves the program. On a runtime that ends, the reading ends
/// with it, and the store says that its values may be out of date.
#[cfg_attr(
    not(feature = "sdk"),
    doc = "\nWithout the feature `sdk` neither the provider nor the SDK is part of the interface:\n\n```compile_fail\nuse oxi_flags::provider::FlagsProvider;\n```"
)]
#[derive(Clone)]
pub struct FlagStore {
    inner: Arc<Inner>,
}

impl fmt::Debug for FlagStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagStore")
            .field("keys", &self.inner.catalogue.len())
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl FlagStore {
    /// Reads the table once and goes on reading it in the background.
    ///
    /// The start fails when the table cannot be read. A program that began with the defaults would
    /// switch back on what a change had switched off. It also fails when the connection could
    /// change the flags: the program that reads them must not be the one that may write them.
    pub async fn connect(catalogue: Catalogue, options: StoreOptions) -> Result<Self, FlagsError> {
        if options.refresh_interval.is_zero() {
            return Err(FlagsError::Options(
                "the time between two readings must be longer than nothing",
            ));
        }
        if options.read_timeout.is_zero() {
            return Err(FlagsError::Options("a reading must be given some time"));
        }
        if options.start_timeout.is_zero() {
            return Err(FlagsError::Options(
                "the first reading must be given some time",
            ));
        }
        let pace = Pace {
            interval: options.refresh_interval,
            read_timeout: options.read_timeout,
            stale_reminder: options.stale_reminder,
        };
        let connect_options = PgConnectOptions::from_str(&options.database_url)?;
        let catalogue = Arc::new(catalogue);
        let mut reader = Reader::new(connect_options, options.role);
        let reading = reader
            .read(options.start_timeout)
            .await
            .map_err(refresh::ReadFailure::into_start_error)?;

        let first = Snapshot::from_reading(&catalogue, &reading);
        let mut reported = HashSet::new();
        refresh::report_misfits(first.misfits(), &mut reported);

        let (feed, snapshots, last_good) = refresh::feed(first, pace);
        let (stop, stopped) = watch::channel(false);
        let reading = tokio::spawn(refresh::run(
            reader,
            Arc::clone(&catalogue),
            snapshots,
            last_good,
            stopped,
            pace,
            reported,
        ));

        // An instance of the API of its own, not the one of the whole process: two stores in one
        // process, as in tests, share nothing.
        let provider = FlagsProvider::new(Arc::clone(&catalogue), feed.clone());
        let mut api = OpenFeature::default();
        #[cfg(feature = "sdk")]
        let kept = provider.clone();
        api.set_provider(provider).await;
        let client = api.create_client();

        Ok(Self {
            inner: Arc::new(Inner {
                catalogue,
                feed,
                #[cfg(feature = "sdk")]
                provider: kept,
                client,
                _api: api,
                stop,
                reading: Mutex::new(Some(reading)),
                fallbacks_reported: Mutex::new(HashSet::new()),
            }),
        })
    }

    /// The values for the whole product, where no client is known.
    #[must_use]
    pub fn product(&self) -> FlagView<'_> {
        FlagView {
            store: self,
            tenant: None,
            context: EvaluationContext::default(),
        }
    }

    /// The values on behalf of one client.
    ///
    /// Today they are those of the whole product. The client stands in the evaluation context of
    /// the standard as its targeting key, so a value per client later changes no caller. The
    /// client comes from the verified token of a request, never from what a browser sends.
    #[must_use]
    pub fn for_tenant(&self, tenant: TenantKey) -> FlagView<'_> {
        FlagView {
            store: self,
            tenant: Some(tenant),
            context: EvaluationContext::default().with_targeting_key(tenant.to_string()),
        }
    }

    /// The provider of this store, for an API or a client of the OpenFeature SDK that code
    /// outside the generated methods already holds. See [`provider`](crate::provider) for what
    /// the feature `sdk` promises and what not.
    #[cfg(feature = "sdk")]
    #[must_use]
    pub fn provider(&self) -> FlagsProvider {
        self.inner.provider.clone()
    }

    /// The keys this store answers.
    #[must_use]
    pub fn catalogue(&self) -> &Catalogue {
        &self.inner.catalogue
    }

    /// What the store knows about the table right now.
    #[must_use]
    pub fn state(&self) -> StoreState {
        StoreState::of(&self.inner.feed)
    }

    /// The news of the store from now on.
    #[must_use]
    pub fn watch(&self) -> StateChanges {
        StateChanges {
            feed: self.inner.feed.clone(),
            snapshots: self.inner.feed.changes(),
        }
    }

    /// Ends the reading and closes its connection. The values stay as they are and are marked as
    /// possibly out of date, for whoever still asks. Without this call the reading ends by itself
    /// when the last copy of the store is dropped.
    pub async fn shutdown(&self) {
        // Nobody listening means the reading has ended already.
        let _ = self.inner.stop.send(true);
        let reading = self
            .inner
            .reading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(reading) = reading {
            // The task ends by the signal above; a panic inside it has nothing left to stop.
            let _ = reading.await;
        }
    }

    /// The official client did not answer a key. With keys from the generated code this cannot
    /// happen, so it is said once for each key and the default of the key holds.
    fn report_fallback(&self, key: &'static str, error: &EvaluationError) {
        let first = self
            .inner
            .fallbacks_reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        if first {
            tracing::error!(
                name: "flags.fallback",
                key,
                code = %error.code,
                "a key has no answer from the provider; its declared default holds"
            );
        }
    }
}

/// The values of the keys for one subject: the whole product or one client.
///
/// The generated code of a project wraps a view and gives every key of the key file one typed
/// method. Each answer comes through the official client of the OpenFeature SDK.
///
/// A key of the key file compiles. The file below is what the generator writes for the key file
/// of the tests of this crate:
///
/// ```
/// mod flags {
///     include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/flags.rs"));
/// }
///
/// async fn writes_are_accepted(flags: &flags::ProjectFlags) -> bool {
///     flags.product().api_accept_writes().await
/// }
/// ```
///
/// A key that is not in the file has no method, so the same code with another name does not:
///
/// ```compile_fail
/// mod flags {
///     include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/flags.rs"));
/// }
///
/// async fn everything_is_accepted(flags: &flags::ProjectFlags) -> bool {
///     flags.product().api_accept_everything().await
/// }
/// ```
pub struct FlagView<'a> {
    store: &'a FlagStore,
    tenant: Option<TenantKey>,
    context: EvaluationContext,
}

impl FlagView<'_> {
    /// The client these values are asked for. None: the whole product.
    #[must_use]
    pub const fn tenant(&self) -> Option<TenantKey> {
        self.tenant
    }

    /// The value of a boolean key.
    pub async fn boolean(&self, key: &Key<bool>) -> bool {
        let answer = self
            .client()
            .get_bool_value(key.name, Some(&self.context), None);
        match answer.await {
            Ok(value) => value,
            Err(error) => {
                self.store.report_fallback(key.name, &error);
                key.default
            }
        }
    }

    /// The value of an integer key.
    pub async fn integer(&self, key: &Key<i64>) -> i64 {
        let answer = self
            .client()
            .get_int_value(key.name, Some(&self.context), None);
        match answer.await {
            Ok(value) => value,
            Err(error) => {
                self.store.report_fallback(key.name, &error);
                key.default
            }
        }
    }

    /// The value of a float key.
    pub async fn float(&self, key: &Key<f64>) -> f64 {
        let answer = self
            .client()
            .get_float_value(key.name, Some(&self.context), None);
        match answer.await {
            Ok(value) => value,
            Err(error) => {
                self.store.report_fallback(key.name, &error);
                key.default
            }
        }
    }

    /// The value of a string key.
    pub async fn string(&self, key: &Key<&'static str>) -> String {
        let answer = self
            .client()
            .get_string_value(key.name, Some(&self.context), None);
        match answer.await {
            Ok(value) => value,
            Err(error) => {
                self.store.report_fallback(key.name, &error);
                key.default.to_owned()
            }
        }
    }

    fn client(&self) -> &Client {
        &self.store.inner.client
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_of_the_database_never_reaches_a_debug_line() {
        let options = StoreOptions::new("postgres://app:a-password@db.example.invalid/product")
            .with_role("flags_reader");
        let shown = format!("{options:?}");
        assert!(!shown.contains("a-password"), "{shown}");
        assert!(!shown.contains("db.example.invalid"), "{shown}");
        assert!(shown.contains("flags_reader"), "{shown}");
    }
}

//! The reading of the table, again and again, on a connection of its own.
//!
//! No signal tells a program that a key changed: a signal can get lost, and then a repeated
//! reading is needed anyway. So the repeated reading is the whole mechanism. The connection is
//! not one of the pool of the requests: when requests use up the pool, a switch still arrives.
//!
//! The connection takes a role and a read-only mode for its whole session, so it must be a
//! connection of its own to the server. Behind a pooler that hands one server connection to many
//! programs between transactions, the store does not work.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection as _, PgConnection};
use tokio::sync::watch;

use crate::catalogue::{Catalogue, ValueError};
use crate::error::FlagsError;
use crate::snapshot::{Misfit, Snapshot};
use crate::table::{self, TableReading};

/// The name the reading connection of every store carries in `pg_stat_activity`, for an operator
/// who looks for it there.
pub const APPLICATION_NAME: &str = "oxi-flags";

/// When the last reading came back with the table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GoodReading {
    at: DateTime<Utc>,
    moment: Instant,
}

impl GoodReading {
    fn now() -> Self {
        Self {
            at: Utc::now(),
            moment: Instant::now(),
        }
    }
}

/// What the reading and those who ask a store share: the values, and when they were last read.
///
/// The time stands beside the values and not in them, so a reading that finds nothing new wakes
/// nobody who waits for a change.
#[derive(Debug, Clone)]
pub(crate) struct Feed {
    snapshots: watch::Receiver<Arc<Snapshot>>,
    last_good: Arc<Mutex<GoodReading>>,
    stale_after: Duration,
}

/// The values of a store at the moment somebody asks, and how far they can be trusted.
#[derive(Debug, Clone)]
pub(crate) struct Current {
    pub snapshot: Arc<Snapshot>,
    /// The values may be out of date: the last reading failed, or the reading has ended, or no
    /// reading came back for longer than a healthy store ever waits.
    pub stale: bool,
    /// When the table was last read.
    pub read_at: DateTime<Utc>,
}

impl Feed {
    pub(crate) fn current(&self) -> Current {
        let snapshot = Arc::clone(&self.snapshots.borrow());
        let last_good = *self
            .last_good
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A reading that is gone says nothing any more: its task ended or panicked, or the
        // runtime it ran on went away. Then the channel is closed, and its last value is all
        // there is. A reading that hangs keeps the channel open and is seen by its age.
        let ended = self.snapshots.has_changed().is_err();
        Current {
            stale: snapshot.is_stale() || ended || last_good.moment.elapsed() > self.stale_after,
            read_at: last_good.at,
            snapshot,
        }
    }

    pub(crate) fn changes(&self) -> watch::Receiver<Arc<Snapshot>> {
        let mut snapshots = self.snapshots.clone();
        snapshots.mark_unchanged();
        snapshots
    }
}

/// How a store reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// The wait between two readings.
    pub interval: Duration,
    /// The time one reading may take, with a new connection when the old one was lost.
    pub read_timeout: Duration,
    /// How often a store that cannot read says so again.
    pub stale_reminder: Duration,
}

impl Pace {
    /// A healthy store has a good reading at least this often: one wait, one reading, and one
    /// more wait for a host that is slow.
    const fn stale_after(self) -> Duration {
        self.interval
            .saturating_mul(2)
            .saturating_add(self.read_timeout)
    }
}

/// The one connection that reads the table. It is opened again when it was lost.
pub(crate) struct Reader {
    options: PgConnectOptions,
    role: Option<String>,
    connection: Option<PgConnection>,
    /// The first connection of a store refuses a role that may write. A later one warns.
    started: bool,
}

impl Reader {
    pub(crate) fn new(options: PgConnectOptions, role: Option<String>) -> Self {
        Self {
            options: options.application_name(APPLICATION_NAME),
            role,
            connection: None,
            started: false,
        }
    }

    /// Reads the whole table within `limit`. After a failure or a reading that took too long the
    /// connection is thrown away: nobody knows in which state it is.
    pub(crate) async fn read(&mut self, limit: Duration) -> Result<TableReading, ReadFailure> {
        let result = match tokio::time::timeout(limit, self.read_unlimited()).await {
            Ok(Ok(reading)) => return Ok(reading),
            Ok(Err(error)) => Err(ReadFailure::Failed(error)),
            Err(_) => Err(ReadFailure::TooSlow(limit)),
        };
        self.connection = None;
        result
    }

    async fn read_unlimited(&mut self) -> Result<TableReading, FlagsError> {
        let connection = match &mut self.connection {
            Some(connection) => connection,
            vacant => {
                let opened = open(&self.options, self.role.as_deref(), self.started).await?;
                self.started = true;
                vacant.insert(opened)
            }
        };
        Ok(table::read_values(connection).await?)
    }

    pub(crate) async fn close(self) {
        if let Some(connection) = self.connection {
            // The server ends the session anyway when the socket goes; this only says goodbye.
            let _ = connection.close().await;
        }
    }
}

/// Why one reading gave nothing.
#[derive(Debug)]
pub(crate) enum ReadFailure {
    Failed(FlagsError),
    TooSlow(Duration),
}

impl ReadFailure {
    /// The error a start reports when its first reading gave nothing.
    pub(crate) fn into_start_error(self) -> FlagsError {
        match self {
            Self::Failed(error) => error,
            Self::TooSlow(limit) => FlagsError::StartTimeout { limit },
        }
    }
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "{error}"),
            Self::TooSlow(limit) => write!(f, "no answer within {limit:?}"),
        }
    }
}

/// Opens the reading connection: fixes where its statements look for what they do not write with
/// a schema, takes the role the caller named, makes the session read-only, and asks whether the
/// connection could change the flags.
///
/// A store does not start on a connection that could: the program that reads the flags must not
/// be the one that may write them. A store that already runs goes on reading when it finds such a
/// right after a reconnect. Somebody granted too much, and cutting every running program off from
/// the changes would take the switch away when it is needed; it says so loudly instead.
async fn open(
    options: &PgConnectOptions,
    role: Option<&str>,
    started: bool,
) -> Result<PgConnection, FlagsError> {
    let mut connection = PgConnection::connect_with(options).await?;
    table::fix_search_path(&mut connection).await?;
    if let Some(role) = role {
        sqlx::query("SELECT pg_catalog.set_config('role', $1, false)")
            .bind(role)
            .execute(&mut connection)
            .await?;
    }
    sqlx::query("SELECT pg_catalog.set_config('default_transaction_read_only', 'on', false)")
        .execute(&mut connection)
        .await?;
    // Inspect every role reachable from `current_user` or `session_user` via inheritance,
    // `SET ROLE` (`set_option`), or `WITH ADMIN OPTION` (`admin_option`). Refuse any role that
    // is a superuser, owns the table or schema, holds column/table write or trigger privileges,
    // can create objects in `flags`, or can mutate the identity sequence.
    let may_write: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE seeds(oid) AS (
             SELECT r.oid FROM pg_catalog.pg_roles r WHERE r.rolname IN (current_user, session_user)
         ),
         reachable(oid) AS (
             SELECT oid FROM seeds
             UNION
             SELECT m.roleid
             FROM reachable rc
             JOIN pg_catalog.pg_auth_members m ON m.member = rc.oid
             WHERE m.inherit_option OR m.set_option OR m.admin_option
         ),
         target AS (
             SELECT c.oid AS rel_oid,
                    c.relowner AS rel_owner,
                    n.oid AS ns_oid,
                    n.nspowner AS ns_owner,
                    pg_catalog.pg_get_serial_sequence('flags.changes', 'id')::pg_catalog.regclass AS seq_oid
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE c.oid = 'flags.changes'::pg_catalog.regclass
         )
         SELECT r.rolname::text
         FROM reachable rc
         JOIN pg_catalog.pg_roles r ON r.oid = rc.oid
         CROSS JOIN target t
         WHERE r.rolsuper
            OR r.oid = t.rel_owner
            OR r.oid = t.ns_owner
            OR pg_catalog.has_any_column_privilege(r.oid, t.rel_oid, 'INSERT, UPDATE')
            OR pg_catalog.has_table_privilege(r.oid, t.rel_oid, 'DELETE, TRUNCATE, TRIGGER')
            OR pg_catalog.has_schema_privilege(r.oid, t.ns_oid, 'CREATE')
            OR (t.seq_oid IS NOT NULL AND pg_catalog.has_sequence_privilege(r.oid, t.seq_oid, 'UPDATE'))
         ORDER BY (r.rolname = session_user) DESC, (r.rolname = current_user) DESC, r.rolname
         LIMIT 1",
    )
    .fetch_optional(&mut connection)
    .await?;
    match may_write {
        Some(role) if started => tracing::error!(
            name: "flags.reader_may_write",
            role = %role,
            "the reading connection of the flags may now change them; it goes on reading, and the right must be taken away"
        ),
        Some(role) => return Err(FlagsError::ReaderMayWrite { role }),
        None => {}
    }
    Ok(connection)
}

/// Says once for every row that is not applied that it is not, in the words of its case.
pub(crate) fn report_misfits(misfits: &[Misfit], reported: &mut HashSet<i64>) {
    for misfit in misfits {
        if !reported.insert(misfit.change) {
            continue;
        }
        let code = misfit.problem.code();
        if matches!(misfit.problem, ValueError::UnknownKey { .. }) {
            // Usual while two releases run side by side: the other one knows the key.
            tracing::warn!(
                name: "flags.unknown_key",
                change = misfit.change,
                key = %misfit.key,
                code,
                "a stored value belongs to a key that the key file of this program does not have; it is not applied here"
            );
        } else {
            // The behaviour of the product is not what the last change of this key asked for.
            tracing::error!(
                name: "flags.misfit",
                change = misfit.change,
                key = %misfit.key,
                code,
                "the stored value of a key does not fit its key file and is not applied; the key is back at its default"
            );
        }
    }
}

/// Starts the shared state of a store from its first reading.
pub(crate) fn feed(
    first: Snapshot,
    pace: Pace,
) -> (Feed, watch::Sender<Arc<Snapshot>>, Arc<Mutex<GoodReading>>) {
    let (sender, snapshots) = watch::channel(Arc::new(first));
    let last_good = Arc::new(Mutex::new(GoodReading::now()));
    let feed = Feed {
        snapshots,
        last_good: Arc::clone(&last_good),
        stale_after: pace.stale_after(),
    };
    (feed, sender, last_good)
}

/// Reads the table every interval until the store is gone, and publishes what changed.
///
/// When the table cannot be read, the last known values stay, without a time limit, and are
/// marked as possibly out of date. Falling back to the defaults would switch back on what a
/// change had switched off. The store says so when it begins, and again every reminder with the
/// age of its values, so an outage of four days does not look like one of four seconds.
pub(crate) async fn run(
    mut reader: Reader,
    catalogue: Arc<Catalogue>,
    snapshots: watch::Sender<Arc<Snapshot>>,
    last_good: Arc<Mutex<GoodReading>>,
    mut stop: watch::Receiver<bool>,
    pace: Pace,
    mut reported: HashSet<i64>,
) {
    let mut last_said: Option<Instant> = None;
    // The wait ends early when the store says stop, and also when the store is gone.
    while tokio::time::timeout(pace.interval, stop.changed())
        .await
        .is_err()
    {
        let Some(outcome) = read_or_stop(&mut reader, pace.read_timeout, &mut stop).await else {
            break;
        };
        match outcome {
            Ok(reading) => {
                let fresh = Snapshot::from_reading(&catalogue, &reading);
                report_misfits(fresh.misfits(), &mut reported);
                *last_good.lock().unwrap_or_else(PoisonError::into_inner) = GoodReading::now();
                if last_said.take().is_some() {
                    tracing::warn!(
                        name: "flags.fresh",
                        last_change = fresh.last_change(),
                        "the flags are read again"
                    );
                }
                snapshots.send_if_modified(|current| {
                    if **current == fresh {
                        return false;
                    }
                    *current = Arc::new(fresh);
                    true
                });
            }
            Err(failure) => {
                let age = last_good
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .moment
                    .elapsed();
                if last_said.is_none_or(|said| said.elapsed() >= pace.stale_reminder) {
                    last_said = Some(Instant::now());
                    tracing::warn!(
                        name: "flags.stale",
                        last_change = snapshots.borrow().last_change(),
                        stale_for_seconds = age.as_secs(),
                        cause = %failure,
                        "the flags cannot be read; the last known values stay"
                    );
                }
                snapshots.send_if_modified(|current| {
                    if current.is_stale() {
                        return false;
                    }
                    *current = Arc::new(current.gone_stale());
                    true
                });
            }
        }
    }
    reader.close().await;
    // The provider of a store can outlive the store. What it then answers is no longer read
    // again, and it says so.
    snapshots.send_modify(|current| *current = Arc::new(current.gone_stale()));
}

async fn read_or_stop(
    reader: &mut Reader,
    timeout: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Option<Result<TableReading, ReadFailure>> {
    use std::future::{Future as _, poll_fn};
    use std::pin::pin;
    use std::task::Poll;

    let mut read_fut = pin!(reader.read(timeout));
    let mut stop_fut = pin!(stop.changed());
    poll_fn(|cx| {
        if stop_fut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        match read_fut.as_mut().poll(cx) {
            Poll::Ready(outcome) => Poll::Ready(Some(outcome)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

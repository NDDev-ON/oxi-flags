//! Changing a key, and reading what was changed.
//!
//! These functions take the connection of the program that may add rows: the worker or operator
//! CLI of a project, with its writer role. The request-serving API of a product holds no such
//! connection, so a fault in a request handler cannot switch behaviour.

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Connection as _, PgConnection};

use crate::catalogue::{Catalogue, ValueError};
use crate::cause::{FlagAction, FlagCause};
use crate::error::{ChangeField, FlagsError, is_lock_timeout, is_outage};
use crate::snapshot::{Misfit, Snapshot};
use crate::table::{self, Cell, NewRow, RecordedRow, TableReading};
use crate::value::{FlagType, FlagValue};

/// How many changes [`history`] gives when the caller names no number.
pub const HISTORY_LIMIT: u32 = 50;

/// The most changes one call of [`history`] gives.
pub const HISTORY_LIMIT_MAX: u32 = 500;

/// How long a change waits for another change that holds the table, before it gives up with
/// `flags.busy`.
pub const CHANGE_WAIT: Duration = Duration::from_secs(5);

/// What a change does when it gives a key a value.
pub const ACTION_SET: FlagAction = FlagAction::from_valid_static("flags.set");

/// What a change does when it takes the stored value of a key away.
pub const ACTION_UNSET: FlagAction = FlagAction::from_valid_static("flags.unset");

/// The checks of the table, by the name the migration gives them, and the column each guards.
const TABLE_CHECKS: [(&str, ChangeField); 9] = [
    ("changes_flag_key_length", ChangeField::FlagKey),
    ("changes_subject_whole_product", ChangeField::Subject),
    ("changes_value_plain", ChangeField::Value),
    ("changes_value_length", ChangeField::Value),
    ("changes_actor_length", ChangeField::Actor),
    ("changes_request_id_length", ChangeField::RequestId),
    ("changes_action_length", ChangeField::Action),
    ("changes_changed_by_length", ChangeField::ChangedBy),
    ("changes_reason_length", ChangeField::Reason),
];

/// Who asked for a change, in its own words.
///
/// It is distinct from [`FlagActor`](crate::FlagActor). The actor of a change is the program that
/// writes. The author is the agent or the operator behind it, as it names itself: free text such
/// as `agent:night-watch`, for whoever reads the history. Nothing of a person belongs here: the
/// record cannot be rewritten. The table says how long the text may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author(String);

impl Author {
    /// The author under this name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// The name as it is recorded.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Author {
    type Err = Infallible;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(name))
    }
}

impl fmt::Display for Author {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One change of one key, for the whole product.
///
/// It is made by [`ChangeRequest::set`] or [`ChangeRequest::unset`], and each takes everything a
/// change must name: there is no change without a cause, an author and a reason.
///
/// What the change does is not the caller's to say: whatever action `cause` came with, the change
/// is recorded as [`ACTION_SET`] or [`ACTION_UNSET`], preserving the actor, request id, and
/// PostgreSQL setting names.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeRequest {
    key: String,
    value: Option<FlagValue>,
    cause: FlagCause,
    by: Author,
    reason: String,
    expect: Option<FlagValue>,
}

impl ChangeRequest {
    /// Gives `key` a value.
    #[must_use]
    pub fn set(
        key: impl Into<String>,
        value: FlagValue,
        cause: &FlagCause,
        by: Author,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            value: Some(value),
            cause: cause.with_action(ACTION_SET),
            by,
            reason: reason.into(),
            expect: None,
        }
    }

    /// Takes the stored value of `key` away, so that the default of the key file holds again.
    ///
    /// It also takes a key that has left the key file, when the table still holds a value for it:
    /// otherwise that value would be named as not applied at every start of every program, and
    /// would hold at once if a later release used the name again.
    #[must_use]
    pub fn unset(
        key: impl Into<String>,
        cause: &FlagCause,
        by: Author,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            value: None,
            cause: cause.with_action(ACTION_UNSET),
            by,
            reason: reason.into(),
            expect: None,
        }
    }

    /// Names the value the key must have right now, or the change is refused. For a caller that
    /// decided on what it saw and must not undo a change somebody else made meanwhile.
    #[must_use]
    pub fn expecting(mut self, value: FlagValue) -> Self {
        self.expect = Some(value);
        self
    }

    /// The key to change.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The cause the change is recorded with: who writes, because of which request, and what
    /// the change does.
    #[must_use]
    pub const fn cause(&self) -> &FlagCause {
        &self.cause
    }
}

/// A change that is recorded.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Applied {
    /// The number of the change. A running program has the change when the number of the last
    /// change it has read reaches this one.
    pub change: i64,
    pub key: String,
    /// The value that held before. None: the key is not in the key file of this program, so no
    /// value of it held here.
    pub old: Option<FlagValue>,
    /// The value that holds now. None: the key is not in the key file of this program.
    pub new: Option<FlagValue>,
    pub changed_at: DateTime<Utc>,
}

/// Where the value of a key comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ValueSource {
    /// The key file: nothing is stored, or the newest row gave the default back, or it does not
    /// fit.
    Default,
    /// The newest row of the key.
    Stored,
}

/// The newest row of a key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct LastChange {
    pub change: i64,
    /// Who wrote the change.
    pub actor: String,
    /// Because of which request.
    pub request_id: String,
    /// What the change did.
    pub action: String,
    /// Who asked for it, in its own words.
    pub changed_by: String,
    pub reason: String,
    pub changed_at: DateTime<Utc>,
}

/// One key of the key file with the value that holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct KeyState {
    pub key: String,
    #[serde(rename = "type")]
    pub flag_type: FlagType,
    pub value: FlagValue,
    pub source: ValueSource,
    pub default: FlagValue,
    pub owner: String,
    pub description: String,
    /// The issue with which the key is meant to go away.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove_with: Option<String>,
    /// The newest row of the key. None: the key was never changed.
    pub changed: Option<LastChange>,
}

/// Every key of the key file, and the rows that fit none of them.
///
/// The crate gives it back and a caller reads it. A caller does not build one, so a field can be
/// added later:
///
/// ```compile_fail
/// let listing = oxi_flags::changes::Listing {
///     keys: Vec::new(),
///     misfits: Vec::new(),
///     last_change: 0,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Listing {
    pub keys: Vec<KeyState>,
    /// Rows that are not applied: a key outside the file, another type, a value outside the
    /// limits, a value that cannot be read.
    pub misfits: Vec<Misfit>,
    /// The number of the last change in the table.
    pub last_change: i64,
}

/// One recorded change with the value before it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ChangeRecord {
    pub change: i64,
    pub key: String,
    /// The value the change stored. None: it gave the default back. A value that this program
    /// cannot read stands here as its text.
    pub value: Option<Value>,
    /// The value stored before. None: the default held.
    pub previous: Option<Value>,
    /// Who wrote the change.
    pub actor: String,
    /// Because of which request.
    pub request_id: String,
    /// What the change did.
    pub action: String,
    /// Who asked for it, in its own words.
    pub changed_by: String,
    pub reason: String,
    pub changed_at: DateTime<Utc>,
}

/// The recorded changes that one call of [`history`] gives.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct History {
    /// The changes, newest first.
    pub changes: Vec<ChangeRecord>,
    /// How many changes were asked for at most. As many as that may mean that there are more.
    pub limit: u32,
}

/// Records one change of one key.
///
/// The key, the type and the limits are checked against the key file before anything is stored.
/// Changes of all programs run one after the other, so the value read as `old` is the one this
/// change replaces. The cause of the change stands in the row and, while the change runs, in the
/// settings of its transaction.
///
/// The change commits by itself. A connection that has a transaction open is refused: there the
/// change would be reported before it is recorded, and it would make every other change wait for
/// that transaction.
pub async fn change(
    connection: &mut PgConnection,
    catalogue: &Catalogue,
    request: &ChangeRequest,
) -> Result<Applied, FlagsError> {
    if connection.is_in_transaction() {
        return Err(FlagsError::InsideTransaction);
    }
    let unknown = || ValueError::UnknownKey {
        key: request.key.clone(),
    };
    let definition = catalogue.get(&request.key);
    // Only the stored value of a key outside the file can be taken away: no value can be given
    // to it and none expected of it, because nothing says of which type it is.
    if definition.is_none() && (request.value.is_some() || request.expect.is_some()) {
        return Err(unknown().into());
    }
    for value in request.value.iter().chain(&request.expect) {
        catalogue.check(&request.key, value)?;
    }
    let stored_json = match &request.value {
        Some(value) => value.to_json(),
        None => None,
    };

    let mut transaction = connection.begin().await?;
    let during = |error: sqlx::Error| {
        if is_lock_timeout(&error) {
            FlagsError::Busy {
                waited: CHANGE_WAIT,
            }
        } else {
            FlagsError::from(error)
        }
    };
    // Install transaction-local settings for audit triggers or hooks that track this table.
    if let Err(error) =
        table::begin_change(&mut transaction, CHANGE_WAIT, request.cause.settings()).await
    {
        let _ = transaction.rollback().await;
        return Err(during(error));
    }

    let stored = match table::newest_value(&mut transaction, &request.key).await {
        Ok(stored) => stored.flatten(),
        Err(error) => {
            let _ = transaction.rollback().await;
            return Err(during(error));
        }
    };
    let old = match definition {
        // A stored value that does not fit is not applied anywhere, so the default is what held.
        Some(definition) => Some(
            stored
                .and_then(|cell| match cell {
                    Cell::Json(json) => catalogue.value_from_json(&request.key, &json).ok(),
                    Cell::Unreadable { .. } => None,
                })
                .unwrap_or_else(|| definition.default().clone()),
        ),
        None if stored.is_some() => None,
        None => {
            let _ = transaction.rollback().await;
            return Err(unknown().into());
        }
    };
    if let (Some(expected), Some(actual)) = (&request.expect, &old)
        && expected != actual
    {
        let _ = transaction.rollback().await;
        return Err(FlagsError::Expectation {
            key: request.key.clone(),
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }

    let inserted = table::insert(
        &mut transaction,
        NewRow {
            key: &request.key,
            value: stored_json.as_ref(),
            actor: request.cause.actor().as_str(),
            request_id: request.cause.request_id().as_str(),
            action: request.cause.action().as_str(),
            changed_by: request.by.as_str(),
            reason: &request.reason,
        },
    )
    .await;
    let (change, changed_at) = match inserted {
        Ok(inserted) => inserted,
        Err(error) => {
            // The transaction is over either way. The table is asked for its own words after it,
            // and a rollback that fails changes nothing about the refusal.
            let _ = transaction.rollback().await;
            return Err(refused_by_the_table(connection, error).await);
        }
    };
    if let Err(error) = transaction.commit().await {
        // The commit was sent. Without its answer nobody here knows whether it is recorded.
        return Err(if is_outage(&error) {
            FlagsError::Unconfirmed {
                key: request.key.clone(),
            }
        } else {
            FlagsError::from(error)
        });
    }

    tracing::info!(
        name: "flags.changed",
        change,
        key = %request.key,
        action = request.cause.action().as_str(),
        "a flag was changed"
    );
    Ok(Applied {
        change,
        key: request.key.clone(),
        old,
        new: definition.map(|definition| {
            request
                .value
                .clone()
                .unwrap_or_else(|| definition.default().clone())
        }),
        changed_at,
    })
}

/// Every key of the key file with its value, and the rows that fit no key.
pub async fn list(
    connection: &mut PgConnection,
    catalogue: &Catalogue,
) -> Result<Listing, FlagsError> {
    let (newest, last_change) = table::read_newest(connection).await?;
    let reading = TableReading {
        rows: newest.iter().map(|recorded| recorded.row.clone()).collect(),
        last_change,
    };
    let snapshot = Snapshot::from_reading(catalogue, &reading);
    let keys = catalogue
        .keys()
        .map(|definition| {
            let stored = snapshot.stored_value(definition.name());
            let changed = newest
                .iter()
                .find(|recorded| recorded.row.key == definition.name());
            KeyState {
                key: definition.name().to_owned(),
                flag_type: definition.flag_type(),
                value: stored.unwrap_or_else(|| definition.default()).clone(),
                source: if stored.is_some() {
                    ValueSource::Stored
                } else {
                    ValueSource::Default
                },
                default: definition.default().clone(),
                owner: definition.owner().to_owned(),
                description: definition.description().to_owned(),
                remove_with: definition.remove_with().map(str::to_owned),
                changed: changed.map(last_change_of),
            }
        })
        .collect();
    Ok(Listing {
        keys,
        misfits: snapshot.misfits().to_vec(),
        last_change: snapshot.last_change(),
    })
}

/// The recorded changes, newest first: of one key, or of all when `key` is None. A key that has
/// left the key file still has its history. A limit above [`HISTORY_LIMIT_MAX`] gives that many.
pub async fn history(
    connection: &mut PgConnection,
    key: Option<&str>,
    limit: u32,
) -> Result<History, FlagsError> {
    let limit = limit.min(HISTORY_LIMIT_MAX);
    let rows = table::history(connection, key, i64::from(limit)).await?;
    Ok(History {
        changes: rows
            .into_iter()
            .map(|row| ChangeRecord {
                change: row.recorded.row.change,
                key: row.recorded.row.key,
                value: row.recorded.row.value.map(Cell::shown),
                previous: row.previous.map(Cell::shown),
                actor: row.recorded.actor,
                request_id: row.recorded.request_id,
                action: row.recorded.action,
                changed_by: row.recorded.changed_by,
                reason: row.recorded.reason,
                changed_at: row.recorded.changed_at,
            })
            .collect(),
        limit,
    })
}

fn last_change_of(recorded: &RecordedRow) -> LastChange {
    LastChange {
        change: recorded.row.change,
        actor: recorded.actor.clone(),
        request_id: recorded.request_id.clone(),
        action: recorded.action.clone(),
        changed_by: recorded.changed_by.clone(),
        reason: recorded.reason.clone(),
        changed_at: recorded.changed_at,
    }
}

/// Turns the failure of the statement that adds a row into the error of the change. A check of
/// the table becomes the refusal that names the column and quotes what the table allows: the
/// limits stand in the migration and nowhere else.
async fn refused_by_the_table(connection: &mut PgConnection, error: sqlx::Error) -> FlagsError {
    if is_lock_timeout(&error) {
        return FlagsError::Busy {
            waited: CHANGE_WAIT,
        };
    }
    let check = error.as_database_error().and_then(|database| {
        TABLE_CHECKS
            .iter()
            .find(|(name, _)| database.constraint() == Some(*name))
            .map(|(name, field)| (*name, *field, database.message().to_owned()))
    });
    let Some((name, field, message)) = check else {
        return FlagsError::from(error);
    };
    let detail = match table::check_definition(connection, name).await {
        Ok(Some(allowed)) => format!("{message}; the table allows {allowed}"),
        // The refusal stands without the quotation.
        Ok(None) | Err(_) => message,
    };
    FlagsError::ChangeRefused { field, detail }
}

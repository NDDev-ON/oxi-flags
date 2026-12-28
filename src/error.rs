//! The one error of the running side of the flags.

use std::fmt;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::catalogue::{CatalogueError, ValueError};

/// Neutral failure classification for [`FlagsError::kind`].
///
/// Downstream integrations can map each variant directly onto HTTP statuses, RPC codes, or
/// application-specific error taxonomies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FlagsErrorKind {
    /// The referenced key does not exist in the key file (or has no stored override to unset).
    NotFound,
    /// A flag value, change metadata field, or constraint check failed validation.
    InvalidInput,
    /// An optimistic-concurrency `--expect` precondition failed because another change won.
    Conflict,
    /// A write was sent and its commit confirmation was lost; read history before retrying.
    Timeout,
    /// The database is temporarily unreachable, busy, or timed out before committing.
    Unavailable,
    /// A configuration, key-file, migration, permission, or invariant defect that retrying will
    /// not resolve.
    Internal,
}

impl FlagsErrorKind {
    /// Stable lowercase identifier for this error kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    /// Whether blindly repeating the same call later can succeed without first inspecting state.
    ///
    /// Note that [`Self::Timeout`] returns `false` because an unconfirmed commit may already have
    /// been recorded; callers must read history before repeating the change.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

impl fmt::Display for FlagsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for FlagsErrorKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A column of a change that the table itself limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeField {
    FlagKey,
    Subject,
    Value,
    Actor,
    RequestId,
    Action,
    ChangedBy,
    Reason,
}

impl ChangeField {
    /// The name of the column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FlagKey => "flag_key",
            Self::Subject => "subject",
            Self::Value => "value",
            Self::Actor => "actor",
            Self::RequestId => "request_id",
            Self::Action => "action",
            Self::ChangedBy => "changed_by",
            Self::Reason => "reason",
        }
    }
}

impl fmt::Display for ChangeField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why the flags could not be read, changed or set up.
///
/// Every variant has a stable [`code`](Self::code), and every code means one thing: a caller
/// decides by the code and [`kind`](Self::kind) whether the same call helps when it is sent again.
/// The text is for a developer or an operator, never for a user of the product.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FlagsError {
    /// The key file has a fault.
    #[error(transparent)]
    Catalogue(#[from] CatalogueError),
    /// A value does not fit its key.
    #[error(transparent)]
    Value(#[from] ValueError),
    /// The key did not have the value the caller expected.
    #[error("`{key}` is `{actual}` and not `{expected}`: another change came first")]
    Expectation {
        key: String,
        expected: String,
        actual: String,
    },
    /// A check of the table refused the row. The limits stand in the table and nowhere else, so
    /// the detail quotes what the table allows.
    #[error("the table of the flags refuses the `{field}` of this change: {detail}")]
    ChangeRefused { field: ChangeField, detail: String },
    /// The caller has a transaction open. A change commits by itself or not at all: inside the
    /// transaction of somebody else it would be reported before it is recorded, and it would make
    /// every other change wait for that transaction.
    #[error("a change of a flag cannot run inside a transaction of its caller")]
    InsideTransaction,
    /// Another change held the table for longer than a change waits.
    #[error("another change of the flags has not ended within {waited:?}: try again")]
    Busy { waited: Duration },
    /// The change was sent and the answer to its commit never came. It may be recorded.
    #[error(
        "the change of `{key}` was sent and the database did not confirm it: read the history of the key before you repeat the change"
    )]
    Unconfirmed { key: String },
    /// An option of the store has no sense.
    #[error("the store of the flags cannot start: {0}")]
    Options(&'static str),
    /// The connection that only reads could change the flags.
    #[error(
        "the role `{role}` of the reading connection may change the flags: a program that reads them must not be able to"
    )]
    ReaderMayWrite { role: String },
    /// The first reading did not come back in time.
    #[error("the flags could not be read within {limit:?} at the start")]
    StartTimeout { limit: Duration },
    /// The schema could not be brought up to date.
    #[error("the schema of the flags could not be brought up to date: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),
    /// The database cannot be reached, or cut the connection, or is shutting down. The same call
    /// can succeed later.
    #[error("the database of the flags cannot be reached: {0}")]
    Unavailable(#[source] sqlx::Error),
    /// The database answered and refused: a missing table, a missing right, a wrong login. The
    /// same call fails again until somebody repairs the cause.
    #[error("the database of the flags refused: {0}")]
    Database(#[source] sqlx::Error),
}

impl FlagsError {
    /// The stable code of this error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Catalogue(_) => "flags.key_file",
            Self::Value(error) => error.code(),
            Self::Expectation { .. } => "flags.expectation_failed",
            Self::ChangeRefused { .. } => "flags.change_refused",
            Self::InsideTransaction => "flags.inside_transaction",
            Self::Busy { .. } => "flags.busy",
            Self::Unconfirmed { .. } => "flags.unconfirmed",
            Self::Options(_) => "flags.options",
            Self::ReaderMayWrite { .. } => "flags.reader_may_write",
            Self::StartTimeout { .. } => "flags.start_timeout",
            Self::Migrate(_) => "flags.migration",
            Self::Unavailable(_) => "flags.unavailable",
            Self::Database(_) => "flags.database",
        }
    }

    /// Neutral failure category indicating whether the caller erred, whether the failure is
    /// internal, and whether retrying helps. Every code maps to exactly one kind.
    #[must_use]
    pub const fn kind(&self) -> FlagsErrorKind {
        match self {
            Self::Value(ValueError::UnknownKey { .. }) => FlagsErrorKind::NotFound,
            Self::Value(_) | Self::ChangeRefused { .. } => FlagsErrorKind::InvalidInput,
            Self::Expectation { .. } => FlagsErrorKind::Conflict,
            // The answer to the commit never came: whether the change is recorded is not known.
            Self::Unconfirmed { .. } => FlagsErrorKind::Timeout,
            Self::Busy { .. } | Self::StartTimeout { .. } | Self::Unavailable(_) => {
                FlagsErrorKind::Unavailable
            }
            Self::Catalogue(_)
            | Self::InsideTransaction
            | Self::Options(_)
            | Self::ReaderMayWrite { .. }
            | Self::Migrate(_)
            | Self::Database(_) => FlagsErrorKind::Internal,
        }
    }

    /// The parts of the error a program may act on, by name.
    #[must_use]
    pub fn params(&self) -> Map<String, Value> {
        let mut params = Map::new();
        let mut put = |name: &str, value: &str| {
            params.insert(name.to_owned(), Value::String(value.to_owned()));
        };
        match self {
            Self::Value(error) => put("key", error.key()),
            Self::Expectation {
                key,
                expected,
                actual,
            } => {
                put("key", key);
                put("expected", expected);
                put("actual", actual);
            }
            Self::ChangeRefused { field, .. } => put("field", field.as_str()),
            Self::Unconfirmed { key } => put("key", key),
            Self::ReaderMayWrite { role } => put("role", role),
            Self::Catalogue(_)
            | Self::InsideTransaction
            | Self::Busy { .. }
            | Self::Options(_)
            | Self::StartTimeout { .. }
            | Self::Migrate(_)
            | Self::Unavailable(_)
            | Self::Database(_) => {}
        }
        params
    }
}

impl From<sqlx::Error> for FlagsError {
    fn from(error: sqlx::Error) -> Self {
        if is_outage(&error) {
            Self::Unavailable(error)
        } else {
            Self::Database(error)
        }
    }
}

impl From<sqlx::migrate::MigrateError> for FlagsError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        match error {
            sqlx::migrate::MigrateError::Execute(error) if is_outage(&error) => {
                Self::Unavailable(error)
            }
            error => Self::Migrate(error),
        }
    }
}

/// Whether an error says that the database could not be reached, as opposed to: it answered and
/// refused. The classes of PostgreSQL: `08` is a connection that failed, `57P01` to `57P03` a
/// server that shuts down or does not take connections yet, `53300` too many connections.
pub(crate) fn is_outage(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(database) => database.code().is_some_and(|code| {
            code.starts_with("08") || matches!(&*code, "57P01" | "57P02" | "57P03" | "53300")
        }),
        _ => false,
    }
}

/// The code of PostgreSQL for a statement that gave up waiting for a lock.
pub(crate) fn is_lock_timeout(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|database| database.code().as_deref() == Some("55P03"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::FlagType;

    #[test]
    fn error_kind_classifies_every_variant_consistently() {
        let unknown = FlagsError::Value(ValueError::UnknownKey {
            key: "api.missing".to_owned(),
        });
        assert_eq!(unknown.code(), "flags.unknown_key");
        assert_eq!(unknown.kind(), FlagsErrorKind::NotFound);
        assert!(!unknown.kind().is_retryable());

        let wrong_type = FlagsError::Value(ValueError::WrongType {
            key: "api.accept-writes".to_owned(),
            expected: FlagType::Boolean,
            given: "off".to_owned(),
        });
        assert_eq!(wrong_type.kind(), FlagsErrorKind::InvalidInput);

        let refused = FlagsError::ChangeRefused {
            field: ChangeField::Reason,
            detail: "too short".to_owned(),
        };
        assert_eq!(refused.kind(), FlagsErrorKind::InvalidInput);
        assert_eq!(
            refused.params().get("field"),
            Some(&Value::String("reason".to_owned()))
        );

        let conflict = FlagsError::Expectation {
            key: "api.accept-writes".to_owned(),
            expected: "true".to_owned(),
            actual: "false".to_owned(),
        };
        assert_eq!(conflict.kind(), FlagsErrorKind::Conflict);
        assert_eq!(conflict.kind().as_str(), "conflict");

        let unconfirmed = FlagsError::Unconfirmed {
            key: "api.accept-writes".to_owned(),
        };
        assert_eq!(unconfirmed.kind(), FlagsErrorKind::Timeout);
        assert!(!unconfirmed.kind().is_retryable());

        let busy = FlagsError::Busy {
            waited: Duration::from_secs(5),
        };
        assert_eq!(busy.kind(), FlagsErrorKind::Unavailable);
        assert!(busy.kind().is_retryable());

        let start_timeout = FlagsError::StartTimeout {
            limit: Duration::from_secs(10),
        };
        assert_eq!(start_timeout.kind(), FlagsErrorKind::Unavailable);

        assert_eq!(
            FlagsError::InsideTransaction.kind(),
            FlagsErrorKind::Internal
        );
        assert_eq!(FlagsError::Options("bad").kind(), FlagsErrorKind::Internal);
        assert_eq!(
            FlagsError::ReaderMayWrite {
                role: "writer".to_owned()
            }
            .kind(),
            FlagsErrorKind::Internal
        );
    }
}

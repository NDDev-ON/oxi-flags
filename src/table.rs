//! The statements against the table of the changes.
//!
//! Every statement names its columns, so a column that a later release adds changes nothing for
//! an earlier one that still runs. No statement walks the whole history: the newest row of a key
//! and the highest number are found by steps over the index, so the price of a reading follows
//! the number of keys and not the number of changes.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};

/// The subject of a value that holds for the whole product.
pub(crate) const WHOLE_PRODUCT: &str = "*";

/// The name under which the changes of all programs wait for each other. One change at a time
/// reads the value before it and adds its row, so the newest number is always the latest change.
const CHANGE_LOCK: &str = "oxi-flags:changes";

/// Where the statements of this crate look for the functions and operators they do not write
/// with a schema. A role with a search path of its own cannot put another `=` in their place.
pub(crate) const SEARCH_PATH: &str = "pg_catalog, pg_temp";

/// What a cell of the column `value` holds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cell {
    /// A value this program can read.
    Json(Value),
    /// A value PostgreSQL holds and this program cannot read, such as a number beyond the range
    /// of a JSON reader. The text of the cell, and why it was not read.
    Unreadable { text: String, why: String },
}

impl Cell {
    /// The cell for a record that shows what is stored: the value, or its text.
    pub(crate) fn shown(self) -> Value {
        match self {
            Self::Json(value) => value,
            Self::Unreadable { text, .. } => Value::String(text),
        }
    }
}

/// The newest row of one key, as far as its value goes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ValueRow {
    pub change: i64,
    pub key: String,
    /// None: the row gives the default back.
    pub value: Option<Cell>,
}

/// One row with everything it records.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordedRow {
    pub row: ValueRow,
    pub actor: String,
    pub request_id: String,
    pub action: String,
    pub changed_by: String,
    pub reason: String,
    pub changed_at: DateTime<Utc>,
}

/// The table at one moment: the newest row of every key, and the number of the last change.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct TableReading {
    pub rows: Vec<ValueRow>,
    pub last_change: i64,
}

/// One row with the value that held before it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HistoryRow {
    pub recorded: RecordedRow,
    /// None: the default held before this row.
    pub previous: Option<Cell>,
}

/// A row to add.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewRow<'a> {
    pub key: &'a str,
    /// None: the row gives the default back.
    pub value: Option<&'a Value>,
    pub actor: &'a str,
    pub request_id: &'a str,
    pub action: &'a str,
    pub changed_by: &'a str,
    pub reason: &'a str,
}

/// The newest row of every key of the whole product, with the named columns of that row.
///
/// The keys are found one after the other, each as the first key above the one before it, and the
/// newest row of each by one step into the index. A plain `DISTINCT ON` would read every row of
/// every key to keep one.
macro_rules! newest_of_every_key {
    ($columns:literal) => {
        concat!(
            "WITH RECURSIVE keys (flag_key) AS (
                 (
                     SELECT c.flag_key FROM flags.changes AS c
                     WHERE c.subject = $1
                     ORDER BY c.flag_key
                     LIMIT 1
                 )
                 UNION ALL
                 SELECT (
                     SELECT c.flag_key FROM flags.changes AS c
                     WHERE c.subject = $1 AND c.flag_key > keys.flag_key
                     ORDER BY c.flag_key
                     LIMIT 1
                 )
                 FROM keys
                 WHERE keys.flag_key IS NOT NULL
             )
             SELECT newest.*
             FROM keys
             CROSS JOIN LATERAL (
                 SELECT ",
            $columns,
            "
                 FROM flags.changes AS c
                 WHERE c.flag_key = keys.flag_key AND c.subject = $1
                 ORDER BY c.id DESC
                 LIMIT 1
             ) AS newest
             ORDER BY newest.flag_key"
        )
    };
}

/// The rows of a history, newest first, each with the value stored before it for the same key.
macro_rules! history_of {
    ($filter:literal) => {
        concat!(
            "SELECT c.id, c.flag_key, c.value::text AS value, c.actor, c.request_id, c.action,
                    c.changed_by, c.reason, c.changed_at, earlier.value AS previous
             FROM (
                 SELECT id, flag_key, subject, value, actor, request_id, action,
                        changed_by, reason, changed_at
                 FROM flags.changes
                 WHERE subject = $1",
            $filter,
            "
                 ORDER BY id DESC
                 LIMIT $2
             ) AS c
             LEFT JOIN LATERAL (
                 SELECT p.value::text AS value
                 FROM flags.changes AS p
                 WHERE p.flag_key = c.flag_key AND p.subject = c.subject AND p.id < c.id
                 ORDER BY p.id DESC
                 LIMIT 1
             ) AS earlier ON true
             ORDER BY c.id DESC"
        )
    };
}

/// Reads what a store needs: the newest value of every key, and the number of the last change.
///
/// Both queries run inside one `REPEATABLE READ READ ONLY` transaction so `last_change` and the
/// returned rows always observe the exact same MVCC snapshot. Each reading takes the whole set:
/// a reader that asked only for rows after the last number it saw would miss a change that was
/// committed late with an earlier number.
pub(crate) async fn read_values(
    connection: &mut PgConnection,
) -> Result<TableReading, sqlx::Error> {
    let mut tx = begin_repeatable_read(connection).await?;
    let result: Result<TableReading, sqlx::Error> = async {
        let last_change = last_change(&mut tx).await?;
        let rows = sqlx::query(newest_of_every_key!(
            "c.id, c.flag_key, c.value::text AS value"
        ))
        .bind(WHOLE_PRODUCT)
        .fetch_all(&mut *tx)
        .await?;
        Ok(TableReading {
            rows: rows.iter().map(value_row).collect::<Result<_, _>>()?,
            last_change,
        })
    }
    .await;
    finish_read_tx(tx, result).await
}

/// Reads the newest row of every key with everything it records, and the number of the last
/// change. When called outside a transaction, runs in a `REPEATABLE READ READ ONLY` transaction
/// so `last_change` and the rows share one MVCC snapshot; when called inside a caller's active
/// transaction, runs without opening a subtransaction and restores `search_path`.
pub(crate) async fn read_newest(
    connection: &mut PgConnection,
) -> Result<(Vec<RecordedRow>, i64), sqlx::Error> {
    if sqlx::Connection::is_in_transaction(connection) {
        let saved = enter_tx_search_path(connection).await?;
        let result: Result<(Vec<RecordedRow>, i64), sqlx::Error> = async {
            let last_change = last_change(connection).await?;
            let rows = sqlx::query(newest_of_every_key!(
                "c.id, c.flag_key, c.value::text AS value, c.actor, c.request_id, c.action,
                 c.changed_by, c.reason, c.changed_at"
            ))
            .bind(WHOLE_PRODUCT)
            .fetch_all(&mut *connection)
            .await?;
            let rows = rows.iter().map(recorded_row).collect::<Result<_, _>>()?;
            Ok((rows, last_change))
        }
        .await;
        return exit_tx_search_path(connection, &saved, result).await;
    }

    let mut tx = begin_repeatable_read(connection).await?;
    let result: Result<(Vec<RecordedRow>, i64), sqlx::Error> = async {
        let last_change = last_change(&mut tx).await?;
        let rows = sqlx::query(newest_of_every_key!(
            "c.id, c.flag_key, c.value::text AS value, c.actor, c.request_id, c.action,
             c.changed_by, c.reason, c.changed_at"
        ))
        .bind(WHOLE_PRODUCT)
        .fetch_all(&mut *tx)
        .await?;
        let rows = rows.iter().map(recorded_row).collect::<Result<_, _>>()?;
        Ok((rows, last_change))
    }
    .await;
    finish_read_tx(tx, result).await
}

async fn enter_tx_search_path(connection: &mut PgConnection) -> Result<String, sqlx::Error> {
    let saved: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(&mut *connection)
        .await?;
    fix_local_search_path(connection).await?;
    Ok(saved)
}

async fn exit_tx_search_path<T>(
    connection: &mut PgConnection,
    saved: &str,
    result: Result<T, sqlx::Error>,
) -> Result<T, sqlx::Error> {
    let restore = sqlx::query("SELECT pg_catalog.set_config('search_path', $1, true)")
        .bind(saved)
        .execute(connection)
        .await;
    match result {
        Ok(value) => {
            restore?;
            Ok(value)
        }
        Err(error) => Err(error),
    }
}

async fn begin_repeatable_read(
    connection: &mut PgConnection,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut tx = sqlx::Connection::begin(connection).await?;
    if let Err(error) = async {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        fix_local_search_path(&mut tx).await?;
        Ok::<(), sqlx::Error>(())
    }
    .await
    {
        let _ = tx.rollback().await;
        return Err(error);
    }
    Ok(tx)
}

async fn begin_read_only(
    connection: &mut PgConnection,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut tx = sqlx::Connection::begin(connection).await?;
    if let Err(error) = async {
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        fix_local_search_path(&mut tx).await?;
        Ok::<(), sqlx::Error>(())
    }
    .await
    {
        let _ = tx.rollback().await;
        return Err(error);
    }
    Ok(tx)
}

async fn finish_read_tx<T>(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<T, sqlx::Error>,
) -> Result<T, sqlx::Error> {
    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// The highest number of the table, for whomever a row holds. 0: the table is empty.
async fn last_change(connection: &mut PgConnection) -> Result<i64, sqlx::Error> {
    let newest: Option<i64> =
        sqlx::query_scalar("SELECT id FROM flags.changes ORDER BY id DESC LIMIT 1")
            .fetch_optional(connection)
            .await?;
    Ok(newest.unwrap_or(0))
}

/// Sets where the statements of a session look for what they do not write with a schema.
pub(crate) async fn fix_search_path(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, false)")
        .bind(SEARCH_PATH)
        .execute(connection)
        .await?;
    Ok(())
}

/// Sets where the statements of the current transaction look for unqualified names.
pub(crate) async fn fix_local_search_path(
    connection: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, true)")
        .bind(SEARCH_PATH)
        .execute(connection)
        .await?;
    Ok(())
}

/// Begins one change inside its transaction.
///
/// The first statement says how long the change waits for another one, where it looks for what it
/// does not write with a schema, and what its cause is: three settings of the transaction, each a
/// name and its value, where an action log that tracks this table reads them. The second makes
/// the changes of all programs wait for each other until the transaction ends.
pub(crate) async fn begin_change(
    connection: &mut PgConnection,
    wait: Duration,
    cause: [(&str, &str); 3],
) -> Result<(), sqlx::Error> {
    let [first, second, third] = cause;
    sqlx::query(
        "SELECT pg_catalog.set_config('lock_timeout', $1, true),
                pg_catalog.set_config('search_path', $2, true),
                pg_catalog.set_config($3, $4, true),
                pg_catalog.set_config($5, $6, true),
                pg_catalog.set_config($7, $8, true)",
    )
    .bind(format!("{}ms", wait.as_millis()))
    .bind(SEARCH_PATH)
    .bind(first.0)
    .bind(first.1)
    .bind(second.0)
    .bind(second.1)
    .bind(third.0)
    .bind(third.1)
    .execute(&mut *connection)
    .await?;
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($1, 0))")
        .bind(CHANGE_LOCK)
        .execute(connection)
        .await?;
    Ok(())
}

/// Makes the grants of two migrations that run at once wait for each other until the transaction
/// ends. Two grants on one table at the same moment can fail.
pub(crate) async fn lock_grants(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($1, 1))")
        .bind(CHANGE_LOCK)
        .execute(connection)
        .await?;
    Ok(())
}

/// The stored value of one key: the outer None says that no row exists, the inner one that the
/// newest row gives the default back.
pub(crate) async fn newest_value(
    connection: &mut PgConnection,
    key: &str,
) -> Result<Option<Option<Cell>>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT value::text AS value
         FROM flags.changes
         WHERE flag_key = $1 AND subject = $2
         ORDER BY id DESC
         LIMIT 1",
    )
    .bind(key)
    .bind(WHOLE_PRODUCT)
    .fetch_optional(connection)
    .await?;
    row.as_ref().map(|row| cell(row, "value")).transpose()
}

/// Adds one row and gives back its number and its time. The table gives both: no statement of
/// this crate names them.
pub(crate) async fn insert(
    connection: &mut PgConnection,
    row: NewRow<'_>,
) -> Result<(i64, DateTime<Utc>), sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO flags.changes
                (flag_key, subject, value, actor, request_id, action, changed_by, reason)
         VALUES ($1, $2, $3::jsonb, $4, $5, $6, $7, $8)
         RETURNING id, changed_at",
    )
    .bind(row.key)
    .bind(WHOLE_PRODUCT)
    .bind(row.value.map(Value::to_string))
    .bind(row.actor)
    .bind(row.request_id)
    .bind(row.action)
    .bind(row.changed_by)
    .bind(row.reason)
    .fetch_one(connection)
    .await?;
    Ok((inserted.try_get("id")?, inserted.try_get("changed_at")?))
}

/// The changes, newest first, of one key or of all.
pub(crate) async fn history(
    connection: &mut PgConnection,
    key: Option<&str>,
    limit: i64,
) -> Result<Vec<HistoryRow>, sqlx::Error> {
    if sqlx::Connection::is_in_transaction(connection) {
        let saved = enter_tx_search_path(connection).await?;
        let result = query_history(connection, key, limit).await;
        return exit_tx_search_path(connection, &saved, result).await;
    }

    let mut tx = begin_read_only(connection).await?;
    let result = query_history(&mut tx, key, limit).await;
    finish_read_tx(tx, result).await
}

async fn query_history(
    connection: &mut PgConnection,
    key: Option<&str>,
    limit: i64,
) -> Result<Vec<HistoryRow>, sqlx::Error> {
    let rows = match key {
        Some(key) => {
            sqlx::query(history_of!(" AND flag_key = $3"))
                .bind(WHOLE_PRODUCT)
                .bind(limit)
                .bind(key)
                .fetch_all(connection)
                .await?
        }
        None => {
            sqlx::query(history_of!(""))
                .bind(WHOLE_PRODUCT)
                .bind(limit)
                .fetch_all(connection)
                .await?
        }
    };
    rows.iter()
        .map(|row| {
            Ok(HistoryRow {
                recorded: recorded_row(row)?,
                previous: cell(row, "previous")?,
            })
        })
        .collect()
}

/// What a check of the table allows, in the words of the table. The limits stand in the migration
/// and nowhere else, so a refusal quotes them from here.
pub(crate) async fn check_definition(
    connection: &mut PgConnection,
    check: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = begin_read_only(connection).await?;
    let result = sqlx::query_scalar(
        "SELECT pg_catalog.pg_get_constraintdef(c.oid)
         FROM pg_catalog.pg_constraint AS c
         WHERE c.conrelid = 'flags.changes'::pg_catalog.regclass AND c.conname = $1",
    )
    .bind(check)
    .fetch_optional(&mut *tx)
    .await;
    finish_read_tx(tx, result).await
}

fn value_row(row: &PgRow) -> Result<ValueRow, sqlx::Error> {
    Ok(ValueRow {
        change: row.try_get("id")?,
        key: row.try_get("flag_key")?,
        value: cell(row, "value")?,
    })
}

fn recorded_row(row: &PgRow) -> Result<RecordedRow, sqlx::Error> {
    Ok(RecordedRow {
        row: value_row(row)?,
        actor: row.try_get("actor")?,
        request_id: row.try_get("request_id")?,
        action: row.try_get("action")?,
        changed_by: row.try_get("changed_by")?,
        reason: row.try_get("reason")?,
        changed_at: row.try_get("changed_at")?,
    })
}

/// A cell of `value`, which the statement gave as text. A text that this program cannot read is
/// kept as it is: it is a fault of one key and must not end the reading of all the others.
fn cell(row: &PgRow, column: &str) -> Result<Option<Cell>, sqlx::Error> {
    let text: Option<String> = row.try_get(column)?;
    Ok(text.map(|text| match serde_json::from_str(&text) {
        Ok(value) => Cell::Json(value),
        Err(error) => Cell::Unreadable {
            why: error.to_string(),
            text,
        },
    }))
}

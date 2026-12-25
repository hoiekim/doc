//! The connection to the database, the rows it answers with, and transactions.
//!
//! The database is hoie-database, reached through its typed client: a query
//! and a write are values built with `hoie_database_client` (`Query`,
//! `Insert`, `Update`, `Delete`), not SQL text. This module holds the one
//! pooled client, runs those values on it or in a transaction ([`Conn`]),
//! and hands back rows as [`Row`]s, whose cells read the way the API
//! answers carry them.

use std::fmt;
use std::sync::OnceLock;

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use hoie_database_client::{Client, Config, Db, Delete, ErrorCode, Insert, Query, Transaction, Update, Value};
use serde_json::Map;

use crate::jsutil::{normalize_numbers, number_json};

pub use crate::schema::migrate;

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug)]
pub enum DbError {
    Db(hoie_database_client::DbError),
    /// A column the code asked for is missing or of an unexpected type.
    Decode(String),
}

impl DbError {
    /// What kind of failure the database reported.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            DbError::Db(e) => Some(e.code),
            DbError::Decode(_) => None,
        }
    }

    /// A unique index (or the primary key) already holds the key.
    pub fn is_unique_violation(&self) -> bool {
        self.code() == Some(ErrorCode::UniqueViolation)
    }

    /// The parent a row points at is missing, or a parent still has children that forbid its removal.
    pub fn is_foreign_key_violation(&self) -> bool {
        self.code() == Some(ErrorCode::ForeignKeyViolation)
    }

    /// The statement broke this index or check.
    pub fn violates(&self, constraint: &str) -> bool {
        matches!(self, DbError::Db(e) if e.violates(constraint))
    }

    /// The connection broke or the server is shutting down or temporarily unavailable.
    pub fn is_transient(&self) -> bool {
        matches!(self.code(), Some(ErrorCode::Connection | ErrorCode::Unavailable))
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Db(e) => write!(f, "{}", e.message),
            DbError::Decode(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<hoie_database_client::DbError> for DbError {
    fn from(error: hoie_database_client::DbError) -> Self {
        DbError::Db(error)
    }
}

// ---------------------------------------------------------------------------
// Values bound into statements

/// Text as the server binds it: half a surrogate pair becomes U+FFFD.
pub fn text(s: &str) -> Value {
    Value::Text(crate::jsutil::to_text(s).into_owned())
}

/// Text that may be absent.
pub fn opt_text(s: Option<&str>) -> Value {
    s.map_or(Value::Null, text)
}

/// JSON, its strings (and keys) bound as [`text`] binds text.
pub fn json(value: &serde_json::Value) -> Value {
    Value::Json(clean_json(value))
}

fn clean_json(value: &serde_json::Value) -> hoie_database_client::Json {
    use hoie_database_client::{Json, JsonNumber};
    use serde_json::Value as J;
    match value {
        J::Null => Json::Null,
        J::Bool(b) => Json::Bool(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Json::Number(JsonNumber::from(i))
            } else if let Some(u) = n.as_u64() {
                Json::Number(JsonNumber::from(u))
            } else if let Some(f) = n.as_f64() {
                JsonNumber::from_f64(f).map(Json::Number).unwrap_or(Json::Null)
            } else {
                Json::Null
            }
        }
        J::String(s) => Json::String(crate::jsutil::to_text(s).into_owned()),
        J::Array(items) => Json::Array(items.iter().map(clean_json).collect()),
        J::Object(map) => Json::Object(
            map.iter()
                .map(|(k, v)| (crate::jsutil::to_text(k).into_owned(), clean_json(v)))
                .collect(),
        ),
    }
}

fn json_to_serde(value: hoie_database_client::Json) -> serde_json::Value {
    use hoie_database_client::Json;
    use serde_json::Value as J;
    match value {
        Json::Null => J::Null,
        Json::Bool(b) => J::Bool(b),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                J::Number(serde_json::Number::from(i))
            } else if let Some(u) = n.as_u64() {
                J::Number(serde_json::Number::from(u))
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f).map(J::Number).unwrap_or(J::Null)
            } else {
                J::Null
            }
        }
        Json::String(s) => J::String(s),
        Json::Array(items) => J::Array(items.into_iter().map(json_to_serde).collect()),
        Json::Object(map) => J::Object(map.into_iter().map(|(k, v)| (k, json_to_serde(v))).collect()),
    }
}

/// A moment, to the microsecond.
pub fn time(at: DateTime<Utc>) -> Value {
    Value::Timestamp(at.timestamp_micros())
}

/// A moment in microseconds since the Unix epoch.
pub fn micros(at: i64) -> Value {
    Value::Timestamp(at)
}

/// A list of ids (or any text) for a uuid list or text list column, or `in_list`.
pub fn texts<S: AsRef<str>>(values: &[S]) -> Value {
    Value::List(values.iter().map(|v| text(v.as_ref())).collect())
}

/// A list of ids for a uuid list column. Each id is parsed; one that is not a
/// uuid is kept as text, which the database refuses as it would refuse it alone.
pub fn uuids<S: AsRef<str>>(values: &[S]) -> Value {
    Value::List(
        values
            .iter()
            .map(|v| match hoie_database_client::Uuid::parse(v.as_ref()) {
                Some(id) => Value::Uuid(id.0),
                None => text(v.as_ref()),
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Rows

/// A column value, as the server reads it.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Text, and uuids as their hyphenated text.
    Text(String),
    Json(serde_json::Value),
    /// Microseconds since the Unix epoch.
    Time(i64),
    Array(Vec<Cell>),
}

const DAY_MICROS: i64 = 86_400_000_000;

impl From<Value> for Cell {
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Cell::Null,
            Value::Bool(b) => Cell::Bool(b),
            Value::Int(i) => Cell::Int(i),
            Value::Float(f) => Cell::Float(f),
            Value::Decimal(d) => d.to_string().parse().map(Cell::Float).unwrap_or_else(|_| Cell::Text(d.to_string())),
            Value::Text(s) => Cell::Text(s),
            Value::Bytes(bytes) => Cell::Text(String::from_utf8_lossy(&bytes).into_owned()),
            Value::Uuid(bytes) => Cell::Text(uuid::Uuid::from_bytes(bytes).hyphenated().to_string()),
            Value::Timestamp(t) => Cell::Time(t),
            Value::Date(days) => Cell::Time(i64::from(days) * DAY_MICROS),
            Value::Json(json) => {
                let mut json = json_to_serde(json);
                normalize_numbers(&mut json);
                Cell::Json(json)
            }
            Value::List(items) => Cell::Array(items.into_iter().map(Cell::from).collect()),
        }
    }
}

/// `new Date(value).toISOString()` for a timestamp in microseconds: JavaScript
/// dates hold milliseconds, so the rest is dropped. The API's timestamps have this form.
pub fn micros_to_iso(micros: i64) -> String {
    let millis = micros.div_euclid(1000);
    match Utc.timestamp_millis_opt(millis).single() {
        Some(time) => time.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => String::new(),
    }
}

impl Cell {
    /// The value as JSON, as the API's answers carry it: timestamps as ISO
    /// strings, 64-bit integers as numbers.
    pub fn into_json(self) -> serde_json::Value {
        use serde_json::Value as J;
        match self {
            Cell::Null => J::Null,
            Cell::Bool(b) => J::Bool(b),
            Cell::Int(i) => J::from(i),
            Cell::Float(f) => number_json(f),
            Cell::Text(s) => J::String(s),
            Cell::Json(v) => v,
            Cell::Time(t) => J::String(micros_to_iso(t)),
            Cell::Array(items) => J::Array(items.into_iter().map(Cell::into_json).collect()),
        }
    }
}

/// A result row with its values decoded.
#[derive(Debug, Clone)]
pub struct Row {
    columns: Vec<(String, Cell)>,
}

impl From<hoie_database_client::Row> for Row {
    fn from(row: hoie_database_client::Row) -> Self {
        let names = row.columns().to_vec();
        Row { columns: names.into_iter().zip(row.into_values().into_iter().map(Cell::from)).collect() }
    }
}

fn rows(rows: hoie_database_client::Rows) -> Vec<Row> {
    rows.into_vec().into_iter().map(Row::from).collect()
}

impl Row {
    /// The value of a column; panics when the query has no such column (a bug in the query).
    pub fn cell(&self, name: &str) -> &Cell {
        self.columns
            .iter()
            .find(|(column, _)| column == name)
            .map(|(_, cell)| cell)
            .unwrap_or_else(|| panic!("query returned no column {name}"))
    }

    pub fn has(&self, name: &str) -> bool {
        self.columns.iter().any(|(column, _)| column == name)
    }

    pub fn is_null(&self, name: &str) -> bool {
        matches!(self.cell(name), Cell::Null)
    }

    /// A text or uuid column that may be NULL.
    pub fn opt_str(&self, name: &str) -> Option<String> {
        match self.cell(name) {
            Cell::Null => None,
            Cell::Text(s) => Some(s.clone()),
            other => panic!("column {name} is not text: {other:?}"),
        }
    }

    /// A text or uuid column; NULL reads as `""`.
    pub fn str(&self, name: &str) -> String {
        self.opt_str(name).unwrap_or_default()
    }

    /// A boolean column; NULL reads as false.
    pub fn bool(&self, name: &str) -> bool {
        match self.cell(name) {
            Cell::Null => false,
            Cell::Bool(b) => *b,
            other => panic!("column {name} is not boolean: {other:?}"),
        }
    }

    pub fn opt_i64(&self, name: &str) -> Option<i64> {
        match self.cell(name) {
            Cell::Null => None,
            Cell::Int(i) => Some(*i),
            Cell::Float(f) => Some(*f as i64),
            Cell::Text(s) => s.parse().ok(),
            other => panic!("column {name} is not a number: {other:?}"),
        }
    }

    /// An integer column; NULL reads as 0.
    pub fn i64(&self, name: &str) -> i64 {
        self.opt_i64(name).unwrap_or(0)
    }

    /// A json column; NULL reads as JSON null.
    pub fn json(&self, name: &str) -> serde_json::Value {
        match self.cell(name) {
            Cell::Null => serde_json::Value::Null,
            Cell::Json(v) => v.clone(),
            other => other.clone().into_json(),
        }
    }

    pub fn opt_json(&self, name: &str) -> Option<serde_json::Value> {
        match self.cell(name) {
            Cell::Null => None,
            _ => Some(self.json(name)),
        }
    }

    /// A timestamp column, in microseconds since the Unix epoch.
    pub fn opt_micros(&self, name: &str) -> Option<i64> {
        match self.cell(name) {
            Cell::Null => None,
            Cell::Time(t) => Some(*t),
            other => panic!("column {name} is not a timestamp: {other:?}"),
        }
    }

    /// A timestamp column in milliseconds since the Unix epoch, as a JavaScript `Date` holds it.
    pub fn opt_millis(&self, name: &str) -> Option<i64> {
        self.opt_micros(name).map(|t| t.div_euclid(1000))
    }

    /// `iso(row.column)`: the timestamp as an ISO string, or `None` for NULL.
    pub fn opt_iso(&self, name: &str) -> Option<String> {
        self.opt_micros(name).map(micros_to_iso)
    }

    /// `iso(row.column)!`.
    pub fn iso(&self, name: &str) -> String {
        self.opt_iso(name).unwrap_or_default()
    }

    /// A list of text or uuids; NULL reads as empty, NULL items are skipped.
    pub fn strings(&self, name: &str) -> Vec<String> {
        match self.cell(name) {
            Cell::Null => Vec::new(),
            Cell::Array(items) => items
                .iter()
                .filter_map(|item| match item {
                    Cell::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            other => panic!("column {name} is not a list: {other:?}"),
        }
    }

    /// The column as JSON (see [`Cell::into_json`]).
    pub fn value(&self, name: &str) -> serde_json::Value {
        self.cell(name).clone().into_json()
    }

    /// The whole row as a JSON object, columns in query order.
    pub fn to_json(&self) -> Map<String, serde_json::Value> {
        self.columns.iter().map(|(name, cell)| (name.clone(), cell.clone().into_json())).collect()
    }
}

/// What a write did: how many rows it inserted, updated or deleted, and what
/// its `returning` asked for.
#[derive(Debug, Clone, Default)]
pub struct Written {
    pub affected: u64,
    pub rows: Vec<Row>,
}

impl Written {
    /// The first returned row, if any.
    pub fn first(self) -> Option<Row> {
        self.rows.into_iter().next()
    }
}

fn written(result: hoie_database_client::Rows) -> Written {
    Written { affected: result.affected(), rows: rows(result) }
}

// ---------------------------------------------------------------------------
// Connections

static CLIENT: OnceLock<Client> = OnceLock::new();

fn has_param(url: &str, name: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else { return false };
    query.split('&').any(|pair| pair.split_once('=').map_or(pair, |(key, _)| key) == name)
}

/// The client's settings from `DATABASE_URL` (`database://doc:<password>@host:5454`):
/// a pool of `max` connections unless the URL sets `?pool=`.
pub fn config(url: &str, max: usize) -> Result<Config, DbError> {
    let mut config = Config::from_url(url)?;
    if !has_param(url, "pool") {
        config.pool_size = max.max(1);
    }
    Ok(config)
}

/// Sets up the pool. Nothing is connected yet: the first statement connects.
pub fn connect(url: &str, max: usize) -> Result<(), DbError> {
    let client = Client::lazy(config(url, max)?);
    CLIENT.set(client).map_err(|_| DbError::Decode("the database is already connected".into()))
}

/// The pooled client.
pub fn client() -> &'static Client {
    CLIENT.get().expect("the database is not connected")
}

pub async fn disconnect() {
    if let Some(client) = CLIENT.get() {
        client.close();
    }
}

/// Where a statement runs: on any pooled connection, or inside a transaction.
#[derive(Clone, Copy)]
pub enum Conn<'a> {
    Pool,
    Tx(&'a Transaction),
}

/// Statements outside a transaction.
pub fn db() -> Conn<'static> {
    Conn::Pool
}

impl Conn<'_> {
    pub async fn query(self, query: Query) -> Result<Vec<Row>, DbError> {
        let result = match self {
            Conn::Pool => client().query(query).await?,
            Conn::Tx(tx) => tx.query(query).await?,
        };
        Ok(rows(result))
    }

    /// The first row, if any.
    pub async fn first(self, query: Query) -> Result<Option<Row>, DbError> {
        Ok(self.query(query).await?.into_iter().next())
    }

    pub async fn insert(self, insert: Insert) -> Result<Written, DbError> {
        let result = match self {
            Conn::Pool => client().insert(insert).await?,
            Conn::Tx(tx) => tx.insert(insert).await?,
        };
        Ok(written(result))
    }

    pub async fn update(self, update: Update) -> Result<Written, DbError> {
        let result = match self {
            Conn::Pool => client().update(update).await?,
            Conn::Tx(tx) => tx.update(update).await?,
        };
        Ok(written(result))
    }

    pub async fn delete(self, delete: Delete) -> Result<Written, DbError> {
        let result = match self {
            Conn::Pool => client().delete(delete).await?,
            Conn::Tx(tx) => tx.delete(delete).await?,
        };
        Ok(written(result))
    }
}

/// Runs `body` in a transaction: committed when it returns `Ok`, rolled back
/// when it returns `Err`. The transaction has the database to itself while
/// it runs (other writers wait for it; readers don't), and `body` runs once.
/// Inside it, write only through the `Conn` it is given: a write through
/// [`db`] would wait for this transaction to end.
pub async fn begin<T, E, F>(body: F) -> Result<T, E>
where
    E: From<DbError>,
    F: for<'c> AsyncFnOnce(Conn<'c>) -> Result<T, E>,
{
    let tx = client().begin().await.map_err(DbError::from)?;
    match body(Conn::Tx(&tx)).await {
        Ok(value) => {
            tx.commit().await.map_err(DbError::from)?;
            Ok(value)
        }
        Err(error) => {
            // A failed rollback leaves nothing to report beyond the original error.
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps_like_javascript() {
        assert_eq!(micros_to_iso(1_767_268_800_123_999), "2026-01-01T12:00:00.123Z");
        assert_eq!(micros_to_iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(micros_to_iso(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn reads_cells_as_the_api_carries_them() {
        let id = hoie_database_client::Uuid::parse("0b6f1c0e-8a3e-4c4e-9a43-2a1f7d1e5b00").unwrap();
        assert_eq!(Cell::from(Value::Uuid(id.0)), Cell::Text("0b6f1c0e-8a3e-4c4e-9a43-2a1f7d1e5b00".into()));
        assert_eq!(Cell::from(Value::Timestamp(5)), Cell::Time(5));
        assert_eq!(Cell::from(Value::List(vec![Value::Text("a".into()), Value::Null])), Cell::Array(vec![Cell::Text("a".into()), Cell::Null]));
    }

    #[test]
    fn pool_size_comes_from_the_url_or_the_setting() {
        assert_eq!(config("database://doc:pw@127.0.0.1:5454", 7).unwrap().pool_size, 7);
        assert_eq!(config("database://doc:pw@127.0.0.1:5454?pool=3", 7).unwrap().pool_size, 3);
        assert!(config("postgres://doc:pw@localhost:5432/doc", 5).is_err());
    }
}

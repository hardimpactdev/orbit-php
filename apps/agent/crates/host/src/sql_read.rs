//! One bounded read for `database.read`, through sqlx: a caller's query, the table names, every table's columns (schema) or one
//! table's columns (describe), on one exact PostgreSQL or MySQL container run or on a registered external server.
//!
//! On a managed server the action attaches to the exact run first, as `database.create` does: the container id and start time
//! from the order, and the order's host and port must be a TCP port that this run publishes (read from Docker, not from the
//! order). On an external server (`external`, read from the Gateway Node) it connects to the registered host and port with the
//! TLS defaults the psql and mysql clients used: PostgreSQL prefers TLS, MySQL prefers it. Either way it logs in as
//! the connection's own user with the password from the sealed order secret, never argv or a log. The read runs inside a READ
//! ONLY transaction with a 30-second statement limit and is rolled back. A query's SQL also comes from the sealed secret. Values come back as the server's text: PostgreSQL's
//! simple query protocol and MySQL's text protocol, as `psql --csv` and `mysql --xml` printed them. A MySQL value that is not
//! UTF-8 (a BINARY or BLOB column) comes back with each invalid sequence replaced by U+FFFD. SQL NULL stays null.
//!
//! The answer is bounded: at most `ROW_LIMIT` rows and `OUTPUT_LIMIT` bytes of values; beyond either it says `truncated`. The
//! Gateway shapes the rows into the operation's result and redacts the password from it.

use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt as _;
use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow, PgSslMode};
use sqlx::{
    AssertSqlSafe, Column as _, ConnectOptions as _, Connection as _, Executor as _, Row as _,
    SqlSafeStr as _, Statement as _, ValueRef as _,
};
use zeroize::Zeroize as _;

use crate::database_run;
use crate::sql_create::{self, Driver, Endpoint, Exact};
use crate::{invalid, Failure};

/// The most rows one read answers; one more marks it truncated.
pub(crate) const ROW_LIMIT: usize = 500;
/// The most bytes of values one read answers, as the CLI's output limit did.
pub(crate) const OUTPUT_LIMIT: usize = 65_536;
/// The longest query the Gateway admits.
const SQL_MAX: usize = 16_384;
/// The longest table name `describe` takes, as the Gateway's rule.
const TABLE_MAX: usize = 64;

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Query,
    Tables,
    Schema,
    Describe,
}

/// A registered external server: its host (a DNS name or an IP literal), port and the connection's user.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct External {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
}

/// A SQLite connection's file on this Node and the account that owns it; the helper reads it as that account.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    pub(crate) path: String,
    pub(crate) owner: String,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReadDriver {
    Pgsql,
    Mysql,
    Sqlite,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    /// A managed server's exact run; or `external`; or, for SQLite, `file`.
    #[serde(default)]
    run: Option<Endpoint>,
    #[serde(default)]
    external: Option<External>,
    #[serde(default)]
    file: Option<File>,
    driver: ReadDriver,
    #[serde(default)]
    database: Option<String>,
    mode: Mode,
    #[serde(default)]
    table: Option<String>,
    /// The sealed secret: the password and, for a query, the SQL. Read with `database_run::secret`.
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// The connection's own password and, for a query, the caller's SQL, from the sealed order secret: SQL is a protected input
/// that the Gateway never stores in the clear.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Login {
    /// Empty for a SQLite file, which has no login.
    #[serde(default)]
    password: String,
    #[serde(default)]
    pub(crate) sql: Option<String>,
}

impl Login {
    pub(crate) fn password(&self) -> &str {
        &self.password
    }
}

impl Drop for Login {
    fn drop(&mut self) {
        self.password.zeroize();
        if let Some(sql) = self.sql.as_mut() {
            sql.zeroize();
        }
    }
}

/// What a read found: its column names and rows as text, in column order.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
    pub(crate) truncated: bool,
    bytes: usize,
}

impl Answer {
    /// An answer holding these rows, not truncated; the caller marks a truncation it learned elsewhere.
    pub(crate) fn from_parts(columns: Vec<String>, rows: Vec<Vec<Option<String>>>) -> Self {
        let bytes = rows
            .iter()
            .flatten()
            .map(|value| value.as_ref().map_or(0, String::len))
            .sum();
        Self {
            columns,
            rows,
            truncated: false,
            bytes,
        }
    }

    /// Takes one row unless a limit is reached; then marks the read truncated and answers false.
    pub(crate) fn push(&mut self, row: Vec<Option<String>>) -> bool {
        let size = row
            .iter()
            .map(|value| value.as_ref().map_or(0, String::len))
            .sum::<usize>();
        if self.rows.len() >= ROW_LIMIT || self.bytes + size > OUTPUT_LIMIT {
            self.truncated = true;
            return false;
        }
        self.bytes += size;
        self.rows.push(row);
        true
    }
}

/// Runs one bounded read on the exact run and answers its rows.
///
/// # Errors
///
/// The input, run or login could not be verified (`host.input_invalid`, `database.run_unavailable`,
/// `database.connect_failed`), or the server refused the read (`database.query_failed`).
pub fn database_sql_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: ReadInput = database_run::input(order)?;
    let login: Login = database_run::secret(order, key)?;
    let driver = match input.driver {
        ReadDriver::Sqlite => return sqlite(&input, &login),
        ReadDriver::Pgsql => Driver::Pgsql,
        ReadDriver::Mysql => Driver::Mysql,
    };
    let database = input
        .database
        .clone()
        .filter(|database| database_name(database))
        .ok_or_else(|| invalid("the database is not one identifier"))?;
    database_run::validate_password(login.password())?;
    let statement = statement(
        driver,
        input.mode,
        login.sql.as_deref(),
        input.table.as_deref(),
    )?;
    let (rows, run) = match (&input.run, &input.external) {
        (Some(run), None) => {
            let exact = Exact::attach(run, driver)?;
            let server = Server {
                host: exact.address.ip().to_string(),
                port: exact.address.port(),
                user: &run.user,
                external: false,
            };
            let rows = sql_create::within(exact.deadline, async {
                let rows = read(driver, &server, login.password(), &database, &statement).await?;
                exact.check()?;
                Ok(rows)
            })?;
            (rows, json!({"id": run.id, "started_at": run.started_at}))
        }
        (None, Some(external)) => {
            validate_external(external)?;
            let server = Server {
                host: external.host.clone(),
                port: external.port,
                user: &external.user,
                external: true,
            };
            let deadline = Instant::now() + EXTERNAL_BUDGET;
            let rows = sql_create::within(deadline, async {
                read(driver, &server, login.password(), &database, &statement).await
            })?;
            (rows, json!({"external": true}))
        }
        _ => return Err(invalid("a read names one exact run or one external server")),
    };
    if input.file.is_some() {
        return Err(invalid("a server read names no file"));
    }
    let mut answer = json!({"database": database, "columns": rows.columns, "rows": rows.rows,
        "truncated": rows.truncated});
    if let (Some(answer), Some(run)) = (answer.as_object_mut(), run.as_object()) {
        answer.extend(run.clone());
    }
    Ok(answer)
}

/// A SQLite file's read, in the helper that runs as the file's owner (`crate::sqlite_read`).
fn sqlite(input: &ReadInput, login: &Login) -> Result<Value, Failure> {
    let (Some(file), None, None, None) =
        (&input.file, &input.run, &input.external, &input.database)
    else {
        return Err(invalid("a SQLite read names one file and nothing else"));
    };
    let mode = match input.mode {
        Mode::Query => "query",
        Mode::Tables => "tables",
        Mode::Schema => "schema",
        Mode::Describe => "describe",
    };
    let rows = crate::sqlite_read::spawn(&crate::sqlite_read::Request {
        path: file.path.clone(),
        owner: file.owner.clone(),
        mode: mode.to_owned(),
        table: input.table.clone(),
        sql: login.sql.clone(),
    })?;
    Ok(
        json!({"file": true, "database": null, "columns": rows.columns, "rows": rows.rows, "truncated": rows.truncated}),
    )
}

/// Where a read logs in: the exact run's published endpoint, or an external server.
pub(crate) struct Server<'a> {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: &'a str,
    /// An external server gets the clients' TLS default (preferred); a managed MySQL run needs TLS for its first login.
    pub(crate) external: bool,
}

/// The time an external read may take, from its connect to its rollback: the statement limit and the login around it.
const EXTERNAL_BUDGET: Duration = Duration::from_secs(40);

/// An external server's host is a DNS name or an IP literal, its port is not 0, and the user is one login name.
pub(crate) fn validate_external(external: &External) -> Result<(), Failure> {
    let host = external.host.trim_start_matches('[').trim_end_matches(']');
    let name = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
    if !(name || host.parse::<IpAddr>().is_ok())
        || external.port == 0
        || external.user.is_empty()
        || external.user.len() > 128
        || external.user.contains(['\0', '\n', '\r'])
    {
        return Err(invalid(
            "the external server is not one host, port and login",
        ));
    }
    Ok(())
}

async fn read(
    driver: Driver,
    server: &Server<'_>,
    password: &str,
    database: &str,
    statement: &str,
) -> Result<Answer, Failure> {
    match driver {
        Driver::Pgsql => pg_read(server, password, database, statement).await,
        Driver::Mysql => my_read(server, password, database, statement).await,
    }
}

/// The one statement a mode runs. A query is the caller's SQL without its trailing semicolon; the Gateway already refused
/// what a read may not run, and the server enforces READ ONLY. A table name is checked again here before it reaches SQL.
fn statement(
    driver: Driver,
    mode: Mode,
    sql: Option<&str>,
    table: Option<&str>,
) -> Result<String, Failure> {
    match mode {
        Mode::Query => {
            let sql = sql
                .map(|sql| sql.trim().trim_end_matches(';').trim_end())
                .unwrap_or_default();
            if sql.is_empty() || sql.len() > SQL_MAX || sql.contains('\0') || table.is_some() {
                return Err(invalid("the read is not one statement"));
            }
            Ok(sql.to_owned())
        }
        Mode::Tables | Mode::Schema if sql.is_some() || table.is_some() => {
            Err(invalid("a catalog read takes no SQL or table"))
        }
        Mode::Tables => Ok(tables(driver).to_owned()),
        Mode::Schema => Ok(columns(driver, None)),
        Mode::Describe => {
            let table = table
                .filter(|table| table_name(table))
                .ok_or_else(|| invalid("the table is not one identifier"))?;
            if sql.is_some() {
                return Err(invalid("a catalog read takes no SQL"));
            }
            Ok(columns(driver, Some(table)))
        }
    }
}

/// The Gateway's database rule (`DATABASE_PATTERN`): a letter or underscore, then up to 63 letters, digits, underscores or
/// `$`, or one to three digits (a Valkey index, never read here). The name is only a connection option; it never enters SQL.
pub(crate) fn database_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let named = bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'));
    named || ((1..=3).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_digit))
}

/// A letter or underscore, then letters, digits or underscores, at most `TABLE_MAX` bytes: the Gateway's table rule.
pub(crate) fn table_name(table: &str) -> bool {
    (1..=TABLE_MAX).contains(&table.len())
        && table
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && table
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn tables(driver: Driver) -> &'static str {
    match driver {
        Driver::Mysql => "SELECT TABLE_NAME AS name FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
        Driver::Pgsql => "SELECT tablename AS name FROM pg_catalog.pg_tables WHERE schemaname = current_schema() ORDER BY tablename",
    }
}

/// One catalog query for one table (describe) or every table (schema), in column order.
fn columns(driver: Driver, table: Option<&str>) -> String {
    match driver {
        Driver::Mysql => format!(
            "SELECT c.TABLE_NAME AS table_name, c.COLUMN_NAME AS name, c.COLUMN_TYPE AS type, c.IS_NULLABLE = 'YES' AS nullable, \
             c.COLUMN_DEFAULT AS default_value, c.COLUMN_KEY = 'PRI' AS is_primary \
             FROM information_schema.COLUMNS c JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA \
             AND t.TABLE_NAME = c.TABLE_NAME AND t.TABLE_TYPE = 'BASE TABLE' WHERE c.TABLE_SCHEMA = DATABASE(){} \
             ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION",
            table.map_or_else(String::new, |table| format!(" AND c.TABLE_NAME = '{table}'"))
        ),
        Driver::Pgsql => format!(
            "SELECT c.relname AS table_name, a.attname AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS type, \
             NOT a.attnotnull AS nullable, pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_value, \
             COALESCE(i.indisprimary, false) AS is_primary FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c \
             ON c.oid = a.attrelid AND c.relkind IN ('r', 'p') AND c.relnamespace = pg_catalog.to_regnamespace(current_schema()) \
             LEFT JOIN pg_catalog.pg_attrdef ad ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
             LEFT JOIN pg_catalog.pg_index i ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) AND i.indisprimary \
             WHERE a.attnum > 0 AND NOT a.attisdropped{} ORDER BY c.relname, a.attnum",
            table.map_or_else(String::new, |table| format!(" AND c.relname = '{table}'"))
        ),
    }
}

pub(crate) fn pg_options(
    server: &Server<'_>,
    password: &str,
    database: &str,
    statement_timeout: &str,
) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(server.host.trim_start_matches('[').trim_end_matches(']'))
        .port(server.port)
        .username(server.user)
        .password(password)
        .database(database)
        .ssl_mode(PgSslMode::Prefer)
        .options([
            ("statement_timeout", statement_timeout),
            ("idle_in_transaction_session_timeout", "30000"),
        ])
        .disable_statement_logging()
}

pub(crate) fn my_options(
    server: &Server<'_>,
    password: &str,
    database: &str,
) -> MySqlConnectOptions {
    // MySQL 8.4 needs TLS for a first caching_sha2_password login; the server's own certificate is not verified. An external
    // server gets the mysql client's default: TLS when the server offers it.
    MySqlConnectOptions::new()
        .host(server.host.trim_start_matches('[').trim_end_matches(']'))
        .port(server.port)
        .username(server.user)
        .password(password)
        .database(database)
        .ssl_mode(if server.external {
            MySqlSslMode::Preferred
        } else {
            MySqlSslMode::Required
        })
        // The server's own session defaults, as the mysql client had them: `||` keeps its meaning and times their zone.
        .pipes_as_concat(false)
        .timezone(None)
        .disable_statement_logging()
}

async fn pg_read(
    server: &Server<'_>,
    password: &str,
    database: &str,
    statement: &str,
) -> Result<Answer, Failure> {
    let mut connection = pg_options(server, password, database, "30000")
        .connect()
        .await
        .map_err(|_| connect_failed())?;
    let rows = async {
        execute_pg(&mut connection, "BEGIN READ ONLY").await?;
        let mut rows = Answer::default();
        {
            let mut stream =
                sqlx::raw_sql(AssertSqlSafe(statement.to_owned())).fetch(&mut connection);
            while let Some(row) = stream.try_next().await.map_err(|_| query_failed())? {
                if rows.columns.is_empty() {
                    rows.columns = pg_columns(&row);
                }
                if !rows.push(pg_values(&row)?) {
                    break;
                }
            }
        }
        if rows.rows.is_empty() {
            // psql --csv printed the header of an empty result: describe the statement without running it. A statement
            // the server cannot prepare (SHOW, for one) keeps no columns.
            if let Ok(prepared) = (&mut connection)
                .prepare(AssertSqlSafe(statement.to_owned()).into_sql_str())
                .await
            {
                rows.columns = prepared
                    .columns()
                    .iter()
                    .map(|column| column.name().to_owned())
                    .collect();
            }
        }
        execute_pg(&mut connection, "ROLLBACK").await?;
        Ok(rows)
    }
    .await;
    let _ = connection.close().await;
    rows
}

async fn execute_pg(connection: &mut PgConnection, sql: &'static str) -> Result<(), Failure> {
    sqlx::raw_sql(sql)
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

fn pg_columns(row: &PgRow) -> Vec<String> {
    row.columns()
        .iter()
        .map(|column| column.name().to_owned())
        .collect()
}

/// Every value of a simple-protocol row is text, or SQL NULL.
fn pg_values(row: &PgRow) -> Result<Vec<Option<String>>, Failure> {
    (0..row.len())
        .map(|index| {
            let value = row.try_get_raw(index).map_err(|_| query_failed())?;
            if value.is_null() {
                return Ok(None);
            }
            value
                .as_str()
                .map(|text| Some(text.to_owned()))
                .map_err(|_| query_failed())
        })
        .collect()
}

async fn my_read(
    server: &Server<'_>,
    password: &str,
    database: &str,
    statement: &str,
) -> Result<Answer, Failure> {
    let mut connection = my_options(server, password, database)
        .connect()
        .await
        .map_err(|_| connect_failed())?;
    let rows = async {
        execute_my(&mut connection, "SET SESSION max_execution_time = 30000").await?;
        execute_my(&mut connection, "START TRANSACTION READ ONLY").await?;
        let mut rows = Answer::default();
        {
            let mut stream =
                sqlx::raw_sql(AssertSqlSafe(statement.to_owned())).fetch(&mut connection);
            while let Some(row) = stream.try_next().await.map_err(|_| query_failed())? {
                if rows.columns.is_empty() {
                    rows.columns = row
                        .columns()
                        .iter()
                        .map(|column| column.name().to_owned())
                        .collect();
                }
                if !rows.push(my_values(&row)?) {
                    break;
                }
            }
        }
        execute_my(&mut connection, "ROLLBACK").await?;
        Ok(rows)
    }
    .await;
    let _ = connection.close().await;
    rows
}

async fn execute_my(connection: &mut MySqlConnection, sql: &'static str) -> Result<(), Failure> {
    sqlx::raw_sql(sql)
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

/// Every value of a text-protocol row is the server's bytes, or SQL NULL. Bytes that are not UTF-8 are replaced.
fn my_values(row: &MySqlRow) -> Result<Vec<Option<String>>, Failure> {
    (0..row.len())
        .map(|index| {
            row.try_get_unchecked::<Option<Vec<u8>>, _>(index)
                .map(|value| value.map(|bytes| text(&bytes)))
                .map_err(|_| query_failed())
        })
        .collect()
}

/// The server's bytes as text; invalid UTF-8 sequences become U+FFFD.
pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn query_failed() -> Failure {
    Failure::new("database.query_failed", "the database read failed")
}

pub(crate) fn connect_failed() -> Failure {
    Failure::new("database.connect_failed", "the database login failed")
}

#[cfg(test)]
#[path = "sql_read_tests.rs"]
mod tests;

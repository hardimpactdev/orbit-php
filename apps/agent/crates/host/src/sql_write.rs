//! One journaled SQL statement on the connection's own login. Only the typed count leaves the executor.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Executor as _, SqlSafeStr as _, Statement as _};

use crate::{
    database_run, invalid,
    sql_create::{self, Driver, Endpoint, Exact},
    sql_read::{self, External, File, Login, ReadDriver, Server},
    Failure,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    driver: ReadDriver,
    database: Option<String>,
    run: Option<Endpoint>,
    external: Option<External>,
    file: Option<File>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

pub(crate) fn unknown() -> Failure {
    Failure::new(
        "database.write_outcome_unknown",
        "The write has no confirmed outcome",
    )
}

/// Runs the statement once. The executor journal owns duplicate delivery and restart recovery.
///
/// # Errors
/// Returns a static refusal, a driver rejection or an unknown outcome after submission.
pub fn database_sql_write(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Input = database_run::input(order)?;
    let login: Login = database_run::secret(order, key)?;
    let sql = login
        .sql
        .as_deref()
        .map(str::trim)
        .filter(|sql| !sql.is_empty() && sql.len() <= 16_384 && !sql.contains('\0'))
        .ok_or_else(|| invalid("a write needs one bounded SQL statement"))?;
    let driver = match input.driver {
        ReadDriver::Sqlite => {
            let (Some(file), None, None, None) =
                (input.file, input.run, input.external, input.database)
            else {
                return Err(invalid("a SQLite write names one file"));
            };
            let count = crate::sqlite_read::spawn_write(file.path, file.owner, sql)?;
            return Ok(json!({"file":true,"row_count":count}));
        }
        ReadDriver::Pgsql => Driver::Pgsql,
        ReadDriver::Mysql => Driver::Mysql,
    };
    let database = input
        .database
        .as_deref()
        .filter(|name| sql_read::database_name(name))
        .ok_or_else(|| invalid("the write needs a database name"))?;
    database_run::validate_password(login.password())?;
    match (input.run, input.external, input.file) {
        (Some(run), None, None) => {
            let exact = Exact::attach(&run, driver)?;
            let server = Server {
                host: exact.address.ip().to_string(),
                port: exact.address.port(),
                user: &run.user,
                external: false,
            };
            let count = sql_create::within(
                exact.deadline,
                write(driver, &server, &login, database, sql, Some(&exact)),
            )?;
            Ok(json!({"id":run.id,"started_at":run.started_at,"row_count":count}))
        }
        (None, Some(external), None) => {
            sql_read::validate_external(&external)?;
            let server = Server {
                host: external.host,
                port: external.port,
                user: &external.user,
                external: true,
            };
            let deadline = Instant::now() + Duration::from_secs(40);
            let count = sql_create::within(
                deadline,
                write(driver, &server, &login, database, sql, None),
            )?;
            Ok(json!({"external":true,"row_count":count}))
        }
        _ => Err(invalid("a SQL write names one server")),
    }
}

async fn write(
    driver: Driver,
    server: &Server<'_>,
    login: &Login,
    database: &str,
    sql: &str,
    exact: Option<&Exact<'_>>,
) -> Result<u64, Failure> {
    // Reserve time after the write budget to close the connection and return a typed outcome.
    let deadline = exact.map_or_else(
        || Instant::now() + Duration::from_secs(38),
        |run| {
            run.deadline
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(run.deadline)
        },
    );
    let check = || exact.map_or(Ok(()), Exact::check);
    let submit_by = tokio::time::Instant::from_std(deadline);
    match driver {
        Driver::Pgsql => {
            let mut connection = sql_read::pg_options(server, login.password(), database)
                .connect()
                .await
                .map_err(|_| sql_read::connect_failed())?;
            check()?;
            // Extended protocol Parse enforces one statement. SQLx drains protocol rows and only returns command tags here.
            let result = tokio::time::timeout_at(
                submit_by,
                sqlx::query(AssertSqlSafe(sql.to_owned()))
                    .persistent(false)
                    .execute(&mut connection),
            )
            .await
            .map_err(|_| unknown())?
            .map_err(|error| write_error(&error))?;
            Ok(result.rows_affected())
        }
        Driver::Mysql => {
            let mut connection = sql_read::my_options(server, login.password(), database)
                .found_rows(false)
                .connect()
                .await
                .map_err(|_| sql_read::connect_failed())?;
            sqlx::raw_sql("SET SESSION max_execution_time = 30000")
                .execute(&mut connection)
                .await
                .map_err(|_| sql_read::query_failed())?;
            check()?;
            tokio::time::timeout_at(submit_by, mysql_statement(&mut connection, sql))
                .await
                .map_err(|_| unknown())?
        }
    }
}

async fn mysql_statement(
    connection: &mut sqlx::MySqlConnection,
    sql: &str,
) -> Result<u64, Failure> {
    let result = match (&mut *connection)
        .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
        .await
    {
        Ok(statement) => statement.query().execute(connection).await,
        Err(sqlx::Error::Database(error))
            if error
                .downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .number()
                == 1295 =>
        {
            // The server explicitly rejected PREPARE for this command. SQLx's text session allows stacked queries,
            // so the fallback accepts no separator even in dialect-specific quoted strings or executable comments.
            let text = sql.trim_end().strip_suffix(';').unwrap_or(sql);
            if text.contains(';') {
                return Err(sql_read::query_failed());
            }
            sqlx::raw_sql(AssertSqlSafe(text.to_owned()))
                .execute(connection)
                .await
        }
        Err(error) => Err(error),
    };
    result
        .map(|result| result.rows_affected())
        .map_err(|error| write_error(&error))
}

fn write_error(error: &sqlx::Error) -> Failure {
    match error {
        sqlx::Error::Database(_) => sql_read::query_failed(),
        _ => unknown(),
    }
}

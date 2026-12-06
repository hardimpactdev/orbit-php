//! One journaled SQL statement on the connection's own login. Only the typed count leaves the executor.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::mysql::{MySqlConnectOptions, MySqlDatabaseError};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Executor as _, SqlSafeStr as _, Statement as _};
use tokio::time::{self, Instant as TokioInstant};

use crate::{
    Failure, database_run, invalid,
    sql_create::{self, Driver, Endpoint, Exact},
    sql_read::{self, External, File, Login, ReadDriver, Server},
};

const UNKNOWN: &str = "database.write_outcome_unknown";
const MYSQL_DRAIN: Duration = Duration::from_secs(15);
const PG_STATEMENT_TIMEOUT_MS: u64 = 25_000;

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
    Failure::new(UNKNOWN, "The write has no confirmed outcome")
}

fn drain_unconfirmed() -> Failure {
    Failure::new(
        "database.write_drain_unconfirmed",
        "The MySQL write session could not be confirmed stopped",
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
            let count = run_write(driver, &server, &login, database, sql, Some(&exact))?;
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
            let count = run_write(driver, &server, &login, database, sql, None)?;
            Ok(json!({"external":true,"row_count":count}))
        }
        _ => Err(invalid("a SQL write names one server")),
    }
}

fn run_write(
    driver: Driver,
    server: &Server<'_>,
    login: &Login,
    database: &str,
    sql: &str,
    exact: Option<&Exact<'_>>,
) -> Result<u64, Failure> {
    let deadline = exact.map_or_else(
        || Instant::now() + Duration::from_secs(39),
        |run| run.deadline,
    );
    let submit_by = TokioInstant::from_std(
        deadline
            .checked_sub(Duration::from_secs(1))
            .ok_or_else(sql_read::query_failed)?,
    );
    let mysql = matches!(driver, Driver::Mysql);
    let finish_by = if mysql {
        deadline + MYSQL_DRAIN
    } else {
        deadline
    };
    sql_create::run_until(
        finish_by,
        write(driver, server, login, database, sql, exact, submit_by),
        if mysql { drain_unconfirmed } else { unknown },
    )
}

async fn write(
    driver: Driver,
    server: &Server<'_>,
    login: &Login,
    database: &str,
    sql: &str,
    exact: Option<&Exact<'_>>,
    submit_by: TokioInstant,
) -> Result<u64, Failure> {
    let check = || exact.map_or(Ok(()), Exact::check);
    match driver {
        Driver::Pgsql => {
            let mut connection = sql_read::pg_options(
                server,
                login.password(),
                database,
                &PG_STATEMENT_TIMEOUT_MS.to_string(),
            )
            .connect()
            .await
            .map_err(|_| sql_read::connect_failed())?;
            check()?;
            // The server's statement timer must fit even if login or the run check was slow.
            if submit_by.saturating_duration_since(TokioInstant::now())
                < Duration::from_millis(PG_STATEMENT_TIMEOUT_MS + 1_000)
            {
                return Err(sql_read::query_failed());
            }
            // Extended protocol Parse enforces one statement. SQLx drains protocol rows and only returns command tags here.
            let result = time::timeout_at(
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
            let options =
                sql_read::my_options(server, login.password(), database).found_rows(false);
            mysql_write(&options, sql, check, submit_by).await
        }
    }
}

async fn mysql_write(
    options: &MySqlConnectOptions,
    sql: &str,
    check: impl FnOnce() -> Result<(), Failure>,
    submit_by: TokioInstant,
) -> Result<u64, Failure> {
    let (mut connection, session) = time::timeout_at(submit_by, async {
        let mut connection = options.connect().await.map_err(|_| sql_read::connect_failed())?;
        sqlx::raw_sql("SET SESSION innodb_lock_wait_timeout = 25, SESSION lock_wait_timeout = 25, SESSION max_execution_time = 25000")
            .execute(&mut connection)
            .await
            .map_err(|_| sql_read::query_failed())?;
        let session = sqlx::query_as::<_, (u64, String)>("SELECT CAST(CONNECTION_ID() AS UNSIGNED), @@server_uuid")
            .fetch_one(&mut connection)
            .await
            .map_err(|_| sql_read::query_failed())?;
        Ok((connection, session))
    })
    .await
    .map_err(|_| sql_read::connect_failed())??;
    check()?;
    if TokioInstant::now() >= submit_by {
        return Err(sql_read::query_failed());
    }
    match time::timeout_at(submit_by, mysql_statement(&mut connection, sql)).await {
        Ok(Ok(Some(count))) => return Ok(count),
        Ok(Ok(None)) => return Err(unknown()),
        Ok(Err(failure)) if failure.code != UNKNOWN => return Err(failure),
        _ => {}
    }

    // Dropping the query future does not cancel it on the server. Keep the original session alive
    // until the control session has addressed its thread, then wait for it to leave the server.
    time::timeout_at(
        submit_by + MYSQL_DRAIN,
        mysql_drain(options, connection, session),
    )
    .await
    .map_err(|_| drain_unconfirmed())??;
    Err(unknown())
}

async fn mysql_drain(
    options: &MySqlConnectOptions,
    connection: sqlx::MySqlConnection,
    (id, server): (u64, String),
) -> Result<(), Failure> {
    let mut control = options.connect().await.map_err(|_| drain_unconfirmed())?;
    let control_server = sqlx::query_scalar::<_, String>("SELECT @@server_uuid")
        .fetch_one(&mut control)
        .await
        .map_err(|_| drain_unconfirmed())?;
    if control_server != server {
        return Err(drain_unconfirmed());
    }
    // KILL uses a server-generated integer, which the MySQL protocol cannot bind as a parameter.
    match sqlx::raw_sql(AssertSqlSafe(format!("KILL QUERY {id}")))
        .execute(&mut control)
        .await
    {
        Ok(_) => {}
        Err(error) if mysql_error(&error) == Some(1094) => return Ok(()),
        Err(_) => return Err(drain_unconfirmed()),
    }
    drop(connection);
    while sqlx::query("SELECT 1 FROM information_schema.PROCESSLIST WHERE ID = ?")
        .bind(id)
        .fetch_optional(&mut control)
        .await
        .map_err(|_| drain_unconfirmed())?
        .is_some()
    {
        time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

async fn mysql_statement(
    connection: &mut sqlx::MySqlConnection,
    sql: &str,
) -> Result<Option<u64>, Failure> {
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
    match result {
        Ok(result) => Ok(Some(result.rows_affected())),
        // The server itself ended the statement, including lock and metadata lock timeouts.
        Err(error) if matches!(mysql_error(&error), Some(1205 | 1317 | 3024)) => Ok(None),
        Err(error) => Err(write_error(&error)),
    }
}

fn mysql_error(error: &sqlx::Error) -> Option<u16> {
    error
        .as_database_error()?
        .try_downcast_ref::<MySqlDatabaseError>()
        .map(MySqlDatabaseError::number)
}

fn write_error(error: &sqlx::Error) -> Failure {
    match error {
        sqlx::Error::Database(_) => sql_read::query_failed(),
        _ => unknown(),
    }
}

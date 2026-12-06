//! One journaled SQL statement on the connection's own login. Only the typed count leaves the executor.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use orbit_executor_core::{
    action::Action,
    executor::{ORDER_EXPIRED, RUN_INTERRUPTED},
    journal::{self, Outcome, Record},
    order::VerifiedOrder,
};
use serde::{Deserialize, Serialize};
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
const DRAIN_UNCONFIRMED: &str = "database.write_drain_unconfirmed";
const MYSQL_DRAIN: Duration = Duration::from_secs(15);
const PG_STATEMENT_TIMEOUT_MS: u64 = 25_000;
type Note<'a> = &'a dyn Fn(&Value) -> Result<(), String>;

#[derive(Serialize, Deserialize)]
struct MysqlSession {
    id: u64,
    server: MysqlServer,
    marker: String,
}

#[derive(Serialize, Deserialize)]
struct MysqlServer {
    uuid: String,
    started: i64,
    uptime: i64,
}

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
        DRAIN_UNCONFIRMED,
        "The MySQL write session could not be confirmed stopped",
    )
}

/// Runs the statement once. The executor journal owns duplicate delivery and restart recovery.
///
/// # Errors
/// Returns a static refusal, a driver rejection or an unknown outcome after submission.
pub fn database_sql_write(
    order: &VerifiedOrder,
    key: &Path,
    note: Note<'_>,
) -> Result<Value, Failure> {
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
            let count = run_write(
                driver,
                &server,
                &login,
                database,
                sql,
                Some(&exact),
                (order, note),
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
            let count = run_write(driver, &server, &login, database, sql, None, (order, note))?;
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
    witness: (&VerifiedOrder, Note<'_>),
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
        write(
            driver, server, login, database, sql, exact, submit_by, witness,
        ),
        if mysql { drain_unconfirmed } else { unknown },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the SQL placement, login, deadline and durable witness are distinct"
)]
async fn write(
    driver: Driver,
    server: &Server<'_>,
    login: &Login,
    database: &str,
    sql: &str,
    exact: Option<&Exact<'_>>,
    submit_by: TokioInstant,
    (order, note): (&VerifiedOrder, Note<'_>),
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
            mysql_write(&options, sql, check, submit_by, order, note).await
        }
    }
}

async fn mysql_write(
    options: &MySqlConnectOptions,
    sql: &str,
    check: impl FnOnce() -> Result<(), Failure>,
    submit_by: TokioInstant,
    order: &VerifiedOrder,
    note: Note<'_>,
) -> Result<u64, Failure> {
    let (mut connection, session) = time::timeout_at(submit_by, async {
        let mut connection = options.connect().await.map_err(|_| sql_read::connect_failed())?;
        sqlx::raw_sql("SET SESSION innodb_lock_wait_timeout = 25, SESSION lock_wait_timeout = 25, SESSION max_execution_time = 25000")
            .execute(&mut connection)
            .await
            .map_err(|_| sql_read::query_failed())?;
        let id = sqlx::query_scalar::<_, u64>("SELECT CAST(CONNECTION_ID() AS UNSIGNED)")
            .fetch_one(&mut connection)
            .await
            .map_err(|_| sql_read::query_failed())?;
        let server = mysql_server(&mut connection).await.map_err(|_| sql_read::query_failed())?;
        let marker = order.nonce().to_string();
        let locked = sqlx::query_scalar::<_, Option<i64>>("SELECT CAST(GET_LOCK(?, 0) AS SIGNED)")
            .bind(&marker).fetch_one(&mut connection).await.map_err(|_| sql_read::query_failed())?;
        if locked != Some(1) {
            return Err(sql_read::query_failed());
        }
        let session = MysqlSession { id, server, marker };
        Ok((connection, session))
    })
    .await
    .map_err(|_| sql_read::connect_failed())??;
    check()?;
    note(&json!({"mysql": session})).map_err(|_| sql_read::query_failed())?;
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
    session: MysqlSession,
) -> Result<(), Failure> {
    let mut control = options.connect().await.map_err(|_| drain_unconfirmed())?;
    if session_stopped(&mut control, &session).await? {
        return Ok(());
    }
    let owner = sqlx::query_scalar::<_, Option<u64>>("SELECT CAST(IS_USED_LOCK(?) AS UNSIGNED)")
        .bind(&session.marker)
        .fetch_one(&mut control)
        .await
        .map_err(|_| drain_unconfirmed())?;
    if owner != Some(session.id) {
        return Err(drain_unconfirmed());
    }
    // KILL uses a server-generated integer, which the MySQL protocol cannot bind as a parameter.
    match sqlx::raw_sql(AssertSqlSafe(format!("KILL QUERY {}", session.id)))
        .execute(&mut control)
        .await
    {
        Ok(_) => {}
        Err(error) if mysql_error(&error) == Some(1094) => return Ok(()),
        Err(_) => return Err(drain_unconfirmed()),
    }
    drop(connection);
    while thread_exists(&mut control, session.id).await? {
        time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

async fn mysql_server(connection: &mut sqlx::MySqlConnection) -> Result<MysqlServer, Failure> {
    let (now, uuid) = sqlx::query_as::<_, (i64, String)>(
        "SELECT CAST(UNIX_TIMESTAMP() AS SIGNED), @@server_uuid",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(|_| drain_unconfirmed())?;
    // SHOW GLOBAL STATUS is available to the session's login without access to performance_schema tables.
    let (_, uptime) = sqlx::query_as::<_, (String, String)>("SHOW GLOBAL STATUS LIKE 'Uptime'")
        .fetch_one(connection)
        .await
        .map_err(|_| drain_unconfirmed())?;
    let uptime = uptime.parse::<i64>().map_err(|_| drain_unconfirmed())?;
    Ok(MysqlServer {
        uuid,
        started: now.saturating_sub(uptime),
        uptime,
    })
}

async fn thread_exists(connection: &mut sqlx::MySqlConnection, id: u64) -> Result<bool, Failure> {
    Ok(
        sqlx::query("SELECT 1 FROM information_schema.PROCESSLIST WHERE ID = ?")
            .bind(id)
            .fetch_optional(connection)
            .await
            .map_err(|_| drain_unconfirmed())?
            .is_some(),
    )
}

async fn session_stopped(
    connection: &mut sqlx::MySqlConnection,
    session: &MysqlSession,
) -> Result<bool, Failure> {
    let server = mysql_server(connection).await?;
    if server.uuid != session.server.uuid {
        return Err(drain_unconfirmed());
    }
    // Both samples are in whole seconds. A new boot is evidence only outside that sampling uncertainty.
    let restarted = server.started > session.server.started.saturating_add(2)
        && server.uptime.saturating_add(2) < session.server.uptime;
    Ok(restarted || !thread_exists(connection, session.id).await?)
}

/// Checks a closed MySQL write claim on this executor. The receipt contains only the drain verdict.
///
/// # Errors
/// Refuses a malformed check or an endpoint whose session state cannot be verified.
pub fn database_sql_write_drain(
    order: &VerifiedOrder,
    key: &Path,
    path: &Path,
) -> Result<Value, Failure> {
    let operation = order.operation().as_str();
    let Some(id) = operation.strip_suffix(":drain-write") else {
        return Err(invalid("a drain check must follow a database write"));
    };
    let write = format!("{id}:run-write");
    let records = journal::read(path).map_err(|_| drain_unconfirmed())?;
    let matches_write = |row: &journal::DoneKey| {
        row.action == Action::DatabaseSqlWrite
            && row.operation.as_str() == write
            && &row.target == order.target()
    };
    let completed = records.iter().rev().find_map(|record| match record {
        Record::Done {
            nonce,
            key,
            outcome,
            ..
        } if matches_write(key)
            && !matches!(outcome, Outcome::Failed { code, .. } if code == ORDER_EXPIRED) =>
        {
            Some((nonce, outcome))
        }
        _ => None,
    });
    let Some((nonce, outcome)) = completed else {
        return Ok(json!({"drained": false}));
    };
    if !matches!(outcome, Outcome::Failed { code, .. } if matches!(code.as_str(), RUN_INTERRUPTED | DRAIN_UNCONFIRMED))
    {
        return Ok(json!({"drained": true}));
    }
    let Some(session) = records.iter().rev().find_map(|record| match record {
        Record::Note {
            nonce: original,
            key,
            note,
        } if original == nonce && matches_write(key) => {
            serde_json::from_value::<MysqlSession>(note["mysql"].clone()).ok()
        }
        _ => None,
    }) else {
        return Ok(json!({"drained": false}));
    };

    let input: Input = database_run::input(order)?;
    let login: Login = database_run::secret(order, key)?;
    database_run::validate_password(login.password())?;
    let database = input
        .database
        .as_deref()
        .filter(|name| sql_read::database_name(name))
        .ok_or_else(|| invalid("the drain check needs a database name"))?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let options = match (input.driver, input.run, input.external, input.file) {
        (ReadDriver::Mysql, Some(run), None, None) => {
            let exact = Exact::attach(&run, Driver::Mysql)?;
            let server = Server {
                host: exact.address.ip().to_string(),
                port: exact.address.port(),
                user: &run.user,
                external: false,
            };
            sql_read::my_options(&server, login.password(), database)
        }
        (ReadDriver::Mysql, None, Some(external), None) => {
            sql_read::validate_external(&external)?;
            let server = Server {
                host: external.host,
                port: external.port,
                user: &external.user,
                external: true,
            };
            sql_read::my_options(&server, login.password(), database)
        }
        _ => return Err(invalid("a drain check names one MySQL server")),
    };
    let drained = sql_create::run_until(
        deadline,
        async {
            let mut connection = options.connect().await.map_err(|_| drain_unconfirmed())?;
            session_stopped(&mut connection, &session).await
        },
        drain_unconfirmed,
    )?;
    Ok(json!({"drained": drained}))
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

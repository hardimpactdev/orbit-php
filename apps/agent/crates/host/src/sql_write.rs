//! One journaled SQL statement on the connection's own login. Only the typed count leaves the executor.

use std::{
    future::Future,
    path::Path,
    time::{Duration, Instant},
};

use orbit_executor_core::{
    action::Action,
    executor::{ORDER_EXPIRED, RUN_INTERRUPTED},
    journal::{self, DoneKey, Outcome, Record, DONE_RETENTION_MS},
    order::VerifiedOrder,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlDatabaseError};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Executor as _, SqlSafeStr as _, Statement as _};
use tokio::time::{self, Instant as TokioInstant};

use crate::{
    database_run, invalid,
    sql_create::{self, Driver, Endpoint, Exact},
    sql_read::{self, External, File, Login, ReadDriver, Server},
    Failure,
};

const UNKNOWN: &str = "database.write_outcome_unknown";
const DRAIN_UNCONFIRMED: &str = "database.write_drain_unconfirmed";
const MYSQL_DRAIN: Duration = Duration::from_secs(15);
const PG_STATEMENT_TIMEOUT_MS: u64 = 25_000;
type Note<'a> = &'a dyn Fn(&Value) -> Result<(), String>;

#[derive(Serialize, Deserialize)]
struct MysqlSession {
    #[serde(flatten)]
    witness: MysqlWitness,
    marker: String,
}

#[derive(Serialize, Deserialize)]
struct MysqlWitness {
    id: u64,
    server: MysqlServer,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrainInput {
    driver: ReadDriver,
    database: String,
    run: Option<Endpoint>,
    external: Option<External>,
    first_write_ms: u64,
    closed_write_ms: u64,
    session: Option<MysqlWitness>,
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
        let session = MysqlSession { witness: MysqlWitness { id, server }, marker };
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
    if session_stopped(&mut control, &session.witness).await? {
        return Ok(());
    }
    let owner = sqlx::query_scalar::<_, Option<u64>>("SELECT CAST(IS_USED_LOCK(?) AS UNSIGNED)")
        .bind(&session.marker)
        .fetch_one(&mut control)
        .await
        .map_err(|_| drain_unconfirmed())?;
    let id = session.witness.id;
    if owner != Some(id) {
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
    while thread_exists(&mut control, id).await? {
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
    session: &MysqlWitness,
) -> Result<bool, Failure> {
    let server = mysql_server(connection).await?;
    session_stopped_at(
        &server,
        &session.server,
        thread_exists(connection, session.id),
    )
    .await
}

async fn session_stopped_at(
    server: &MysqlServer,
    recorded: &MysqlServer,
    thread_present: impl Future<Output = Result<bool, Failure>>,
) -> Result<bool, Failure> {
    if server.uuid != recorded.uuid {
        return Err(drain_unconfirmed());
    }
    // Both samples are in whole seconds. A new boot is evidence only outside that sampling uncertainty.
    let restarted = server.started > recorded.started.saturating_add(2);
    Ok(restarted || !thread_present.await?)
}

enum WriteClaim {
    NotOpened,
    Open,
    Stopped,
    Unconfirmed,
    Session(MysqlWitness),
}

fn mysql_claim(records: &[Record], original: &DoneKey) -> WriteClaim {
    let completed = records.iter().rev().find_map(|record| match record {
        Record::Done {
            nonce,
            key,
            outcome,
            ..
        } if key == original
            && !matches!(outcome, Outcome::Failed { code, .. } if code == ORDER_EXPIRED) =>
        {
            Some((nonce, outcome))
        }
        _ => None,
    });
    let Some((nonce, outcome)) = completed else {
        return if records
            .iter()
            .any(|record| matches!(record, Record::Open { key, .. } if key == original))
        {
            WriteClaim::Open
        } else {
            WriteClaim::NotOpened
        };
    };
    if !matches!(outcome, Outcome::Failed { code, .. } if matches!(code.as_str(), RUN_INTERRUPTED | DRAIN_UNCONFIRMED))
    {
        return WriteClaim::Stopped;
    }
    records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Note {
                nonce: observed,
                key,
                note,
            } if observed == nonce && key == original => {
                serde_json::from_value::<MysqlSession>(note["mysql"].clone())
                    .ok()
                    .map(|session| session.witness)
            }
            _ => None,
        })
        .map_or(WriteClaim::Unconfirmed, WriteClaim::Session)
}

fn drain_result(state: &str, session: Option<&MysqlWitness>) -> Value {
    json!({"drained": state == "stopped", "state": state, "session": session})
}

fn proves_unsent(claim: &WriteClaim, first_write_ms: u64, now: u64) -> bool {
    matches!(claim, WriteClaim::NotOpened) && now.saturating_sub(first_write_ms) < DONE_RETENTION_MS
}

/// Checks whether a MySQL write could still act. Only its session witness and the drain verdict leave the Node.
///
/// # Errors
/// Refuses a malformed check or an invalid order binding.
pub fn database_sql_write_drain(
    order: &VerifiedOrder,
    key: &Path,
    path: &Path,
) -> Result<Value, Failure> {
    let input: DrainInput = database_run::input(order)?;
    let now = orbit_executor_core::server::now_ms();
    if !matches!(input.driver, ReadDriver::Mysql)
        || input.first_write_ms == 0
        || input.first_write_ms >= input.closed_write_ms
        || input.closed_write_ms > now
    {
        return Err(invalid("a drain check needs a closed MySQL write window"));
    }
    let Some(id) = order.operation().as_str().strip_suffix(":drain-write") else {
        return Err(invalid("a drain check must follow a database write"));
    };
    let original = DoneKey {
        operation: format!("{id}:run-write")
            .parse()
            .map_err(|_| invalid("invalid MySQL write identity"))?,
        target: order.target().clone(),
        action: Action::DatabaseSqlWrite,
    };
    let records = journal::read(path).map_err(|_| drain_unconfirmed())?;
    let claim = mysql_claim(&records, &original);
    let session = match claim {
        WriteClaim::Stopped => return Ok(drain_result("stopped", None)),
        WriteClaim::NotOpened
            if input.session.is_none() && proves_unsent(&claim, input.first_write_ms, now) =>
        {
            return Ok(drain_result("stopped", None));
        }
        WriteClaim::Open => return Ok(drain_result("unconfirmed", input.session.as_ref())),
        WriteClaim::Session(session) => session,
        WriteClaim::NotOpened | WriteClaim::Unconfirmed => {
            let Some(session) = input.session else {
                return Ok(drain_result("unconfirmed", None));
            };
            session
        }
    };
    let login: Login = database_run::secret(order, key)?;
    database_run::validate_password(login.password())?;
    let database = &input.database;
    if !sql_read::database_name(database) {
        return Err(invalid("the drain check needs a database name"));
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    let options = match (input.run, input.external) {
        (Some(run), None) => {
            let Ok(exact) = Exact::attach(&run, Driver::Mysql) else {
                let docker =
                    orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", deadline);
                let ended = docker
                    .exact_run_ended(&run.id, &run.started_at)
                    .unwrap_or(false);
                return Ok(drain_result(
                    if ended { "stopped" } else { "unconfirmed" },
                    Some(&session),
                ));
            };
            let server = Server {
                host: exact.address.ip().to_string(),
                port: exact.address.port(),
                user: &run.user,
                external: false,
            };
            sql_read::my_options(&server, login.password(), database)
        }
        (None, Some(external)) => {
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
    let state = sql_create::run_until(
        deadline,
        async {
            let mut connection =
                match time::timeout(Duration::from_secs(4), options.connect()).await {
                    Ok(Ok(connection)) => connection,
                    Ok(Err(error)) => return Ok(mysql_login_failure(mysql_error(&error))),
                    Err(_) => return Ok("unconfirmed"),
                };
            Ok(match session_stopped(&mut connection, &session).await {
                Ok(true) => "stopped",
                Ok(false) => "visible",
                Err(_) => "unconfirmed",
            })
        },
        drain_unconfirmed,
    )
    .unwrap_or("unconfirmed");
    Ok(drain_result(state, Some(&session)))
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

fn mysql_login_failure(code: Option<u16>) -> &'static str {
    match code {
        Some(1044 | 1045) => "login_unavailable",
        _ => "unconfirmed",
    }
}

fn write_error(error: &sqlx::Error) -> Failure {
    match error {
        sqlx::Error::Database(_) => sql_read::query_failed(),
        _ => unknown(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use super::*;

    #[test]
    fn only_mysql_access_denials_allow_manual_confirmation() {
        for code in [1044, 1045] {
            assert_eq!(mysql_login_failure(Some(code)), "login_unavailable");
        }
        for code in [None, Some(1040), Some(1129), Some(1049), Some(2026)] {
            assert_eq!(mysql_login_failure(code), "unconfirmed");
        }
    }

    #[tokio::test]
    async fn a_different_mysql_uuid_cannot_verify_the_session() {
        let recorded = mysql_boot("original", 100, 5);
        let observed = mysql_boot("other", 110, 30);
        let verdict = session_stopped_at(&observed, &recorded, async {
            panic!("a different server cannot check the original thread");
        })
        .await;
        assert_eq!(verdict.unwrap_err().code, DRAIN_UNCONFIRMED);
    }

    #[tokio::test]
    async fn a_new_mysql_boot_proves_stop_even_if_uptime_has_grown_and_id_was_reused() {
        let recorded = mysql_boot("same", 100, 5);
        let observed = mysql_boot("same", 103, 30);
        assert!(session_stopped_at(&observed, &recorded, ready(Ok(true)))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn an_unchanged_mysql_boot_requires_the_thread_to_be_gone() {
        let recorded = mysql_boot("same", 100, 5);
        let observed = mysql_boot("same", 102, 30);
        for present in [true, false] {
            assert_eq!(
                session_stopped_at(&observed, &recorded, ready(Ok(present)))
                    .await
                    .unwrap(),
                !present
            );
        }
    }

    fn mysql_boot(uuid: &str, started: i64, uptime: i64) -> MysqlServer {
        MysqlServer {
            uuid: uuid.to_owned(),
            started,
            uptime,
        }
    }

    #[test]
    fn expired_orders_without_an_open_write_are_drained() {
        let key = DoneKey {
            operation: "42:run-write".parse().unwrap(),
            action: Action::DatabaseSqlWrite,
            target: "7".parse().unwrap(),
        };
        let nonce = "00000000000000000000000000000001".parse().unwrap();
        let mut records = vec![
            Record::Seen {
                nonce,
                key: key.clone(),
                expires_ms: 18_000,
            },
            Record::Done {
                nonce,
                key: key.clone(),
                outcome: Outcome::failed(ORDER_EXPIRED),
                at_ms: 18_000,
            },
        ];
        let now = 130_000;
        assert!(proves_unsent(&mysql_claim(&records, &key), 10_000, now));
        assert!(!proves_unsent(
            &mysql_claim(&records, &key),
            10_000,
            10_000 + DONE_RETENTION_MS
        ));
        records.insert(
            1,
            Record::Open {
                nonce,
                key: key.clone(),
                expires_ms: 18_000,
                power_check: orbit_executor_core::order::PowerCheck::Default,
                input: json!({}),
            },
        );
        assert!(!proves_unsent(&mysql_claim(&records, &key), 10_000, now));
    }
}

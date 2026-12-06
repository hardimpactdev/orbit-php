//! Creation of one managed database for `database.create`: the owner, its credential, the databases, their grants and the
//! owner's own login, on one exact PostgreSQL or MySQL container run, through sqlx.
//!
//! One code path serves both drivers. Each action attaches to the exact run first: the container id and start time from the
//! order, and the order's host and port must be a TCP port that this run publishes (read from Docker, not from the order).
//! The run is checked again after the work. Secrets come only from the sealed order input; they never reach argv, a log or
//! an answer, and a failure carries a code only. PostgreSQL gets a SCRAM verifier, so the plaintext never reaches its SQL.
//! The owner is created locked (`NOLOGIN` or `ACCOUNT LOCK`) and opened only after its credential is installed.
//! `database.destroy`'s removal actions live in the child module `sql_destroy.rs`.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _};
use zeroize::Zeroize as _;

use crate::database_run;
use crate::{invalid, Failure};

/// The time one action may take, from its attach to its last check.
const BUDGET: Duration = Duration::from_secs(30);
/// The most test workers an Instance's pool has, as Gateway admission allows.
const MAX_TEST_PROCESSES: usize = 32;
/// The primary database, its test database and one database a test worker.
const MAX_DATABASES: usize = 2 + MAX_TEST_PROCESSES;
/// Random bytes of the password the login check offers first. A server that accepts it does not check passwords.
const PROBE_BYTES: usize = 24;

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Driver {
    Pgsql,
    Mysql,
}

impl Driver {
    /// The administrative login and catalog of the server.
    fn admin(self) -> (&'static str, &'static str) {
        match self {
            Self::Pgsql => ("postgres", "postgres"),
            Self::Mysql => ("root", "mysql"),
        }
    }

    /// The container port the server listens on.
    pub(crate) fn container_port(self) -> u16 {
        match self {
            Self::Pgsql => 5432,
            Self::Mysql => 3306,
        }
    }

    fn owner_max(self) -> usize {
        match self {
            Self::Pgsql => 63,
            Self::Mysql => 32,
        }
    }

    fn database_max(self) -> usize {
        match self {
            Self::Pgsql => 63,
            Self::Mysql => 64,
        }
    }
}

/// The exact run and the endpoint the order names.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Endpoint {
    pub(crate) id: String,
    pub(crate) started_at: String,
    pub(crate) container_port: u16,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    run: Endpoint,
    driver: Driver,
    owner: String,
    databases: Vec<String>,
    attempt: Option<String>,
    /// MySQL: the test prefix the create grants; a database under it that is not planned belongs to someone else.
    #[serde(default)]
    test_prefix: Option<String>,
    /// The Gateway recorded this owner already (an Instance's shared owner, or a repair): a plain owner of that name is
    /// adopted whatever attempt tagged it (`adopt_owner: true`).
    #[serde(default, rename = "adopt_owner", deserialize_with = "adopt_owner")]
    claim: Claim,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerInput {
    run: Endpoint,
    driver: Driver,
    server: String,
    owner: String,
    attempt: String,
    #[serde(default, rename = "adopt_owner", deserialize_with = "adopt_owner")]
    claim: Claim,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaInput {
    run: Endpoint,
    driver: Driver,
    server: String,
    owner: String,
    attempt: String,
    databases: Vec<String>,
    test_prefix: Option<String>,
    locale: Option<String>,
    #[serde(default, rename = "adopt_owner", deserialize_with = "adopt_owner")]
    claim: Claim,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginInput {
    run: Endpoint,
    driver: Driver,
    database: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// The sealed admin password.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admin {
    password: String,
}

/// The sealed admin password and the owner's credential: a SCRAM verifier for PostgreSQL, the password for MySQL.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    password: String,
    credential: String,
}

impl Drop for Admin {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.password.zeroize();
        self.credential.zeroize();
    }
}

/// One attached run: the published endpoint and the init PID Docker reported for it.
pub(crate) struct Exact<'a> {
    pub(crate) run: &'a Endpoint,
    pub(crate) address: SocketAddr,
    pid: u32,
    pub(crate) deadline: Instant,
}

impl<'a> Exact<'a> {
    pub(crate) fn attach(run: &'a Endpoint, driver: Driver) -> Result<Self, Failure> {
        let address = endpoint(&run.host, run.port)
            .ok_or_else(|| invalid("the database endpoint is not an IPv4 address and port"))?;
        if run.container_port != driver.container_port() {
            return Err(invalid("the container port is not the driver's port"));
        }
        if !identifier(&run.user, 63) {
            return Err(invalid("the database login is not one identifier"));
        }
        let deadline = Instant::now() + BUDGET;
        let pid = published(run, address, deadline)?;
        Ok(Self {
            run,
            address,
            pid,
            deadline,
        })
    }

    /// The run still holds the published endpoint, with the same init process.
    pub(crate) fn check(&self) -> Result<(), Failure> {
        if published(self.run, self.address, self.deadline)? == self.pid {
            Ok(())
        } else {
            Err(run_unavailable())
        }
    }
}

pub(crate) fn published(run: &Endpoint, address: SocketAddr, deadline: Instant) -> Result<u32, Failure> {
    orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", deadline)
        .exact_published_tcp(&run.id, &run.started_at, run.container_port, address)
        .map_err(|_| run_unavailable())
}

/// One sqlx session, PostgreSQL or MySQL.
enum Session {
    Pg(PgConnection),
    My(MySqlConnection),
}

/// What the server holds under the owner's name.
#[derive(Debug, PartialEq, Eq)]
struct Owner {
    tag: Option<String>,
    /// PostgreSQL: the role can log in. MySQL: the account is unlocked.
    open: bool,
    credential: bool,
    /// No superuser, create or replication rights.
    plain: bool,
}

impl Session {
    async fn open(
        driver: Driver,
        address: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
    ) -> Result<Self, sqlx::Error> {
        let host = address.ip().to_string();
        Ok(match driver {
            Driver::Pgsql => Self::Pg(
                PgConnectOptions::new()
                    .host(&host)
                    .port(address.port())
                    .username(user)
                    .password(password)
                    .database(database)
                    .ssl_mode(PgSslMode::Prefer)
                    .options([
                        ("statement_timeout", "30000"),
                        ("idle_in_transaction_session_timeout", "30000"),
                    ])
                    .disable_statement_logging()
                    .connect()
                    .await?,
            ),
            // MySQL 8.4 needs TLS for a first caching_sha2_password login; the server's own certificate is not verified.
            Driver::Mysql => Self::My(
                MySqlConnectOptions::new()
                    .host(&host)
                    .port(address.port())
                    .username(user)
                    .password(password)
                    .database(database)
                    .ssl_mode(MySqlSslMode::Required)
                    .disable_statement_logging()
                    .connect()
                    .await?,
            ),
        })
    }

    async fn admin(
        exact: &Exact<'_>,
        driver: Driver,
        password: &str,
        database: Option<&str>,
    ) -> Result<Self, Failure> {
        database_run::validate_password(password)?;
        let (user, catalog) = driver.admin();
        if exact.run.user != user {
            return Err(invalid(
                "the administrative login is not the driver's admin",
            ));
        }
        Self::open(
            driver,
            exact.address,
            user,
            password,
            database.unwrap_or(catalog),
        )
        .await
        .map_err(|_| connect_failed())
    }

    async fn execute(&mut self, sql: String) -> Result<(), Failure> {
        let sql = sqlx::raw_sql(AssertSqlSafe(sql));
        match self {
            Self::Pg(connection) => sql.execute(connection).await.map(drop),
            Self::My(connection) => sql.execute(connection).await.map(drop),
        }
        .map_err(|_| query_failed())
    }

    async fn close(self) {
        let _ = match self {
            Self::Pg(connection) => connection.close().await,
            Self::My(connection) => connection.close().await,
        };
    }

    /// The server's identity: PostgreSQL's system identifier and postmaster start, MySQL's server UUID.
    async fn identity(&mut self) -> Result<String, Failure> {
        let found: Option<String> = match self {
            Self::Pg(connection) => sqlx::query_scalar(
                "SELECT 'pgsql:' || system_identifier::text || ':' || (extract(epoch FROM pg_postmaster_start_time()) * 1000000)::bigint::text
                 FROM pg_catalog.pg_control_system() WHERE NOT pg_catalog.pg_is_in_recovery()",
            )
            .fetch_optional(connection)
            .await,
            Self::My(connection) => sqlx::query_scalar("SELECT CONCAT('mysql:', @@server_uuid)").fetch_optional(connection).await,
        }
        .map_err(|_| query_failed())?;
        found
            .filter(|identity| identity.len() <= 128)
            .ok_or_else(stale)
    }

    async fn owner(&mut self, name: &str) -> Result<Option<Owner>, Failure> {
        match self {
            Self::Pg(connection) => sqlx::query_as::<_, (Option<String>, bool, bool, bool)>(
                "SELECT shobj_description(oid, 'pg_authid'), rolcanlogin, rolpassword IS NOT NULL,
                        NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls)
                 FROM pg_catalog.pg_authid WHERE rolname = $1::name",
            )
            .bind(name)
            .fetch_optional(connection)
            .await
            .map(|row| row.map(|(tag, open, credential, plain)| Owner { tag, open, credential, plain })),
            Self::My(connection) => {
                let row = sqlx::query_as::<_, (i64, i64, i64)>(
                    "SELECT CAST(account_locked = 'N' AS SIGNED), CAST(authentication_string <> '' AS SIGNED),
                            CAST(Super_priv = 'N' AND Create_user_priv = 'N' AND Grant_priv = 'N' AS SIGNED)
                     FROM mysql.user WHERE User = ? AND Host = '%'",
                )
                .bind(name)
                .fetch_optional(&mut *connection)
                .await;
                let Ok(Some((open, credential, plain))) = row else {
                    return row.map(|_| None).map_err(|_| query_failed());
                };
                // A separate read: information_schema and mysql.user compare names under different collations.
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.attempt')) FROM information_schema.USER_ATTRIBUTES
                     WHERE USER = ? AND HOST = '%'",
                )
                .bind(name)
                .fetch_optional(connection)
                .await
                .map(|tag| Some(Owner { tag: tag.flatten(), open: open == 1, credential: credential == 1, plain: plain == 1 }))
            }
        }
        .map_err(|_| query_failed())
    }

    /// MySQL: an account of this name at another host belongs to someone else. PostgreSQL roles have no host.
    async fn owner_elsewhere(&mut self, name: &str) -> Result<bool, Failure> {
        match self {
            Self::Pg(_) => Ok(false),
            Self::My(connection) => sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host <> '%'",
            )
            .bind(name)
            .fetch_one(connection)
            .await
            .map(|count| count > 0)
            .map_err(|_| query_failed()),
        }
    }

    /// Whether a database of this name exists, and whether `owner` holds it: PostgreSQL's database owner, MySQL's full grant.
    async fn database(&mut self, name: &str, owner: &str) -> Result<Option<bool>, Failure> {
        match self {
            Self::Pg(connection) => sqlx::query_scalar::<_, bool>("SELECT pg_get_userbyid(datdba) = $2::name FROM pg_catalog.pg_database WHERE datname = $1::name")
                .bind(name)
                .bind(owner)
                .fetch_optional(connection)
                .await
                .map_err(|_| query_failed()),
            Self::My(connection) => {
                let exists = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?")
                    .bind(name)
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(|_| query_failed())?;
                if exists == 0 {
                    return Ok(None);
                }
                Ok(Some(mysql_granted(connection, owner, &crate::mysql::escape_grant_database(name)).await?))
            }
        }
    }
}

impl Session {
    /// MySQL: the test prefix grant covers every database under the prefix, so one that is not planned belongs to
    /// someone else and refuses the create (`database.name_conflict`).
    async fn refuse_unplanned(&mut self, prefix: &str, planned: &[String]) -> Result<(), Failure> {
        let Self::My(connection) = self else {
            return Ok(());
        };
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME LIKE ? ESCAPE '\\\\'",
        )
        .bind(like_prefix(prefix))
        .fetch_all(connection)
        .await
        .map_err(|_| query_failed())?;
        if found.iter().any(|name| !planned.contains(name)) {
            return Err(name_conflict());
        }
        Ok(())
    }
}

async fn mysql_granted(
    connection: &mut MySqlConnection,
    owner: &str,
    grant: &str,
) -> Result<bool, Failure> {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mysql.db WHERE User = ? AND Host = '%' AND Db = ? AND Create_priv = 'Y' AND Drop_priv = 'Y'")
        .bind(owner)
        .bind(grant)
        .fetch_one(connection)
        .await
        .map(|count| count == 1)
        .map_err(|_| query_failed())
}

/// Reads the server identity and whether the owner and every planned database are free. A name the server holds for
/// someone else is `database.name_conflict`; a name this create's attempt made earlier answers as its own.
///
/// # Errors
///
/// The input, run, login or reads could not be verified, or a name is taken.
pub fn database_owner_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: ReadInput = database_run::input(order)?;
    validate_owner(input.driver, &input.owner)?;
    validate_databases(input.driver, &input.databases)?;
    let attempt = input.attempt.as_deref().map(attempt_tag).transpose()?;
    let prefix = input
        .test_prefix
        .as_deref()
        .map(|prefix| validate_prefix(input.driver, prefix))
        .transpose()?;
    let admin: Admin = database_run::secret(order, key)?;
    let exact = Exact::attach(&input.run, input.driver)?;
    within(exact.deadline, async {
        let mut session = Session::admin(&exact, input.driver, &admin.password, None).await?;
        let server = session.identity().await?;
        let owner = session.owner(&input.owner).await?;
        let owner_state = match &owner {
            None if !session.owner_elsewhere(&input.owner).await? => "absent",
            Some(found) if owns(found, attempt, input.claim) => "own",
            _ => return Err(name_conflict()),
        };
        if let Some(prefix) = prefix {
            session.refuse_unplanned(prefix, &input.databases).await?;
        }
        let mut databases = Vec::with_capacity(input.databases.len());
        for name in &input.databases {
            let state = match session.database(name, &input.owner).await? {
                None => "absent",
                Some(true) if owner_state == "own" => "own",
                Some(_) => return Err(name_conflict()),
            };
            databases.push(json!({"name": name, "state": state}));
        }
        session.close().await;
        exact.check()?;
        Ok(json!({"server": server, "owner": owner_state, "databases": databases}))
    })
}

/// Creates the owner locked, installs its credential and only then opens it. A repeat with the same attempt answers the
/// owner it made; any other holder of the name is `database.name_conflict`.
///
/// # Errors
///
/// The input, run, server identity, name or credential could not be verified, or the write outcome is unknown.
pub fn database_owner_create(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: OwnerInput = database_run::input(order)?;
    validate_owner(input.driver, &input.owner)?;
    let attempt = attempt_tag(&input.attempt)?;
    let secret: Credential = database_run::secret(order, key)?;
    match input.driver {
        Driver::Pgsql if !crate::postgres_create::verifier_ok(&secret.credential) => {
            return Err(invalid("the owner credential is not a SCRAM verifier"))
        }
        Driver::Mysql => database_run::validate_password(&secret.credential)?,
        Driver::Pgsql => {}
    }
    let exact = Exact::attach(&input.run, input.driver)?;
    within_write(exact.deadline, async {
        let mut session = Session::admin(&exact, input.driver, &secret.password, None).await?;
        if session.identity().await? != input.server {
            return Err(stale());
        }
        match input.driver {
            Driver::Pgsql => {
                create_pg_owner(
                    &mut session,
                    &input.owner,
                    attempt,
                    input.claim,
                    &secret.credential,
                )
                .await?;
            }
            Driver::Mysql => {
                create_mysql_owner(
                    &mut session,
                    &input.owner,
                    attempt,
                    input.claim,
                    &secret.credential,
                )
                .await?;
            }
        }
        let owner = session.owner(&input.owner).await.map_err(|_| unknown())?;
        session.close().await;
        if !owner.is_some_and(|owner| {
            owner.open && owner.credential && owns(&owner, Some(attempt), input.claim)
        }) {
            return Err(unknown());
        }
        exact.check().map_err(|_| unknown())?;
        Ok(json!({"server": input.server, "owner": input.owner, "open": true}))
    })
}

async fn create_pg_owner(
    session: &mut Session,
    owner: &str,
    attempt: &str,
    claim: Claim,
    verifier: &str,
) -> Result<(), Failure> {
    let Session::Pg(connection) = &mut *session else {
        return Err(query_failed());
    };
    sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    let plain_logging: bool = sqlx::query_scalar(
        "SELECT current_setting('shared_preload_libraries') = '' AND current_setting('session_preload_libraries') = ''
         AND current_setting('local_preload_libraries') = ''",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(|_| query_failed())?;
    if !plain_logging {
        return Err(Failure::new(
            "database.logging_unsupported",
            "the PostgreSQL logging settings are outside the supported scope",
        ));
    }
    let found = session.owner(owner).await?;
    let Session::Pg(connection) = &mut *session else {
        return Err(query_failed());
    };
    match found {
        // An adopted owner gets the recorded credential again in this transaction; an open one stays open meanwhile, so
        // the Instance's other databases keep working, and a closed one opens only once the verifier reads back.
        Some(found) if claim == Claim::Adopted && found.plain => {}
        Some(found) if found.tag.as_deref() == Some(attempt) && found.plain => {
            if found.open && found.credential {
                return sqlx::raw_sql("COMMIT")
                    .execute(&mut *connection)
                    .await
                    .map(drop)
                    .map_err(|_| unknown());
            }
        }
        Some(_) => return Err(name_conflict()),
        None => {
            sqlx::raw_sql(AssertSqlSafe(pg_create_role_sql(owner, attempt)))
                .execute(&mut *connection)
                .await
                .map_err(|_| query_failed())?;
        }
    }
    // The verifier is a bound parameter, never statement text; the session logs nothing of this transaction.
    sqlx::raw_sql(PG_QUIET)
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    sqlx::query("SELECT set_config('creation.verifier', $1, true)")
        .bind(verifier)
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    sqlx::raw_sql(AssertSqlSafe(pg_install_sql(owner)))
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    let installed: bool = sqlx::query_scalar("SELECT coalesce(rolpassword = $2::text, false) FROM pg_catalog.pg_authid WHERE rolname = $1::name")
        .bind(owner)
        .bind(verifier)
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    if !installed {
        return Err(stale());
    }
    sqlx::raw_sql(AssertSqlSafe(format!("ALTER ROLE \"{owner}\" LOGIN")))
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    sqlx::raw_sql("COMMIT")
        .execute(&mut *connection)
        .await
        .map(drop)
        .map_err(|_| unknown())
}

const PG_QUIET: &str = "SET LOCAL log_statement = 'none'; SET LOCAL log_min_duration_statement = -1;
    SET LOCAL log_min_duration_sample = -1; SET LOCAL log_transaction_sample_rate = 0; SET LOCAL log_parameter_max_length = 0;
    SET LOCAL log_parameter_max_length_on_error = 0; SET LOCAL log_min_error_statement = 'panic';
    SET LOCAL log_min_messages = 'panic'; SET LOCAL log_duration = off";

fn pg_create_role_sql(owner: &str, attempt: &str) -> String {
    format!(
        "CREATE ROLE \"{owner}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS; COMMENT ON ROLE \"{owner}\" IS '{attempt}'"
    )
}

fn pg_install_sql(owner: &str) -> String {
    format!("DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', '{owner}', current_setting('creation.verifier')); END $$")
}

async fn create_mysql_owner(
    session: &mut Session,
    owner: &str,
    attempt: &str,
    claim: Claim,
    password: &str,
) -> Result<(), Failure> {
    let found = session.owner(owner).await?;
    match found {
        // An adopted owner gets the recorded credential again. An open one is not locked, so the Instance's other databases
        // keep working; a locked one stays locked until the credential reads back installed.
        Some(found)
            if claim == Claim::Adopted
                && found.plain
                && !session.owner_elsewhere(owner).await? =>
        {
            session
                .execute(if found.open {
                    mysql_reset_sql(owner, password)
                } else {
                    mysql_alter_sql(owner, password)
                })
                .await
                .map_err(|_| unknown())?;
            if found.open {
                return Ok(());
            }
        }
        Some(found) if found.tag.as_deref() == Some(attempt) && found.plain => {
            if found.open && found.credential {
                return Ok(());
            }
            session.execute(mysql_alter_sql(owner, password)).await?;
        }
        Some(_) => return Err(name_conflict()),
        None if session.owner_elsewhere(owner).await? => return Err(name_conflict()),
        None => session
            .execute(mysql_create_user_sql(owner, attempt, password))
            .await
            .map_err(|_| unknown())?,
    }
    let locked = session.owner(owner).await?;
    if !locked.is_some_and(|account| account.credential && owns(&account, Some(attempt), claim)) {
        return Err(unknown());
    }
    session
        .execute(format!("ALTER USER '{owner}'@'%' ACCOUNT UNLOCK"))
        .await
        .map_err(|_| unknown())
}

/// The account starts locked; it opens only after its credential reads back installed.
fn mysql_create_user_sql(owner: &str, attempt: &str, password: &str) -> String {
    format!(
        "CREATE USER '{owner}'@'%' IDENTIFIED BY {} ACCOUNT LOCK ATTRIBUTE '{{\"attempt\":\"{attempt}\"}}'",
        mysql_literal(password)
    )
}

/// The recorded credential of an open, adopted account, installed in place without locking it.
fn mysql_reset_sql(owner: &str, password: &str) -> String {
    format!(
        "ALTER USER '{owner}'@'%' IDENTIFIED BY {}",
        mysql_literal(password)
    )
}

fn mysql_alter_sql(owner: &str, password: &str) -> String {
    format!(
        "ALTER USER '{owner}'@'%' IDENTIFIED BY {} ACCOUNT LOCK",
        mysql_literal(password)
    )
}

/// One MySQL string literal under the default SQL mode: backslash and quote are escaped, nothing else is special.
fn mysql_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

/// Creates each planned database for the owner and restricts it: PostgreSQL revokes PUBLIC and gives the owner the public
/// schema; MySQL grants the owner each database and the test prefix, then creates the databases. A database this attempt's
/// owner already holds is kept; any other holder is `database.name_conflict`.
///
/// # Errors
///
/// The input, run, server identity, owner, names or grants could not be verified, or the write outcome is unknown.
pub fn database_schema_create(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: SchemaInput = database_run::input(order)?;
    validate_owner(input.driver, &input.owner)?;
    validate_databases(input.driver, &input.databases)?;
    if input.databases.is_empty() {
        return Err(invalid("a create names at least one database"));
    }
    let attempt = attempt_tag(&input.attempt)?;
    let locale = validate_locale(input.driver, input.locale.as_deref())?;
    let prefix = input
        .test_prefix
        .as_deref()
        .map(|prefix| validate_prefix(input.driver, prefix))
        .transpose()?;
    let admin: Admin = database_run::secret(order, key)?;
    let exact = Exact::attach(&input.run, input.driver)?;
    within_write(exact.deadline, async {
        let mut session = Session::admin(&exact, input.driver, &admin.password, None).await?;
        if session.identity().await? != input.server {
            return Err(stale());
        }
        if !session
            .owner(&input.owner)
            .await?
            .is_some_and(|owner| owns(&owner, Some(attempt), input.claim))
        {
            return Err(stale());
        }
        if let Some(prefix) = prefix {
            session.refuse_unplanned(prefix, &input.databases).await?;
        }
        let mut present = Vec::with_capacity(input.databases.len());
        for name in &input.databases {
            match session.database(name, &input.owner).await? {
                Some(false) => return Err(name_conflict()),
                held => present.push(held.is_some()),
            }
        }
        match input.driver {
            Driver::Pgsql => {
                for (name, held) in input.databases.iter().zip(&present) {
                    if !held {
                        session
                            .execute(pg_create_database_sql(name, &input.owner, locale))
                            .await
                            .map_err(|_| unknown())?;
                    }
                }
                session.close().await;
                for name in &input.databases {
                    restrict_pg(&exact, &admin.password, name, &input.owner).await?;
                }
            }
            Driver::Mysql => {
                for statement in mysql_grant_sql(&input.owner, &input.databases, prefix) {
                    session.execute(statement).await.map_err(|_| unknown())?;
                }
                for name in &input.databases {
                    session
                        .execute(format!("CREATE DATABASE IF NOT EXISTS `{name}`"))
                        .await
                        .map_err(|_| unknown())?;
                }
                for name in &input.databases {
                    if session.database(name, &input.owner).await? != Some(true) {
                        return Err(unknown());
                    }
                }
                if let (Session::My(connection), Some(prefix)) = (&mut session, prefix) {
                    if !mysql_granted(
                        connection,
                        &input.owner,
                        &format!("{}%", crate::mysql::escape_grant_database(prefix)),
                    )
                    .await?
                    {
                        return Err(unknown());
                    }
                }
                session.close().await;
            }
        }
        exact.check().map_err(|_| unknown())?;
        Ok(json!({"server": input.server, "owner": input.owner, "databases": input.databases}))
    })
}

fn pg_create_database_sql(name: &str, owner: &str, locale: Option<&str>) -> String {
    let locale = locale.map_or_else(String::new, |locale| {
        format!(
            " TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE '{locale}'"
        )
    });
    format!("CREATE DATABASE \"{name}\" OWNER \"{owner}\"{locale}")
}

fn mysql_grant_sql(owner: &str, databases: &[String], prefix: Option<&str>) -> Vec<String> {
    let grant = |target: String| format!("GRANT ALL PRIVILEGES ON `{target}`.* TO '{owner}'@'%'");
    let mut statements: Vec<String> = databases
        .iter()
        .map(|name| grant(crate::mysql::escape_grant_database(name)))
        .collect();
    if let Some(prefix) = prefix {
        statements.push(grant(format!(
            "{}%",
            crate::mysql::escape_grant_database(prefix)
        )));
    }
    statements
}

/// PUBLIC loses the database and the public schema's CREATE; the owner gets the public schema. Each is read back.
async fn restrict_pg(
    exact: &Exact<'_>,
    password: &str,
    database: &str,
    owner: &str,
) -> Result<(), Failure> {
    let mut session = Session::admin(exact, Driver::Pgsql, password, None).await?;
    session
        .execute(format!("REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC"))
        .await
        .map_err(|_| unknown())?;
    session.close().await;
    let mut inside = Session::admin(exact, Driver::Pgsql, password, Some(database)).await?;
    inside
        .execute(format!(
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC; GRANT ALL ON SCHEMA public TO \"{owner}\""
        ))
        .await
        .map_err(|_| unknown())?;
    let Session::Pg(connection) = &mut inside else {
        return Err(query_failed());
    };
    let restricted: bool = sqlx::query_scalar(
        "SELECT NOT has_database_privilege('public', current_database(), 'CONNECT')
            AND NOT has_database_privilege('public', current_database(), 'TEMPORARY')
            AND NOT has_schema_privilege('public', 'public', 'CREATE')
            AND has_schema_privilege($1::name, 'public', 'CREATE') AND has_schema_privilege($1::name, 'public', 'USAGE')",
    )
    .bind(owner)
    .fetch_one(&mut *connection)
    .await
    .map_err(|_| unknown())?;
    inside.close().await;
    if restricted {
        Ok(())
    } else {
        Err(unknown())
    }
}

/// Proves the owner's password login over TCP: the server refuses a wrong password, then accepts the credential, and the
/// session is the owner on its database.
///
/// # Errors
///
/// The input, run or login could not be verified, or the server accepts a wrong password (`database.login_unverified`).
pub fn database_login_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: LoginInput = database_run::input(order)?;
    validate_owner(input.driver, &input.run.user)?;
    validate_databases(input.driver, std::slice::from_ref(&input.database))?;
    let login: Admin = database_run::secret(order, key)?;
    database_run::validate_password(&login.password)?;
    let probe = probe_password()?;
    if login.password == probe {
        return Err(invalid("the owner credential is the probe password"));
    }
    let exact = Exact::attach(&input.run, input.driver)?;
    let owner = &input.run.user;
    within(exact.deadline, async {
        match Session::open(input.driver, exact.address, owner, &probe, &input.database).await {
            Ok(session) => {
                session.close().await;
                return Err(Failure::new(
                    "database.login_unverified",
                    "the server accepted a wrong password",
                ));
            }
            Err(error) if !auth_refused(&error) => return Err(connect_failed()),
            Err(_) => {}
        }
        let session = Session::open(
            input.driver,
            exact.address,
            owner,
            &login.password,
            &input.database,
        )
        .await
        .map_err(|error| {
            if auth_refused(&error) {
                login_refused()
            } else {
                connect_failed()
            }
        })?;
        let (user, database) = whoami(session).await?;
        let expected = match input.driver {
            Driver::Pgsql => owner.clone(),
            Driver::Mysql => format!("{owner}@%"),
        };
        if user != expected || database != input.database {
            return Err(login_refused());
        }
        exact.check()?;
        Ok(
            json!({"authenticated": true, "password_required": true, "user": user, "database": database}),
        )
    })
}

/// A fresh random password, never the credential: 24 bytes from the kernel, in standard base64.
fn probe_password() -> Result<String, Failure> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::io::Read as _;
    let mut bytes = [0_u8; PROBE_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|_| {
            Failure::new(
                "database.query_failed",
                "no random bytes for the login probe",
            )
        })?;
    Ok(STANDARD.encode(bytes))
}

async fn whoami(session: Session) -> Result<(String, String), Failure> {
    let (found, session) = match session {
        Session::Pg(mut connection) => {
            let found = sqlx::query_as::<_, (String, String)>(
                "SELECT current_user::text, current_database()::text",
            )
            .fetch_one(&mut connection)
            .await;
            (found, Session::Pg(connection))
        }
        Session::My(mut connection) => {
            let found = sqlx::query_as::<_, (String, String)>("SELECT CURRENT_USER(), DATABASE()")
                .fetch_one(&mut connection)
                .await;
            (found, Session::My(connection))
        }
    };
    session.close().await;
    found.map_err(|_| query_failed())
}

/// A refused login: PostgreSQL `28P01` or `28000`, MySQL's access denied (`28000`).
pub(crate) fn auth_refused(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| matches!(code.as_ref(), "28P01" | "28000"))
}

pub(crate) fn within<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    run_until(deadline, work, query_failed)
}

/// A timeout after a write may have been submitted leaves its outcome unknown.
fn within_write<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    run_until(deadline, work, unknown)
}

/// The executor's primitives are synchronous: each action runs its sqlx work on its own current-thread runtime.
pub(crate) fn run_until<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
    timed_out: fn() -> Failure,
) -> Result<T, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| query_failed())?;
    runtime.block_on(async {
        tokio::time::timeout_at(deadline.into(), work)
            .await
            .map_err(|_| timed_out())?
    })
}

/// An IPv4 literal and a port: the endpoint Docker must publish for the run.
pub(crate) fn endpoint(host: &str, port: u16) -> Option<SocketAddr> {
    let ip: Ipv4Addr = host.parse().ok()?;
    if port == 0
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.to_string() != host
    {
        return None;
    }
    Some(SocketAddr::new(IpAddr::V4(ip), port))
}

/// How a create claims an existing owner: only one its own attempt tagged, or any plain owner of the name, because the
/// Gateway recorded it before (an Instance's shared owner, or a repair's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Claim {
    #[default]
    Tagged,
    Adopted,
}

/// The order's `adopt_owner` flag, read as a [`Claim`].
fn adopt_owner<'de, D: serde::Deserializer<'de>>(flag: D) -> Result<Claim, D::Error> {
    Ok(if <bool as Deserialize>::deserialize(flag)? {
        Claim::Adopted
    } else {
        Claim::Tagged
    })
}

/// Whether an existing owner is this create's under `claim`.
fn owns(owner: &Owner, attempt: Option<&str>, claim: Claim) -> bool {
    owner.plain
        && (claim == Claim::Adopted || (attempt.is_some() && owner.tag.as_deref() == attempt))
}

/// A MySQL `LIKE` pattern for the names under `prefix`, with `_`, `%` and `\` escaped.
fn like_prefix(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 1);
    for ch in prefix.chars() {
        if matches!(ch, '_' | '%' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

pub(crate) fn identifier(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn validate_owner(driver: Driver, owner: &str) -> Result<(), Failure> {
    if !identifier(owner, driver.owner_max()) || reserved(driver, owner) {
        return Err(invalid("the owner is not a plain, unreserved identifier"));
    }
    Ok(())
}

/// The server's admin login, a system role, or a name the server keeps for itself.
fn reserved(driver: Driver, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    match driver {
        Driver::Pgsql => {
            lower.starts_with("pg_")
                || matches!(
                    lower.as_str(),
                    "postgres"
                        | "public"
                        | "none"
                        | "current_user"
                        | "session_user"
                        | "current_role"
                        | "system_user"
                )
        }
        Driver::Mysql => lower.starts_with("mysql") || matches!(lower.as_str(), "root" | "public"),
    }
}

fn system_database(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("template")
        || matches!(
            lower.as_str(),
            "postgres" | "mysql" | "sys" | "information_schema" | "performance_schema"
        )
}

fn validate_databases(driver: Driver, names: &[String]) -> Result<(), Failure> {
    if names.len() > MAX_DATABASES
        || names
            .iter()
            .any(|name| !identifier(name, driver.database_max()) || system_database(name))
    {
        return Err(invalid(
            "a database name is not a plain, unreserved identifier",
        ));
    }
    if names
        .iter()
        .enumerate()
        .any(|(index, name)| names[..index].contains(name))
    {
        return Err(invalid("a database name repeats"));
    }
    Ok(())
}

fn validate_prefix(driver: Driver, prefix: &str) -> Result<&str, Failure> {
    if driver != Driver::Mysql || !identifier(prefix, 55) || system_database(prefix) {
        return Err(invalid("the test prefix is not a MySQL identifier"));
    }
    Ok(prefix)
}

fn validate_locale(driver: Driver, locale: Option<&str>) -> Result<Option<&str>, Failure> {
    match (driver, locale) {
        (_, None) => Ok(None),
        (Driver::Pgsql, Some(locale @ ("C" | "C.UTF-8"))) => Ok(Some(locale)),
        _ => Err(invalid(
            "the locale is not a supported builtin PostgreSQL locale",
        )),
    }
}

/// A create attempt is 32 lower-case hex digits; it tags the owner it made.
fn attempt_tag(attempt: &str) -> Result<&str, Failure> {
    if attempt.len() == 32
        && attempt
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(attempt)
    } else {
        Err(invalid("invalid database creation attempt"))
    }
}

fn name_conflict() -> Failure {
    Failure::new(
        "database.name_conflict",
        "the server holds a planned name for someone else",
    )
}

fn query_failed() -> Failure {
    Failure::new("database.query_failed", "the guarded database query failed")
}

fn connect_failed() -> Failure {
    Failure::new("database.connect_failed", "the database login failed")
}

fn login_refused() -> Failure {
    Failure::new(
        "database.owner_login_failed",
        "the owner could not log in with its credential",
    )
}

fn unknown() -> Failure {
    Failure::new(
        "database.write_outcome_unknown",
        "the database write outcome could not be verified",
    )
}

fn stale() -> Failure {
    Failure::new(
        "database.identity_mismatch",
        "the database server or owner identity did not match",
    )
}

fn run_unavailable() -> Failure {
    Failure::new(
        "database.run_unavailable",
        "the named container run or its published port could not be verified",
    )
}

// database.destroy reuses this module's exact-run session, identity and owner reads.
#[path = "sql_user.rs"]
mod user;
pub use user::{database_role_ensure, database_role_read};

#[path = "sql_destroy.rs"]
mod destroy;
pub use destroy::{database_removal_drop, database_removal_read};

#[cfg(test)]
#[path = "sql_create_tests.rs"]
mod tests;

/// Proves that the exact published PostgreSQL or MySQL endpoint refuses a wrong password and
/// accepts its built-in administrator credential.
///
/// # Errors
///
/// The exact run, password requirement or administrator session could not be verified.
pub fn database_admin_login_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: LoginInput = database_run::input(order)?;
    let (admin, database) = match input.driver {
        Driver::Pgsql => ("postgres", "postgres"),
        Driver::Mysql => ("root", "mysql"),
    };
    if input.run.user != admin || input.database != database {
        return Err(invalid("the database admin login must use the built-in account"));
    }
    let login: Admin = database_run::secret(order, key)?;
    let password = &login.password;
    database_run::validate_password(password)?;
    let probe = probe_password()?;
    let exact = Exact::attach(&input.run, input.driver)?;
    within(exact.deadline, async {
        match Session::open(input.driver, exact.address, admin, &probe, database).await {
            Ok(session) => {
                session.close().await;
                return Err(Failure::new("database.login_unverified", "the server accepted a wrong password"));
            }
            Err(error) if !auth_refused(&error) => return Err(connect_failed()),
            Err(_) => {}
        }
        let session = Session::open(input.driver, exact.address, admin, password, database)
            .await.map_err(|_| connect_failed())?;
        let (user, current) = whoami(session).await?;
        let found = match input.driver {
            Driver::Pgsql => user.as_str(),
            Driver::Mysql => user.split_once('@').map_or("", |(name, _)| name),
        };
        if found != admin || current != database {
            return Err(connect_failed());
        }
        exact.check()?;
        Ok(json!({"authenticated":true, "id":input.run.id, "started_at":input.run.started_at}))
    })
}

//! Managed user roles on the exact runs used by database creation.

use super::*;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserInput {
    run: Endpoint,
    driver: Driver,
    database: String,
    owner: String,
    username: String,
    attempt: String,
    adopt: bool,
    grants: Grants,
    server: Option<String>,
    #[serde(rename = "sealed")]
    _sealed: Option<String>,
    #[serde(rename = "private_secret")]
    _private_secret: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grants {
    read_only: bool,
    replication: bool,
    recorded_replication: bool,
    recorded_read_only: Option<bool>,
}

#[derive(Clone, Copy)]
enum GrantMode {
    Reader,
    Writer,
}

impl From<bool> for GrantMode {
    fn from(read_only: bool) -> Self {
        if read_only { Self::Reader } else { Self::Writer }
    }
}

impl UserInput {
    fn validate(&self) -> Result<(), Failure> {
        attempt_tag(&self.attempt)?;
        validate_databases(self.driver, std::slice::from_ref(&self.database))?;
        let user = &self.username;
        if !identifier(user, 32)
            || !user.as_bytes()[0].is_ascii_alphabetic() && !user.starts_with('_')
            || match self.driver {
                Driver::Pgsql => reserved(self.driver, user),
                Driver::Mysql => matches!(
                    user.to_ascii_lowercase().as_str(),
                    "root" | "mysql" | "sys" | "public" | "mariadb"
                ),
            }
            || user == &self.owner
            || !identifier(&self.owner, self.driver.owner_max())
            || self.grants.replication && (self.driver != Driver::Pgsql || !self.grants.read_only)
        {
            return Err(invalid("invalid database user scope"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserSecret {
    password: String,
    credential: String,
    verifier: Option<String>,
}

impl Drop for UserSecret {
    fn drop(&mut self) {
        self.password.zeroize();
        self.credential.zeroize();
        self.verifier.zeroize();
    }
}

struct PgRole {
    oid: i64,
    tag: Option<String>,
    plain: bool,
    open: bool,
    replication: bool,
}

struct MyRole {
    tag: Option<String>,
    plugin: String,
    open: i64,
    plain: i64,
}

fn login_failed() -> Failure {
    Failure::new(
        "database.user_login_failed",
        "the database user's own login or grants could not be verified",
    )
}

fn wal_not_logical() -> Failure {
    Failure::new(
        "database.wal_level_not_logical",
        "the database server does not have logical WAL",
    )
}

async fn pg_role(
    connection: &mut PgConnection,
    input: &UserInput,
) -> Result<Option<PgRole>, Failure> {
    let found = sqlx::query_as::<_, (i64, Option<String>, bool, bool, bool)>(
        "SELECT oid::bigint AS oid, shobj_description(oid, 'pg_authid') AS tag, rolcanlogin AS open,
           NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls) AS plain, rolreplication
         FROM pg_catalog.pg_authid WHERE rolname = $1::name",
    )
    .bind(&input.username)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|_| query_failed())?;
    let found = found.map(|(oid, tag, open, plain, replication)| PgRole {
        oid,
        tag,
        plain,
        open,
        replication,
    });
    if let Some(role) = &found {
        check_role(
            input,
            role.tag.as_deref(),
            RoleAccess {
                plain: role.plain
                    && (!role.replication
                        || input.grants.replication
                        || role.tag.as_deref() == Some(&input.attempt)
                        || input.adopt && input.grants.recorded_replication),
                open: role.open,
            },
        )?;
    }
    if input.grants.replication {
        let wal: String = sqlx::query_scalar("SHOW wal_level")
            .fetch_one(connection)
            .await
            .map_err(|_| query_failed())?;
        if wal != "logical" {
            return Err(wal_not_logical());
        }
    }
    Ok(found)
}

async fn my_role(
    connection: &mut MySqlConnection,
    input: &UserInput,
) -> Result<Option<MyRole>, Failure> {
    let elsewhere: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host <> '%'")
            .bind(&input.username)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| query_failed())?;
    if elsewhere != 0 {
        return Err(name_conflict());
    }
    let found = sqlx::query_as::<_, (Option<String>, String, i64, i64)>(
        "SELECT JSON_UNQUOTE(JSON_EXTRACT(a.ATTRIBUTE, '$.attempt')) AS tag, u.plugin,
         CAST(u.account_locked = 'N' AS SIGNED) AS open,
         CAST(u.Super_priv = 'N' AND u.Create_user_priv = 'N' AND u.Grant_priv = 'N' AS SIGNED) AS plain
         FROM mysql.user u LEFT JOIN information_schema.USER_ATTRIBUTES a
         ON BINARY a.USER = BINARY u.User AND a.HOST = u.Host WHERE u.User = ? AND u.Host = '%'",
    )
    .bind(&input.username)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|_| query_failed())?;
    let found = found.map(|(tag, plugin, open, plain)| MyRole {
        tag,
        plugin,
        open,
        plain,
    });
    if let Some(role) = &found {
        check_role(
            input,
            role.tag.as_deref(),
            RoleAccess {
                plain: role.plain == 1,
                open: role.open == 1,
            },
        )?;
        if !matches!(
            role.plugin.as_str(),
            "caching_sha2_password" | "mysql_native_password" | "sha256_password"
        ) {
            return Err(name_conflict());
        }
    }
    Ok(found)
}

#[derive(Clone, Copy)]
struct RoleAccess {
    plain: bool,
    open: bool,
}

fn check_role(input: &UserInput, tag: Option<&str>, access: RoleAccess) -> Result<(), Failure> {
    if access.plain && (tag == Some(&input.attempt) || input.adopt && access.open) {
        Ok(())
    } else {
        Err(name_conflict())
    }
}

/// Read the owned run and classify the proposed user before any mutation.
///
/// # Errors
///
/// The run or role could not be verified, the name is foreign, or replication lacks logical WAL.
pub fn database_role_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: UserInput = database_run::input(order)?;
    input.validate()?;
    let admin: Admin = database_run::secret(order, key)?;
    let exact = Exact::attach(&input.run, input.driver)?;
    within(exact.deadline, async {
        let mut session = Session::admin(&exact, input.driver, &admin.password, None).await?;
        let server = session.identity().await?;
        let exists = match &mut session {
            Session::Pg(connection) => pg_role(connection, &input).await?.is_some(),
            Session::My(connection) => my_role(connection, &input).await?.is_some(),
        };
        exact.check()?;
        Ok(json!({"server":server, "state":if exists {"own"} else {"absent"}}))
    })
}

/// Ensure an attempt-tagged SQL user and attest its own TCP login and grants before acknowledging the change.
///
/// # Errors
///
/// The run, ownership, WAL, SQL change or user login could not be verified.
pub fn database_role_ensure(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: UserInput = database_run::input(order)?;
    input.validate()?;
    let recorded_mode = if input.adopt {
        Some(GrantMode::from(
            input.grants.recorded_read_only
                .ok_or_else(|| invalid("missing recorded database user grants"))?,
        ))
    } else {
        None
    };
    let secret: UserSecret = database_run::private_secret(order, key)?;
    if secret.credential.is_empty()
        || secret.credential.chars().count() > 1024
        || secret.credential.contains(['\0', '\r', '\n'])
        || input.driver == Driver::Pgsql
            && !secret
                .credential
                .bytes()
                .all(|byte| (b' '..=b'~').contains(&byte))
    {
        return Err(invalid("invalid sealed database user password"));
    }
    let exact = Exact::attach(&input.run, input.driver)?;
    let server = input.server.as_deref().ok_or_else(stale)?;
    within_write(exact.deadline, async {
        let mut session = Session::admin(
            &exact,
            input.driver,
            &secret.password,
            Some(&input.database),
        )
        .await?;
        if session.identity().await? != server {
            return Err(stale());
        }
        match &mut session {
            Session::Pg(connection) => pg_ensure(connection, &input, &exact, &secret, recorded_mode).await?,
            Session::My(connection) => my_ensure(connection, &input, &exact, &secret, recorded_mode).await?,
        }
        exact.check().map_err(|_| unknown())?;
        Ok(
            json!({"server":server, "username":input.username, "attempt":input.attempt,
                  "authenticated":true, "grants":true}),
        )
    })
}

async fn pg_exec(connection: &mut PgConnection, statement: String) -> Result<(), Failure> {
    sqlx::raw_sql(AssertSqlSafe(statement))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

async fn pg_begin(connection: &mut PgConnection) -> Result<(), Failure> {
    sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    let plain_logging: bool = sqlx::query_scalar(
        "SELECT current_setting('shared_preload_libraries') = '' AND current_setting('session_preload_libraries') = ''
         AND current_setting('local_preload_libraries') = ''",
    ).fetch_one(&mut *connection).await.map_err(|_| query_failed())?;
    if !plain_logging {
        return Err(Failure::new(
            "database.logging_unsupported",
            "the PostgreSQL logging settings are outside the supported scope",
        ));
    }
    sqlx::raw_sql(PG_QUIET)
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

async fn pg_set_verifier(
    connection: &mut PgConnection,
    username: &str,
    verifier: Option<&str>,
) -> Result<(), Failure> {
    if let Some(verifier) = verifier {
        sqlx::query("SELECT set_config('creation.verifier', $1, true)")
            .bind(verifier)
            .execute(&mut *connection)
            .await
            .map_err(|_| query_failed())?;
        pg_exec(connection, pg_install_sql(username)).await
    } else {
        pg_exec(
            connection,
            format!("ALTER ROLE \"{username}\" PASSWORD NULL"),
        )
        .await
    }
}

async fn pg_ensure(
    connection: &mut PgConnection,
    input: &UserInput,
    exact: &Exact<'_>,
    secret: &UserSecret,
    recorded_mode: Option<GrantMode>,
) -> Result<(), Failure> {
    let verifier = secret
        .verifier
        .as_deref()
        .filter(|value| crate::postgres_create::verifier_ok(value))
        .ok_or_else(|| invalid("a PostgreSQL SCRAM verifier is required"))?;
    pg_begin(connection).await?;
    let prior = pg_role(connection, input).await?;
    let user = &input.username;
    let rollback = if let Some(role) = &prior {
        if let Some(mode) = recorded_mode {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT rolpassword FROM pg_catalog.pg_authid WHERE oid::bigint = $1",
            )
            .bind(role.oid)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| query_failed())?;
            Some((role, stored.map(Zeroizing::new), mode))
        } else {
            None
        }
    } else {
        pg_exec(connection, pg_create_role_sql(user, &input.attempt)).await?;
        None
    };
    pg_set_verifier(connection, user, Some(verifier)).await?;
    let replication = if input.grants.replication {
        "REPLICATION"
    } else {
        "NOREPLICATION"
    };
    pg_exec(
        connection,
        format!("ALTER ROLE \"{user}\" LOGIN {replication}"),
    )
    .await?;
    pg_exec(connection, pg_grants(input, input.grants.read_only.into())).await?;
    sqlx::raw_sql("COMMIT")
        .execute(&mut *connection)
        .await
        .map_err(|_| unknown())?;

    if attest(input, exact, &secret.credential).await.is_err() {
        if let Some((role, before, mode)) = rollback {
            // Restore the same role only while it still has this action's verifier.
            pg_begin(connection).await.map_err(|_| unknown())?;
            let unchanged: bool = sqlx::query_scalar(
                "SELECT coalesce((SELECT rolpassword = $2::text FROM pg_catalog.pg_authid
                  WHERE oid::bigint = $1 AND rolname = $3::name), false)",
            )
            .bind(role.oid)
            .bind(verifier)
            .bind(user)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| unknown())?;
            if !unchanged {
                return Err(unknown());
            }
            pg_set_verifier(
                connection,
                user,
                before.as_ref().map(|value| value.as_str()),
            )
            .await
            .map_err(|_| unknown())?;
            let previous_replication = if role.replication {
                "REPLICATION"
            } else {
                "NOREPLICATION"
            };
            pg_exec(
                connection,
                format!("ALTER ROLE \"{user}\" {previous_replication}"),
            )
            .await
            .map_err(|_| unknown())?;
            pg_exec(connection, pg_grants(input, mode))
                .await
                .map_err(|_| unknown())?;
            sqlx::raw_sql("COMMIT")
                .execute(connection)
                .await
                .map_err(|_| unknown())?;
        }
        return Err(login_failed());
    }
    Ok(())
}

fn pg_grants(input: &UserInput, mode: GrantMode) -> String {
    let UserInput {
        username: user,
        database,
        owner,
        ..
    } = input;
    let (tables, sequences) = match mode {
        GrantMode::Reader => ("SELECT", "SELECT"),
        GrantMode::Writer => (
            "SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER",
            "USAGE, SELECT, UPDATE",
        ),
    };
    format!("REVOKE ALL ON DATABASE \"{database}\" FROM \"{user}\";
        GRANT CONNECT ON DATABASE \"{database}\" TO \"{user}\";
        REVOKE ALL ON SCHEMA public FROM \"{user}\";
        GRANT USAGE ON SCHEMA public TO \"{user}\";
        REVOKE ALL ON ALL TABLES IN SCHEMA public FROM \"{user}\";
        REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM \"{user}\";
        ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON TABLES FROM \"{user}\";
        ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON SEQUENCES FROM \"{user}\";
        GRANT {tables} ON ALL TABLES IN SCHEMA public TO \"{user}\";
        GRANT {sequences} ON ALL SEQUENCES IN SCHEMA public TO \"{user}\";
        ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {tables} ON TABLES TO \"{user}\";
        ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {sequences} ON SEQUENCES TO \"{user}\";")
}

async fn my_exec(connection: &mut MySqlConnection, statement: String) -> Result<(), Failure> {
    sqlx::raw_sql(AssertSqlSafe(statement))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

async fn my_ensure(
    connection: &mut MySqlConnection,
    input: &UserInput,
    exact: &Exact<'_>,
    secret: &UserSecret,
    recorded_mode: Option<GrantMode>,
) -> Result<(), Failure> {
    let user = &input.username;
    let account = format!("'{user}'@'%'");
    let prior = my_role(connection, input).await?;
    sqlx::raw_sql("SET SESSION sql_log_off = 1; SET SESSION long_query_time = 31536000;
         SET SESSION sql_mode = REPLACE(REPLACE(@@sql_mode, ',NO_BACKSLASH_ESCAPES', ''), 'NO_BACKSLASH_ESCAPES', '')")
        .execute(&mut *connection).await.map_err(|_| query_failed())?;

    let previous = if let Some(role) = &prior {
        let stored = if let Some(mode) = recorded_mode {
            let verifier: String = sqlx::query_scalar(
                "SELECT authentication_string FROM mysql.user WHERE User = ? AND Host = '%'",
            )
            .bind(user)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| query_failed())?;
            Some((Zeroizing::new(verifier), mode))
        } else {
            None
        };
        let plugin = &role.plugin;
        my_exec(
            connection,
            format!(
                "ALTER USER {account} IDENTIFIED WITH {plugin} BY {}",
                mysql_literal(&secret.credential)
            ),
        )
        .await
        .map_err(|_| unknown())?;
        stored
    } else {
        my_exec(
            connection,
            mysql_create_user_sql(user, &input.attempt, &secret.credential),
        )
        .await
        .map_err(|_| unknown())?;
        None
    };
    let finish = async {
        my_grants(connection, input, &account, input.grants.read_only.into()).await?;
        if prior.as_ref().is_none_or(|role| role.open == 0) {
            my_exec(connection, format!("ALTER USER {account} ACCOUNT UNLOCK")).await?;
        }
        attest(input, exact, &secret.credential).await
    }
    .await;
    if let Err(failure) = finish {
        if let Some((verifier, mode)) = previous {
            let plugin = prior.ok_or_else(unknown)?.plugin;
            my_exec(
                connection,
                format!(
                    "ALTER USER {account} IDENTIFIED WITH {plugin} AS {}",
                    mysql_literal(&verifier)
                ),
            )
            .await
            .map_err(|_| unknown())?;
            // MySQL account management statements commit separately on this admin session.
            my_grants(connection, input, &account, mode)
                .await
                .map_err(|_| unknown())?;
        }
        return Err(failure);
    }
    Ok(())
}

async fn my_grants(
    connection: &mut MySqlConnection,
    input: &UserInput,
    account: &str,
    mode: GrantMode,
) -> Result<(), Failure> {
    let db = crate::mysql::escape_grant_database(&input.database);
    let grant = |privilege: &str| format!("GRANT {privilege} ON `{db}`.* TO {account}");
    my_exec(connection, grant("SELECT")).await?;
    my_exec(
        connection,
        format!("REVOKE ALL PRIVILEGES ON `{db}`.* FROM {account}"),
    )
    .await?;
    let privilege = match mode {
        GrantMode::Reader => "SELECT",
        GrantMode::Writer => "ALL PRIVILEGES",
    };
    my_exec(connection, grant(privilege)).await
}

async fn attest(input: &UserInput, exact: &Exact<'_>, password: &str) -> Result<(), Failure> {
    // Limit the login check separately so a connection timeout leaves a budget for restoring the old verifier.
    tokio::time::timeout(Duration::from_secs(8), async {
        let probe = Zeroizing::new(probe_password()?);
        if probe.as_str() == password {
            return Err(login_failed());
        }
        match Session::open(
            input.driver,
            exact.address,
            &input.username,
            &probe,
            &input.database,
        )
        .await
        {
            Err(error) if auth_refused(&error) => {}
            _ => return Err(login_failed()),
        }
        let session = Session::open(
            input.driver,
            exact.address,
            &input.username,
            password,
            &input.database,
        )
        .await
        .map_err(|_| login_failed())?;
        let valid = match session {
            Session::Pg(mut connection) => pg_attest(&mut connection, input).await?,
            Session::My(mut connection) => my_attest(&mut connection, input).await?,
        };
        if !valid {
            return Err(login_failed());
        }
        Ok(())
    })
    .await
    .map_err(|_| login_failed())?
}

async fn pg_attest(connection: &mut PgConnection, input: &UserInput) -> Result<bool, Failure> {
    sqlx::query_scalar(
        "SELECT current_user::text = $1 AND current_database()::text = $2
           AND has_database_privilege(current_database(), 'CONNECT') AND has_schema_privilege('public', 'USAGE')
           AND (SELECT rolreplication = $4 AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls)
            FROM pg_catalog.pg_roles WHERE rolname = current_user)
           AND NOT EXISTS (
             SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN unnest(ARRAY['SELECT','INSERT','UPDATE','DELETE','TRUNCATE','REFERENCES','TRIGGER']) priv
             WHERE n.nspname = 'public' AND c.relkind IN ('r','p','v','m','f')
               AND has_table_privilege(c.oid, priv) <> (priv = 'SELECT' OR NOT $3)
           ) AND NOT EXISTS (
             SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN unnest(ARRAY['SELECT','USAGE','UPDATE']) priv
             WHERE n.nspname = 'public' AND c.relkind = 'S'
               AND has_sequence_privilege(c.oid, priv) <> (priv = 'SELECT' OR NOT $3)
           ) AND (
             SELECT count(*) FROM pg_catalog.pg_default_acl d
             JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace
             CROSS JOIN LATERAL aclexplode(d.defaclacl) a
             WHERE d.defaclrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $5::name)
               AND a.grantee = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = current_user)
               AND n.nspname = 'public' AND d.defaclobjtype IN ('r','S') AND NOT a.is_grantable
               AND (a.privilege_type = 'SELECT' OR NOT $3)
           ) = CASE WHEN $3 THEN 2 ELSE 10 END",
    )
    .bind(&input.username).bind(&input.database).bind(input.grants.read_only).bind(input.grants.replication).bind(&input.owner)
    .fetch_one(connection).await.map_err(|_| login_failed())
}

async fn my_attest(connection: &mut MySqlConnection, input: &UserInput) -> Result<bool, Failure> {
    let identity: (String, String) = sqlx::query_as("SELECT CURRENT_USER(), DATABASE()")
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| login_failed())?;
    let account = format!("`{}`@`%`", input.username);
    let expected = if input.grants.read_only {
        "SELECT"
    } else {
        "ALL PRIVILEGES"
    };
    let database = crate::mysql::escape_grant_database(&input.database);
    let grants: Vec<String> = sqlx::query_scalar("SHOW GRANTS")
        .fetch_all(connection)
        .await
        .map_err(|_| login_failed())?;
    Ok(
        identity == (format!("{}@%", input.username), input.database.clone())
            && grants.len() == 2
            && grants.contains(&format!("GRANT USAGE ON *.* TO {account}"))
            && grants.contains(&format!("GRANT {expected} ON `{database}`.* TO {account}")),
    )
}

#[cfg(test)]
#[path = "sql_user_tests.rs"]
mod tests;

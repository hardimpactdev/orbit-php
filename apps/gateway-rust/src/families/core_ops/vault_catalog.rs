use hmac::{Hmac, KeyInit, Mac};
use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::Value;
use sha2::Sha256;

const NOTES: &str = "Managed by Orbit. Orbit overwrites changes made here and deletes this item when the database or user is removed.";

#[derive(laravel::db::FromRow, Serialize)]
pub(super) struct LedgerItem {
    source: String,
    cipher_id: String,
    // Option: a row an older Gateway stored without a revision still reads.
    revision_date: Option<String>,
    fingerprint: String,
}

pub(super) async fn ledger(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<LedgerItem>> {
    tx.query("select source,cipher_id,revision_date,fingerprint from vault_items order by id")
        .select_as()
        .await
}

#[derive(laravel::db::FromRow)]
struct Connection {
    id: i64,
    slug: String,
    driver: String,
    host: String,
    port: Option<i64>,
    database: String,
    username: Option<String>,
    password: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct User {
    id: i64,
    username: String,
    password: String,
}

#[derive(Serialize)]
pub(super) struct Wanted {
    pub(super) source: String,
    pub(super) fingerprint: String,
    cipher: Cipher,
}

#[derive(Serialize)]
struct Cipher {
    name: String,
    notes: &'static str,
    fields: Vec<Field>,
}

#[derive(Serialize)]
struct Field {
    name: &'static str,
    value: String,
    hidden: bool,
}

impl Cipher {
    fn new(
        name: String,
        connection: &Connection,
        username: &str,
        password: String,
        source: &str,
        installation: &str,
    ) -> Self {
        let postgres = connection.driver == "pgsql";
        let port = connection
            .port
            .unwrap_or(if postgres { 5432 } else { 3306 })
            .to_string();
        let fields = [
            ("vault.schema", "1".into()),
            ("type", "database".into()),
            (
                "driver",
                if postgres { "postgresql" } else { "mysql" }.into(),
            ),
            ("host", connection.host.clone()),
            ("port", port),
            ("database", connection.database.clone()),
            ("username", username.into()),
            ("password", password),
            ("tls", "disabled".into()),
            ("orbit.source", source.into()),
            ("orbit.installation", installation.into()),
        ];
        Self {
            name,
            notes: NOTES,
            fields: fields
                .into_iter()
                .map(|(name, value)| Field {
                    name,
                    value,
                    hidden: name == "password",
                })
                .collect(),
        }
    }

    fn item(self, source: String, settings: &Value, key: &[u8]) -> laravel::Result<Wanted> {
        let payload = crate::php_json::encode_ordered(&(
            &settings["organization_id"],
            &settings["collection_id"],
            &self.name,
            self.notes,
            &self.fields,
        ))?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key)
            .map_err(|_| std::io::Error::other("Vault catalogue key unavailable"))?;
        mac.update(payload.as_bytes());
        Ok(Wanted {
            source,
            fingerprint: hex::encode(mac.finalize().into_bytes()),
            cipher: self,
        })
    }
}

/// This Gateway's Vault installation ID: the marker field `orbit.installation` on every item it publishes, so a sync adopts only items
/// this installation made. It is made once and kept, also across a teardown, so items kept by `vault:destroy --keep-items` stay adoptable.
pub(super) async fn installation(tx: &mut AnyTransaction<'_>) -> laravel::Result<String> {
    let key = "vault.installation_id";
    let stored = tx
        .query("select value from settings where scope_type='gateway' and scope_id=0 and key=?")
        .bind(key)
        .scalar::<String>()
        .await?;
    if let Some(stored) = stored.filter(|value| uuid::Uuid::parse_str(value).is_ok()) {
        return Ok(stored);
    }
    let made = uuid::Uuid::new_v4().to_string();
    let now = crate::engine::now();
    tx.query("insert into settings (scope_type,scope_id,key,is_secret,value,created_at,updated_at)
        values ('gateway',0,?,0,?,?,?) on conflict (scope_type,scope_id,key) do update set value=excluded.value, updated_at=excluded.updated_at")
        .bind(key).bind(&made).bind(&now).bind(&now).statement().await?;
    Ok(made)
}

/// The sources whose record still exists, complete or not. Sync removes an item only when its source is gone: an incomplete
/// connection or user (no password, no host, another driver) keeps its item and ledger row.
pub(super) async fn present(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<String>> {
    let connections = tx
        .query("select id from database_connections order by id")
        .select_as::<(i64,)>()
        .await?;
    let users = tx
        .query("select id from database_users order by id")
        .select_as::<(i64,)>()
        .await?;
    Ok(connections
        .into_iter()
        .map(|(id,)| format!("database-connection:{id}"))
        .chain(users.into_iter().map(|(id,)| format!("database-user:{id}")))
        .collect())
}

pub(super) async fn wanted(
    tx: &mut AnyTransaction<'_>,
    settings: &Value,
    installation: &str,
) -> laravel::Result<Vec<Wanted>> {
    let key = std::env::var("APP_KEY")
        .map_err(|_| std::io::Error::other("Vault catalogue key unavailable"))?;
    let connections = tx.query(r#"select id,slug,driver,host,port,"database",username,password
        from database_connections where driver in ('mysql','pgsql') and host is not null and host<>''
        and "database" is not null and "database"<>'' order by id"#).select_as::<Connection>().await?;
    let mut wanted = Vec::new();
    for connection in connections {
        if let (Some(username), Some(password)) = (&connection.username, &connection.password)
            && !username.is_empty()
        {
            let password = laravel::crypt::decrypt_string(password)?;
            if !password.is_empty() {
                let source = format!("database-connection:{}", connection.id);
                let cipher = Cipher::new(
                    connection.slug.clone(),
                    &connection,
                    username,
                    password,
                    &source,
                    installation,
                );
                wanted.push(cipher.item(source, settings, key.as_bytes())?);
            }
        }
        let users = tx
            .query(
                "select id,username,password from database_users where database_connection_id=?
            and password is not null order by id",
            )
            .bind(connection.id)
            .select_as::<User>()
            .await?;
        for user in users {
            if connection.username.as_deref() == Some(&user.username) {
                continue;
            }
            let password = laravel::crypt::decrypt_string(&user.password)?;
            if password.is_empty() {
                continue;
            }
            let source = format!("database-user:{}", user.id);
            let name = format!("{} ({})", connection.slug, user.username);
            let cipher = Cipher::new(
                name,
                &connection,
                &user.username,
                password,
                &source,
                installation,
            );
            wanted.push(cipher.item(source, settings, key.as_bytes())?);
        }
    }
    Ok(wanted)
}

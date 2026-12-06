use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{activity_http::gateway_db, engine};

use super::{
    vault_result::{SetupVerified, SyncVerified},
    vault_session::Session,
};

static VAULT: Mutex<()> = Mutex::const_new(());
const DELIVERY_WAIT: Duration = Duration::from_secs(1);
const WORKER_BUDGET: Duration = Duration::from_secs(120);

pub(super) fn for_kind(kind: &str) -> bool {
    matches!(kind, "vault.setup" | "vault.sync" | "vault.teardown")
}

fn invalid() -> laravel::Error {
    engine::fail("vault.binding_invalid")
}

#[derive(laravel::db::FromRow)]
struct Metadata {
    gateway: i64,
    version: i64,
    parent: Option<i64>,
}

struct Run {
    id: i64,
    kind: String,
    lock: String,
    input: Value,
    state: Value,
    configuration: Value,
    /// A sync's ledger after its final read, and the sources it skipped; the terminal writes both.
    ledger_end: Option<Vec<Value>>,
    skipped: Value,
}

impl Run {
    async fn load(id: i64) -> laravel::Result<Option<Self>> {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let row = engine::operation(&mut tx, id).await?.ok_or_else(invalid)?;
        let state = engine::state_of(&row);
        if engine::TERMINAL.contains(&row.status.as_str())
            || state["engine"]["receipt_outcome"].is_object()
        {
            return Ok(None);
        }
        let metadata = tx.query("select target_id as gateway, operation_version as version, parent_operation_id as parent
            from operations where id=? and target_type='vault' and target_id=node_id")
            .bind(id).select_one_as::<Metadata>().await?.ok_or_else(invalid)?;
        let lock = format!("vault:{}", metadata.gateway);
        if metadata.version != 1
            || metadata.parent.is_some()
            || !for_kind(&row.kind)
            || state["swamp_run_id"] != format!("engine-{id}")
            || state["engine"]["owner"] != "rust"
            || state["engine"]["local_plan"] != format!("{}.r1", row.kind)
            || state["engine"]["receipt_plan"]["kind"] != row.kind
            || state["engine"]["receipt_plan"]["fence"] != lock
            || row.lock_key.as_deref() != Some(&lock)
            || !state["engine"]["deadline_ms"]
                .as_i64()
                .is_some_and(|ms| ms > 0)
        {
            return Err(invalid());
        }
        let ciphertext = tx
            .query(
                "select value from settings where scope_type='gateway' and scope_id=0
            and key=? and is_secret=1 and value is not null",
            )
            .bind(format!("vault.operation.{id}"))
            .scalar::<String>()
            .await?
            .ok_or_else(invalid)?;
        if state["engine"]["vault_snapshot"] != hex::encode(Sha256::digest(ciphertext.as_bytes())) {
            return Err(invalid());
        }
        let plaintext = laravel::crypt::decrypt_string(&ciphertext).map_err(|_| invalid())?;
        let configuration = serde_json::from_str(&plaintext).map_err(|_| invalid())?;
        let input = serde_json::from_str(&row.input).map_err(|_| invalid())?;
        tx.commit().await?;
        Ok(Some(Self {
            id,
            kind: row.kind,
            lock,
            input,
            state,
            configuration,
            ledger_end: None,
            skipped: json!([]),
        }))
    }

    fn effects(&self) -> &Value {
        &self.state["engine"]["vault_effects"]
    }

    fn unresolved(&self) -> bool {
        self.effects().as_object().is_some_and(|effects| {
            effects.values().any(|effect| {
                !matches!(effect["phase"].as_str(), Some("confirmed" | "not_applied"))
            })
        })
    }

    async fn stop(&self) -> laravel::Result<Option<&'static str>> {
        let mut tx = gateway_db()?.begin().await?;
        let row = engine::operation(&mut tx, self.id)
            .await?
            .ok_or_else(invalid)?;
        Ok(self.stop_for(&row))
    }

    fn stop_for(&self, row: &engine::OpRow) -> Option<&'static str> {
        if row.cancel_requested_at.is_some() {
            Some("operation.cancelled")
        } else if engine::now_ms()
            >= self.state["engine"]["deadline_ms"]
                .as_i64()
                .unwrap_or_default()
        {
            Some("operation.timed_out")
        } else {
            None
        }
    }

    async fn save(
        &mut self,
        update: impl FnOnce(&mut Value),
        allow_stopped: bool,
    ) -> laravel::Result<bool> {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, self.id).await?;
        let row = engine::operation(&mut tx, self.id)
            .await?
            .ok_or_else(invalid)?;
        if row.lock_key.as_deref() != Some(&self.lock) || engine::state_of(&row) != self.state {
            return Err(invalid());
        }
        if !allow_stopped && self.stop_for(&row).is_some() {
            return Ok(false);
        }
        update(&mut self.state);
        engine::change(&mut tx, self.id, false, "state=?", vec![self.state.clone()]).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn issue(
        &mut self,
        name: &str,
        scope: &Scope,
        cipher: Option<&str>,
        cleanup: bool,
    ) -> laravel::Result<bool> {
        self.save(|state| {
            state["engine"]["vault_effects"][name] = json!({"phase":"issued", "organization":scope.organization_id,
                "collection":scope.collection_id, "cipher":cipher});
        }, cleanup).await
    }

    async fn confirm(&mut self, name: &str, cipher: &str) -> laravel::Result<()> {
        self.save(
            |state| {
                let claim = &mut state["engine"]["vault_effects"][name];
                claim["phase"] = json!("confirmed");
                claim["cipher"] = json!(cipher);
            },
            true,
        )
        .await?;
        Ok(())
    }

    async fn not_applied(&mut self, name: &str, code: &'static str) -> laravel::Result<Outcome> {
        self.save(
            |state| state["engine"]["vault_effects"][name]["phase"] = json!("not_applied"),
            true,
        )
        .await?;
        self.refusal(code).await
    }

    async fn refusal(&self, code: &'static str) -> laravel::Result<Outcome> {
        Ok(Outcome::Refused(self.stop().await?.unwrap_or(code)))
    }

    async fn finish(&mut self, outcome: Outcome) -> laravel::Result<()> {
        if self.unresolved() || matches!(outcome, Outcome::Pending) {
            return Err(engine::fail("vault.effect_unconfirmed"));
        }
        let (status, error, result) = match outcome {
            Outcome::Success(result) => ("succeeded", None, result),
            Outcome::Refused("operation.cancelled") => ("cancelled", None, json!([])),
            Outcome::Refused(code) => ("failed", Some(code), json!({"error_code":code})),
            Outcome::Pending => unreachable!(),
        };
        self.settle(status, error, result, engine::now_ms()).await
    }

    /// The terminal of a setup, written by Rust in one transaction with its projection (VaultOperationCompletion): the
    /// encrypted configuration and a cleared verification time on success, the last error on failure, and the snapshots no
    /// unfinished Vault Operation still needs.
    async fn settle(
        &mut self,
        status: &str,
        error: Option<&str>,
        result: Value,
        now: i64,
    ) -> laravel::Result<()> {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, self.id).await?;
        let row = engine::operation(&mut tx, self.id)
            .await?
            .ok_or_else(invalid)?;
        if engine::TERMINAL.contains(&row.status.as_str()) {
            return Ok(());
        }
        if row.lock_key.as_deref() != Some(&self.lock) || engine::state_of(&row) != self.state {
            return Err(invalid());
        }
        let engine = &mut self.state["engine"];
        if engine["started_ms"].is_null() {
            engine["started_ms"] = json!(now);
        }
        engine["finished_ms"] = json!(now);
        engine["start_pending"] = json!(false);
        engine["receipt_outcome"] = json!({"status":status,"error_code":error});
        let started = engine["started_ms"].as_i64().unwrap_or(now);
        if self.kind == "vault.sync" {
            self.project_sync(&mut tx, status, error, now).await?;
        } else if self.kind == "vault.teardown" {
            self.project_teardown(&mut tx, status, error).await?;
        } else {
            self.project_setup(&mut tx, status, error, &result).await?;
        }
        tx.query(
            "delete from settings where scope_type='gateway' and scope_id=0 and key like 'vault.operation.%'
            and key not in (select 'vault.operation.' || id from operations where kind like 'vault.%' and id != ?
              and status not in ('succeeded','failed','cancelled'))",
        )
        .bind(self.id)
        .statement()
        .await?;
        engine::change(
            &mut tx,
            self.id,
            true,
            "status=?,started_at=coalesce(started_at,?),finished_at=?,lock_key=null,current_step=null,error_code=?,result=?,state=?",
            vec![
                json!(status),
                json!(database_time(started)),
                json!(database_time(now)),
                json!(error),
                result,
                self.state.clone(),
            ],
        )
        .await?;
        tx.commit().await
    }

    /// VaultOperationCompletion for a sync: the ledger with every confirmed effect, on every terminal; on success the sync and
    /// verification times, and the skipped sources as the last error, or none.
    async fn project_sync(
        &self,
        tx: &mut laravel::db::AnyTransaction<'_>,
        status: &str,
        error: Option<&str>,
        now: i64,
    ) -> laravel::Result<()> {
        let rows = self
            .ledger_end
            .clone()
            .unwrap_or_else(|| merged_ledger(self, &BTreeMap::new()));
        let at = engine::now();
        tx.query("delete from vault_items").statement().await?;
        for row in &rows {
            tx.query("insert into vault_items (source,cipher_id,fingerprint,revision_date,created_at,updated_at) values (?,?,?,?,?,?)")
                .bind(row["source"].as_str()).bind(row["cipher_id"].as_str()).bind(row["fingerprint"].as_str())
                .bind(row["revision_date"].as_str()).bind(&at).bind(&at).statement().await?;
        }
        match (status, error) {
            ("succeeded", _) => {
                let zulu = laravel::time::Timestamp::from_millisecond(now).map_or_else(
                    |_| String::new(),
                    |t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
                );
                put_setting(tx, "vault.last_synced_at", &zulu, false).await?;
                put_setting(tx, "vault.last_verified_at", &zulu, false).await?;
                let skipped = self.skipped.as_array().map_or(&[][..], Vec::as_slice);
                if skipped.is_empty() {
                    tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key='vault.last_error'")
                        .statement().await?;
                } else {
                    let message = skipped_message(self.id, skipped);
                    let error = crate::php_json::encode(
                        &json!({"code": "vault.items_skipped", "message": message, "items": skipped}),
                    );
                    put_setting(tx, "vault.last_error", &error, false).await?;
                }
            }
            ("failed", Some(code)) => {
                let message = format!("The Vault Operation failed. Read Operation {}.", self.id);
                put_setting(
                    tx,
                    "vault.last_error",
                    &crate::php_json::encode(&json!({"code": code, "message": message})),
                    false,
                )
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// VaultOperationCompletion for a deleting teardown: on success the setup, the ledger and the sync state go (the installation ID
    /// stays, so a later setup can adopt items kept elsewhere); otherwise only the confirmed removals leave the ledger, and a
    /// failure becomes the last error.
    async fn project_teardown(
        &self,
        tx: &mut laravel::db::AnyTransaction<'_>,
        status: &str,
        error: Option<&str>,
    ) -> laravel::Result<()> {
        if status == "succeeded" {
            tx.query("delete from vault_items").statement().await?;
            tx.query("delete from settings where scope_type='gateway' and scope_id=0 and
                key in ('vault.configuration','vault.last_synced_at','vault.last_verified_at','vault.last_error')")
                .statement().await?;
            return Ok(());
        }
        let rows = merged_ledger(self, &BTreeMap::new());
        let at = engine::now();
        tx.query("delete from vault_items").statement().await?;
        for row in &rows {
            tx.query("insert into vault_items (source,cipher_id,fingerprint,revision_date,created_at,updated_at) values (?,?,?,?,?,?)")
                .bind(row["source"].as_str()).bind(row["cipher_id"].as_str()).bind(row["fingerprint"].as_str())
                .bind(row["revision_date"].as_str()).bind(&at).bind(&at).statement().await?;
        }
        if let ("failed", Some(code)) = (status, error) {
            let message = format!("The Vault Operation failed. Read Operation {}.", self.id);
            put_setting(
                tx,
                "vault.last_error",
                &crate::php_json::encode(&json!({"code": code, "message": message})),
                false,
            )
            .await?;
        }
        Ok(())
    }

    async fn project_setup(
        &self,
        tx: &mut laravel::db::AnyTransaction<'_>,
        status: &str,
        error: Option<&str>,
        result: &Value,
    ) -> laravel::Result<()> {
        match (status, error) {
            ("succeeded", _) => {
                let stored = stored_configuration(&self.configuration, result, self.effects())
                    .ok_or_else(|| engine::fail("operation.completion_unproven"))?;
                let sealed = laravel::crypt::encrypt_string(&crate::php_json::encode(&stored))?;
                put_setting(tx, "vault.configuration", &sealed, true).await?;
                tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key='vault.last_verified_at'")
                    .statement()
                    .await?;
            }
            ("failed", Some(code)) => {
                let message = format!("The Vault Operation failed. Read Operation {}.", self.id);
                let error = crate::php_json::encode(&json!({"code": code, "message": message}));
                put_setting(tx, "vault.last_error", &error, false).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn reserve_workspace(&mut self) -> laravel::Result<()> {
        let now = engine::now_ms();
        if self.state["engine"]["vault_workspace_until"]
            .as_i64()
            .is_some_and(|expires| expires > now)
        {
            return Err(engine::fail("vault.worker_pending"));
        }
        let lease = now + (WORKER_BUDGET.as_millis() as i64) + 5_000;
        self.save(
            |state| {
                let engine = &mut state["engine"];
                if engine["started_ms"].is_null() {
                    engine["started_ms"] = json!(now);
                }
                engine["vault_workspace_until"] = json!(lease);
            },
            true,
        )
        .await?;
        Ok(())
    }

    async fn release_workspace(&mut self) -> laravel::Result<()> {
        self.save(
            |state| state["engine"]["vault_workspace_until"] = Value::Null,
            true,
        )
        .await?;
        Ok(())
    }
}

fn database_time(ms: i64) -> String {
    laravel::time::Timestamp::from_millisecond(ms).map_or_else(
        |_| engine::now(),
        |at| at.strftime("%Y-%m-%d %H:%M:%S").to_string(),
    )
}

async fn put_setting(
    tx: &mut laravel::db::AnyTransaction<'_>,
    key: &str,
    value: &str,
    secret: bool,
) -> laravel::Result<()> {
    let now = engine::now();
    tx.query(
        "insert into settings (scope_type,scope_id,key,is_secret,value,created_at,updated_at)
        values ('gateway',0,?,?,?,?,?) on conflict (scope_type,scope_id,key)
        do update set is_secret=excluded.is_secret, value=excluded.value, updated_at=excluded.updated_at",
    )
    .bind(key)
    .bind(i64::from(secret))
    .bind(value)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    Ok(())
}

/// VaultConfiguration::toStoredArray from the admitted snapshot and the verified metadata, once the probe's create and its
/// delete are both confirmed on the same cipher in the configured scope (VaultRustResultProjection::assertSucceeded).
fn stored_configuration(snapshot: &Value, result: &Value, effects: &Value) -> Option<Value> {
    let data = &result["data"];
    let create = &effects["probe-create"];
    if data["backend"] != "configured"
        || create["phase"] != "confirmed"
        || effects["probe-delete"]["phase"] != "confirmed"
        || !create["cipher"].is_string()
        || create["cipher"] != effects["probe-delete"]["cipher"]
        || create["organization"] != data["organization_id"]
        || create["collection"] != data["collection_id"]
    {
        return None;
    }
    let from_snapshot = [
        "url",
        "client_id",
        "client_secret",
        "master_password",
        "device_identifier",
    ];
    let from_result = [
        "email",
        "organization_id",
        "organization_name",
        "collection_id",
        "collection_name",
    ];
    let mut stored = serde_json::Map::new();
    for (source, keys) in [(snapshot, &from_snapshot), (data, &from_result)] {
        for key in keys {
            let value = source[*key].as_str().filter(|value| !value.is_empty())?;
            stored.insert((*key).to_owned(), json!(value));
        }
    }
    Some(Value::Object(stored))
}

enum Outcome {
    Success(Value),
    Refused(&'static str),
    Pending,
}

struct Scope {
    organization_id: String,
    organization_name: String,
    collection_id: String,
    collection_name: String,
}

fn row_text<'a>(row: &'a Value, field: &str) -> std::result::Result<&'a str, &'static str> {
    row[field]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 1024)
        .ok_or("vault.result_invalid")
}

fn select<'a>(
    list: &'a Value,
    refusal: &'static str,
    mut matches: impl FnMut(&Value) -> bool,
) -> std::result::Result<&'a Value, &'static str> {
    let rows = list
        .as_array()
        .filter(|rows| rows.len() <= 16_384)
        .ok_or("vault.result_invalid")?;
    let mut matching = rows.iter().filter(|row| matches(row));
    let chosen = matching.next().ok_or(refusal)?;
    if matching.next().is_some() {
        return Err(refusal);
    }
    Ok(chosen)
}

impl Scope {
    async fn resolve(
        session: &Session,
        configuration: &Value,
        configure: bool,
    ) -> std::result::Result<Self, &'static str> {
        let organizations = session.json(&["list", "organizations"]).await?;
        let requested = &configuration[if configure {
            "organization"
        } else {
            "organization_id"
        }];
        let organization = select(&organizations, "vault.organization_missing", |row| {
            &row["id"] == requested || (configure && &row["name"] == requested)
        })?;
        let organization_id = row_text(organization, "id")?;
        let collections = session.json(&["list", "collections"]).await?;
        let requested = &configuration[if configure {
            "collection"
        } else {
            "collection_id"
        }];
        let collection = select(&collections, "vault.collection_missing", |row| {
            row["organizationId"] == organization_id
                && (&row["id"] == requested || (configure && &row["name"] == requested))
        })?;
        let collection_id = row_text(collection, "id")?;
        if configuration["published"] == true
            && (configuration["previous"]["organization_id"] != organization_id
                || configuration["previous"]["collection_id"] != collection_id)
        {
            return Err("vault.items_published");
        }
        if collection["readOnly"] == true {
            return Err("vault.collection_read_only");
        }
        Ok(Self {
            organization_id: organization_id.into(),
            organization_name: row_text(organization, "name")?.into(),
            collection_id: collection_id.into(),
            collection_name: row_text(collection, "name")?.into(),
        })
    }

    async fn probe(
        &self,
        session: &Session,
        marker: &str,
    ) -> std::result::Result<Option<String>, &'static str> {
        let (active, trash) = self.inventory(session).await?;
        let mut selected = None;
        for item in active
            .into_iter()
            .chain(trash)
            .filter(|item| item["name"] == marker)
        {
            if item["organizationId"] != self.organization_id
                || item["collectionIds"] != json!([self.collection_id])
                || item["type"] != 2
                || selected.is_some()
            {
                return Err("vault.effect_ambiguous");
            }
            let id = row_text(&item, "id")?;
            uuid::Uuid::parse_str(id).map_err(|_| "vault.result_invalid")?;
            selected = Some(id.to_owned());
        }
        Ok(selected)
    }

    async fn inventory(
        &self,
        session: &Session,
    ) -> std::result::Result<(Vec<Value>, Vec<Value>), &'static str> {
        self.read_inventory(session, true).await
    }

    async fn read_inventory(
        &self,
        session: &Session,
        collection_only: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), &'static str> {
        session.command(&["sync"]).await?;
        let mut query = vec!["--organizationid", self.organization_id.as_str()];
        if collection_only {
            query.extend(["--collectionid", self.collection_id.as_str()]);
        }
        let mut active = session
            .json(&[&["list", "items"][..], &query].concat())
            .await?;
        let mut trash = session
            .json(&[&["list", "items", "--trash"][..], &query].concat())
            .await?;
        let take = |value: &mut Value| {
            value
                .as_array_mut()
                .filter(|items| items.len() <= 16_384)
                .map(std::mem::take)
                .ok_or("vault.result_invalid")
        };
        Ok((take(&mut active)?, take(&mut trash)?))
    }
}

async fn setup(run: &mut Run, session: &Session) -> laravel::Result<Outcome> {
    let account = async {
        Ok::<_, &'static str>((
            session.email().await?,
            Scope::resolve(session, &run.configuration, true).await?,
        ))
    }
    .await;
    let (email, scope) = match account {
        Ok(account) => account,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let revision = row_text(&run.state["engine"], "vault_snapshot").map_err(engine::fail)?;
    let marker = format!("Orbit setup check {} {}", run.id, &revision[..12]);
    let create = "probe-create";
    let delete = "probe-delete";
    if run.effects()[create].is_null() {
        if !matches!(scope.probe(session, &marker).await, Ok(None)) {
            return Ok(Outcome::Refused("vault.effect_ambiguous"));
        }
        if !run.issue(create, &scope, None, false).await? {
            return Ok(Outcome::Refused(
                run.stop().await?.unwrap_or("operation.cancelled"),
            ));
        }
        let item = json!({"type":2,"secureNote":{"type":0},"name":marker,"organizationId":scope.organization_id,
            "collectionIds":[scope.collection_id]});
        let _ = session.write(&["create", "item"], &item).await;
    }
    if run.effects()[create]["organization"] != scope.organization_id
        || run.effects()[create]["collection"] != scope.collection_id
    {
        return Ok(Outcome::Pending);
    }
    if run.effects()[create]["phase"] == "not_applied" {
        return run.refusal("vault.setup_failed").await;
    }
    if run.effects()[create]["phase"] != "confirmed" {
        let cipher = match scope.probe(session, &marker).await {
            Ok(Some(cipher)) => cipher,
            Ok(None) => return run.not_applied(create, "vault.setup_failed").await,
            Err(_) => return Ok(Outcome::Pending),
        };
        run.confirm(create, &cipher).await?;
    }
    let cipher = row_text(&run.effects()[create], "cipher")
        .map_err(engine::fail)?
        .to_owned();
    if run.effects()[delete]["phase"] == "not_applied" {
        return run.refusal("vault.setup_cleanup_failed").await;
    }
    if run.effects()[delete]["phase"] != "confirmed" {
        let mut observed = match scope.probe(session, &marker).await {
            Ok(observed) => observed,
            Err(_) => return Ok(Outcome::Pending),
        };
        if observed.as_deref().is_some_and(|id| id != cipher) {
            return Ok(Outcome::Pending);
        }
        if run.effects()[delete].is_null() {
            run.issue(delete, &scope, Some(&cipher), true).await?;
            if observed.is_some() {
                let _ = session
                    .command(&["delete", "item", &cipher, "--permanent"])
                    .await;
                observed = match scope.probe(session, &marker).await {
                    Ok(observed) => observed,
                    Err(_) => return Ok(Outcome::Pending),
                };
            }
        }
        match observed.as_deref() {
            None => run.confirm(delete, &cipher).await?,
            Some(id) if id == cipher => {
                return run.not_applied(delete, "vault.setup_cleanup_failed").await;
            }
            Some(_) => return Ok(Outcome::Pending),
        }
    }
    if let Some(stop) = run.stop().await? {
        return Ok(Outcome::Refused(stop));
    }
    let private = ["client_secret", "master_password"]
        .map(|key| run.configuration[key].as_str().unwrap_or_default());
    let verified = SetupVerified {
        email,
        organization_id: scope.organization_id,
        organization_name: scope.organization_name,
        collection_id: scope.collection_id,
        collection_name: scope.collection_name,
    };
    Ok(verified
        .project(&private)
        .map(Outcome::Success)
        .unwrap_or(Outcome::Refused("vault.result_invalid")))
}

fn fields(item: &Value, saved: bool) -> std::result::Result<Vec<Value>, &'static str> {
    let rows = item["fields"]
        .as_array()
        .filter(|rows| rows.len() <= 64)
        .ok_or("vault.result_invalid")?;
    let mut fields = rows.iter().map(|field| {
        let name = row_text(field, "name")?;
        let value = field["value"].as_str().filter(|value| value.len() <= 32_768).ok_or("vault.result_invalid")?;
        let kind = if saved { field["type"].as_u64() } else { field["hidden"].as_bool().map(u64::from) };
        Ok(json!({"name":name,"value":value,"type":kind.filter(|kind| *kind <= 1).ok_or("vault.result_invalid")?}))
    }).collect::<std::result::Result<Vec<_>, &'static str>>()?;
    fields.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    if fields
        .windows(2)
        .any(|pair| pair[0]["name"] == pair[1]["name"])
    {
        return Err("vault.result_invalid");
    }
    Ok(fields)
}

fn source_matches(item: &Value, source: &str) -> bool {
    field_is(item, "orbit.source", source)
}

fn field_is(item: &Value, name: &str, value: &str) -> bool {
    item["fields"].as_array().is_some_and(|fields| {
        fields
            .iter()
            .any(|field| field["name"] == name && field["value"] == value)
    })
}

fn in_collection(item: &Value, collection: &str) -> bool {
    item["collectionIds"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == collection))
}

/// In Orbit's collection and also in another one: a purge would delete it there too. An item moved out of Orbit's collection
/// entirely is not shared; teardown lists it and leaves it alone.
fn shared_elsewhere(item: &Value, collection: &str) -> bool {
    in_collection(item, collection) && !only_in_collection(item, collection)
}

fn only_in_collection(item: &Value, collection: &str) -> bool {
    item["collectionIds"] == json!([collection])
}

fn revision_of(item: &Value) -> std::result::Result<&str, &'static str> {
    let revision = row_text(item, "revisionDate")?;
    if !revision.bytes().all(|char| {
        char.is_ascii_digit() || matches!(char, b'T' | b'Z' | b'-' | b':' | b'.' | b'+')
    }) {
        return Err("vault.result_invalid");
    }
    Ok(revision)
}

fn cipher_id(item: &Value) -> std::result::Result<&str, &'static str> {
    let id = row_text(item, "id")?;
    uuid::Uuid::parse_str(id).map_err(|_| "vault.result_invalid")?;
    Ok(id)
}

/// Whether an item in Vaultwarden already holds exactly the wanted payload.
fn holds_payload(item: &Value, payload: &Value) -> bool {
    [
        "type",
        "organizationId",
        "collectionIds",
        "name",
        "notes",
        "secureNote",
    ]
    .iter()
    .all(|key| item[key] == payload[key])
        && fields(item, true).is_ok_and(|fields| json!(fields) == payload["fields"])
}

/// The organization's live and trashed items, read once per pass.
struct Inventory {
    live: Vec<Value>,
    trash: Vec<Value>,
}

impl Inventory {
    async fn read(scope: &Scope, session: &Session) -> std::result::Result<Self, &'static str> {
        let (live, trash) = scope.read_inventory(session, false).await?;
        Ok(Self { live, trash })
    }

    /// The item with this ID, and whether it is in the trash.
    fn by_id(&self, id: &str) -> Option<(&Value, bool)> {
        self.live
            .iter()
            .map(|item| (item, false))
            .chain(self.trash.iter().map(|item| (item, true)))
            .find(|(item, _)| item["id"] == id)
    }

    /// Live items marked with this source and installation in Orbit's collection, apart from `except`.
    fn marked(
        &self,
        source: &str,
        installation: &str,
        collection: &str,
        except: &[Value],
    ) -> Vec<&Value> {
        self.live
            .iter()
            .filter(|item| {
                source_matches(item, source)
                    && field_is(item, "orbit.installation", installation)
                    && in_collection(item, collection)
                    && !except.contains(&item["id"])
            })
            .collect()
    }

    fn marked_ids(&self, source: &str, installation: &str, collection: &str) -> Vec<Value> {
        self.marked(source, installation, collection, &[])
            .into_iter()
            .map(|item| item["id"].clone())
            .collect()
    }
}

/// One source's step in a sync. Writes are journalled per source before they are sent; `drop` and `adopt` write nothing.
enum Step {
    Create,
    Edit(String),
    Adopt(String),
    Trash(String, String),
    Drop,
    Keep,
    Skip(&'static str),
}

struct Wanted {
    payload: Value,
}

/// The sync's frozen inputs, from the sealed snapshot and checked against the Operation's public intent.
struct SyncInput<'a> {
    ledger: BTreeMap<String, &'a Value>,
    wanted: BTreeMap<String, Wanted>,
    present: BTreeSet<String>,
    installation: &'a str,
}

impl<'a> SyncInput<'a> {
    fn read(run: &'a Run, scope: &Scope) -> std::result::Result<Self, &'static str> {
        let configuration = &run.configuration;
        let intent = &run.input["intent"];
        let rows = |value: &'a Value| {
            value
                .as_array()
                .filter(|rows| rows.len() <= 4096)
                .ok_or("vault.intent_changed")
        };
        if configuration["ledger"] != intent["ledger"]
            || intent["organization_id"] != scope.organization_id
            || intent["collection_id"] != scope.collection_id
        {
            return Err("vault.intent_changed");
        }
        let installation = row_text(configuration, "installation")?;
        let mut ledger = BTreeMap::new();
        for row in rows(&configuration["ledger"])? {
            cipher_id(&json!({"id": row["cipher_id"]}))?;
            if ledger
                .insert(row_text(row, "source")?.to_owned(), row)
                .is_some()
            {
                return Err("vault.intent_changed");
            }
        }
        let mut wanted = BTreeMap::new();
        let mut public = Vec::new();
        for item in rows(&configuration["wanted"])? {
            let source = row_text(item, "source")?.to_owned();
            let fingerprint = row_text(item, "fingerprint")?;
            let cipher = &item["cipher"];
            let fields = fields(cipher, false)?;
            if !fields
                .iter()
                .any(|field| field["name"] == "orbit.source" && field["value"] == source)
                || !fields.iter().any(|field| {
                    field["name"] == "orbit.installation" && field["value"] == installation
                })
            {
                return Err("vault.intent_changed");
            }
            let payload = json!({"type":2,"organizationId":scope.organization_id,"collectionIds":[scope.collection_id],
                "folderId":null,"name":row_text(cipher,"name")?,"notes":cipher["notes"],"secureNote":{"type":0},
                "favorite":false,"reprompt":0,"fields":fields});
            public.push(json!({"source": source, "fingerprint": fingerprint}));
            if wanted.insert(source, Wanted { payload }).is_some() {
                return Err("vault.intent_changed");
            }
        }
        if intent["wanted"] != json!(public) {
            return Err("vault.intent_changed");
        }
        let present = rows(&configuration["present"])?
            .iter()
            .map(|source| {
                source
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("vault.intent_changed")
            })
            .collect::<std::result::Result<_, _>>()?;
        Ok(Self {
            ledger,
            wanted,
            present,
            installation,
        })
    }

    fn sources(&self) -> BTreeSet<&String> {
        self.ledger.keys().chain(self.wanted.keys()).collect()
    }

    /// What this pass does for one source that has no settled effect yet.
    fn plan(&self, source: &str, scope: &Scope, inventory: &Inventory) -> Step {
        let collection = scope.collection_id.as_str();
        let recorded = self
            .ledger
            .get(source)
            .and_then(|row| row["cipher_id"].as_str());
        let Some(wanted) = self.wanted.get(source) else {
            // Not wanted: delete only when its source record is gone; an incomplete source keeps its item.
            if self.present.contains(source) {
                return Step::Keep;
            }
            return match recorded.and_then(|id| inventory.by_id(id)) {
                Some((item, false))
                    if source_matches(item, source)
                        && item["organizationId"] == scope.organization_id =>
                {
                    if !only_in_collection(item, collection) {
                        Step::Skip("vault.item_shared")
                    } else {
                        match (cipher_id(item), revision_of(item)) {
                            (Ok(id), Ok(revision)) => {
                                Step::Trash(id.to_owned(), revision.to_owned())
                            }
                            _ => Step::Skip("vault.result_invalid"),
                        }
                    }
                }
                Some((_, false)) => Step::Skip("vault.effect_ambiguous"),
                // Already in the trash (a person put it there) or gone: only the ledger row goes.
                _ => Step::Drop,
            };
        };
        if let Some(id) = recorded {
            match inventory.by_id(id) {
                Some((item, false)) => {
                    if !source_matches(item, source)
                        || item["organizationId"] != scope.organization_id
                    {
                        return Step::Skip("vault.effect_ambiguous");
                    }
                    if !only_in_collection(item, collection) {
                        return Step::Skip("vault.item_shared");
                    }
                    return if holds_payload(item, &wanted.payload) {
                        Step::Keep
                    } else {
                        Step::Edit(id.to_owned())
                    };
                }
                // A person trashed it, or it is gone: it stays where it is, and a new item replaces it.
                Some((_, true)) | None => return Step::Create,
            }
        }
        // No ledger row: adopt this installation's one marked item in Orbit's collection (a lost create, or kept items).
        match inventory
            .marked(source, self.installation, collection, &[])
            .as_slice()
        {
            [] => Step::Create,
            [item] if !only_in_collection(item, collection) => Step::Skip("vault.item_shared"),
            [item] => match cipher_id(item) {
                Ok(id) if holds_payload(item, &wanted.payload) => Step::Adopt(id.to_owned()),
                Ok(id) => Step::Edit(id.to_owned()),
                Err(code) => Step::Skip(code),
            },
            _ => Step::Skip("vault.effect_ambiguous"),
        }
    }
}

/// An issued write's outcome, read from the inventory only: an issued claim is never sent again.
fn resolve(
    effect: &Value,
    source: &str,
    installation: &str,
    collection: &str,
    inventory: &Inventory,
) -> Value {
    let settled = |phase: &str, cipher: &Value, code: Option<&str>| {
        let mut effect = effect.clone();
        effect["phase"] = json!(phase);
        effect["cipher"] = cipher.clone();
        if let Some(code) = code {
            effect["code"] = json!(code);
        }
        effect
    };
    let cipher = effect["cipher"].as_str().unwrap_or_default();
    match effect["action"].as_str() {
        Some("create") => {
            let empty = Vec::new();
            let before = effect["preexisting"].as_array().unwrap_or(&empty);
            match inventory
                .marked(source, installation, collection, before)
                .as_slice()
            {
                [] => settled("not_applied", &Value::Null, Some("vault.sync_failed")),
                [item] => {
                    let mut confirmed = settled("confirmed", &item["id"], None);
                    confirmed["written_revision"] = item["revisionDate"].clone();
                    confirmed
                }
                _ => settled("not_applied", &Value::Null, Some("vault.effect_ambiguous")),
            }
        }
        Some("edit") => match inventory.by_id(cipher) {
            Some((item, false)) if item["revisionDate"] != effect["revision"] => {
                let mut confirmed = settled("confirmed", &effect["cipher"], None);
                confirmed["written_revision"] = item["revisionDate"].clone();
                confirmed
            }
            Some((_, false)) => {
                settled("not_applied", &effect["cipher"], Some("vault.sync_failed"))
            }
            _ => settled(
                "not_applied",
                &effect["cipher"],
                Some("vault.cipher_missing"),
            ),
        },
        Some("trash") => match inventory.by_id(cipher) {
            Some((item, false)) if item["revisionDate"] == effect["revision"] => {
                settled("not_applied", &effect["cipher"], Some("vault.sync_failed"))
            }
            Some((_, false)) => settled(
                "not_applied",
                &effect["cipher"],
                Some("vault.effect_ambiguous"),
            ),
            _ => settled("confirmed", &effect["cipher"], None),
        },
        // Teardown purges: only an item gone from both the live list and the trash is removed.
        Some("purge") => match inventory.by_id(cipher) {
            None => settled("confirmed", &effect["cipher"], None),
            Some((item, _)) if item["revisionDate"] == effect["revision"] => settled(
                "not_applied",
                &effect["cipher"],
                Some("vault.teardown_failed"),
            ),
            Some(_) => settled(
                "not_applied",
                &effect["cipher"],
                Some("vault.effect_ambiguous"),
            ),
        },
        _ => settled("not_applied", &Value::Null, Some("vault.result_invalid")),
    }
}

/// The ledger after this run: the admitted rows with every confirmed effect applied. `observed` gives the cipher ID and revision
/// the final inventory read found; without it (a run that ended before that read) a confirmed write keeps its journalled cipher.
fn merged_ledger(run: &Run, observed: &BTreeMap<String, (String, String)>) -> Vec<Value> {
    let mut rows: BTreeMap<String, Value> = run.configuration["ledger"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["source"].as_str()?.to_owned(), row.clone())))
        .collect();
    let wanted: BTreeMap<&str, &Value> = run.configuration["wanted"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| Some((item["source"].as_str()?, &item["fingerprint"])))
        .collect();
    for (source, effect) in run.effects().as_object().into_iter().flatten() {
        if effect["phase"] != "confirmed" {
            continue;
        }
        match effect["action"].as_str() {
            Some("trash" | "purge" | "drop") => {
                rows.remove(source);
            }
            Some("create" | "edit" | "adopt") => {
                // Without the final read, a confirmed write keeps the revision it wrote, an adopted item the one it was adopted at,
                // and an edit at worst the row's earlier one: the ledger never stores a missing revision.
                let fallback = effect["written_revision"]
                    .as_str()
                    .or_else(|| effect["revision"].as_str())
                    .or_else(|| {
                        rows.get(source)
                            .and_then(|row| row["revision_date"].as_str())
                    })
                    .unwrap_or_default()
                    .to_owned();
                let (cipher, revision) = observed.get(source).map_or_else(
                    || (effect["cipher"].clone(), json!(fallback)),
                    |(cipher, revision)| (json!(cipher), json!(revision)),
                );
                rows.insert(
                    source.clone(),
                    json!({"source": source, "cipher_id": cipher, "revision_date": revision,
                        "fingerprint": wanted.get(source.as_str()).copied().cloned().unwrap_or(Value::Null)}),
                );
            }
            _ => {}
        }
    }
    for (source, (cipher, revision)) in observed {
        if let Some(row) = rows.get_mut(source) {
            row["cipher_id"] = json!(cipher);
            row["revision_date"] = json!(revision);
            if let Some(fingerprint) = wanted.get(source.as_str()) {
                row["fingerprint"] = (*fingerprint).clone();
            }
        }
    }
    rows.into_values().collect()
}

/// More than 5 removals that are also more than half the ledger look like a lost catalogue, not deleted databases.
/// The last error's message for skipped sources: held removals say how to apply them; other skips name the items Orbit does not
/// own alone.
fn skipped_message(operation: i64, skipped: &[Value]) -> String {
    let (held, other): (Vec<&Value>, Vec<&Value>) = skipped
        .iter()
        .partition(|row| row["error_code"] == "vault.mass_delete_held");
    let names = |rows: &[&Value]| {
        rows.iter()
            .filter_map(|row| row["source"].as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    if !held.is_empty() {
        parts.push(format!(
            "Operation {operation} held {} removal(s) as a mass delete: {}. Run vault:sync --confirm-deletes, or send confirm_deletes: true, to apply them.",
            held.len(),
            names(&held)
        ));
    }
    if !other.is_empty() {
        parts.push(format!(
            "Operation {operation} skipped {} item(s) Orbit does not own alone: {}.",
            other.len(),
            names(&other)
        ));
    }
    parts.join(" ")
}

/// Turns every removal an operator has not confirmed into a `vault.mass_delete_held` skip when `hold` is set; creates, edits and
/// adoptions still run.
fn hold_removals(
    plan: Vec<(String, Step)>,
    hold: bool,
    confirmed: &BTreeSet<String>,
) -> Vec<(String, Step)> {
    plan.into_iter()
        .map(|(source, step)| match step {
            Step::Trash(..) | Step::Drop if hold && !confirmed.contains(&source) => {
                (source, Step::Skip("vault.mass_delete_held"))
            }
            step => (source, step),
        })
        .collect()
}

fn mass_delete(removals: usize, ledger: usize) -> bool {
    removals > 5 && removals * 2 > ledger
}

// A pass sends writes until this much of the worker budget is used, then hands the rest to the next delivery.
const WRITE_WINDOW: Duration = Duration::from_secs(80);

async fn sync(run: &mut Run, session: &Session) -> laravel::Result<Outcome> {
    let started = std::time::Instant::now();
    let account = async {
        session.email().await?;
        Scope::resolve(session, &run.configuration, false).await
    }
    .await;
    let scope = match account {
        Ok(scope) => scope,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let collection = scope.collection_id.clone();
    let Ok(inventory) = Inventory::read(&scope, session).await else {
        return Ok(Outcome::Pending);
    };
    let (installation, sources) = {
        let input = match SyncInput::read(run, &scope) {
            Ok(input) => input,
            Err(code) => return Ok(Outcome::Refused(code)),
        };
        (
            input.installation.to_owned(),
            input.sources().into_iter().cloned().collect::<Vec<_>>(),
        )
    };
    // Settle the writes an earlier delivery sent without a reply, from this inventory only.
    let issued: Vec<(String, Value)> = run
        .effects()
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, effect)| effect["phase"] == "issued")
        .map(|(source, effect)| {
            (
                source.clone(),
                resolve(effect, source, &installation, &collection, &inventory),
            )
        })
        .collect();
    for (source, settled) in issued {
        put_effect(run, &source, settled, true).await?;
    }
    let plan: Vec<(String, Step)> = {
        let input = SyncInput::read(run, &scope).map_err(engine::fail)?;
        sources
            .iter()
            .filter(|source| run.effects()[source.as_str()].is_null())
            .map(|source| (source.clone(), input.plan(source, &scope, &inventory)))
            .collect()
    };
    let removals = plan
        .iter()
        .filter(|(_, step)| matches!(step, Step::Trash(..) | Step::Drop))
        .count()
        + run
            .effects()
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, effect)| matches!(effect["action"].as_str(), Some("trash" | "drop")))
            .count();
    let ledger_size = run.configuration["ledger"].as_array().map_or(0, Vec::len);
    // Too many removals at once look like a lost catalogue: hold only the removals, list them, and sync everything else. An
    // operator confirms them with `confirm_deletes`, which applies only the removals the last sync held and listed.
    let confirmed: BTreeSet<String> = if run.configuration["confirm_deletes"] == true {
        run.configuration["confirmed_removals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|source| source.as_str().map(str::to_owned))
            .collect()
    } else {
        BTreeSet::new()
    };
    let plan = hold_removals(plan, mass_delete(removals, ledger_size), &confirmed);
    let mut skipped = Vec::new();
    for (source, step) in plan {
        if let Some(stop) = run.stop().await? {
            return Ok(Outcome::Refused(stop));
        }
        let claim = |action: &str, cipher: Option<&str>, revision: Option<&str>| {
            json!({"action": action, "phase": "issued", "cipher": cipher, "revision": revision,
                "organization": scope.organization_id, "collection": collection})
        };
        match step {
            Step::Keep => {}
            Step::Skip(code) => skipped.push(json!({"source": source, "error_code": code})),
            Step::Drop => {
                let mut effect = claim("drop", None, None);
                effect["phase"] = json!("confirmed");
                if !put_effect(run, &source, effect, false).await? {
                    return run.refusal("operation.cancelled").await;
                }
            }
            Step::Adopt(id) => {
                let mut effect = claim("adopt", Some(&id), None);
                effect["phase"] = json!("confirmed");
                effect["written_revision"] = inventory
                    .by_id(&id)
                    .map_or(Value::Null, |(item, _)| item["revisionDate"].clone());
                if !put_effect(run, &source, effect, false).await? {
                    return run.refusal("operation.cancelled").await;
                }
            }
            write => {
                if started.elapsed() > WRITE_WINDOW {
                    return Ok(Outcome::Pending);
                }
                let input = SyncInput::read(run, &scope).map_err(engine::fail)?;
                let payload = input
                    .wanted
                    .get(&source)
                    .map(|wanted| wanted.payload.clone());
                drop(input);
                let (mut effect, reply) = match &write {
                    Step::Create => {
                        let mut effect = claim("create", None, None);
                        effect["preexisting"] =
                            json!(inventory.marked_ids(&source, &installation, &collection));
                        (effect, None)
                    }
                    Step::Edit(id) => {
                        let revision = inventory
                            .by_id(id)
                            .and_then(|(item, _)| item["revisionDate"].as_str())
                            .map(str::to_owned);
                        (claim("edit", Some(id), revision.as_deref()), revision)
                    }
                    Step::Trash(id, revision) => (claim("trash", Some(id), Some(revision)), None),
                    _ => unreachable!(),
                };
                if !put_effect(run, &source, effect.clone(), false).await? {
                    return run.refusal("operation.cancelled").await;
                }
                let sent = match (&write, payload) {
                    (Step::Create, Some(payload)) => {
                        session.write(&["create", "item"], &payload).await
                    }
                    (Step::Edit(id), Some(mut payload)) => {
                        payload["revisionDate"] = json!(reply);
                        session.write(&["edit", "item", id], &payload).await
                    }
                    (Step::Trash(id, _), _) => session
                        .command(&["delete", "item", id])
                        .await
                        .map(|()| json!({"id": id})),
                    _ => Err("vault.intent_changed"),
                };
                // Only a reply naming the item confirms the write (with the revision it wrote, for a create or an edit); anything
                // else stays issued for the inventory to settle.
                if let Ok(item) = sent
                    && let Some(id) = item["id"]
                        .as_str()
                        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                    && (matches!(write, Step::Create) || effect["cipher"] == id)
                    && (matches!(write, Step::Trash(..)) || revision_of(&item).is_ok())
                {
                    effect["phase"] = json!("confirmed");
                    effect["cipher"] = json!(id);
                    effect["written_revision"] = item["revisionDate"].clone();
                    put_effect(run, &source, effect, true).await?;
                }
            }
        }
    }
    // The final read: every issued write is settled from it, and the ledger takes each item's ID and revision from it.
    let Ok(inventory) = Inventory::read(&scope, session).await else {
        return Ok(Outcome::Pending);
    };
    let issued: Vec<(String, Value)> = run
        .effects()
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, effect)| effect["phase"] == "issued")
        .map(|(source, effect)| {
            (
                source.clone(),
                resolve(effect, source, &installation, &collection, &inventory),
            )
        })
        .collect();
    for (source, settled) in issued {
        put_effect(run, &source, settled, true).await?;
    }
    let mut observed = BTreeMap::new();
    let mut failed = None;
    {
        let input = SyncInput::read(run, &scope).map_err(engine::fail)?;
        let skipped_sources: BTreeSet<String> = skipped
            .iter()
            .filter_map(|row| row["source"].as_str().map(str::to_owned))
            .collect();
        for (source, wanted) in &input.wanted {
            let effect = &run.effects()[source.as_str()];
            if skipped_sources.contains(source) {
                continue;
            }
            if effect["phase"] == "not_applied" {
                let code = effect["code"].as_str().unwrap_or("vault.sync_failed");
                if code == "vault.effect_ambiguous" {
                    skipped.push(json!({"source": source, "error_code": code}));
                } else {
                    failed.get_or_insert("vault.sync_failed");
                }
                continue;
            }
            // The item this source now has: the confirmed write's cipher, or the recorded one.
            let id = effect["cipher"].as_str().or_else(|| {
                input
                    .ledger
                    .get(source)
                    .and_then(|row| row["cipher_id"].as_str())
            });
            let Some((item, false)) = id.and_then(|id| inventory.by_id(id)) else {
                failed.get_or_insert("vault.cipher_missing");
                continue;
            };
            if !holds_payload(item, &wanted.payload) {
                failed.get_or_insert("vault.result_invalid");
                continue;
            }
            match (cipher_id(item), revision_of(item)) {
                (Ok(id), Ok(revision)) => {
                    observed.insert(source.clone(), (id.to_owned(), revision.to_owned()));
                }
                _ => {
                    failed.get_or_insert("vault.result_invalid");
                }
            }
        }
    }
    run.ledger_end = Some(merged_ledger(run, &observed));
    run.skipped = json!(skipped);
    if let Some(stop) = run.stop().await? {
        return Ok(Outcome::Refused(stop));
    }
    if let Some(code) = failed {
        return Ok(Outcome::Refused(code));
    }
    let rows = run.ledger_end.as_deref().unwrap_or_default();
    let column = |key: &str| {
        rows.iter()
            .map(|row| row[key].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let verified = SyncVerified {
        sources: column("source"),
        cipher_ids: column("cipher_id"),
        revisions: column("revision_date"),
        fingerprints: column("fingerprint"),
    };
    Ok(match verified.project() {
        Ok(mut result) => {
            result["data"]["skipped"] = json!(skipped);
            Outcome::Success(result)
        }
        Err(_) => Outcome::Refused("vault.result_invalid"),
    })
}

/// A deleting teardown: every ledger item that is still Orbit's is deleted permanently, including one already in the trash
/// (Vaultwarden keeps its trash until someone empties it). An item in Orbit's collection that also sits in another collection stops
/// the whole teardown before anything is removed (`vault.item_shared`); one moved out of Orbit's collection entirely is listed and
/// left alone. An item at a
/// recorded ID that is not Orbit's (another source, or another installation's mark) is left alone and listed. Writes follow the
/// sync's rules: a claim per source before the write, never sent twice, settled from the inventory.
async fn teardown(run: &mut Run, session: &Session) -> laravel::Result<Outcome> {
    let started = std::time::Instant::now();
    let account = async {
        session.email().await?;
        Scope::resolve(session, &run.configuration, false).await
    }
    .await;
    let scope = match account {
        Ok(scope) => scope,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let collection = scope.collection_id.clone();
    let Ok(inventory) = Inventory::read(&scope, session).await else {
        return Ok(Outcome::Pending);
    };
    let Ok(installation) = row_text(&run.configuration, "installation").map(str::to_owned) else {
        return Ok(Outcome::Refused("vault.intent_changed"));
    };
    if run.configuration["ledger"] != run.input["intent"]["ledger"]
        || run.input["intent"]["organization_id"] != scope.organization_id
        || run.input["intent"]["collection_id"] != scope.collection_id
    {
        return Ok(Outcome::Refused("vault.intent_changed"));
    }
    let ledger: Vec<(String, String)> = run.configuration["ledger"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row["source"].as_str()?.to_owned(),
                row["cipher_id"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let issued: Vec<(String, Value)> = run
        .effects()
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, effect)| effect["phase"] == "issued")
        .map(|(source, effect)| {
            (
                source.clone(),
                resolve(effect, source, &installation, &collection, &inventory),
            )
        })
        .collect();
    for (source, settled) in issued {
        put_effect(run, &source, settled, true).await?;
    }
    let ours = |item: &Value, source: &str| {
        source_matches(item, source)
            && item["organizationId"] == scope.organization_id
            && item["fields"].as_array().is_none_or(|fields| {
                fields
                    .iter()
                    .filter(|field| field["name"] == "orbit.installation")
                    .all(|field| field["value"] == installation)
            })
    };
    // Before the first removal: an item Orbit shares with another collection, live or trashed, stops the whole teardown.
    if run.effects().as_object().is_none_or(|effects| effects.is_empty())
        && ledger.iter().any(|(source, id)| {
            matches!(inventory.by_id(id), Some((item, _)) if ours(item, source) && shared_elsewhere(item, &collection))
        })
    {
        return Ok(Outcome::Refused("vault.item_shared"));
    }
    let mut skipped = Vec::new();
    for (source, id) in &ledger {
        if !run.effects()[source.as_str()].is_null() {
            continue;
        }
        if let Some(stop) = run.stop().await? {
            return Ok(Outcome::Refused(stop));
        }
        let claim = |action: &str, revision: Option<&str>| {
            json!({"action": action, "phase": "issued", "cipher": id, "revision": revision,
                "organization": scope.organization_id, "collection": collection})
        };
        match inventory.by_id(id) {
            // Orbit's item, live or already in the trash, is purged: Vaultwarden keeps its trash until someone empties it.
            Some((item, _)) if ours(item, source) && in_collection(item, &collection) => {
                if started.elapsed() > WRITE_WINDOW {
                    return Ok(Outcome::Pending);
                }
                let Ok(revision) = revision_of(item) else {
                    skipped.push(json!({"source": source, "error_code": "vault.result_invalid"}));
                    continue;
                };
                let effect = claim("purge", Some(revision));
                if !put_effect(run, source, effect.clone(), false).await? {
                    return run.refusal("operation.cancelled").await;
                }
                if session
                    .command(&["delete", "item", id, "--permanent"])
                    .await
                    .is_ok()
                {
                    let mut confirmed = effect;
                    confirmed["phase"] = json!("confirmed");
                    put_effect(run, source, confirmed, true).await?;
                }
            }
            // Not Orbit's item, or moved out of Orbit's collection: listed and left alone.
            Some(_) => {
                skipped.push(json!({"source": source, "error_code": "vault.effect_ambiguous"}))
            }
            // Gone from the live list and the trash: only the ledger row goes.
            None => {
                let mut effect = claim("drop", None);
                effect["phase"] = json!("confirmed");
                if !put_effect(run, source, effect, false).await? {
                    return run.refusal("operation.cancelled").await;
                }
            }
        }
    }
    let Ok(inventory) = Inventory::read(&scope, session).await else {
        return Ok(Outcome::Pending);
    };
    let mut failed = false;
    for (source, id) in &ledger {
        let effect = run.effects()[source.as_str()].clone();
        if effect["phase"] == "issued" {
            let settled = resolve(&effect, source, &installation, &collection, &inventory);
            failed |= settled["phase"] != "confirmed";
            put_effect(run, source, settled, true).await?;
        } else if effect["action"] == "purge" && inventory.by_id(id).is_some() {
            // A confirmed purge must read back as gone from the live list and the trash.
            failed = true;
        } else if effect["phase"] == "not_applied" {
            failed = true;
        }
    }
    run.skipped = json!(skipped);
    if let Some(stop) = run.stop().await? {
        return Ok(Outcome::Refused(stop));
    }
    if failed {
        return Ok(Outcome::Refused("vault.teardown_failed"));
    }
    Ok(Outcome::Success(
        json!({"outcome": "succeeded", "data": {"backend": "absent", "skipped": skipped}}),
    ))
}

async fn put_effect(
    run: &mut Run,
    source: &str,
    effect: Value,
    allow_stopped: bool,
) -> laravel::Result<bool> {
    run.save(
        |state| state["engine"]["vault_effects"][source] = effect,
        allow_stopped,
    )
    .await
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let guard = VAULT
        .try_lock()
        .map_err(|_| engine::fail("vault.worker_pending"))?;
    deliver(async move {
        let _guard = guard;
        advance_one(id, deadline).await
    })
    .await
}

async fn deliver(
    work: impl Future<Output = laravel::Result<()>> + Send + 'static,
) -> laravel::Result<()> {
    let context = laravel::context::Context::current().ok_or_else(invalid)?;
    let task = tokio::spawn(context.scope(async move {
        tokio::time::timeout(WORKER_BUDGET, work)
            .await
            .map_err(|_| engine::fail("vault.worker_budget_exceeded"))?
    }));
    // Dropping the join handle lets the bounded attempt complete. JetStream retries the delivery until its effects settle.
    tokio::time::timeout(DELIVERY_WAIT, task)
        .await
        .map_err(|_| engine::fail("vault.worker_pending"))?
        .map_err(|_| engine::fail("vault.worker_unavailable"))?
}

async fn advance_one(id: i64, deadline: bool) -> laravel::Result<()> {
    let Some(mut run) = Run::load(id).await? else {
        return Ok(());
    };
    let stop = run.stop().await?;
    if deadline && stop.is_none() {
        return Ok(());
    }
    if let Some(code) = stop
        && run.effects().is_null()
        && run.state["engine"]["vault_workspace_until"].is_null()
    {
        return run.finish(Outcome::Refused(code)).await;
    }
    run.reserve_workspace().await?;
    if let Some(code) = stop
        && run.effects().is_null()
    {
        Session::discard(&run.configuration, run.id).map_err(engine::fail)?;
        run.release_workspace().await?;
        return run.finish(Outcome::Refused(code)).await;
    }
    let session = match Session::open(&run.configuration, run.id).await {
        Ok(session) => session,
        Err("vault.custody_failed") => return Err(engine::fail("vault.custody_failed")),
        Err("vault.cli_failed" | "vault.cli_timeout") => {
            run.release_workspace().await?;
            return run.finish(Outcome::Refused("vault.login_failed")).await;
        }
        Err(code) => {
            run.release_workspace().await?;
            return run.finish(Outcome::Refused(code)).await;
        }
    };
    let outcome = match run.kind.as_str() {
        "vault.setup" => setup(&mut run, &session).await,
        "vault.teardown" => teardown(&mut run, &session).await,
        _ => sync(&mut run, &session).await,
    };
    let cleanup = session.close().await;
    if cleanup == Err("vault.custody_failed") {
        return Err(engine::fail("vault.custody_failed"));
    }
    run.release_workspace().await?;
    run.finish(match (outcome?, cleanup) {
        (Outcome::Success(_), Err(code)) => Outcome::Refused(code),
        (outcome, _) => outcome,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_stores_the_snapshot_credentials_with_the_verified_scope_only_after_a_confirmed_cleanup()
     {
        let snapshot = json!({"url":"https://vault.orbit","client_id":"user.fixture","client_secret":"secret",
            "master_password":"password","device_identifier":"device","organization":"Orbit","collection":"Databases"});
        let result = json!({"outcome":"succeeded","data":{"backend":"configured","email":"fixture@example.test",
            "organization_id":"org","organization_name":"Orbit","collection_id":"col","collection_name":"Databases"}});
        let claim =
            json!({"phase":"confirmed","organization":"org","collection":"col","cipher":"cipher"});
        let effects = json!({"probe-create": claim, "probe-delete": claim});
        let stored = stored_configuration(&snapshot, &result, &effects).unwrap();
        assert_eq!(stored.as_object().unwrap().len(), 10);
        assert_eq!(stored["client_secret"], "secret");
        assert_eq!(stored["collection_id"], "col");
        assert!(stored.get("organization").is_none());

        let mut pending = effects.clone();
        pending["probe-delete"]["phase"] = json!("issued");
        let mut other_scope = effects.clone();
        other_scope["probe-create"]["collection"] = json!("other");
        let mut missing = snapshot.clone();
        missing["master_password"] = json!("");
        let mut unconfigured = result.clone();
        unconfigured["data"]["backend"] = json!("synced");
        for (snapshot, result, effects) in [
            (&snapshot, &result, &pending),
            (&snapshot, &result, &other_scope),
            (&snapshot, &result, &json!({})),
            (&missing, &result, &effects),
            (&snapshot, &unconfigured, &effects),
        ] {
            assert!(stored_configuration(snapshot, result, effects).is_none());
        }
    }

    const ORG: &str = "org";
    const COL: &str = "col";
    const HERE: &str = "11111111-1111-4111-8111-111111111111";

    fn scope() -> Scope {
        Scope {
            organization_id: ORG.into(),
            organization_name: "Orbit".into(),
            collection_id: COL.into(),
            collection_name: "Databases".into(),
        }
    }

    fn payload(source: &str, password: &str) -> Value {
        json!({"type":2,"organizationId":ORG,"collectionIds":[COL],"folderId":null,"name":source,"notes":"n",
            "secureNote":{"type":0},"favorite":false,"reprompt":0,"fields":[
                {"name":"orbit.installation","value":HERE,"type":0},
                {"name":"orbit.source","value":source,"type":0},
                {"name":"password","value":password,"type":1}]})
    }

    fn item(
        id: &str,
        source: &str,
        password: &str,
        collections: Value,
        installation: &str,
    ) -> Value {
        let mut item = payload(source, password);
        item["id"] = json!(id);
        item["revisionDate"] = json!("2026-12-06T00:00:00.000Z");
        item["collectionIds"] = collections;
        item["fields"][0]["value"] = json!(installation);
        item
    }

    fn input<'a>(
        ledger: &'a [Value],
        wanted: &[(&str, &'a str)],
        present: &[&str],
    ) -> SyncInput<'a> {
        SyncInput {
            ledger: ledger
                .iter()
                .map(|row| (row["source"].as_str().unwrap().to_owned(), row))
                .collect(),
            wanted: wanted
                .iter()
                .map(|(source, _)| {
                    (
                        (*source).to_owned(),
                        Wanted {
                            payload: payload(source, "new"),
                        },
                    )
                })
                .collect(),
            present: present.iter().map(|source| (*source).to_owned()).collect(),
            installation: HERE,
        }
    }

    const A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    #[test]
    fn a_wanted_source_is_kept_edited_or_recreated_from_its_recorded_item() {
        let ledger = [
            json!({"source":"database-connection:1","cipher_id":A,"revision_date":"r","fingerprint":"f"}),
        ];
        let input = input(
            &ledger,
            &[("database-connection:1", "f2")],
            &["database-connection:1"],
        );
        let plan = |live: Vec<Value>, trash: Vec<Value>| {
            input.plan(
                "database-connection:1",
                &scope(),
                &Inventory { live, trash },
            )
        };
        let current = item(A, "database-connection:1", "new", json!([COL]), HERE);
        assert!(matches!(plan(vec![current.clone()], vec![]), Step::Keep));
        let stale = item(A, "database-connection:1", "old", json!([COL]), HERE);
        assert!(matches!(plan(vec![stale.clone()], vec![]), Step::Edit(id) if id == A));
        // A person trashed it: it stays in the trash and a new item replaces it.
        assert!(matches!(plan(vec![], vec![stale.clone()]), Step::Create));
        assert!(matches!(plan(vec![], vec![]), Step::Create));
        let shared = item(
            A,
            "database-connection:1",
            "old",
            json!([COL, "other"]),
            HERE,
        );
        assert!(matches!(
            plan(vec![shared], vec![]),
            Step::Skip("vault.item_shared")
        ));
    }

    #[test]
    fn adoption_takes_only_this_installations_one_item_in_orbits_collection() {
        let input = input(&[], &[("database-user:2", "f")], &["database-user:2"]);
        let plan = |live: Vec<Value>| {
            input.plan(
                "database-user:2",
                &scope(),
                &Inventory {
                    live,
                    trash: vec![],
                },
            )
        };
        let elsewhere = item(B, "database-user:2", "new", json!(["other"]), HERE);
        let foreign = item(
            B,
            "database-user:2",
            "new",
            json!([COL]),
            "22222222-2222-4222-8222-222222222222",
        );
        assert!(matches!(
            plan(vec![elsewhere.clone(), foreign]),
            Step::Create
        ));
        let ours = item(A, "database-user:2", "new", json!([COL]), HERE);
        assert!(matches!(plan(vec![elsewhere, ours.clone()]), Step::Adopt(id) if id == A));
        let stale = item(A, "database-user:2", "old", json!([COL]), HERE);
        assert!(matches!(plan(vec![stale]), Step::Edit(id) if id == A));
        let copy = item(B, "database-user:2", "new", json!([COL]), HERE);
        assert!(matches!(
            plan(vec![ours, copy]),
            Step::Skip("vault.effect_ambiguous")
        ));
    }

    #[test]
    fn an_unwanted_item_is_trashed_only_when_its_source_is_gone() {
        let ledger = [
            json!({"source":"database-connection:3","cipher_id":A,"revision_date":"r","fingerprint":"f"}),
        ];
        let recorded = item(A, "database-connection:3", "old", json!([COL]), HERE);
        let gone = input(&ledger, &[], &[]);
        let incomplete = input(&ledger, &[], &["database-connection:3"]);
        let inventory = Inventory {
            live: vec![recorded.clone()],
            trash: vec![],
        };
        assert!(matches!(
            incomplete.plan("database-connection:3", &scope(), &inventory),
            Step::Keep
        ));
        assert!(
            matches!(gone.plan("database-connection:3", &scope(), &inventory), Step::Trash(id, _) if id == A)
        );
        let trashed = Inventory {
            live: vec![],
            trash: vec![recorded],
        };
        assert!(matches!(
            gone.plan("database-connection:3", &scope(), &trashed),
            Step::Drop
        ));
    }

    #[test]
    fn a_lost_create_reply_is_settled_from_the_inventory_without_a_second_create() {
        let source = "database-connection:4";
        let old_copy = item(B, source, "new", json!([COL]), HERE);
        let claim = json!({"action":"create","phase":"issued","cipher":null,"preexisting":[B]});
        let before = Inventory {
            live: vec![old_copy.clone()],
            trash: vec![],
        };
        let settled = resolve(&claim, source, HERE, COL, &before);
        assert_eq!(
            (settled["phase"].as_str(), settled["code"].as_str()),
            (Some("not_applied"), Some("vault.sync_failed"))
        );
        let made = item(A, source, "new", json!([COL]), HERE);
        let after = Inventory {
            live: vec![old_copy, made],
            trash: vec![],
        };
        let settled = resolve(&claim, source, HERE, COL, &after);
        assert_eq!(
            (settled["phase"].as_str(), settled["cipher"].as_str()),
            (Some("confirmed"), Some(A))
        );
        let edit = json!({"action":"edit","phase":"issued","cipher":A,"revision":"2026-12-06T00:00:00.000Z"});
        assert_eq!(
            resolve(&edit, source, HERE, COL, &after)["phase"],
            "not_applied"
        );
        let trash = json!({"action":"trash","phase":"issued","cipher":A,"revision":"2026-12-06T00:00:00.000Z"});
        let trashed = Inventory {
            live: vec![],
            trash: vec![item(A, source, "new", json!([COL]), HERE)],
        };
        assert_eq!(
            resolve(&trash, source, HERE, COL, &trashed)["phase"],
            "confirmed"
        );
    }

    #[test]
    fn only_an_item_in_orbits_collection_and_another_blocks_teardown() {
        let source = "database-connection:6";
        let at = |collections: Value| item(A, source, "p", collections, HERE);
        assert!(shared_elsewhere(&at(json!([COL, "other"])), COL));
        assert!(!shared_elsewhere(&at(json!([COL])), COL));
        // Moved to another collection entirely: listed and left alone, not a refusal of the whole teardown.
        assert!(!shared_elsewhere(&at(json!(["other"])), COL));
        assert!(!shared_elsewhere(&at(json!([])), COL));
    }

    /// A teardown purge whose reply was lost: gone from the live list and the trash is confirmed; still there at the claimed
    /// revision, live or trashed, was not applied; there at another revision is ambiguous. A trashed item is not a purge.
    #[test]
    fn a_lost_purge_reply_is_confirmed_only_when_the_item_is_gone_from_the_trash_too() {
        let source = "database-connection:5";
        let claimed = "2026-12-06T00:00:00.000Z";
        let purge = json!({"action":"purge","phase":"issued","cipher":A,"revision":claimed});
        let settle = |live: Vec<Value>, trash: Vec<Value>| {
            let settled = resolve(&purge, source, HERE, COL, &Inventory { live, trash });
            (
                settled["phase"].as_str().map(str::to_owned),
                settled["code"].as_str().map(str::to_owned),
            )
        };
        let at = |revision: &str| {
            let mut item = item(A, source, "new", json!([COL]), HERE);
            item["revisionDate"] = json!(revision);
            item
        };
        assert_eq!(settle(vec![], vec![]), (Some("confirmed".into()), None));
        assert_eq!(
            settle(vec![at(claimed)], vec![]),
            (
                Some("not_applied".into()),
                Some("vault.teardown_failed".into())
            )
        );
        assert_eq!(
            settle(vec![], vec![at(claimed)]),
            (
                Some("not_applied".into()),
                Some("vault.teardown_failed".into())
            )
        );
        assert_eq!(
            settle(vec![], vec![at("2026-12-06T00:00:01.000Z")]),
            (
                Some("not_applied".into()),
                Some("vault.effect_ambiguous".into())
            )
        );
        assert_eq!(
            settle(vec![at("2026-12-06T00:00:01.000Z")], vec![]),
            (
                Some("not_applied".into()),
                Some("vault.effect_ambiguous".into())
            )
        );
    }

    #[test]
    fn a_run_that_ends_before_its_final_read_keeps_every_confirmed_revision() {
        let effect = |action: &str, cipher: &str, revision: Option<&str>, written: Option<&str>| json!({"action": action, "phase": "confirmed", "cipher": cipher, "revision": revision, "written_revision": written});
        let run = Run {
            id: 9,
            kind: "vault.sync".into(),
            lock: "vault:1".into(),
            input: json!({}),
            state: json!({"engine": {"vault_effects": {
                "database-connection:1": effect("edit", A, Some("r1"), Some("r2")),
                "database-connection:2": effect("trash", B, Some("r1"), None),
                "database-connection:3": effect("create", "cccccccc-cccc-4ccc-8ccc-cccccccccccc", None, Some("r3")),
                "database-connection:4": effect("adopt", "dddddddd-dddd-4ddd-8ddd-dddddddddddd", None, Some("r4")),
            }}}),
            configuration: json!({
                "ledger": [
                    {"source": "database-connection:1", "cipher_id": A, "revision_date": "r1", "fingerprint": "old"},
                    {"source": "database-connection:2", "cipher_id": B, "revision_date": "r1", "fingerprint": "old"},
                ],
                "wanted": [
                    {"source": "database-connection:1", "fingerprint": "f1"},
                    {"source": "database-connection:3", "fingerprint": "f3"},
                    {"source": "database-connection:4", "fingerprint": "f4"},
                ],
            }),
            ledger_end: None,
            skipped: json!([]),
        };
        let rows = merged_ledger(&run, &BTreeMap::new());
        let by_source: BTreeMap<&str, &Value> = rows
            .iter()
            .map(|row| (row["source"].as_str().unwrap(), row))
            .collect();
        assert_eq!(by_source.len(), 3);
        assert!(!by_source.contains_key("database-connection:2"));
        assert_eq!(by_source["database-connection:1"]["revision_date"], "r2");
        assert_eq!(by_source["database-connection:1"]["fingerprint"], "f1");
        assert_eq!(by_source["database-connection:3"]["revision_date"], "r3");
        assert_eq!(by_source["database-connection:4"]["revision_date"], "r4");
        assert!(rows.iter().all(|row| row["revision_date"].is_string()));
    }

    #[test]
    fn the_mass_delete_guard_needs_more_than_five_and_more_than_half() {
        assert!(!mass_delete(5, 6));
        assert!(!mass_delete(6, 12));
        assert!(mass_delete(6, 11));
        assert!(mass_delete(47, 47));
    }

    #[test]
    fn the_last_error_says_how_to_apply_held_removals() {
        let skipped = [
            json!({"source": "database-connection:1", "error_code": "vault.mass_delete_held"}),
            json!({"source": "database-connection:2", "error_code": "vault.item_shared"}),
        ];
        assert_eq!(
            skipped_message(7, &skipped),
            "Operation 7 held 1 removal(s) as a mass delete: database-connection:1. Run vault:sync --confirm-deletes, or send \
             confirm_deletes: true, to apply them. Operation 7 skipped 1 item(s) Orbit does not own alone: database-connection:2."
        );
        assert_eq!(
            skipped_message(7, &skipped[1..]),
            "Operation 7 skipped 1 item(s) Orbit does not own alone: database-connection:2."
        );
    }

    #[test]
    fn a_held_mass_delete_skips_only_the_removals_and_keeps_syncing_the_rest() {
        let plan = || {
            vec![
                (
                    "a".to_owned(),
                    Step::Trash("id-a".to_owned(), "r".to_owned()),
                ),
                ("b".to_owned(), Step::Drop),
                ("c".to_owned(), Step::Create),
                ("d".to_owned(), Step::Edit("id-d".to_owned())),
            ]
        };
        let held = hold_removals(plan(), true, &BTreeSet::new());
        assert!(matches!(held[0].1, Step::Skip("vault.mass_delete_held")));
        assert!(matches!(held[1].1, Step::Skip("vault.mass_delete_held")));
        assert!(matches!(held[2].1, Step::Create));
        assert!(matches!(held[3].1, Step::Edit(_)));
        let small = hold_removals(plan(), false, &BTreeSet::new());
        assert!(matches!(small[0].1, Step::Trash(..)));
        assert!(matches!(small[1].1, Step::Drop));
        // A confirmation of the listed set applies only those; a removal added since is held again.
        let seen = BTreeSet::from(["a".to_owned()]);
        let confirmed = hold_removals(plan(), true, &seen);
        assert!(matches!(confirmed[0].1, Step::Trash(..)));
        assert!(matches!(
            confirmed[1].1,
            Step::Skip("vault.mass_delete_held")
        ));
    }

    #[tokio::test]
    async fn early_delivery_timeout_leaves_the_attempt_running() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let (release, wait) = tokio::sync::oneshot::channel();
            let (complete, completed) = tokio::sync::oneshot::channel();
            let pending = deliver(async move {
                wait.await.unwrap();
                complete.send(()).unwrap();
                Ok(())
            })
            .await;
            assert!(pending.is_err());
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), completed)
                .await
                .unwrap()
                .unwrap();
        })
        .await;
    }
}

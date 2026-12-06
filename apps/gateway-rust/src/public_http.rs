//! Public request input and command audit shared by HTTP operation handlers.
use std::error::Error as StdError;
use std::io::Write as _;
use std::net::SocketAddr;
use std::time::Instant;

use laravel::axum::body::Bytes;
use laravel::axum::http::{HeaderMap, Method, StatusCode, Uri};
use laravel::db::sqlx;
use serde_json::{Map, Value, json};

use crate::activity_http::{Answer, error, gateway_db};

/// The managed Unix listener uses stderr for its journal. The syslog priority prefix makes this an
/// error in systemd. The chain uses typed diagnostics because free-form error messages can include
/// SQL, bound values, or upstream response bodies.
pub(crate) fn report_failure(
    request_id: &str,
    route: &str,
    status: StatusCode,
    code: Option<&str>,
    error: Option<&laravel::Error>,
) {
    let record = json!({
        "message": "Gateway front door request failed",
        "level": "error",
        "runtime": "rust",
        "request_id": request_id,
        "route": route,
        "status": status.as_u16(),
        "code": code,
        "error_type": error.map(laravel::Error::type_name),
        "origin": error.and_then(laravel::Error::location).map(ToString::to_string),
        "error_chain": error.map(|error| error.chain().map(diagnostic_cause).collect::<Vec<_>>()),
    });
    let _ = writeln!(std::io::stderr().lock(), "<3>{record}");
}

pub(crate) fn diagnostic_cause(cause: &(dyn StdError + 'static)) -> Value {
    if let Some(error) = cause.downcast_ref::<sqlx::Error>() {
        if let Some(database) = error.as_database_error() {
            let reason = ["no such table", "no such column", "database is locked"]
                .into_iter()
                .find(|prefix| database.message().starts_with(prefix));
            return json!({
                "type": "database",
                "code": database.code().and_then(|code| code.parse::<u32>().ok()),
                "kind": format!("{:?}", database.kind()),
                "reason": reason,
            });
        }
        let reason = match error {
            sqlx::Error::PoolTimedOut => "connection pool timed out",
            sqlx::Error::PoolClosed => "connection pool closed",
            sqlx::Error::ColumnDecode { .. } => "column decode failed",
            sqlx::Error::ColumnNotFound(_) => "column not found",
            sqlx::Error::RowNotFound => "row not found",
            _ => "SQLx error",
        };
        return json!({"type": "database", "reason": reason});
    }
    if let Some(error) = cause.downcast_ref::<std::io::Error>() {
        return json!({"type": "io", "kind": format!("{:?}", error.kind()), "os_code": error.raw_os_error()});
    }
    if let Some(error) = cause.downcast_ref::<tokio::task::JoinError>() {
        return json!({"type": "task", "panicked": error.is_panic(), "cancelled": error.is_cancelled()});
    }
    json!({"type": "redacted"})
}

pub struct PublicInput {
    pub bytes: Bytes,
    pub fields: Value,
}

impl PublicInput {
    pub fn from_http(headers: &HeaderMap, uri: &Uri, bytes: Bytes) -> Result<Self, Answer> {
        let mut fields = parse_body(headers, &bytes)?;
        if let Value::Object(query) =
            crate::read_audit::query_values(uri.query()).map_err(|reason| {
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    json!({"query":[reason]}),
                )
            })?
        {
            for (name, value) in query {
                fields.entry(name).or_insert(value);
            }
        }
        let mut fields = Value::Object(fields);
        clean(&mut fields);
        Ok(Self { bytes, fields })
    }
}

/// Parse the formats the public Gateway can forward losslessly. PHP may consume
/// multipart bytes before forwarding, so even an empty multipart body is refused.
pub(crate) fn parse_body(headers: &HeaderMap, bytes: &[u8]) -> Result<Map<String, Value>, Answer> {
    let invalid = |message: &str| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": [message]}),
        )
    };
    let mut types = headers.get_all("content-type").iter();
    let media = types
        .next()
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| invalid("The request content type is invalid."))?
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if types.next().is_some() || media.starts_with("multipart/") {
        return Err(invalid("The request content type is unsupported."));
    }
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    let body = if media.contains("/json") || media.contains("+json") {
        decode_unique_json(bytes).map_err(invalid)?
    } else if media == "application/x-www-form-urlencoded" {
        let form = std::str::from_utf8(bytes).map_err(|_| invalid("The form body is invalid."))?;
        crate::read_audit::query_values(Some(form)).map_err(|reason| invalid(&reason))?
    } else {
        return Err(invalid("The request content type is unsupported."));
    };
    match body {
        Value::Object(fields) => Ok(fields),
        Value::Array(values) if values.is_empty() => Ok(Map::new()),
        _ => Err(invalid("The request body must be a valid JSON object.")),
    }
}

fn clean(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(clean),
        Value::Object(values) => {
            for (name, value) in values {
                if !matches!(
                    name.as_str(),
                    "current_password" | "password" | "password_confirmation"
                ) {
                    clean(value);
                }
            }
        }
        Value::String(text) => {
            *text = text.trim().to_owned();
            if text.is_empty() {
                *value = Value::Null;
            }
        }
        _ => {}
    }
}

/// PHP fingerprints duplicate top-level keys as invalid JSON, including escaped copies of a key.
pub fn unique_json(content: &[u8]) -> Option<Value> {
    decode_unique_json(content).ok()
}

fn decode_unique_json(content: &[u8]) -> Result<Value, &'static str> {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde_json::Map;

    struct Fields;

    impl<'de> Visitor<'de> for Fields {
        type Value = Map<String, Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object with unique fields")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            while let Some((key, value)) = source.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate top-level key"));
                }
            }
            Ok(fields)
        }
    }

    let value: Value = serde_json::from_slice(content)
        .map_err(|_| "The request body must be a valid JSON object.")?;
    if value.is_object() {
        let mut decoder = serde_json::Deserializer::from_slice(content);
        decoder
            .deserialize_map(Fields)
            .map(Value::Object)
            .map_err(|_| "The request body contains duplicate top-level keys.")
    } else {
        Ok(value)
    }
}

/// Laravel TopLevelJsonObjectInspector, with the empty-list exception used by
/// the empty Schedule and Route request classes.
pub fn strict_body(
    bytes: &[u8],
    allowed: &[&str],
    accepts_empty_list: bool,
) -> Result<Map<String, Value>, Answer> {
    let is_trimmed = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b);
    let Some(start) = bytes.iter().position(|byte| !is_trimmed(byte)) else {
        return Ok(Map::new());
    };
    if accepts_empty_list
        && bytes[start..]
            .strip_prefix(b"[]")
            .is_some_and(|tail| tail.iter().all(is_trimmed))
    {
        return Ok(Map::new());
    }
    let invalid = |message| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": [message]}),
        )
    };
    let Value::Object(fields) = decode_unique_json(bytes).map_err(invalid)? else {
        return Err(invalid("The request body must be a valid JSON object."));
    };
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(
            "The request body contains unsupported top-level keys.",
        ));
    }
    Ok(fields)
}

pub fn select_idempotency_key<'a>(
    mut values: impl Iterator<Item = &'a str>,
) -> Result<Option<&'a str>, Answer> {
    let Some(key) = values.next() else {
        return Ok(None);
    };
    if values.next().is_none()
        && (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Ok(Some(key));
    }
    Err(error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({"Idempotency-Key": ["The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -."]}),
    ))
}

pub fn idempotency_key(headers: &HeaderMap) -> Result<Option<&str>, Answer> {
    select_idempotency_key(
        headers
            .get_all("idempotency-key")
            .iter()
            .map(|value| value.to_str().unwrap_or_default()),
    )
}

pub fn operation_fingerprint(caller: Option<(i64, &str)>, target: &str, bytes: &[u8]) -> String {
    fingerprint(caller, target, bytes, false)
}

pub fn operation_fingerprint_preserving_fractions(
    caller: Option<(i64, &str)>,
    target: &str,
    bytes: &[u8],
) -> String {
    fingerprint(caller, target, bytes, true)
}

fn fingerprint(
    caller: Option<(i64, &str)>,
    target: &str,
    bytes: &[u8],
    preserve_fractions: bool,
) -> String {
    use sha2::Digest as _;
    let caller = caller.map_or_else(String::new, |(id, command)| {
        format!(
            r#""caller_node_id":{id},"command":{},"#,
            crate::php_json::encode(&json!(command))
        )
    });
    let identity = format!(
        r#"{{{caller}"target":{},"input":{}}}"#,
        target,
        crate::php_json::encode(&json!(fingerprint_input(bytes, preserve_fractions))),
    );
    hex::encode(sha2::Sha256::digest(identity))
}

pub async fn operation_replay(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: &str,
) -> laravel::Result<Result<Option<i64>, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct Keyed {
        id: i64,
        fingerprint: Option<String>,
    }
    let row = tx.query(
        "select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
         union all select operation_id as id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1",
    ).bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Keyed>().await?;
    Ok(match row {
        None => Ok(None),
        Some(row) if row.fingerprint.as_deref() == Some(fingerprint) => Ok(Some(row.id)),
        Some(_) => Err(error(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
            json!({}),
        )),
    })
}

fn fingerprint_input(content: &[u8], preserve_fractions: bool) -> String {
    use sha2::Digest as _;
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), canonical(&map[k])))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
            other => other.clone(),
        }
    }
    match crate::public_http::unique_json(content) {
        Some(value) if preserve_fractions => {
            crate::php_json::encode_preserving_fractions(&canonical(&value))
        }
        Some(value) => crate::php_json::encode(&canonical(&value)),
        None => format!(
            "invalid-json:{}",
            hex::encode(sha2::Sha256::digest(content))
        ),
    }
}

pub async fn replay_operation_answer(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: &str,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    match operation_replay(tx, kind, key, fingerprint).await? {
        Ok(Some(id)) => accepted_operation(tx, id, true, request_id).await.map(Some),
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

pub fn required_idempotency_key(headers: &HeaderMap) -> Result<&str, Answer> {
    idempotency_key(headers)?.ok_or_else(|| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"Idempotency-Key": ["Idempotency-Key is required."]}),
        )
    })
}

pub async fn accepted_operation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    replayed: bool,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = crate::firewall::operation_data(tx, id, replayed).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

/// Stage a committed native start for the Gateway worker. The existing outbox
/// dispatches Operation IDs, and the worker resolves the pinned workflow.
pub async fn stage_native_start(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
) -> laravel::Result<()> {
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    tx.query("insert into rust_firewall_starts (operation_id) values (?)")
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub fn payload_too_large() -> Answer {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!([]),
    )
}

pub fn validation_error(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field: [message]}),
    )
}

pub fn operation_identity(
    headers: &HeaderMap,
    bytes: &[u8],
    target: &Value,
) -> Result<Option<crate::credential_admission::Replay>, Answer> {
    Ok(
        idempotency_key(headers)?.map(|key| crate::credential_admission::Replay {
            key: key.to_owned(),
            fingerprint: operation_fingerprint(None, &crate::php_json::encode(target), bytes),
        }),
    )
}

pub async fn operation_receipt(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = crate::firewall::operation_data(tx, id, true).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":request_id}}),
        None,
    ))
}

pub async fn operation_replay_receipt(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    identity: &crate::credential_admission::Replay,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    match operation_replay(tx, kind, &identity.key, &identity.fingerprint).await? {
        Ok(Some(id)) => operation_receipt(tx, id, request_id).await.map(Some),
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

pub struct CommandAudit {
    id: i64,
    started: Instant,
    properties: Value,
}

fn audit_input(fields: &Value) -> Value {
    // Some PHP command policies redact the entire input to an empty list.
    match fields {
        Value::Array(values) if values.is_empty() => fields.clone(),
        _ => crate::sanitizer::sanitize_properties(fields.as_object().cloned().unwrap_or_default()),
    }
}

impl CommandAudit {
    pub async fn start(
        command: &str,
        request_id: &str,
        peer: SocketAddr,
        uri: &Uri,
        fields: &Value,
    ) -> laravel::Result<Self> {
        Self::start_for(command, request_id, peer, &Method::POST, uri, fields).await
    }

    pub async fn start_for(
        command: &str,
        request_id: &str,
        peer: SocketAddr,
        method: &Method,
        uri: &Uri,
        fields: &Value,
    ) -> laravel::Result<Self> {
        let started = Instant::now();
        let caller = crate::activity_http::active_peer(peer).await?.ok();
        let properties = json!({
            "method": method.as_str(),
            "path": uri.path().trim_matches('/'),
            "input": audit_input(fields)
        });
        let id = gateway_db()?
            .query("insert into activity_log (log_name, description, event, properties, request_id, command,
                caller_node_id, caller_ip, status, created_at, updated_at)
                values ('commands', ?, 'command', ?, ?, ?, ?, ?, 'running', datetime('now'), datetime('now')) returning id")
            .bind(command)
            .bind(crate::php_json::encode(&properties))
            .bind(request_id)
            .bind(command)
            .bind(caller.map(|node| node.id))
            .bind(peer.ip().to_string())
            .insert_returning_id()
            .await?
            .ok_or_else(|| std::io::Error::other("Activity insert returned no ID"))?;
        Ok(Self {
            id,
            started,
            properties,
        })
    }

    pub fn record_input(&mut self, fields: &Value) {
        self.properties["input"] = audit_input(fields);
    }

    pub async fn refuse_extraction(
        self,
        id: &str,
        rejection: laravel::axum::extract::rejection::BytesRejection,
    ) -> laravel::axum::response::Response {
        use laravel::axum::response::IntoResponse;
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return self.refuse_input(id, payload_too_large()).await;
        }
        let mut response = rejection.into_response();
        if let Err(error) = self
            .finish(None, response.status().as_u16(), &Value::Null)
            .await
        {
            tracing::error!(%error, "Activity completion failed");
        }
        if let Ok(value) = id.parse() {
            response.headers_mut().insert("x-orbit-request-id", value);
        }
        response
    }

    pub async fn refuse_input(
        self,
        id: &str,
        (status, body, _): Answer,
    ) -> laravel::axum::response::Response {
        if let Err(error) = self.finish(None, status.as_u16(), &body).await {
            tracing::error!(%error, "Activity completion failed");
        }
        crate::activity_http::respond(status, id, body)
    }

    pub async fn refuse_unparsed(
        command: &str,
        id: &str,
        peer: SocketAddr,
        method: &Method,
        uri: &Uri,
        answer: Answer,
    ) -> laravel::axum::response::Response {
        match Self::start_for(command, id, peer, method, uri, &json!({})).await {
            Ok(audit) => audit.refuse_input(id, answer).await,
            Err(error) => crate::activity_http::gateway_response(command, id, Err(error)),
        }
    }

    pub async fn finish(self, node: Option<i64>, status: u16, body: &Value) -> laravel::Result<()> {
        self.finish_subject(node.map(|id| ("App\\Models\\Node", id, node)), status, body)
            .await
    }

    pub async fn finish_subject(
        self,
        subject: Option<(&str, i64, Option<i64>)>,
        status: u16,
        body: &Value,
    ) -> laravel::Result<()> {
        let code = if status >= 400 {
            Some(
                body["error"]["code"]
                    .as_str()
                    .map_or_else(|| format!("http.{status}"), str::to_owned),
            )
        } else {
            None
        };
        gateway_db()?
            .query(
                "update activity_log set status = ?, duration_ms = ?, error_code = ?, properties = ?,
                subject_type = ?,
                subject_id = ?, target_node_id = ?, updated_at = datetime('now') where id = ? and status = 'running'",
            )
            .bind(if status >= 400 { "failed" } else { "succeeded" })
            .bind(i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX))
            .bind(code)
            .bind(crate::php_json::encode(&self.properties))
            .bind(subject.map(|(model, _, _)| model))
            .bind(subject.map(|(_, id, _)| id))
            .bind(subject.and_then(|(_, _, node)| node))
            .bind(self.id)
            .statement()
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_bound_fingerprint_matches_php_field_order() {
        use sha2::Digest as _;
        assert_eq!(
            super::operation_fingerprint(Some((7, "websocket:app:rotate")), r#"{"websocket_app":"demo"}"#, b"{}"),
            hex::encode(sha2::Sha256::digest(br#"{"caller_node_id":7,"command":"websocket:app:rotate","target":{"websocket_app":"demo"},"input":"{}"}"#)),
        );
    }

    #[test]
    fn public_body_accepts_laravel_json_types() {
        let mut headers = HeaderMap::new();
        for media in ["text/json; charset=utf-8", "application/problem+json"] {
            headers.insert("content-type", media.parse().unwrap());
            assert_eq!(parse_body(&headers, br#"{"port":22}"#).unwrap()["port"], 22);
        }
    }

    #[test]
    fn public_body_reports_php_json_errors() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        for (input, message) in [
            ("{", "The request body must be a valid JSON object."),
            ("42", "The request body must be a valid JSON object."),
            (
                r#"{"a":1,"\u0061":2}"#,
                "The request body contains duplicate top-level keys.",
            ),
            (
                r#"{"a":1,"a":2,"#,
                "The request body must be a valid JSON object.",
            ),
        ] {
            let (_, body, _) = parse_body(&headers, input.as_bytes()).unwrap_err();
            assert_eq!(body["error"]["details"]["body"][0], message);
        }
    }

    #[test]
    fn strict_body_distinguishes_invalid_shape_duplicate_and_unknown_keys() {
        for (input, message) in [
            (
                r#"{"unknown":"#,
                "The request body must be a valid JSON object.",
            ),
            (
                r#"{"unknown":1,"\u0075nknown":2}"#,
                "The request body contains duplicate top-level keys.",
            ),
            (
                r#"{"unknown":1}"#,
                "The request body contains unsupported top-level keys.",
            ),
        ] {
            let (status, body, _) = strict_body(input.as_bytes(), &["name"], false).unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["details"]["body"][0], message);
        }
        assert!(strict_body(b"\t[]\r\n", &[], true).unwrap().is_empty());
        assert!(strict_body(b"[]", &[], false).is_err());
        assert_eq!(
            strict_body(br#"{"name":"web"}"#, &["name"], false).unwrap()["name"],
            "web"
        );
    }
}

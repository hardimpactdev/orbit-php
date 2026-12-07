//! Orbit's GitHub App on the key-holding worker: its JWT from the Gateway settings, and repository-scoped read tokens.
//! Moved out of `credential_admission/project_merge.rs` so Project inspection mints the same way; tokens stay in memory.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use laravel::crypt::Encrypter;
use serde_json::{Value, json};

use crate::activity_http::gateway_db;

#[derive(laravel::db::FromRow)]
struct Setting {
    key: String,
    value: String,
    is_secret: bool,
}

/// The App's JWT, from the `github.app` and `github.app.private_key` Gateway settings; None when the App is not installed or its
/// key cannot be read.
pub(crate) async fn jwt_from_settings() -> laravel::Result<Option<String>> {
    let settings = gateway_db()?
        .query(
            "select key, value, is_secret from settings where scope_type = 'gateway' and scope_id = 0
            and key in ('github.app', 'github.app.private_key')",
        )
        .select_as::<Setting>()
        .await?;
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    let value = |key| -> Option<String> {
        let setting = settings.iter().find(|setting| setting.key == key)?;
        if setting.is_secret {
            encrypter.decrypt_string(&setting.value).ok()
        } else if key == "github.app" {
            Some(setting.value.clone())
        } else {
            None
        }
    };
    let app = value("github.app").and_then(|value| serde_json::from_str::<Value>(&value).ok());
    let Some(app_id) = app
        .as_ref()
        .and_then(|app| app["app_id"].as_i64())
        .filter(|id| *id > 0)
    else {
        return Ok(None);
    };
    Ok(value("github.app.private_key").and_then(|pem| app_jwt(app_id, &pem)))
}

/// An RS256 App JWT valid for nine minutes, backdated a minute for clock skew.
pub(crate) fn app_jwt(id: i64, pem: &str) -> Option<String> {
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let (begin, end, pkcs8) = if pem.starts_with("-----BEGIN RSA PRIVATE KEY-----") {
        (
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
            false,
        )
    } else {
        (
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
            true,
        )
    };
    let body = pem.trim().strip_prefix(begin)?.strip_suffix(end)?;
    let der = STANDARD
        .decode(
            body.chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect::<String>(),
        )
        .ok()?;
    let key = if pkcs8 {
        RsaKeyPair::from_pkcs8(&der)
    } else {
        RsaKeyPair::from_der(&der)
    }
    .ok()?;
    let now = crate::engine::now_ms() / 1000;
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD
            .encode(json!({"iat": now - 60, "exp": now + 540, "iss": id.to_string()}).to_string())
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .ok()?;
    Some(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// One authenticated GitHub REST call; None for any failure or a non-2xx answer.
pub(crate) async fn send(request: reqwest::RequestBuilder, token: &str) -> Option<Value> {
    request
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()
}

/// The token of a mint reply with one read permission and metadata.
pub(crate) fn read_token(reply: &Value, permission: &str) -> Option<String> {
    read_token_permissions(reply, &[permission])
}

/// The token of a mint reply, when it grants exactly the requested read permissions (and metadata) for at most an hour.
fn read_token_permissions(reply: &Value, permissions: &[&str]) -> Option<String> {
    let expires: jiff::Timestamp = reply["expires_at"].as_str()?.parse().ok()?;
    let lifetime = expires.as_second() - jiff::Timestamp::now().as_second();
    let grants = reply["permissions"].as_object()?;
    if !(1..=3600).contains(&lifetime)
        || permissions
            .iter()
            .any(|name| reply["permissions"][name] != "read")
        || grants.iter().any(|(name, level)| {
            (!permissions.contains(&name.as_str()) && name != "metadata") || level != "read"
        })
    {
        return None;
    }
    reply["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// A read token for one `owner/name` repository and the requested read permissions: the App's installation on it, then a scoped mint.
#[allow(
    dead_code,
    reason = "Project inspection mints with it (project.detect PR 3)"
)]
pub(crate) async fn repository_token(
    client: &reqwest::Client,
    api: &str,
    jwt: &str,
    repository: &str,
    permissions: &[&str],
) -> Option<String> {
    let installation = send(
        client.get(format!("{api}/repos/{repository}/installation")),
        jwt,
    )
    .await
    .and_then(|reply| reply["id"].as_i64().filter(|id| *id > 0))?;
    let (_, name) = repository.split_once('/')?;
    let grants: serde_json::Map<String, Value> = permissions
        .iter()
        .map(|name| ((*name).into(), json!("read")))
        .collect();
    let reply = send(
        client
            .post(format!(
                "{api}/app/installations/{installation}/access_tokens"
            ))
            .json(&json!({"repositories": [name], "permissions": grants})),
        jwt,
    )
    .await?;
    read_token_permissions(&reply, permissions)
}

//! Create and attest one container with an explicit process configuration.

mod database;
pub use database::{database_acl_restart, database_acl_volume};

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    thread,
    time::Duration,
};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api::NodeSystem,
    container::{invalid, system, target},
    image::reference_ok,
    DedicatedVolume, Failure,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    image: String,
    command: Vec<String>,
    working_directory: String,
    volume: DedicatedVolume,
    volume_target: String,
    ports: BTreeMap<u16, BTreeSet<SocketAddr>>,
    labels: BTreeMap<String, String>,
    health_command: Vec<String>,
    database: Option<database::Database>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Health {
    profile: Profile,
    id: String,
    started_at: String,
}

fn path(value: &str) -> bool {
    value.strip_prefix('/').is_some_and(|rest| {
        rest.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
    })
}

fn argv(args: &[String]) -> bool {
    !args.is_empty()
        && args.len() <= 32
        && args
            .iter()
            .all(|arg| !arg.is_empty() && arg.len() <= 1024 && !arg.chars().any(char::is_control))
}

impl Profile {
    fn check(&self) -> Result<(), Failure> {
        target(None, &self.name, 60)?;
        target(None, &self.volume.name, 60)?;
        if !reference_ok(&self.image)
            || !argv(&self.command)
            || !argv(&self.health_command)
            || !path(&self.working_directory)
            || !path(&self.volume_target)
            || self.ports.len() != 1
            || self.ports.iter().any(|(port, bindings)| {
                *port == 0
                    || bindings.is_empty()
                    || bindings.len() > 2
                    || bindings.iter().any(|binding| match binding {
                        SocketAddr::V4(address) => {
                            address.port() == 0 || !address.ip().is_private()
                        }
                        SocketAddr::V6(_) => true,
                    })
            })
            || self.labels.is_empty()
            || self.labels.len() > 32
            || self.labels.iter().any(|(key, value)| {
                key.is_empty()
                    || key.len() > 256
                    || value.len() > 256
                    || key.chars().chain(value.chars()).any(char::is_control)
            })
        {
            return Err(invalid("invalid configured container profile"));
        }
        Ok(())
    }

    fn body(&self) -> Value {
        let bindings: BTreeMap<_, Vec<_>> = self.ports.iter().map(|(port, endpoints)| (
            format!("{port}/tcp"),
            endpoints.iter().map(|endpoint| json!({"HostIp":endpoint.ip(),"HostPort":endpoint.port().to_string()})).collect(),
        )).collect();
        let exposed: BTreeMap<_, _> = bindings.keys().map(|port| (port, json!({}))).collect();
        let health: Vec<_> = std::iter::once("CMD")
            .chain(self.health_command.iter().map(String::as_str))
            .collect();
        json!({
            "Image":self.image,"Cmd":self.command,"WorkingDir":self.working_directory,"Labels":self.labels,
            "ExposedPorts":exposed,
            "Healthcheck":{"Test":health,"Interval":2_000_000_000_u64,"Timeout":5_000_000_000_u64,
                "Retries":3,"StartPeriod":300_000_000_000_u64},
            "HostConfig":{
                "Mounts":[{"Type":"volume","Source":self.volume.name,"Target":self.volume_target,"VolumeOptions":{"NoCopy":true}}],
                "PortBindings":bindings,"RestartPolicy":{"Name":"unless-stopped","MaximumRetryCount":0},
                "NetworkMode":"bridge",
            },
        })
    }

    fn verify(
        &self,
        found: &Value,
        id: &str,
        digest: &Value,
        volume_path: &std::path::Path,
    ) -> Result<(), Failure> {
        let want = self.body();
        let config = &found["Config"];
        let labels = self
            .labels
            .iter()
            .all(|(key, value)| config["Labels"][key] == *value);
        let host = &found["HostConfig"];
        let mounts_match = found["Mounts"].as_array().is_some_and(|mounts| matches!(mounts.as_slice(), [mount]
            if mount["Type"] == "volume" && mount["Driver"] == "local"
            && mount["Name"] == self.volume.name && mount["Source"].as_str().map(std::path::Path::new) == Some(volume_path) && mount["Destination"] == self.volume_target && mount["RW"] == true));
        if found["Id"] != id
            || found["Name"] != format!("/{}", self.name)
            || config["Image"] != self.image
            || found["Image"] != *digest
            || config["Cmd"] != want["Cmd"]
            || config["WorkingDir"] != self.working_directory
            || !labels
            || !mounts_match
            || !config["Healthcheck"].as_object().is_some_and(|health| {
                want["Healthcheck"].as_object().is_some_and(|expected| {
                    expected
                        .iter()
                        .all(|(key, value)| health.get(key) == Some(value))
                })
            })
            || host["PortBindings"] != want["HostConfig"]["PortBindings"]
            || host["RestartPolicy"] != want["HostConfig"]["RestartPolicy"]
            || host["NetworkMode"] != "bridge"
            || host["AutoRemove"] != false
            || host["Privileged"] != false
        {
            return Err(stale());
        }
        Ok(())
    }
}

fn stale() -> Failure {
    Failure::new(
        "docker.configured_run_unavailable",
        "the configured container run differs",
    )
}

fn inspect(docker: &NodeSystem, id: &str) -> Result<Value, Failure> {
    let found = docker.request("GET", &format!("/containers/{id}/json"))?;
    if found.status != 200 {
        return Err(stale());
    }
    Ok(found.body)
}

fn image_id(docker: &NodeSystem, profile: &Profile) -> Result<Value, Failure> {
    let reference = crate::api::encode(&profile.image);
    let found = docker.request("GET", &format!("/images/{reference}/json"))?;
    if found.status != 200 || !found.body["Id"].as_str().is_some_and(reference_digest) {
        return Err(stale());
    }
    Ok(found.body["Id"].clone())
}

fn reference_digest(id: &str) -> bool {
    id.strip_prefix("sha256:").is_some_and(valid_id)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Creates and starts a configured container at a vacant name. Returns its immutable run identity.
///
/// # Errors
///
/// The profile is invalid, the name is occupied, or Docker cannot attest the new run.
pub fn container_configured_create(input: &Value, environment: &[String]) -> Result<Value, Failure> {
    let mut input = input.clone();
    if let Some(fields) = input.as_object_mut() {
        fields.remove("sealed");
    }
    let profile: Profile = serde_json::from_value(input)
        .map_err(|_| invalid("invalid configured container profile"))?;
    profile.check()?;
    let docker = system(None, 30);
    if let Some(database) = &profile.database {
        return database::converge(&docker, &profile, database, environment);
    }
    if !environment.is_empty() {
        return Err(invalid("sealed environment requires a database profile"));
    }
    let digest = image_id(&docker, &profile)?;
    let volume_path = profile.volume.unmounted_path(&docker)?;
    let url = format!(
        "/containers/create?name={}",
        crate::api::encode(&profile.name)
    );
    let created = docker.request_json("POST", &url, profile.body().to_string().as_bytes())?;
    let id = created.body["Id"]
        .as_str()
        .filter(|id| created.status == 201 && valid_id(id))
        .ok_or_else(stale)?;
    let start = || {
        profile.verify(&inspect(&docker, id)?, id, &digest, &volume_path)?;
        if docker
            .request("POST", &format!("/containers/{id}/start"))?
            .status
            != 204
        {
            return Err(stale());
        }
        let found = inspect(&docker, id)?;
        profile.verify(&found, id, &digest, &volume_path)?;
        let started_at = found["State"]["StartedAt"]
            .as_str()
            .filter(|started| !started.is_empty())
            .ok_or_else(stale)?;
        docker.exact_running_pid(id, started_at)?;
        Ok(json!({"id":id,"started_at":started_at}))
    };
    let result = start();
    if result.is_err() {
        let _ = docker.request("DELETE", &format!("/containers/{id}?v=false&force=true"));
    }
    result
}

/// Waits for Docker health while continuously verifying the exact configured run.
///
/// # Errors
///
/// The profile or run differs, Docker rejects inspection, or health does not arrive within the budget.
pub fn container_configured_health(input: &Value) -> Result<Value, Failure> {
    let input: Health = serde_json::from_value(input.clone())
        .map_err(|_| invalid("invalid configured health input"))?;
    let profile = input.profile;
    profile.check()?;
    if !valid_id(&input.id) || input.started_at.is_empty() {
        return Err(invalid("invalid run identity"));
    }
    let docker = system(None, 60);
    let strict = if profile.database.is_none() {
        Some((image_id(&docker, &profile)?, profile.volume.local_path(&docker)?))
    } else {
        None
    };
    loop {
        let found = inspect(&docker, &input.id)?;
        if let Some((digest, volume_path)) = &strict {
            profile.verify(&found, &input.id, digest, volume_path)?;
        } else {
            database::verify_existing(&docker, &profile, &found, &input.id)?;
        }
        let state = &found["State"];
        if state["Status"] != "running" || state["StartedAt"] != input.started_at {
            return Err(stale());
        }
        if state["Health"]["Status"] == "healthy" {
            return Ok(json!({"id":input.id,"started_at":input.started_at,"healthy":true}));
        }
        let pause = Duration::from_secs(1);
        if docker.remaining().is_none_or(|left| left <= pause) {
            return Err(Failure::new(
                "docker.unhealthy",
                "the exact run did not become healthy",
            ));
        }
        thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Profile, Value};

    #[test]
    fn typed_profile_checks_private_bindings_and_rejects_mount_and_run_drift() {
        let wire = json!({
            "name":"database","image":format!("db/cache@sha256:{}", "a".repeat(64)),
            "command":["cache-server"],"working_directory":"/data",
            "volume":{"name":"cache-data","labels":{"owner":"one"}},
            "volume_target":"/data","ports":{"6379":["10.1.2.3:36379"]},
            "labels":{"process":"53"},"health_command":["cache-cli","PING"]
        });
        let profile: Profile = serde_json::from_value(wire.clone()).unwrap();
        profile.check().unwrap();
        let mut public = wire;
        public["ports"]["6379"] = json!(["0.0.0.0:36379"]);
        assert!(serde_json::from_value::<Profile>(public)
            .unwrap()
            .check()
            .is_err());

        let body = profile.body();
        let id = "b".repeat(64);
        let digest = json!(format!("sha256:{}", "c".repeat(64)));
        let mut found = json!({
            "Name":"/database","Id":id,"Image":digest,"Config":body,
            "HostConfig":body["HostConfig"],
            "Mounts":[{"Type":"volume","Driver":"local","Name":"cache-data",
                "Source":"/store/volumes/cache-data/_data","Destination":"/data","RW":true}]
        });
        found["HostConfig"]["AutoRemove"] = Value::Bool(false);
        found["HostConfig"]["Privileged"] = Value::Bool(false);
        let path = std::path::Path::new("/store/volumes/cache-data/_data");
        profile.verify(&found, &id, &digest, path).unwrap();
        assert!(profile
            .verify(&found, &"d".repeat(64), &digest, path)
            .is_err());
        found["Mounts"][0]["Source"] = json!("/other/path");
        assert!(profile.verify(&found, &id, &digest, path).is_err());
    }
}

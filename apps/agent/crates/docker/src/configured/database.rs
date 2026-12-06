//! Converge the exact run and local volume of a managed database Process.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use super::{inspect, stale, valid_id, Profile};
use crate::{
    api::encode,
    container::{invalid, system},
    volume::mounted,
    Failure, NodeSystem,
};

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Driver {
    Mysql,
    Pgsql,
    Redis,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Database {
    driver: Driver,
    owner_labels: [String; 3],
    volume_owner_label: String,
    scrub: Option<Run>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    id: String,
    started_at: String,
}

impl Database {
    fn password_variable(&self) -> Option<&'static str> {
        match self.driver {
            Driver::Mysql => Some("MYSQL_ROOT_PASSWORD"),
            Driver::Pgsql => Some("POSTGRES_PASSWORD"),
            Driver::Redis => None,
        }
    }

    fn startup_env<'a>(&self, volume: &Path, env: &'a [String]) -> Result<&'a [String], Failure> {
        let marker = match self.driver {
            Driver::Mysql => "mysql",
            Driver::Pgsql => "18/docker/PG_VERSION",
            Driver::Redis => return Ok(&[]),
        };
        match std::fs::symlink_metadata(volume.join(marker)) {
            Ok(meta)
                if (self.driver == Driver::Mysql && meta.is_dir())
                    || (self.driver == Driver::Pgsql && meta.is_file() && meta.len() > 0) =>
            {
                Ok(&[])
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self.scrub.is_none()
                    && self
                        .password_variable()
                        .is_some_and(|key| has_env(env, key)) =>
            {
                Ok(env)
            }
            _ => Err(stale()),
        }
    }

    fn has_startup_env(&self, found: &Value) -> Result<bool, Failure> {
        let env = found["Config"]["Env"].as_array().ok_or_else(stale)?;
        Ok(self.password_variable().is_some_and(|key| {
            env.iter().filter_map(Value::as_str).any(|line| {
                is_env(line, key)
                    || line
                        .split_once('=')
                        .is_some_and(|(name, _)| name.strip_suffix("_FILE") == Some(key))
                    || (self.driver == Driver::Pgsql && is_env(line, "POSTGRES_INITDB_ARGS"))
            })
        }))
    }
}

fn is_env(line: &str, key: &str) -> bool {
    line.split_once('=').is_some_and(|(name, _)| name == key)
}

fn has_env(env: &[String], key: &str) -> bool {
    env.iter().any(|entry| is_env(entry, key))
}

fn find(docker: &NodeSystem, name: &str) -> Result<Option<Value>, Failure> {
    let found = docker.request("GET", &format!("/containers/{}/json", encode(name)))?;
    match found.status {
        200 => Ok(Some(found.body)),
        404 => Ok(None),
        _ => Err(stale()),
    }
}

fn owned_id<'a>(profile: &Profile, found: &'a Value) -> Result<&'a str, Failure> {
    let id = found["Id"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or_else(stale)?;
    let labels = &found["Config"]["Labels"];
    let database = profile.database.as_ref().ok_or_else(stale)?;
    let owner = &database.owner_labels;
    if found["Name"] != format!("/{}", profile.name)
        || found["HostConfig"]["AutoRemove"] != false
        || found["HostConfig"]["Privileged"] != false
        || owner.iter().any(|key| {
            profile
                .labels
                .get(key)
                .is_none_or(|value| labels[key] != *value)
        })
        || (owner[0] == owner[1] || owner[0] == owner[2] || owner[1] == owner[2])
    {
        return Err(stale());
    }
    Ok(id)
}

fn verify_mount(profile: &Profile, found: &Value, path: &Path) -> Result<(), Failure> {
    let correctly_mounted = found["Mounts"].as_array().is_some_and(|mounts| {
        matches!(mounts.as_slice(), [mount] if
            mount["Type"] == "volume" && mount["Driver"] == "local"
            && mount["Name"] == profile.volume.name && mount["RW"] == true
            && mount["Source"].as_str().map(Path::new) == Some(path)
            && mount["Destination"] == profile.volume_target)
    });
    let matching_bindings = profile.ports.iter().all(|(port, bindings)| {
        found["HostConfig"]["PortBindings"][format!("{port}/tcp")]
            .as_array()
            .is_some_and(|observed| {
                observed.len() == bindings.len()
                    && bindings.iter().all(|binding| {
                        observed.iter().any(|item| {
                            item["HostIp"]
                                .as_str()
                                .and_then(|ip| ip.parse::<std::net::IpAddr>().ok())
                                == Some(binding.ip())
                                && item["HostPort"]
                                    .as_str()
                                    .and_then(|port| port.parse::<u16>().ok())
                                    == Some(binding.port())
                        })
                    })
            })
    });
    if !correctly_mounted || !matching_bindings {
        return Err(stale());
    }
    Ok(())
}

fn volume(
    docker: &NodeSystem,
    profile: &Profile,
    existing: Option<&Value>,
) -> Result<PathBuf, Failure> {
    let checked = if let Some(found) = existing {
        // A pre-migration Process can attest its own unlabelled volume. A labelled volume must still name this server.
        owned_id(profile, found)?;
        let path = profile.volume.attached_database_path(
            docker,
            &profile
                .database
                .as_ref()
                .ok_or_else(stale)?
                .volume_owner_label,
        )?;
        verify_mount(profile, found, &path)?;
        path
    } else {
        let name = &profile.volume.name;
        if docker.request("GET", &format!("/volumes/{name}"))?.status == 404 {
            let labels = serde_json::to_value(&profile.volume.labels).map_err(|_| stale())?;
            let body = json!({"Name":name,"Driver":"local","Labels":labels});
            if docker
                .request_json("POST", "/volumes/create", body.to_string().as_bytes())?
                .status
                != 201
            {
                return Err(stale());
            }
        }
        profile.volume.unmounted_path(docker)?
    };
    Ok(checked)
}

fn run(docker: &NodeSystem, id: &str, found: &Value) -> Result<Value, Failure> {
    let started_at = found["State"]["StartedAt"].as_str().ok_or_else(stale)?;
    docker.exact_running_pid(id, started_at)?;
    Ok(json!({"id":id,"started_at":started_at}))
}

fn start(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    let result = docker.request("POST", &format!("/containers/{id}/start"))?;
    matches!(result.status, 204 | 304)
        .then_some(())
        .ok_or_else(stale)
}

pub(super) fn converge(
    docker: &NodeSystem,
    profile: &Profile,
    database: &Database,
    env: &[String],
) -> Result<Value, Failure> {
    let existing = find(docker, &profile.name)?;
    let path = volume(docker, profile, existing.as_ref())?;
    if let Some(found) = existing {
        let id = owned_id(profile, &found)?;
        if let Some(expected) = &database.scrub {
            if id != expected.id || found["State"]["StartedAt"] != expected.started_at {
                return Err(stale());
            }
            if !database.has_startup_env(&found)? {
                return run(docker, id, &found);
            }
            // Validate everything needed for recreation before deleting the attested first run.
            database.startup_env(&path, env)?;
            super::image_id(docker, profile)?;
            docker.exact_running_pid(id, &expected.started_at)?;
            let removed =
                docker.request("DELETE", &format!("/containers/{id}?v=false&force=true"))?;
            if removed.status != 204 || mounted(docker, &profile.volume.name)? {
                return Err(stale());
            }
        } else {
            if matches!(
                found["State"]["Status"].as_str(),
                Some("created" | "exited")
            ) {
                start(docker, id)?;
            }
            return run(docker, id, &inspect(docker, id)?);
        }
    }
    if mounted(docker, &profile.volume.name)? {
        return Err(stale());
    }
    let mut body = profile.body();
    let env = database.startup_env(&path, env)?;
    if !env.is_empty() {
        body["Env"] = json!(env);
    }
    let digest = super::image_id(docker, profile)?;
    let url = format!("/containers/create?name={}", encode(&profile.name));
    let created = docker.request_json("POST", &url, body.to_string().as_bytes())?;
    let id = created.body["Id"]
        .as_str()
        .filter(|id| created.status == 201 && valid_id(id))
        .ok_or_else(stale)?;
    let result = (|| {
        profile.verify(&inspect(docker, id)?, id, &digest, &path)?;
        start(docker, id)?;
        let found = inspect(docker, id)?;
        profile.verify(&found, id, &digest, &path)?;
        if database.has_startup_env(&found)? == env.is_empty() {
            return Err(stale());
        }
        run(docker, id, &found)
    })();
    if result.is_err()
        && inspect(docker, id).is_ok_and(|found| {
            matches!(
                found["State"]["Status"].as_str(),
                Some("created" | "exited")
            )
        })
    {
        let _ = docker.request("DELETE", &format!("/containers/{id}?v=false&force=true"));
    }
    result
}

pub(super) fn verify_existing(
    docker: &NodeSystem,
    profile: &Profile,
    found: &Value,
    id: &str,
) -> Result<(), Failure> {
    if owned_id(profile, found)? != id {
        return Err(stale());
    }
    volume(docker, profile, Some(found))?;
    Ok(())
}

/// Resolve the local storage of a managed Valkey server. With a run, attest that exact run and mount.
/// Before startup, make the dedicated volume or attest the existing Process and leave its mounted file alone.
///
/// # Errors
///
/// The volume, labels or container do not identify the managed database.
pub fn database_acl_volume(
    input: &Value,
    expected: Option<(&str, &str)>,
) -> Result<Option<PathBuf>, Failure> {
    let profile: Profile = serde_json::from_value(input.clone()).map_err(|_| stale())?;
    profile.check()?;
    if profile
        .database
        .as_ref()
        .is_none_or(|db| db.driver != Driver::Redis)
        || profile.volume_target != "/data"
    {
        return Err(stale());
    }
    let docker = system(None, 10);
    let found = find(&docker, &profile.name)?;
    let path = volume(&docker, &profile, found.as_ref())?;
    if let Some((id, started_at)) = expected {
        let found = found.as_ref().ok_or_else(stale)?;
        if owned_id(&profile, found)? != id {
            return Err(stale());
        }
        docker.exact_running_pid(id, started_at)?;
    } else if found.as_ref().is_some_and(|found| {
        !matches!(
            found["State"]["Status"].as_str(),
            Some("created" | "exited")
        )
    }) {
        return Ok(None);
    }
    Ok(Some(path))
}

/// Restart the attested Valkey run only if its startup configuration reads the managed ACL.
///
/// # Errors
///
/// The run or its startup command changed, or Docker failed to restart it.
pub fn database_acl_restart(input: &Value, id: &str, started_at: &str) -> Result<Value, Failure> {
    let profile: Profile = serde_json::from_value(input.clone()).map_err(|_| stale())?;
    profile.check()?;
    let docker = system(None, 30);
    let found = inspect(&docker, id)?;
    verify_existing(&docker, &profile, &found, id)?;
    if !profile
        .database
        .as_ref()
        .is_some_and(|db| db.driver == Driver::Redis)
        || !found["Config"]["Cmd"].as_array().is_some_and(|command| {
            command
                .windows(2)
                .any(|pair| pair[0] == "--aclfile" && pair[1] == "/data/users.acl")
        })
    {
        return Err(invalid(
            "the exact Valkey run cannot reload its managed ACL at restart",
        ));
    }
    docker.exact_running_pid(id, started_at)?;
    if docker
        .request("POST", &format!("/containers/{id}/restart?t=10"))?
        .status
        != 204
    {
        return Err(stale());
    }
    run(&docker, id, &inspect(&docker, id)?)
}

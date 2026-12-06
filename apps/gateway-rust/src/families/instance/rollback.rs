//! Receipt plan for the retained AppProd release.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Next;
use super::stability::{self, Stability};
use crate::engine::{StepRow, fail};

const INVALID: &str = "deployment.selection_invalid";
/// The restore switched traffic back, but a restored unit did not stay up.
const RESTORE_UNSTABLE: &str = "deployment.restore_unstable";

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    if input["rollback_stopping"] == true && !done(steps, "resume-retained") {
        return Ok(Next::Fail("deployment.not_ready"));
    }
    plan(input, steps).or_else(|_| Ok(Next::Fail("deployment.selection_unconfirmed")))
}

fn plan(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let release = &input["production_release"];
    let id = release["instance_id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| fail(INVALID))?;
    let old = sha(&release["sha"])?;
    let live = sha(&release["expected_live"])?;
    let artifact = input["rollback"]["live_artifact"]
        .as_str()
        .filter(|value| sealed(value))
        .ok_or_else(|| fail(INVALID))?;
    if release["retained"] != true || old[..12] == live[..12] {
        return Ok(Next::Fail(INVALID));
    }
    let root = format!("/var/lib/orbit/production/{id}");
    let target = format!("instance-{id}");
    let current = format!("{target}-{}", &live[..12]);
    let retained = format!("{target}-{}", &old[..12]);

    let Some(selector) = output(steps, "live-selector")? else {
        return Ok(read(
            "live-selector",
            "file.read",
            json!({
                "path": format!("{root}/live"), "link_revision": true,
            }),
        ));
    };
    if selector["type"] != "symlink"
        || selector["link_sha256"] != hex::encode(Sha256::digest(current.as_bytes()))
    {
        return Ok(Next::Fail(INVALID));
    }
    let Some(inventory) = output(steps, "inventory")? else {
        return Ok(read_file(
            "inventory",
            format!("{root}/.release/inventory.json"),
        ));
    };
    if decode_json(&inventory)? != json!({"live": live, "old": old}) {
        return Ok(Next::Fail(INVALID));
    }
    let Some(upstream) = output(steps, "upstream")? else {
        return Ok(read_file("upstream", format!("{root}/upstream.caddy")));
    };
    let original_upstream = bytes(&upstream)?;
    let Some(upstream_address) = route_address(&original_upstream) else {
        return Ok(Next::Fail(INVALID));
    };
    let Some(previous) = output(steps, "live-identity")? else {
        return Ok(read_guest("live-identity", &current, true));
    };
    if !identity(&previous, &target, live, artifact)
        || previous["status"] != "Running"
        || bridge_ipv4(&previous) != Some(upstream_address)
    {
        return Ok(Next::Fail(INVALID));
    }
    let Some(metadata) = output(steps, "retained-record")? else {
        return Ok(read_file(
            "retained-record",
            format!("{root}/.release/{retained}.json"),
        ));
    };
    let record = decode_json(&metadata)?;
    let retained_artifact = record["artifact"]
        .as_str()
        .filter(|value| sealed(value))
        .ok_or_else(|| fail(INVALID))?;
    let Some(candidate) = output(steps, "retained-identity")? else {
        return Ok(read_guest("retained-identity", &retained, false));
    };
    if !identity(&candidate, &target, old, retained_artifact) || candidate["status"] != "Stopped" {
        return Ok(Next::Fail(INVALID));
    }

    let complete = prepared(steps, &input["rollback"]);
    let can_restore_policy = done(steps, "live-web-policy");
    if !complete || !can_restore_policy {
        let abort = input["rollback_stopping"] == true
            || steps
                .iter()
                .any(|step| step.status == "failed" && !probe_step(&step.name));
        if abort {
            return Ok(park_unpublished(steps, &retained));
        }
    }
    if !complete {
        match prepare(
            input,
            steps,
            &retained,
            old,
            &target,
            retained_artifact,
            &record,
        ) {
            Ok(Some(Next::Fail(_))) | Err(_) => return Ok(park_unpublished(steps, &retained)),
            Ok(Some(next)) => return Ok(next),
            Ok(None) => {}
        }
    }
    Cutover {
        input,
        steps,
        root: &root,
        target: &target,
        current: &current,
        retained: &retained,
        live,
        old,
        artifact,
        retained_artifact,
        retained_metadata: &metadata,
        before: &previous,
        upstream: &upstream,
        inventory: &inventory,
        selector: &selector,
    }
    .next()
}

struct Cutover<'a> {
    input: &'a Value,
    steps: &'a [StepRow],
    root: &'a str,
    target: &'a str,
    current: &'a str,
    retained: &'a str,
    live: &'a str,
    old: &'a str,
    artifact: &'a str,
    retained_artifact: &'a str,
    retained_metadata: &'a Value,
    before: &'a Value,
    upstream: &'a Value,
    inventory: &'a Value,
    selector: &'a Value,
}

impl Cutover<'_> {
    fn next(&self) -> laravel::Result<Next> {
        let steps = self.steps;
        let material = &self.input["rollback"];
        let prior_at = guest(self.current);
        let selected_at = guest(self.retained);
        let web = "orbit-frankenphp.service";
        let Some(import) = output(steps, "upstream-import")? else {
            return Ok(read(
                "upstream-import",
                "file.read",
                json!({
                    "path": format!("{}/selected/upstream.caddy",self.root), "link_revision":true,
                }),
            ));
        };
        if import["type"] != "symlink" || import["link_sha256"] != hash(b"../upstream.caddy") {
            return Ok(Next::Fail(INVALID));
        }
        let Some(listing) = output(steps, "live-unit-files")? else {
            return Ok(read(
                "live-unit-files",
                "file.read",
                json!({
                    "at":prior_at,"path":"/etc/systemd/system","guest_entries":{"pattern":"orbit-*.service"},
                }),
            ));
        };
        let prior_units: Vec<_> = names(&listing)?
            .into_iter()
            .filter(|name| worker_unit(name))
            .collect();
        let mut policy = Vec::new();
        for (index, name) in prior_units.iter().enumerate() {
            let key = format!("live-worker-policy-{index}");
            let Some(unit) = output(steps, &key)? else {
                return Ok(unit_read(&key, &prior_at, name));
            };
            let Some(state) = unit_policy(&unit) else {
                return Ok(Next::Fail(INVALID));
            };
            policy.push((*name, state));
        }
        let Some(previous_web) = output(steps, "live-web-policy")? else {
            return Ok(unit_read("live-web-policy", &prior_at, web));
        };
        let Some(web_policy) = unit_policy(&previous_web).filter(|(active, _)| *active) else {
            return Ok(Next::Fail(INVALID));
        };
        let autostart = self.before["config"]["boot.autostart"]
            .as_str()
            .filter(|value| matches!(*value, "true" | "false"))
            .ok_or_else(|| fail(INVALID))?;
        let candidate = output(steps, "retained-address")?.ok_or_else(|| fail(INVALID))?;
        let address = bridge_ipv4(&candidate).ok_or_else(|| fail(INVALID))?;
        let changed_upstream = format!("reverse_proxy {address}:8080\n");
        let routes = material["routes"].as_array().ok_or_else(|| fail(INVALID))?;
        let workers = units(material)?;

        if let Some(error) = self.failure() {
            if done(steps, "inventory-published") {
                return self.readback(true, Some(error));
            }
            return self.restore(
                &policy,
                web_policy,
                autostart,
                &changed_upstream,
                workers,
                error,
            );
        }

        if !done(steps, "publish-release") {
            return Ok(self.publish(
                "publish-release",
                self.retained,
                &changed_upstream,
                &self.upstream["sha256"],
                &self.selector["link_sha256"],
            ));
        }
        if !done(steps, "disable-previous-autostart") {
            return Ok(autostart_change(
                "disable-previous-autostart",
                self.current,
                "false",
            ));
        }
        for (index, (name, _)) in policy.iter().enumerate() {
            let action = format!("stop-live-worker-{index}");
            if !done(steps, &action) {
                return Ok(unit_change(&action, &prior_at, name, false, false));
            }
            let check = format!("live-worker-stopped-{index}");
            let Some(unit) = output(steps, &check)? else {
                return Ok(unit_read(&check, &prior_at, name));
            };
            if unit_policy(&unit) != Some((false, false)) {
                return self.restore(
                    &policy,
                    web_policy,
                    autostart,
                    &changed_upstream,
                    workers,
                    "deployment.step_failed",
                );
            }
        }
        for (index, worker) in workers.iter().enumerate() {
            if worker["desired"] == "running" {
                let key = format!("start-retained-worker-{index}");
                if !done(steps, &key) {
                    return Ok(unit_change(
                        &key,
                        &selected_at,
                        worker["name"].as_str().ok_or_else(|| fail(INVALID))?,
                        true,
                        true,
                    ));
                }
            }
        }
        if !done(steps, "enable-retained-web") {
            return Ok(unit_change(
                "enable-retained-web",
                &selected_at,
                web,
                true,
                true,
            ));
        }
        if !done(steps, "enable-retained-autostart") {
            return Ok(autostart_change(
                "enable-retained-autostart",
                self.retained,
                "true",
            ));
        }
        match self.check_public("retained", self.retained, routes) {
            Ok(Some(next)) => return Ok(next),
            Ok(None) => {}
            Err(_) => {
                return self.restore(
                    &policy,
                    web_policy,
                    autostart,
                    &changed_upstream,
                    workers,
                    "deployment.selection_unconfirmed",
                );
            }
        }
        let Some(retained_web) = output(steps, "public-retained-web")? else {
            return Ok(unit_read("public-retained-web", &selected_at, web));
        };
        if unit_policy(&retained_web) != Some((true, true)) {
            return self.restore(
                &policy,
                web_policy,
                autostart,
                &changed_upstream,
                workers,
                "deployment.not_ready",
            );
        }
        for (index, worker) in workers.iter().enumerate() {
            let key = format!("public-worker-{index}");
            let name = worker["name"].as_str().ok_or_else(|| fail(INVALID))?;
            let Some(unit) = output(steps, &key)? else {
                return Ok(unit_read(&key, &selected_at, name));
            };
            let expected = worker["desired"] == "running";
            if unit_policy(&unit) != Some((expected, expected)) {
                return self.restore(
                    &policy,
                    web_policy,
                    autostart,
                    &changed_upstream,
                    workers,
                    "deployment.not_ready",
                );
            }
        }
        match retained_stability(material, steps, &selected_at, web, workers)? {
            None | Some(Stability::Stable) => {}
            Some(Stability::Read(next)) => return Ok(next),
            Some(Stability::Restarted) => {
                return self.restore(
                    &policy,
                    web_policy,
                    autostart,
                    &changed_upstream,
                    workers,
                    "deployment.not_ready",
                );
            }
        }
        if !done(steps, "inventory-published") {
            let inventory = format!("{}\n", json!({"live":self.old,"old":self.live}));
            let metadata = decode_json(self.retained_metadata)?;
            let retained = format!(
                "{}\n",
                json!({
                    "artifact":self.retained_artifact,
                    "units":workers.iter().map(|worker|json!({"name":worker["name"],"desired":worker["desired"]})).collect::<Vec<_>>(),
                    "routes":routes,"health_path":material["health_path"],"php_version":metadata["php_version"],
                    "build_bytes":metadata["build_bytes"].as_u64().unwrap_or_default(),
                })
            );
            return Ok(change(
                "inventory-published",
                "config.apply",
                json!({
                    "lock":"/var/lib/orbit/production/.routing.lock",
                    "recovery_dir":"/var/lib/orbit/executor/recovery",
                    "files":[
                        {"path":format!("{}/.release/{}.json",self.root,self.retained),
                            "content":{"blob":{"content":retained}},"from_sha256":self.retained_metadata["sha256"],
                            "owner":{"user":"root","group":"root","mode":self.retained_metadata["mode"]}},
                        {"path":format!("{}/.release/inventory.json",self.root),
                            "content":{"blob":{"content":inventory}},"from_sha256":self.inventory["sha256"],
                            "owner":{"user":"root","group":"root","mode":self.inventory["mode"]}},
                    ],
                }),
            ));
        }
        if !done(steps, "stop-previous-web") {
            return Ok(unit_change(
                "stop-previous-web",
                &prior_at,
                web,
                false,
                false,
            ));
        }
        if let Some(next) = self.drain(&prior_at)? {
            return Ok(next);
        }
        if !done(steps, "park-previous-release") {
            return Ok(stop_guest("park-previous-release", self.current));
        }
        self.readback(true, None)
    }

    fn failure(&self) -> Option<&'static str> {
        if self.input["rollback_stopping"] == true {
            return Some("deployment.switch_failed");
        }
        self.steps
            .iter()
            .find(|step| {
                step.status == "failed"
                    && !step.name.starts_with("restore-")
                    && !step.name.starts_with("drain-")
                    && !probe_step(&step.name)
            })
            .map(|step| {
                if step.name.contains("probe") || step.name.starts_with("public-") {
                    "deployment.not_ready"
                } else {
                    "deployment.switch_failed"
                }
            })
    }

    fn publish(&self, key: &str, name: &str, contents: &str, from: &Value, link: &Value) -> Next {
        change(
            key,
            "config.apply",
            json!({
                "lock":"/var/lib/orbit/production/.routing.lock","recovery_dir":"/var/lib/orbit/executor/recovery",
                "files":[{"path":format!("{}/upstream.caddy",self.root),
                    "content":{"blob":{"content":contents}},"from_sha256":from,
                    "owner":{"user":"root","group":"root","mode":self.upstream["mode"]}}],
                "guarded_link":{"path":format!("{}/live",self.root),"target":name,
                    "from_link_sha256":link,"uid":self.selector["uid"],"gid":self.selector["gid"]},
                "validators":[{"kind":"caddy","config":"/etc/caddy/Caddyfile","user":"root"}],
                "units":[{"unit":"caddy.service","load":"reload"}],
            }),
        )
    }

    fn check_public(
        &self,
        phase: &str,
        name: &str,
        routes: &[Value],
    ) -> laravel::Result<Option<Next>> {
        let steps = self.steps;
        let key = format!("{phase}-public-selector");
        let Some(selector) = output(steps, &key)? else {
            return Ok(Some(read(
                &key,
                "file.read",
                json!({"path":format!("{}/live",self.root),"link_revision":true}),
            )));
        };
        if selector["type"] != "symlink" || selector["link_sha256"] != hash(name.as_bytes()) {
            return Err(fail(INVALID));
        }
        let health = self.input["rollback"]["health_path"]
            .as_str()
            .ok_or_else(|| fail(INVALID))?;
        probe_window(
            self.steps,
            &format!("{phase}-public-probe-"),
            routes,
            1,
            |domain| json!({"url":format!("https://{domain}{health}"),"status":200,"budget_ms":5000}),
        )
    }

    fn restore(
        &self,
        policy: &[(&str, (bool, bool))],
        web: (bool, bool),
        autostart: &str,
        candidate_upstream: &str,
        workers: &[Value],
        error: &'static str,
    ) -> laravel::Result<Next> {
        let steps = self.steps;
        if steps.iter().any(|step| {
            step.name.starts_with("restore-") && step.status == "failed" && !probe_step(&step.name)
        }) {
            return Ok(Next::Fail("deployment.selection_unconfirmed"));
        }
        if published(steps) {
            let previous_at = guest(self.current);
            let selected_at = guest(self.retained);
            for (index, worker) in workers.iter().enumerate() {
                let key = format!("restore-stop-retained-worker-{index}");
                if !done(steps, &key) {
                    return Ok(unit_change(
                        &key,
                        &selected_at,
                        worker["name"].as_str().ok_or_else(|| fail(INVALID))?,
                        false,
                        false,
                    ));
                }
            }
            if !done(steps, "restore-disable-retained-autostart") {
                return Ok(autostart_change(
                    "restore-disable-retained-autostart",
                    self.retained,
                    "false",
                ));
            }
            for (index, (name, (active, enabled))) in policy.iter().enumerate() {
                let key = format!("restore-live-worker-{index}");
                if !done(steps, &key) {
                    return Ok(unit_change(&key, &previous_at, name, *active, *enabled));
                }
            }
            if !done(steps, "restore-live-web") {
                return Ok(unit_change(
                    "restore-live-web",
                    &previous_at,
                    "orbit-frankenphp.service",
                    web.0,
                    web.1,
                ));
            }
            if !done(steps, "restore-live-autostart") {
                return Ok(autostart_change(
                    "restore-live-autostart",
                    self.current,
                    autostart,
                ));
            }
            if !done(steps, "restore-publication") {
                let original =
                    String::from_utf8(bytes(self.upstream)?).map_err(|_| fail(INVALID))?;
                return Ok(self.publish(
                    "restore-publication",
                    self.current,
                    &original,
                    &hash(candidate_upstream.as_bytes()),
                    &hash(self.retained.as_bytes()),
                ));
            }
            let routes = self.input["rollback"]["routes"]
                .as_array()
                .ok_or_else(|| fail(INVALID))?;
            if let Some(next) = self.check_public("restore", self.current, routes)? {
                return Ok(next);
            }
            // Traffic is back on the live release; its restored units must keep their restart counts.
            let checked =
                restore_stability(&self.input["rollback"], steps, &previous_at, policy, web)?;
            if let Some(next) = restore_verdict(checked, steps, self.retained) {
                return Ok(next);
            }
        }
        if !done(steps, "restore-park-retained") {
            return Ok(stop_guest("restore-park-retained", self.retained));
        }
        let mut next = self.readback(false, Some(error))?;
        if published(steps)
            && let Next::FailObserved { result, .. } = &mut next
        {
            result["restored"] = json!(true);
        }
        Ok(next)
    }

    fn drain(&self, at: &Value) -> laravel::Result<Option<Next>> {
        let started = self
            .steps
            .iter()
            .find(|step| step.name == "stop-previous-web")
            .and_then(|step| step.done_ms)
            .ok_or_else(|| fail(INVALID))?;
        let mut attempt = 0;
        loop {
            let state_key = format!("drain-state-{attempt}");
            if !self.steps.iter().any(|step| step.name == state_key) {
                if crate::engine::now_ms() >= started + 600_000 {
                    return Ok(None);
                }
                return Ok(Some(read_guest(&state_key, self.current, false)));
            }
            if output(self.steps, &state_key)?
                .is_some_and(|state| state["state"] == "absent" || state["status"] == "Stopped")
            {
                return Ok(None);
            }
            let key = format!("drain-send-queue-{attempt}");
            if let Some(step) = self.steps.iter().find(|step| step.name == key) {
                if output(self.steps, &key)?.is_some_and(|value| value["state"] == "drained") {
                    return Ok(None);
                }
                if step.done_ms.unwrap_or(started) >= started + 600_000 {
                    return Ok(None);
                }
                attempt += 1;
            } else if crate::engine::now_ms() >= started + 600_000 {
                return Ok(None);
            } else {
                let last = self
                    .steps
                    .iter()
                    .rev()
                    .find(|step| step.name.starts_with("drain-send-queue-"))
                    .and_then(|step| step.done_ms);
                let mut next = read(
                    &key,
                    "tcp.send_queue.read",
                    json!({"at":at,"port":8080,"budget_seconds":5}),
                );
                if let Next::Step { spec, .. } = &mut next {
                    spec["not_before_ms"] = json!(last.map_or(started, |last| last + 2000));
                }
                return Ok(Some(next));
            }
        }
    }

    fn readback(&self, promoted: bool, error: Option<&'static str>) -> laravel::Result<Next> {
        let steps = self.steps;
        if steps
            .iter()
            .any(|step| step.name.starts_with("final-") && step.status == "failed")
        {
            return Ok(Next::Fail("deployment.selection_unconfirmed"));
        }

        let (live, old, name, artifact) = if promoted {
            (self.old, self.live, self.retained, self.retained_artifact)
        } else {
            (self.live, self.old, self.current, self.artifact)
        };
        let Some(inventory) = output(steps, "final-inventory")? else {
            return Ok(read_file(
                "final-inventory",
                format!("{}/.release/inventory.json", self.root),
            ));
        };
        let Some(selector) = output(steps, "final-selector")? else {
            return Ok(read(
                "final-selector",
                "file.read",
                json!({"path":format!("{}/live",self.root),"link_revision":true}),
            ));
        };
        let Some(selected) = output(steps, "final-selected-guest")? else {
            return Ok(read_guest("final-selected-guest", name, true));
        };
        let Some(upstream) = output(steps, "final-upstream")? else {
            return Ok(read_file(
                "final-upstream",
                format!("{}/upstream.caddy", self.root),
            ));
        };
        let address = bridge_ipv4(&selected);
        if decode_json(&inventory)? != json!({"live":live,"old":old})
            || selector["type"] != "symlink"
            || selector["link_sha256"] != hash(name.as_bytes())
            || selected["status"] != "Running"
            || !identity(&selected, self.target, live, artifact)
            || address.is_none()
            || address != route_address(&bytes(&upstream)?)
        {
            return Ok(Next::Fail("deployment.selection_unconfirmed"));
        }
        let result =
            json!({"live":live,"old":old,"name":name,"artifact":artifact,"address":address});
        Ok(error.map_or_else(
            || Next::Finish(result.clone()),
            |code| Next::FailObserved {
                code,
                result: result.clone(),
            },
        ))
    }
}

fn hash(bytes: &[u8]) -> Value {
    json!(hex::encode(Sha256::digest(bytes)))
}

fn guest(name: &str) -> Value {
    json!({"instance":{"project":"orbit-releases","name":name}})
}

fn stop_guest(key: &str, name: &str) -> Next {
    change(
        key,
        "incus.instance.ensure",
        json!({
            "project":"orbit-releases","name":name,"state":"stopped","timeout_seconds":60,
        }),
    )
}

fn autostart_change(key: &str, name: &str, value: &str) -> Next {
    change(
        key,
        "incus.config.ensure",
        json!({
            "project":"orbit-releases","instance":name,"config":{"boot.autostart":value},"timeout_ms":5000,
        }),
    )
}

fn unit_policy(value: &Value) -> Option<(bool, bool)> {
    if value["load_state"] != "loaded" || !matches!(value["job"].as_str(), Some("" | "0")) {
        return None;
    }
    let running = match value["active_state"].as_str()? {
        "active" => true,
        "inactive" | "failed" => false,
        _ => return None,
    };
    let enabled = match value["unit_file_state"].as_str()? {
        "enabled" => true,
        "disabled" => false,
        _ => return None,
    };
    Some((running, enabled))
}

fn park_unpublished(steps: &[StepRow], retained: &str) -> Next {
    if done(steps, "resume-retained")
        && !steps
            .iter()
            .any(|step| step.name == "restore-park-retained")
    {
        return stop_guest("restore-park-retained", retained);
    }
    Next::Fail("deployment.not_ready")
}

fn probe_step(name: &str) -> bool {
    name.starts_with("retained-health-") || name.contains("-public-probe-")
}

struct ProbeProgress {
    attempts: usize,
    streak: usize,
    first: Option<i64>,
    last_failure: Option<i64>,
}

fn probe_progress(steps: &[StepRow], prefix: &str) -> ProbeProgress {
    let mut progress = ProbeProgress {
        attempts: 0,
        streak: 0,
        first: None,
        last_failure: None,
    };
    for step in steps.iter().filter(|step| step.name.starts_with(prefix)) {
        progress.first = progress.first.or(step.first_sent_ms);
        progress.attempts += 1;
        if step.status == "done" {
            progress.streak += 1;
        } else {
            progress.streak = 0;
            progress.last_failure = step.done_ms;
        }
    }
    progress
}

fn probe_window(
    steps: &[StepRow],
    prefix: &str,
    routes: &[Value],
    passes: usize,
    request: impl FnOnce(&str) -> Value,
) -> laravel::Result<Option<Next>> {
    if routes.is_empty() {
        return Err(fail(INVALID));
    }
    let progress = probe_progress(steps, prefix);
    if progress.streak >= routes.len() * passes {
        return Ok(None);
    }
    let now = crate::engine::now_ms();
    if progress.first.is_some_and(|first| now >= first + 60_000) {
        return Err(fail("deployment.not_ready"));
    }
    let host = domain(&routes[progress.streak % routes.len()])?;
    let key = format!("{prefix}{}", progress.attempts);
    let mut next = probe_status(&key, request(host));
    if let Next::Step { spec, .. } = &mut next {
        spec["not_before_ms"] = json!(progress.last_failure.map_or(now, |at| at + 1000));
    }
    Ok(Some(next))
}

fn prepared(steps: &[StepRow], material: &Value) -> bool {
    material["routes"].as_array().is_some_and(|routes| {
        !routes.is_empty() && probe_progress(steps, "retained-health-").streak >= 3 * routes.len()
    })
}

fn prepare(
    input: &Value,
    steps: &[StepRow],
    retained: &str,
    commit: &str,
    target: &str,
    artifact: &str,
    record: &Value,
) -> laravel::Result<Option<Next>> {
    let material = &input["rollback"];
    let at = json!({"instance":{"project":"orbit-releases","name":retained}});
    let account_at = json!({"instance":at["instance"], "user":"orbit"});
    let version = record["php_version"]
        .as_str()
        .filter(|version| {
            let Some((major, minor)) = version.split_once('.') else {
                return false;
            };
            major.len() == 1
                && (1..=2).contains(&minor.len())
                && major
                    .bytes()
                    .chain(minor.bytes())
                    .all(|byte| byte.is_ascii_digit())
        })
        .ok_or_else(|| fail(INVALID))?;
    let php = format!("/opt/orbit-runtime/current/php/{version}/bin/php");
    let applications = applications(material)?;
    let admitted = units(material)?;
    if !digest(&material["environment"]["sha256"]) {
        return Err(fail(INVALID));
    }

    if !done(steps, "resume-retained") {
        return Ok(Some(change(
            "resume-retained",
            "incus.instance.ensure",
            json!({
                "project":"orbit-releases","name":retained,"state":"running","timeout_seconds":60,
            }),
        )));
    }
    let Some(observed) = output(steps, "retained-running")? else {
        return Ok(Some(read_guest("retained-running", retained, false)));
    };
    if !identity(&observed, target, commit, artifact) || observed["status"] != "Running" {
        return Ok(Some(Next::Fail(INVALID)));
    }
    let Some(account) = output(steps, "retained-account")? else {
        return Ok(Some(read(
            "retained-account",
            "account.read",
            json!({"at":at,"user":"orbit"}),
        )));
    };
    if account["state"] != "present"
        || account["user"] != "orbit"
        || account["home"] != "/home/orbit"
        || !nonroot(&account["uid"])
        || !nonroot(&account["gid"])
    {
        return Ok(Some(Next::Fail(INVALID)));
    }

    for (index, app) in applications.iter().enumerate() {
        let path = format!("{app}/.env");
        if let Some(next) = write_guest_file(
            steps,
            &format!("environment-{index}"),
            &at,
            &path,
            &material["environment"],
            json!({"uid":account["uid"],"gid":account["gid"],"mode":"0600"}),
        )? {
            return Ok(Some(next));
        }
    }
    let cache = "refresh-configuration-cache";
    if !done(steps, cache) {
        let app = rooted_application(
            material["application_suffix"]
                .as_str()
                .ok_or_else(|| fail(INVALID))?,
        )?;
        return Ok(Some(change(
            cache,
            "laravel.config.cache",
            json!({
                "at":at,"application":app,"php":php,"user":"orbit","timeout_seconds":30,
            }),
        )));
    }

    if let Some(next) = prepare_units(steps, &at, admitted)? {
        return Ok(Some(next));
    }
    if !done(steps, "reload-retained-manager") {
        return Ok(Some(change(
            "reload-retained-manager",
            "systemd.manager.ensure",
            json!({
                "at":at,"reloaded":true,"force":true,"budget_ms":10000,
            }),
        )));
    }
    for (index, unit) in admitted.iter().enumerate() {
        let name = unit["name"].as_str().ok_or_else(|| fail(INVALID))?;
        let key = format!("retained-disabled-{index}");
        if !done(steps, &key) {
            return Ok(Some(unit_change(&key, &at, name, false, false)));
        }
    }

    let Some(head) = output(steps, "retained-head")? else {
        return Ok(Some(read(
            "retained-head",
            "git.worktree.read",
            json!({
                "at":account_at,"worktree":"/srv/workspace/current","counts_only":true,"budget_ms":5000,
            }),
        )));
    };
    if head["head"] != commit {
        return Ok(Some(Next::Fail(INVALID)));
    }
    let web = "orbit-frankenphp.service";
    if !done(steps, "start-retained-web") {
        return Ok(Some(change(
            "start-retained-web",
            "systemd.unit.ensure",
            json!({
                "at":at,"unit":web,"enabled":false,"preserve_enabled":true,"state":"running","strict":true,"budget_ms":15000,
            }),
        )));
    }
    let Some(unit) = output(steps, "retained-web")? else {
        return Ok(Some(unit_read("retained-web", &at, web)));
    };
    if unit["active_state"] != "active" {
        return Ok(Some(Next::Fail("deployment.not_ready")));
    }
    let Some(modules) = output(steps, "retained-php-extensions")? else {
        return Ok(Some(read(
            "retained-php-extensions",
            "php.extensions.read",
            json!({
                "at":at,"path":php,"trusted_root":"/opt/orbit-runtime/current","uid":account["uid"],"gid":account["gid"],
                "home":"/home/orbit","budget_seconds":5,
            }),
        )));
    };
    if modules["extensions"].as_array().is_none_or(|modules| {
        modules.iter().any(|name| {
            name.as_str()
                .is_none_or(|name| matches!(name, "pcov" | "php_data_bridge"))
        })
    }) {
        return Ok(Some(Next::Fail("deployment.not_ready")));
    }
    let Some(candidate) = output(steps, "retained-address")? else {
        return Ok(Some(read_guest("retained-address", retained, true)));
    };
    if !identity(&candidate, target, commit, artifact) {
        return Ok(Some(Next::Fail(INVALID)));
    }
    let address = bridge_ipv4(&candidate).ok_or_else(|| fail("deployment.not_ready"))?;
    let routes = material["routes"].as_array().ok_or_else(|| fail(INVALID))?;
    let health = material["health_path"]
        .as_str()
        .filter(|path| path.starts_with('/') && !path.chars().any(char::is_control))
        .ok_or_else(|| fail(INVALID))?;
    probe_window(steps, "retained-health-", routes, 3, |domain| {
        json!({
            "url":format!("http://{address}:8080{health}"),"status":200,"budget_ms":5000,
            "headers":[{"name":"Host","value":domain},{"name":"X-Forwarded-Proto","value":"https"}],
        })
    })
}

fn prepare_units(
    steps: &[StepRow],
    at: &Value,
    admitted: &[Value],
) -> laravel::Result<Option<Next>> {
    let Some(installed) = output(steps, "retained-unit-files")? else {
        return Ok(Some(read(
            "retained-unit-files",
            "file.read",
            json!({
                "at":at, "path":"/etc/systemd/system", "guest_entries":{"pattern":"orbit-*.service"},
            }),
        )));
    };
    let known = names(&installed)?;
    for (index, stale) in known
        .iter()
        .filter(|name| worker_unit(name))
        .filter(|name| {
            !admitted
                .iter()
                .any(|unit| unit["name"].as_str() == Some(**name))
        })
        .enumerate()
    {
        let stop = format!("stop-obsolete-{index}");
        if !done(steps, &stop) {
            return Ok(Some(unit_change(&stop, at, stale, false, false)));
        }
        let path = format!("/etc/systemd/system/{stale}");
        let witness = format!("read-obsolete-{index}");
        let Some(file) = output(steps, &witness)? else {
            return Ok(Some(read(
                &witness,
                "file.read",
                json!({"at":at,"path":path}),
            )));
        };
        let remove = format!("remove-obsolete-{index}");
        if file["state"] != "absent" && !done(steps, &remove) {
            return Ok(Some(change(
                &remove,
                "file.ensure",
                json!({
                    "at":at,"state":"absent","path":path,"from_revision":revision(&file)?,
                }),
            )));
        }
    }
    for (index, unit) in admitted.iter().enumerate() {
        let name = unit["name"].as_str().ok_or_else(|| fail(INVALID))?;
        let path = format!("/etc/systemd/system/{name}");
        let owner = |mode: &str| json!({"uid":0,"gid":0,"mode":mode});
        if let Some(file) = unit["environment_file"].as_object() {
            let path = file
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| fail(INVALID))?;
            let parent = path
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .ok_or_else(|| fail(INVALID))?;
            for (slot, folder) in ["/etc/orbit/processes", parent].into_iter().enumerate() {
                let key = format!("retained-unit-env-dir-{index}-{slot}");
                if !done(steps, &key) {
                    return Ok(Some(change(
                        &key,
                        "file.ensure",
                        json!({
                            "at":at,"state":"directory","path":folder,"owner":owner("0700"),
                        }),
                    )));
                }
            }
            if let Some(next) = write_guest_file(
                steps,
                &format!("retained-unit-env-{index}"),
                at,
                path,
                &unit["environment_file"]["content"],
                owner("0600"),
            )? {
                return Ok(Some(next));
            }
        }
        if let Some(next) = write_guest_file(
            steps,
            &format!("retained-unit-{index}"),
            at,
            &path,
            &unit["content"],
            owner("0644"),
        )? {
            return Ok(Some(next));
        }
    }
    Ok(None)
}

/// Whether the rollback sent its switch to the retained release, so a failure restores the live one.
fn published(steps: &[StepRow]) -> bool {
    steps
        .iter()
        .any(|step| step.name == "publish-release" && step.first_order_expires_ms.is_some())
}

/// The live release's restored units whose recorded state is running must keep their restart counts. Rollbacks admitted
/// before the stability pair carry no `stability` marker and keep the restore's single route check.
fn restore_stability(
    material: &Value,
    steps: &[StepRow],
    at: &Value,
    policy: &[(&str, (bool, bool))],
    web: (bool, bool),
) -> laravel::Result<Option<Stability>> {
    if material["stability"] != true {
        return Ok(None);
    }
    let mut restored = Vec::new();
    if web.0 {
        restored.push("orbit-frankenphp.service".to_owned());
    }
    restored.extend(
        policy
            .iter()
            .filter(|(_, (active, _))| *active)
            .map(|(name, _)| (*name).to_owned()),
    );
    stability::pair(steps, "restore-live", at, &restored).map(Some)
}

/// What the restore does after its stability pair: the next read, or on a restart the parked retained release and then
/// `deployment.restore_unstable`. The retained guest is stopped either way, so a later rollback can select it again.
fn restore_verdict(checked: Option<Stability>, steps: &[StepRow], retained: &str) -> Option<Next> {
    match checked {
        None | Some(Stability::Stable) => None,
        Some(Stability::Read(next)) => Some(next),
        Some(Stability::Restarted) if !done(steps, "restore-park-retained") => {
            Some(stop_guest("restore-park-retained", retained))
        }
        Some(Stability::Restarted) => Some(Next::Fail(RESTORE_UNSTABLE)),
    }
}

/// The retained web and its running workers must keep their restart counts before the switch. Rollbacks admitted before the
/// stability pair carry no `stability` marker and keep their single reads.
fn retained_stability(
    material: &Value,
    steps: &[StepRow],
    at: &Value,
    web: &str,
    workers: &[Value],
) -> laravel::Result<Option<Stability>> {
    if material["stability"] != true || done(steps, "inventory-published") {
        return Ok(None);
    }
    let mut started = vec![web.to_owned()];
    for worker in workers
        .iter()
        .filter(|worker| worker["desired"] == "running")
    {
        started.push(
            worker["name"]
                .as_str()
                .ok_or_else(|| fail(INVALID))?
                .to_owned(),
        );
    }
    stability::pair(steps, "stable-retained", at, &started).map(Some)
}

fn unit_read(name: &str, at: &Value, unit: &str) -> Next {
    read(
        name,
        "systemd.unit.read",
        json!({"at":at,"unit":unit,"budget_ms":5000,"runtime":true}),
    )
}

fn unit_change(name: &str, at: &Value, unit: &str, running: bool, enabled: bool) -> Next {
    change(
        name,
        "systemd.unit.ensure",
        json!({
            "at":at,"unit":unit,"enabled":enabled,"state":if running { "running" } else { "stopped" },
            "strict":true,"budget_ms":10000,
        }),
    )
}

fn probe_status(name: &str, input: Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action":"http.probe","input":input,"check_only":true,"optional":true}),
    }
}

fn write_guest_file(
    steps: &[StepRow],
    key: &str,
    at: &Value,
    path: &str,
    blob: &Value,
    owner: Value,
) -> laravel::Result<Option<Next>> {
    if done(steps, key) {
        return Ok(None);
    }
    if !digest(&blob["sha256"]) {
        return Err(fail(INVALID));
    }
    let witness = format!("read-{key}");
    let Some(before) = output(steps, &witness)? else {
        return Ok(Some(read(
            &witness,
            "file.read",
            json!({"at":at,"path":path}),
        )));
    };
    let mut order =
        json!({"at":at,"state":"file","path":path,"content":{"blob":blob},"owner":owner});
    if before["state"] == "absent" {
        order["expect_absent"] = true.into();
    } else {
        order["from_revision"] = revision(&before)?;
    }
    Ok(Some(change(key, "file.ensure", order)))
}

fn revision(file: &Value) -> laravel::Result<Value> {
    if file["state"] != "present"
        || file["type"] != "file"
        || !digest(&file["sha256"])
        || !file["uid"].is_u64()
        || !file["gid"].is_u64()
        || !file["mode"].is_string()
    {
        return Err(fail(INVALID));
    }
    Ok(json!({"sha256":file["sha256"],"uid":file["uid"],"gid":file["gid"],"mode":file["mode"]}))
}

fn applications(material: &Value) -> laravel::Result<std::collections::BTreeSet<String>> {
    let mut apps = std::collections::BTreeSet::new();
    apps.insert(rooted_application(
        material["application_suffix"]
            .as_str()
            .ok_or_else(|| fail(INVALID))?,
    )?);
    let routes = material["routes"]
        .as_array()
        .filter(|routes| !routes.is_empty())
        .ok_or_else(|| fail(INVALID))?;
    for route in routes {
        domain(route)?;
        let web = route["web_root"].as_str().ok_or_else(|| fail(INVALID))?;
        if web == "public" {
            apps.insert(rooted_application("")?);
        } else if let Some(parent) = web.strip_suffix("/public") {
            apps.insert(rooted_application(&format!("/{parent}"))?);
        }
    }
    Ok(apps)
}

fn rooted_application(suffix: &str) -> laravel::Result<String> {
    if !suffix.is_empty()
        && suffix.strip_prefix('/').is_none_or(|path| {
            path.split('/').any(|part| {
                part.is_empty()
                    || matches!(part, "." | ".." | ".git")
                    || !part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
            })
        })
    {
        return Err(fail(INVALID));
    }
    Ok(format!("/srv/workspace/current{suffix}"))
}

fn domain(route: &Value) -> laravel::Result<&str> {
    route["domain"]
        .as_str()
        .filter(|domain| {
            !domain.is_empty()
                && domain.len() <= 253
                && domain
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        })
        .ok_or_else(|| fail(INVALID))
}

fn units(material: &Value) -> laravel::Result<&[Value]> {
    let units = material["units"].as_array().ok_or_else(|| fail(INVALID))?;
    if units.iter().any(|unit| {
        !unit["name"].as_str().is_some_and(worker_unit)
            || !matches!(unit["desired"].as_str(), Some("running" | "stopped"))
    }) {
        return Err(fail(INVALID));
    }
    Ok(units)
}

fn worker_unit(name: &str) -> bool {
    name.strip_prefix("orbit-process-")
        .and_then(|tail| tail.strip_suffix(".service"))
        .and_then(|tail| tail.split_once('-'))
        .is_some_and(|(id, name)| {
            id.parse::<u64>().is_ok_and(|id| id > 0)
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn names(value: &Value) -> laravel::Result<Vec<&str>> {
    if value["state"] != "present" {
        return Err(fail(INVALID));
    }
    value["names"]
        .as_array()
        .ok_or_else(|| fail(INVALID))?
        .iter()
        .map(|name| name.as_str().ok_or_else(|| fail(INVALID)))
        .collect()
}

fn nonroot(value: &Value) -> bool {
    value
        .as_u64()
        .is_some_and(|n| n > 0 && n < u64::from(u32::MAX))
}

fn done(steps: &[StepRow], name: &str) -> bool {
    steps
        .iter()
        .any(|step| step.name == name && step.status == "done")
}

fn change(name: &str, action: &str, input: Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action":action,"input":input,"optional":true}),
    }
}

fn read_file(name: &str, path: String) -> Next {
    read(
        name,
        "file.read",
        json!({"path": path, "content": {"offset": 0, "length": 8192}}),
    )
}

fn read_guest(name: &str, guest: &str, with_address: bool) -> Next {
    let mut input = json!({"project": "orbit-releases", "name": guest, "timeout_seconds": 5});
    if with_address {
        input["ipv4_interface"] = json!("eth0");
        input["devices"] = json!(true);
    }
    Next::Step {
        name: name.into(),
        spec: json!({"action": "incus.instance.read", "input": input, "observe": true, "optional":true,
            "observe_keys": {
                "config": ["user.orbit.release.target", "user.orbit.release.role",
                    "user.orbit.release.commit", "user.orbit.release.artifact", "boot.autostart"],
                "expanded_config": [],
                "expanded_devices": ["eth0"],
            },
        }),
    }
}

fn bridge_ipv4(guest: &Value) -> Option<std::net::Ipv4Addr> {
    let device = &guest["expanded_devices"]["eth0"];
    if device["type"] != "nic" || device["network"].as_str().is_none_or(str::is_empty) {
        return None;
    }
    let addresses = guest["ipv4_addresses"].as_array()?;
    let [address] = addresses.as_slice() else {
        return None;
    };
    let address = address.as_str()?.parse::<std::net::Ipv4Addr>().ok()?;
    if !address.is_private() {
        return None;
    }
    let reserved = device["ipv4.address"].as_str()?;
    (reserved.parse().ok() == Some(address)).then_some(address)
}

fn identity(value: &Value, owner: &str, commit: &str, artifact: &str) -> bool {
    let config = &value["config"];
    value["state"] == "present"
        && config["user.orbit.release.target"] == owner
        && config["user.orbit.release.role"] == "candidate"
        && config["user.orbit.release.commit"] == commit
        && config["user.orbit.release.artifact"] == artifact
}

fn read(name: &str, action: &str, input: Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action": action, "input": input, "observe": true, "optional":true}),
    }
}

fn output(steps: &[StepRow], name: &str) -> laravel::Result<Option<Value>> {
    steps
        .iter()
        .find(|step| step.name == name && step.status == "done")
        .and_then(|step| step.output.as_deref())
        .map(|encoded| serde_json::from_str(encoded).map_err(|_| fail(INVALID)))
        .transpose()
}

fn bytes(file: &Value) -> laravel::Result<Vec<u8>> {
    let content = &file["content"];
    let bytes = content["base64"]
        .as_str()
        .and_then(|encoded| STANDARD.decode(encoded).ok())
        .ok_or_else(|| fail(INVALID))?;
    if file["type"] != "file"
        || !digest(&file["sha256"])
        || content["offset"] != 0
        || file["size"] != bytes.len() as u64
    {
        return Err(fail(INVALID));
    }
    Ok(bytes)
}

fn decode_json(file: &Value) -> laravel::Result<Value> {
    serde_json::from_slice(&bytes(file)?).map_err(|_| fail(INVALID))
}

fn route_address(bytes: &[u8]) -> Option<std::net::Ipv4Addr> {
    let address = std::str::from_utf8(bytes)
        .ok()?
        .strip_prefix("reverse_proxy ")?
        .strip_suffix(":8080\n")?;
    address.parse().ok()
}

fn hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|text| hex(text, 64))
}

fn sealed(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|digest| hex(digest, 64))
}

fn sha(value: &Value) -> laravel::Result<&str> {
    value
        .as_str()
        .filter(|text| hex(text, 40))
        .ok_or_else(|| fail(INVALID))
}

crate::families::engine_handler!(handler!("instance.rollback", self));
crate::families::local_plan!("instance.rollback.r1");

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(name: &str, output: Value) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 3,
            action: "systemd.unit.read".into(),
            target: "3".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 5000,
            resend_ms: 1000,
            first_sent_ms: Some(1000),
            resend_at_ms: None,
            done_ms: Some(2000),
            output: Some(output.to_string()),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    #[test]
    fn retained_units_must_stay_up_before_the_switch() {
        let at = guest("instance-17-aaaaaaaaaaaa");
        let web = "orbit-frankenphp.service";
        let workers = [
            json!({"name": "orbit-process-1-worker.service", "desired": "running"}),
            json!({"name": "orbit-process-2-cron.service", "desired": "stopped"}),
        ];
        let marked = json!({"stability": true});
        // A rollback admitted before the pair keeps its single reads.
        assert!(
            retained_stability(&json!({}), &[], &at, web, &workers)
                .unwrap()
                .is_none()
        );
        let Some(Stability::Read(Next::Step { name, spec })) =
            retained_stability(&marked, &[], &at, web, &workers).unwrap()
        else {
            panic!("expected the first stability read");
        };
        assert_eq!(
            (name.as_str(), &spec["input"]["unit"]),
            ("stable-retained-restarts-0", &json!(web))
        );

        let running = json!({"active_state": "active", "n_restarts": 0});
        let mut steps = vec![
            observed("stable-retained-restarts-0", running.clone()),
            observed("stable-retained-restarts-1", running.clone()),
            observed("stable-retained-stable-0", running.clone()),
        ];
        let Some(Stability::Read(Next::Step { name, spec })) =
            retained_stability(&marked, &steps, &at, web, &workers).unwrap()
        else {
            panic!("expected the running worker's second read");
        };
        assert_eq!(
            (name.as_str(), &spec["input"]["unit"]),
            (
                "stable-retained-stable-1",
                &json!("orbit-process-1-worker.service")
            )
        );

        let mut looping = steps.clone();
        looping.push(observed(
            "stable-retained-stable-1",
            json!({"active_state": "activating", "n_restarts": 1}),
        ));
        assert!(matches!(
            retained_stability(&marked, &looping, &at, web, &workers).unwrap(),
            Some(Stability::Restarted)
        ));
        steps.push(observed("stable-retained-stable-1", running));
        assert!(matches!(
            retained_stability(&marked, &steps, &at, web, &workers).unwrap(),
            Some(Stability::Stable)
        ));
        // After the switch the pair is no longer read.
        steps.push(observed("inventory-published", json!({})));
        assert!(
            retained_stability(&marked, &steps, &at, web, &workers)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn restored_units_must_stay_up_after_the_restore() {
        let at = guest("instance-17-bbbbbbbbbbbb");
        let policy = [
            ("orbit-process-1-worker.service", (true, true)),
            ("orbit-process-2-cron.service", (false, false)),
        ];
        let marked = json!({"stability": true});
        // A rollback admitted before the pair keeps the restore's single route check.
        assert!(
            restore_stability(&json!({}), &[], &at, &policy, (true, true))
                .unwrap()
                .is_none()
        );
        let Some(Stability::Read(Next::Step { name, spec })) =
            restore_stability(&marked, &[], &at, &policy, (true, true)).unwrap()
        else {
            panic!("expected the first restored read");
        };
        assert_eq!(
            (name.as_str(), &spec["input"]["unit"]),
            (
                "restore-live-restarts-0",
                &json!("orbit-frankenphp.service")
            )
        );
        assert_eq!(spec["input"]["at"], at);

        let running = json!({"active_state": "active", "n_restarts": 0});
        let mut steps = vec![
            observed("restore-live-restarts-0", running.clone()),
            observed("restore-live-restarts-1", running.clone()),
            observed("restore-live-stable-0", running.clone()),
        ];
        let Some(Stability::Read(Next::Step { name, spec })) =
            restore_stability(&marked, &steps, &at, &policy, (true, true)).unwrap()
        else {
            panic!("expected the running worker's second read; the stopped one is not read");
        };
        assert_eq!(
            (name.as_str(), &spec["input"]["unit"]),
            (
                "restore-live-stable-1",
                &json!("orbit-process-1-worker.service")
            )
        );
        let mut looping = steps.clone();
        looping.push(observed(
            "restore-live-stable-1",
            json!({"active_state": "active", "n_restarts": 3}),
        ));
        assert!(matches!(
            restore_stability(&marked, &looping, &at, &policy, (true, true)).unwrap(),
            Some(Stability::Restarted)
        ));
        steps.push(observed("restore-live-stable-1", running));
        assert!(matches!(
            restore_stability(&marked, &steps, &at, &policy, (true, true)).unwrap(),
            Some(Stability::Stable)
        ));
        // A web recorded as stopped is not read.
        let Some(Stability::Read(Next::Step { spec, .. })) =
            restore_stability(&marked, &[], &at, &policy, (false, false)).unwrap()
        else {
            panic!("expected the worker's first read");
        };
        assert_eq!(spec["input"]["unit"], "orbit-process-1-worker.service");
        assert!(RESTORE_UNSTABLE.starts_with("deployment."));
    }

    #[test]
    fn an_unstable_restore_parks_the_retained_release_before_it_fails() {
        let retained = "instance-17-aaaaaaaaaaaa";
        let Some(Next::Step { name, spec }) =
            restore_verdict(Some(Stability::Restarted), &[], retained)
        else {
            panic!("expected the retained release to be parked first");
        };
        assert_eq!(name, "restore-park-retained");
        assert_eq!(
            (&spec["input"]["name"], &spec["input"]["state"]),
            (&json!(retained), &json!("stopped"))
        );
        let parked = [observed("restore-park-retained", json!({}))];
        assert!(matches!(
            restore_verdict(Some(Stability::Restarted), &parked, retained),
            Some(Next::Fail(RESTORE_UNSTABLE))
        ));
        assert!(restore_verdict(Some(Stability::Stable), &[], retained).is_none());
        assert!(restore_verdict(None, &[], retained).is_none());
    }

    #[test]
    fn guest_listing_captures_the_systemd_worker_names() {
        let listing = json!({"state":"present","names":["orbit-frankenphp.service","orbit-process-1-worker.service"]});
        let owned: Vec<_> = names(&listing)
            .unwrap()
            .into_iter()
            .filter(|name| worker_unit(name))
            .collect();
        assert_eq!(owned, ["orbit-process-1-worker.service"]);
    }

    #[test]
    fn retained_release_identity_binds_full_commit_artifact_and_owner() {
        let commit = "a".repeat(40);
        let artifact = format!("sha256:{}", "b".repeat(64));
        let mut guest = json!({"state":"present", "config":{
            "user.orbit.release.target": "instance-17",
            "user.orbit.release.role": "candidate",
            "user.orbit.release.commit": commit,
            "user.orbit.release.artifact": artifact,
        }});
        assert!(identity(&guest, "instance-17", &commit, &artifact));
        assert!(!identity(&guest, "instance-18", &commit, &artifact));
        guest["config"]["user.orbit.release.commit"] =
            json!(format!("{}{}", &commit[..12], "f".repeat(28)));
        assert!(!identity(&guest, "instance-17", &commit, &artifact));
        assert!(sealed(&artifact));
    }

    #[test]
    fn serving_address_requires_a_single_observed_private_reservation() {
        let mut guest = json!({"expanded_devices":{"eth0":{"type":"nic","network":"bridge",
            "ipv4.address":"10.253.6.10"}},"ipv4_addresses":["10.253.6.10"]});
        assert_eq!(bridge_ipv4(&guest).unwrap().to_string(), "10.253.6.10");
        guest["ipv4_addresses"] = json!(["10.253.6.11"]);
        assert!(bridge_ipv4(&guest).is_none());
        guest["ipv4_addresses"] = json!(["10.253.6.10", "10.253.6.11"]);
        assert!(bridge_ipv4(&guest).is_none());
    }

    #[test]
    fn reads_complete_host_bytes_and_an_exact_single_ipv4_upstream() {
        let upstream = b"reverse_proxy 10.253.6.10:8080\n";
        let mut receipt = json!({"type":"file", "sha256":hex::encode(Sha256::digest(upstream)),
            "size":upstream.len(), "content":{"offset":0,"base64":STANDARD.encode(upstream)}});
        assert_eq!(
            route_address(&bytes(&receipt).unwrap())
                .unwrap()
                .to_string(),
            "10.253.6.10"
        );
        receipt["size"] = json!(upstream.len() + 1);
        assert!(bytes(&receipt).is_err());
        assert!(route_address(b"reverse_proxy 10.253.6.10:8080\n# second-line\n").is_none());
    }
}

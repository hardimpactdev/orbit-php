//! Receipt graph for a fresh production checkout and its private preview.

mod members;

use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use crate::{
    families::core_ops::route_caddy,
    route_engine::{self, Outputs, Step, observation, owner, text},
};

pub(crate) const KIND: &str = "instance.clone";
pub(crate) const PLAN: &str = "instance.clone.r1";
const MEMBERS_PLAN: &str = "instance.clone.r2";

const CANDIDATE_ACCOUNT: &str = "clone-candidate-account";
const CANDIDATE: &str = "clone-candidate";
const FETCH: &str = "clone-fetch";
const CHECKOUT: &str = "clone-checkout";
const ACCOUNT: &str = "clone-account-read";
const ENVIRONMENT_GROUP: &str = "clone-env-group-read";
/// The account before anything is written: absent, or this target's own from an earlier attempt (its marker present).
const ACCOUNT_BEFORE: &str = "clone-account-before";
/// The root-owned release-layout marker of this target (`/var/lib/orbit/app-instance-sources/<id>/release-layout`).
const MARKER: &str = "clone-marker-read";
/// The target checkout's profile, read after the checkout: `composer.json` in ranges (`clone-target-composer-<k>`) and the
/// framework entry point, then checked as one file.
const TARGET_COMPOSER: &str = "clone-target-composer-";
const TARGET_ENTRY: &str = "clone-target-entry";
const PROFILE_CHECK: &str = "clone-target-profile-check";
/// One `file.read` range (the action's most), and as many as 1 MiB takes: the largest `composer.json` a source profile reads.
const COMPOSER_RANGE: u32 = 32 * 1024;
const COMPOSER_RANGES: u64 = 32;
const COMPOSER_MOST: u64 = COMPOSER_RANGES * COMPOSER_RANGE as u64;
/// The candidate profile paths that may be present: `composer.json` (index 0) and, read apart, the entry point. Any other is
/// a Node.js or Vite+ manifest, which this plan does not prepare.
const PROFILE_ALLOWED: usize = 1;
const PROFILE_PATHS: [&str; 6] = [
    "composer.json",
    "package.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    ".node-version",
    ".nvmrc",
];

fn invalid() -> laravel::Error {
    route_engine::invalid("instance.clone_plan_invalid")
}

pub(crate) fn build(input: &Value) -> laravel::Result<Vec<Step>> {
    let candidate = node(&input["candidate"]["node_id"])?;
    let destination = node(&input["direct_provisioning"]["node_id"])?;
    // A Project that serves no web root has no preview Route: the plan then publishes and probes nothing.
    let mut publication = if input["route_create"].is_null() {
        if !input["route_id"].is_null() {
            return Err(invalid());
        }
        Vec::new()
    } else {
        let mut site = input["route_create"].clone();
        if site["site_nodes"] != json!([destination])
            || site["probes"].as_array().is_none_or(|rows| rows.len() != 1)
            || site["probes"][0]["node_id"] != destination
            || site["probes"][0]["domain"] != site["domain"]
            || site["awake"] != json!([])
            || input["route_id"] != site["route_id"]
        {
            return Err(invalid());
        }
        site["probes"] = json!([]);
        crate::route_create::build_site(&site, true)?
    };
    if input["branch"].as_str().is_none_or(str::is_empty) {
        return Err(invalid());
    }
    let mut steps = vec![
        Step::host(
            CANDIDATE_ACCOUNT,
            candidate,
            Action::AccountRead,
            vec![],
            30_000,
            10_000,
        ),
        Step::host(
            CANDIDATE,
            candidate,
            Action::GitWorktreeRead,
            vec![CANDIDATE_ACCOUNT.into()],
            30_000,
            10_000,
        ),
    ];
    for (index, _) in PROFILE_PATHS.iter().enumerate() {
        steps.push(Step::host(
            &format!("clone-profile-{index}"),
            candidate,
            Action::FileRead,
            vec![],
            30_000,
            10_000,
        ));
    }
    steps.push(Step::host(
        "clone-entry",
        candidate,
        Action::FileRead,
        vec![],
        30_000,
        10_000,
    ));
    let before = steps.iter().map(|step| step.name.clone()).collect();
    steps.push(Step::local(
        "clone-ready",
        "clone.candidate.check",
        before,
        30_000,
    ));
    // Ownership before any write: account.ensure changes an existing account, so the account and this target's marker are read
    // first. An absent account gets the marker, then is created; a present one is adopted only with this target's marker.
    append(&mut steps, destination, ACCOUNT_BEFORE, Action::AccountRead);
    append(&mut steps, destination, MARKER, Action::FileRead);
    local(&mut steps, "clone-adopt-check", "clone.account.check");
    for (name, action) in [
        ("clone-state", Action::FileEnsure),
        ("clone-layout", Action::FileEnsure),
        ("clone-account", Action::AccountEnsure),
        (ACCOUNT, Action::AccountRead),
        ("clone-home", Action::FileEnsure),
        ("clone-releases", Action::FileEnsure),
        (FETCH, Action::GitFetch),
    ] {
        append(&mut steps, destination, name, action);
    }
    local(&mut steps, "clone-verify-fetch", "clone.fetch.check");
    append(
        &mut steps,
        destination,
        "clone-origin",
        Action::GitConfigEnsure,
    );
    append(&mut steps, destination, CHECKOUT, Action::GitCheckout);
    // Every range is a step; one past the end of the file sends nothing (`order` answers none) and is recorded done.
    for range in 0..COMPOSER_RANGES {
        append(
            &mut steps,
            destination,
            &format!("{TARGET_COMPOSER}{range}"),
            Action::FileRead,
        );
    }
    append(&mut steps, destination, TARGET_ENTRY, Action::FileRead);
    local(&mut steps, PROFILE_CHECK, "clone.profile.check");
    append(
        &mut steps,
        destination,
        "clone-env-link-read",
        Action::FileRead,
    );
    local(&mut steps, "clone-env-link-check", "clone.link.check");
    append(
        &mut steps,
        destination,
        "clone-env-link",
        Action::FileEnsure,
    );
    append(
        &mut steps,
        destination,
        "clone-env-group",
        Action::AccountEnsure,
    );
    append(
        &mut steps,
        destination,
        ENVIRONMENT_GROUP,
        Action::AccountRead,
    );
    append(
        &mut steps,
        destination,
        "clone-env-access",
        Action::PosixAclEnsure,
    );
    append(
        &mut steps,
        destination,
        "clone-env-install",
        Action::FileEnsure,
    );
    append(
        &mut steps,
        destination,
        "clone-env-protect",
        Action::FileEnsure,
    );
    append(&mut steps, destination, "clone-env-read", Action::FileRead);
    local(&mut steps, "clone-env-check", "clone.environment.check");
    members::build(input, destination, &mut steps)?;
    let before = previous(&steps);
    for step in publication.iter_mut().filter(|step| step.after.is_empty()) {
        step.after.clone_from(&before);
    }
    if !publication.is_empty() {
        steps.append(&mut publication);
        local(&mut steps, "probe-0", "route.probe");
    }
    route_engine::validate(&steps)?;
    Ok(steps)
}

fn node(value: &Value) -> laravel::Result<i64> {
    value.as_i64().filter(|node| *node > 0).ok_or_else(invalid)
}

fn previous(steps: &[Step]) -> Vec<String> {
    steps
        .last()
        .map(|step| step.name.clone())
        .into_iter()
        .collect()
}

fn append(steps: &mut Vec<Step>, node: i64, name: &str, action: Action) {
    steps.push(Step::host(
        name,
        node,
        action,
        previous(steps),
        330_000,
        30_000,
    ));
}

fn local(steps: &mut Vec<Step>, name: &str, action: &str) {
    steps.push(Step::local(name, action, previous(steps), 60_000));
}

fn host_identity(outputs: &Outputs, direct: &Value) -> laravel::Result<Value> {
    let read = observation(outputs, ACCOUNT)?;
    if read["state"] != "present"
        || read["user"] != direct["user"]
        || read["group"] != direct["user"]
        || read["home"] != direct["home"]["path"]
    {
        return Err(invalid());
    }
    numeric_identity(&read)
}

fn numeric_identity(read: &Value) -> laravel::Result<Value> {
    let valid_id = |value: &Value| {
        value
            .as_u64()
            .is_some_and(|id| id > 0 && u32::try_from(id).is_ok())
    };
    if !valid_id(&read["uid"]) || !valid_id(&read["gid"]) {
        return Err(invalid());
    }
    Ok(json!({"uid": read["uid"], "gid": read["gid"]}))
}

pub(crate) fn order(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    if step.name.starts_with("member-") {
        return members::order(input, step, outputs);
    }
    let candidate = &input["candidate"];
    let direct = &input["direct_provisioning"];
    let settings = &input["rust_clone"];
    let user = text(direct, "user")?;
    let home = text(&direct["home"], "path")?;
    let state = text(&direct["home"], "state")?;
    let checkout = text(direct, "checkout")?;
    let application = text(direct, "application")?;
    let repository = text(settings, "repository")?;
    let branch = text(input, "branch")?;
    let directory = |path: &str, user: &str, mode: &str| json!({"state": "directory", "path": path, "owner": owner(user, user, mode)});
    let env = format!("{home}/.env");
    let site = &input["route_create"];
    let command = match step.name.as_str() {
        CANDIDATE_ACCOUNT => json!({"user": settings["candidate_user"]}),
        CANDIDATE => {
            let account = observation(outputs, CANDIDATE_ACCOUNT)?;
            if account["state"] != "present" || account["user"] != settings["candidate_user"] {
                return Err(invalid());
            }
            json!({"worktree": candidate["checkout"], "counts_only": true, "renames": true,
                "source_identity": candidate["repository_identity"], "user": numeric_identity(&account)?})
        }
        name if name.starts_with("clone-profile-") || name == "clone-entry" => {
            let path = if name == "clone-entry" {
                text(direct, "entry_point")?
            } else {
                let index = name["clone-profile-".len()..]
                    .parse::<usize>()
                    .map_err(|_| invalid())?;
                PROFILE_PATHS.get(index).copied().ok_or_else(invalid)?
            };
            json!({"path": format!("{}/{path}", text(settings, "candidate_application")?)})
        }
        ACCOUNT_BEFORE => json!({"user": user}),
        MARKER => json!({"path": format!("{state}/release-layout")}),
        name if name.starts_with(TARGET_COMPOSER) => {
            let range = name[TARGET_COMPOSER.len()..]
                .parse::<u64>()
                .map_err(|_| invalid())?;
            if range > 0 {
                let first = observation(outputs, &format!("{TARGET_COMPOSER}0"))?;
                let size = first["size"].as_u64().unwrap_or_default();
                if first["state"] != "present"
                    || first["type"] != "file"
                    || size <= range * u64::from(COMPOSER_RANGE)
                {
                    return Ok(None);
                }
            }
            json!({"path": format!("{application}/composer.json"),
                "content": {"offset": range * u64::from(COMPOSER_RANGE), "length": COMPOSER_RANGE}})
        }
        TARGET_ENTRY => json!({"path": format!("{application}/{}", text(direct, "entry_point")?)}),
        "clone-account" => json!({"state": "present", "user": user, "group": user,
            "assign": true, "home": home, "shell": "/usr/sbin/nologin"}),
        ACCOUNT => json!({"user": user}),
        "clone-home" => directory(home, user, "0700"),
        "clone-releases" => directory(&format!("{home}/releases"), user, "0755"),
        "clone-state" => directory(state, "root", "0700"),
        "clone-layout" => json!({"state": "file", "path": format!("{state}/release-layout"),
            "content":{"blob":{"base64": direct["home"]["release_layout"]}},
            "owner":owner("root","root","0600")}),
        FETCH => {
            let mut source = json!({"url": repository});
            if settings["credential_sha256"].is_string() {
                source["private_credential"] =
                    json!({"blob":{"sha256":settings["credential_sha256"]}});
            }
            json!({"repository":checkout, "source":{"url":source}, "ref":format!("refs/heads/{branch}"),
                "into":format!("refs/remotes/origin/{branch}"), "create":true, "layout":"worktree",
                "tracking_heads":true, "user":host_identity(outputs, direct)?})
        }
        "clone-origin" => json!({"scope":"file", "state":"present", "key":"remote.origin.url",
            "keep_existing":true, "values":[input["repository"]], "file":format!("{checkout}/.git/config"),
            "user":host_identity(outputs, direct)?}),
        CHECKOUT => json!({"worktree":checkout, "branch":branch, "recreate":true,
            "start":observation(outputs, FETCH)?["commit"], "user":host_identity(outputs, direct)?}),
        "clone-env-link-read" => {
            json!({"path":format!("{application}/.env"), "entries":{"limit":1,"allow_stopped":true}})
        }
        "clone-env-link" => json!({"state":"link","path":format!("{application}/.env"),
            "target":direct["home"]["environment_link"], "user":user, "group":user}),
        "clone-env-group" => json!({"state":"group","presence":"present","group":"orbit-env"}),
        ENVIRONMENT_GROUP => json!({"group":"orbit-env"}),
        "clone-env-access" => {
            json!({"path":home,"group":"orbit-env","perms":"--x","mask":"recalculate"})
        }
        "clone-env-install" => json!({"state":"account_file","path":env,"user":user,
            "uid":host_identity(outputs, direct)?["uid"],"mode":"0640",
            "content":{"blob":{"sha256":settings["environment_sha256"]}}}),
        "clone-env-protect" => {
            json!({"state":"metadata","path":env,"owner":owner(user,"orbit-env","0640")})
        }
        "clone-env-read" => json!({"path":env}),
        name if name == format!("site-{}-read-caddy", step.node_id) => route_caddy::read_input(),
        name if name == format!("site-{}-caddy", step.node_id) => route_caddy::publish_input(
            text(&site["caddy"][0], "content")?,
            &observation(outputs, &format!("site-{}-read-caddy", step.node_id))?,
            route_caddy::Replace::IfDifferent,
        )?,
        _ => return crate::route_create::input_with_numeric_gid(site, step, outputs),
    };
    Ok(Some(command))
}

pub(crate) async fn local_step(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    if step.name.starts_with("member-") {
        return members::check(input, step, outputs);
    }
    let held = observation(outputs, CANDIDATE)?;
    let settings = &input["rust_clone"];
    let direct = &input["direct_provisioning"];
    match step.name.as_str() {
        "clone-ready" => {
            if held["state"] != "present"
                || held["head"].as_str().is_none()
                || held["branch"] != input["candidate"]["branch"]
                || held["toplevel"] != input["candidate"]["checkout"]
                || held["modified"] != 0
                || held["untracked"] != 0
                || held["origin_matches"] != true
                || held["has_gitlinks"] != false
            {
                return Err(route_engine::invalid(
                    "instance.clone_candidate_source_invalid",
                ));
            }
            for name in (PROFILE_ALLOWED..PROFILE_PATHS.len()).map(|i| format!("clone-profile-{i}"))
            {
                if observation(outputs, &name)?["state"] != "absent" {
                    return Err(route_engine::invalid(
                        "instance.clone_profile_outside_scope",
                    ));
                }
            }
        }
        PROFILE_CHECK => {
            composer_bytes(outputs)?;
        }
        "clone-adopt-check" => adopt_check(
            &observation(outputs, ACCOUNT_BEFORE)?,
            &observation(outputs, MARKER)?,
            direct,
        )?,
        "clone-verify-fetch" => {
            let found = observation(outputs, FETCH)?;
            if found["commit"].is_null() {
                return Err(route_engine::invalid("instance.branch_not_found"));
            }
            // On the candidate's own branch the clone takes the candidate's commit; another branch is pinned to what was fetched.
            if same_branch(input) && found["commit"] != held["head"] {
                return Err(route_engine::invalid("instance.clone_candidate_changed"));
            }
        }
        "clone-env-link-check" => {
            let link = observation(outputs, "clone-env-link-read")?;
            if link["state"] != "absent"
                && (link["type"] != "symlink"
                    || link["listing"]["target"] != direct["home"]["environment_link"])
            {
                return Err(route_engine::invalid(
                    "instance.clone_environment_link_conflict",
                ));
            }
        }
        "clone-env-check" => {
            let account = host_identity(outputs, direct)?;
            let group = observation(outputs, ENVIRONMENT_GROUP)?;
            let file = observation(outputs, "clone-env-read")?;
            let checkout = observation(outputs, CHECKOUT)?;
            if group["state"] != "group"
                || group["group"] != "orbit-env"
                || group["gid"].as_u64().is_none()
                || file["state"] != "present"
                || file["type"] != "file"
                || file["sha256"] != settings["environment_sha256"]
                || file["uid"] != account["uid"]
                || file["gid"] != group["gid"]
                || file["mode"] != "0640"
                || checkout["head"] != observation(outputs, FETCH)?["commit"]
                || checkout["branch"] != input["branch"]
            {
                return Err(route_engine::invalid(
                    "instance.clone_environment_check_failed",
                ));
            }
        }
        _ => {
            return route_engine::local_step("route.create", &input["route_create"], step, outputs)
                .await;
        }
    }
    Ok(None)
}

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(crate::families::receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(crate::families::receipt_plan::on_receipt(node, line)),
};

pub(crate) async fn plan(
    laravel::axum::Json(input): laravel::axum::Json<Value>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    use laravel::axum::http::StatusCode;
    let graph = build(&input).map_err(|_| StatusCode::PRECONDITION_FAILED)?;
    let mut reports = std::collections::BTreeMap::new();
    for step in graph.iter().filter(|step| step.node_id > 0) {
        use std::collections::btree_map::Entry;
        if let Entry::Vacant(slot) = reports.entry(step.node_id) {
            slot.insert(
                crate::engine::node_report(step.node_id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            );
        }
        let report = &reports[&step.node_id];
        let has = |group, value| {
            report[group]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == value))
        };
        let features: &[&str] = match step.name.as_str() {
            name if name.starts_with("member-") => members::features(step),
            CANDIDATE => &[
                "git.worktree.counts_only",
                "git.worktree.renames",
                "git.worktree.source_identity",
                "git.worktree.host_user",
            ],
            FETCH => &[
                "git.fetch.init",
                "git.fetch.host_user",
                "git.fetch.private_credential",
                "git.fetch.tracking_heads",
            ],
            CHECKOUT => &["git.checkout.recreate", "git.checkout.host_user"],
            "clone-origin" => &["git.config.file_origin"],
            "clone-account" | "clone-env-group" => &["account.ensure_assigned"],
            "clone-env-install" => &["file.ensure.account"],
            "clone-env-protect" => &["file.ensure_metadata"],
            "clone-env-link-read" => &["file.read_entries"],
            name if name.starts_with(TARGET_COMPOSER) => &["file.read_content"],
            name if name.ends_with("-caddy") => &[route_caddy::FEATURE],
            _ if step.action == Action::TlsEnsureCsr.name() => &["tls.csr_input"],
            _ if step.action == Action::PosixAclEnsure.name() => &[
                "posix.acl.tree",
                "posix.acl.tree_options",
                "posix.acl.tree_hard_links",
            ],
            _ => &[],
        };
        if !has("actions", step.action.as_str())
            || !has("node_targets", step.action.as_str())
            || !features.iter().all(|feature| has("features", *feature))
        {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
    }
    let body = graph
        .iter()
        .map(|step| {
            let mode = match step.action.parse::<Action>() {
                _ if step.node_id == 0 => "local",
                Ok(
                    Action::AccountRead
                    | Action::FileRead
                    | Action::GitWorktreeRead
                    | Action::SystemdUnitRead,
                ) => "read",
                Ok(
                    Action::GitFetch
                    | Action::GitCheckout
                    | Action::GitConfigEnsure
                    | Action::PosixAclEnsure
                    | Action::TlsEnsureCsr,
                ) => "output",
                _ => "applied",
            };
            json!({"name":step.name,"node":step.node_id,"action":step.action,"target":step.target,
            "after":step.after,"budget_ms":step.budget_ms,"resend_ms":step.resend_ms,"mode":mode})
        })
        .collect::<Vec<_>>();
    Ok(laravel::axum::Json(json!({"steps":body})))
}

pub(in crate::families) async fn execute(
    operation: i64,
    step: &crate::engine::StepRow,
    spec: &Value,
    fence: &str,
    plan: &Value,
    outputs: &Outputs,
) -> laravel::Result<bool> {
    use crate::engine::{self, receipt_bound};
    use receipt_bound::Receipt;
    let mode = text(spec, "clone")?;
    let graph_step = step.spec()?;
    if mode == "local" || mode == "read" {
        engine::schedule_deadline(
            operation,
            &step.name,
            step.sends,
            step.resend_at_ms.unwrap_or_default(),
        )
        .await?;
    }
    let result = if mode == "local" {
        match local_step(plan, &graph_step, outputs).await {
            Ok(output) => Receipt::Done(output.unwrap_or_default()),
            Err(error) => {
                let reason = error.to_string();
                let code = [
                    "instance.clone_candidate_source_invalid",
                    "instance.clone_profile_outside_scope",
                    "instance.clone_candidate_changed",
                    "instance.branch_not_found",
                    "instance.clone_environment_link_conflict",
                    "instance.clone_environment_check_failed",
                    "instance.clone_account_conflict",
                    members::CONFLICT,
                    members::STATE_MISMATCH,
                    "app-dev.source_metadata_unsafe",
                ]
                .into_iter()
                .find(|code| reason.contains(code))
                .unwrap_or("instance.clone_publication_failed");
                Receipt::Failed { code: code.into() }
            }
        }
    } else {
        let mut order = match order(plan, &graph_step, outputs) {
            Ok(Some(order)) => order,
            Ok(None) => return record(operation, step, Receipt::Done(String::new())).await,
            Err(_) => return receipt_bound::fail_unpublished(step).await,
        };
        if mode == "read" {
            let line =
                engine::request_read(operation, step.node_id, &step.name, &step.action, order)
                    .await;
            match line {
                Ok(Some(line)) if line["status"] == "output" => line["stdout"]
                    .as_str()
                    .filter(|stdout| super::restore::output_evidence(&step.action, stdout))
                    .map_or_else(
                        || Receipt::Failed {
                            code: "engine.receipt_invalid".into(),
                        },
                        |stdout| Receipt::Done(stdout.into()),
                    ),
                Ok(Some(line))
                    if step.name.starts_with("member-") && line["status"] == "failed" =>
                {
                    Receipt::Failed {
                        code: members::read_failure(
                            &step.name,
                            line["code"].as_str().unwrap_or("engine.receipt_invalid"),
                        ),
                    }
                }
                _ if step
                    .first_sent_ms
                    .is_some_and(|first| first + step.budget_ms <= engine::now_ms()) =>
                {
                    Receipt::Failed {
                        code: "engine.step_budget_exceeded".into(),
                    }
                }
                _ => return Ok(false),
            }
        } else {
            engine::put_content(step.node_id, &mut order).await?;
            return receipt_bound::publish_step(operation, step, order, fence).await;
        }
    };
    record(operation, step, result).await
}

async fn record(
    operation: i64,
    step: &crate::engine::StepRow,
    result: crate::engine::receipt_bound::Receipt,
) -> laravel::Result<bool> {
    use crate::engine;
    let _writer = engine::WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    engine::claim(&mut tx, operation).await?;
    let current = engine::steps(&mut tx, operation)
        .await?
        .into_iter()
        .find(|current| {
            current.id == step.id && current.status == "sent" && current.sends == step.sends
        });
    let recorded = current.is_some();
    if let Some(current) = current {
        engine::receipt_bound::record(&mut tx, &current, result).await?;
    }
    tx.commit().await?;
    Ok(recorded)
}

/// The terminal result. `php_version` and `laravel` come from `profile`, which the Gateway's projection classifies with the
/// same Composer rules as every other source; a clone of another branch than the candidate's names no candidate commit.
pub(in crate::families) fn report(input: &Value, outputs: &Outputs) -> laravel::Result<Value> {
    let candidate = observation(outputs, CANDIDATE)?;
    let checkout = observation(outputs, CHECKOUT)?;
    use base64::Engine as _;
    let composer = observation(outputs, &format!("{TARGET_COMPOSER}0"))?;
    let bytes = composer_bytes(outputs)?;
    let entry = observation(outputs, TARGET_ENTRY)?;
    Ok(json!({
        "ready": true,
        "instance_id": input["instance_id"],
        "branch": checkout["branch"],
        "commit": checkout["head"],
        "candidate_commit": if same_branch(input) { candidate["head"].clone() } else { Value::Null },
        "php_version": null,
        "laravel": false,
        "profile": {
            "composer": {"state": composer["state"], "type": composer["type"], "size": composer["size"],
                "base64": bytes.map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))},
            "entry": {"state": entry["state"], "type": entry["type"]},
        },
        "vp_environment": null,
        "environment_keys": input["rust_clone"]["environment_keys"],
    }))
}

/// The whole `composer.json` from its ranges, or `None` when it is absent or not a plain file (the projection classifies those).
/// Every range must come from the one file the first read found, by its digest and size, and the file must fit 1 MiB.
fn composer_bytes(outputs: &Outputs) -> laravel::Result<Option<Vec<u8>>> {
    use base64::Engine as _;
    let unsafe_profile = || route_engine::invalid("app-dev.source_metadata_unsafe");
    let first = observation(outputs, &format!("{TARGET_COMPOSER}0"))?;
    if first["state"] != "present" || first["type"] != "file" {
        return Ok(None);
    }
    let size = first["size"].as_u64().ok_or_else(unsafe_profile)?;
    if size > COMPOSER_MOST {
        return Err(unsafe_profile());
    }
    let mut bytes = Vec::new();
    for range in 0..size.div_ceil(u64::from(COMPOSER_RANGE)).max(1) {
        let read = observation(outputs, &format!("{TARGET_COMPOSER}{range}"))?;
        if read["sha256"] != first["sha256"]
            || read["size"] != first["size"]
            || read["content"]["offset"].as_u64() != Some(range * u64::from(COMPOSER_RANGE))
        {
            return Err(unsafe_profile());
        }
        let chunk = read["content"]["base64"]
            .as_str()
            .ok_or_else(unsafe_profile)?;
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(chunk)
                .map_err(|_| unsafe_profile())?,
        );
    }
    if bytes.len() as u64 != size {
        return Err(unsafe_profile());
    }
    Ok(Some(bytes))
}

fn same_branch(input: &Value) -> bool {
    input["branch"] == input["candidate"]["branch"]
}

/// An absent account is the clone's to create. A present one is adopted only when this target's root-owned marker already
/// holds the admitted release layout (an earlier attempt of this clone wrote it before creating the account); any other
/// account of that name is refused, and nothing is written.
fn adopt_check(account: &Value, marker: &Value, direct: &Value) -> laravel::Result<()> {
    use base64::Engine as _;
    use sha2::Digest as _;
    match account["state"].as_str() {
        Some("absent") => Ok(()),
        Some("present") => {
            let layout = base64::engine::general_purpose::STANDARD
                .decode(text(&direct["home"], "release_layout")?)
                .map_err(|_| invalid())?;
            let expected = hex::encode(sha2::Sha256::digest(&layout));
            if marker["state"] == "present"
                && marker["type"] == "file"
                && marker["sha256"] == expected.as_str()
                && account["user"] == direct["user"]
                && account["home"] == direct["home"]["path"]
            {
                Ok(())
            } else {
                Err(route_engine::invalid("instance.clone_account_conflict"))
            }
        }
        _ => Err(invalid()),
    }
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);
crate::families::local_plan!(MEMBERS_PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn production_graph_gates_writes_on_candidate_and_site_on_private_environment() {
        let input = json!({
            "instance_id": 41,
            "route_id": 42,
            "branch": "main",
            "candidate": {"node_id": 1, "branch": "main", "checkout": "/work/candidate",
                "repository_identity": "git.test/example"},
            "direct_provisioning": {"node_id": 2, "user": "app", "checkout": "/home/app/releases/initial",
                "application": "/home/app/releases/initial", "entry_point": "bin/console",
                "home":{"path":"/home/app","state":"/var/lib/example/41","environment_link":"../../.env"}},
            "rust_clone": {"repository":"https://git.test/example.git", "candidate_application":"/work/candidate",
                "environment_sha256":"a".repeat(64), "credential_sha256":"b".repeat(64), "environment_keys":["APP_ENV"]},
            "route_create": {
                "route_id":42, "domain":"preview.test", "site_nodes":[2], "nodes":{"2":{"account":"app"}},
                "leaves":[{"node_id":2, "domain":"preview.test"}], "trust":[2], "caddy":[{"node_id":2}],
                "probes":[{"node_id":2,"domain":"preview.test","address":"10.0.0.2"}],
                "acl":[], "links":[], "url_lines":[], "php_files":[], "php_tests":[], "php_reloads":[],
                "dns":[], "lan":[], "env_files":[], "ingress":[], "ingress_ports":[], "awake":[]
            },
        });
        let graph = build(&input).expect("clone graph");
        let step =
            |name: &str| -> &Step { graph.iter().find(|step| step.name == name).expect("step") };
        assert_eq!(step(ACCOUNT_BEFORE).after, ["clone-ready"]);
        assert_eq!(step("clone-adopt-check").after, [MARKER]);
        assert_eq!(step("clone-state").after, ["clone-adopt-check"]);
        assert_eq!(step("clone-account").after, ["clone-layout"]);
        assert_eq!(step(&format!("{TARGET_COMPOSER}0")).after, [CHECKOUT]);
        assert_eq!(step(TARGET_ENTRY).after, [format!("{TARGET_COMPOSER}31")]);
        assert_eq!(step(PROFILE_CHECK).after, [TARGET_ENTRY]);
        assert!(step("clone-ready").after.contains(&CANDIDATE.to_owned()));
        assert_eq!(step("clone-env-link").after, ["clone-env-link-check"]);
        assert_eq!(step("site-2-read-trust").after, ["clone-env-check"]);
        assert_eq!(step("probe-0").after, ["site-2-caddy"]);
        assert!(graph.iter().all(|step| step.name != "site-2-unlink-caddy"));

        let record = |value: Value| route_engine::StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        };
        let commit = "1".repeat(40);
        let mut outputs = Outputs::from([
            (
                CANDIDATE.into(),
                record(json!({"state":"present","head":commit,"branch":"main",
                "toplevel":"/work/candidate","modified":0,"untracked":0,"origin_matches":true,"has_gitlinks":false})),
            ),
            (
                ACCOUNT.into(),
                record(
                    json!({"state":"present","user":"app","group":"app","home":"/home/app","uid":123,"gid":456}),
                ),
            ),
            (FETCH.into(), record(json!({"commit":commit}))),
        ]);
        for name in (0..PROFILE_PATHS.len())
            .map(|i| format!("clone-profile-{i}"))
            .chain(["clone-entry".into()])
        {
            outputs.insert(name, record(json!({"state":"absent"})));
        }
        local_step(&input, step("clone-ready"), &outputs)
            .await
            .expect("clean candidate");
        local_step(&input, step("clone-verify-fetch"), &outputs)
            .await
            .expect("pinned fetch");
        let fetch = order(&input, step(FETCH), &outputs)
            .expect("fetch order")
            .expect("fetch");
        assert_eq!(fetch["user"], json!({"uid":123,"gid":456}));
        assert_eq!(
            fetch["source"]["url"]["private_credential"]["blob"]["sha256"],
            "b".repeat(64)
        );
        let checkout = order(&input, step(CHECKOUT), &outputs)
            .expect("checkout order")
            .expect("checkout");
        assert_eq!(checkout["start"], commit);

        outputs.insert(FETCH.into(), record(json!({"commit":"2".repeat(40)})));
        assert!(
            local_step(&input, step("clone-verify-fetch"), &outputs)
                .await
                .is_err()
        );
    }

    fn direct() -> Value {
        use base64::Engine as _;
        json!({"user":"app","home":{"path":"/home/app","state":"/var/lib/example/41",
            "release_layout": base64::engine::general_purpose::STANDARD.encode(b"layout")}})
    }

    #[test]
    fn an_absent_account_is_created_and_only_this_targets_marked_account_is_adopted() {
        use sha2::Digest as _;
        let marked = json!({"state":"present","type":"file","sha256":hex::encode(sha2::Sha256::digest(b"layout"))});
        let account = json!({"state":"present","user":"app","home":"/home/app"});
        adopt_check(
            &json!({"state":"absent"}),
            &json!({"state":"absent"}),
            &direct(),
        )
        .expect("absent: create");
        adopt_check(&account, &marked, &direct()).expect("this target's retry: adopt");
        let conflict = |account: &Value, marker: &Value| {
            adopt_check(account, marker, &direct())
                .expect_err("refused")
                .to_string()
                .contains("instance.clone_account_conflict")
        };
        assert!(
            conflict(&account, &json!({"state":"absent"})),
            "a foreign account without the marker"
        );
        assert!(
            conflict(
                &account,
                &json!({"state":"present","type":"file","sha256":"0".repeat(64)})
            ),
            "another layout"
        );
        assert!(
            conflict(
                &account,
                &json!({"state":"present","type":"symlink","sha256":marked["sha256"]})
            ),
            "a link as marker"
        );
        assert!(
            conflict(
                &json!({"state":"present","user":"app","home":"/srv/elsewhere"}),
                &marked
            ),
            "another home"
        );
    }

    #[test]
    fn a_project_without_a_web_root_gets_no_publication_and_no_probe() {
        let input = json!({"instance_id":41, "route_id":null, "route_create":null, "branch":"main",
            "candidate":{"node_id":1,"branch":"main"}, "direct_provisioning":{"node_id":2}});
        let graph = build(&input).expect("graph without a Route");
        assert!(
            graph
                .iter()
                .all(|step| !step.name.starts_with("site-") && step.name != "probe-0")
        );
        assert_eq!(graph.last().expect("a step").name, "clone-env-check");
        assert!(
            build(&json!({"route_id":42, "route_create":null, "branch":"main",
            "candidate":{"node_id":1}, "direct_provisioning":{"node_id":2}}))
            .is_err(),
            "a Route id without its plan"
        );
    }

    #[tokio::test]
    async fn another_branch_is_pinned_to_its_fetch_and_names_no_candidate_commit() {
        let record = |value: Value| route_engine::StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        };
        let input = json!({"instance_id":41, "branch":"release", "candidate":{"branch":"main"},
            "rust_clone":{"environment_keys":["APP_ENV"]}});
        let step = Step::local("clone-verify-fetch", "clone.fetch.check", vec![], 1);
        let mut outputs = Outputs::from([
            (CANDIDATE.into(), record(json!({"head":"1".repeat(40)}))),
            (FETCH.into(), record(json!({"commit":"2".repeat(40)}))),
        ]);
        local_step(&input, &step, &outputs)
            .await
            .expect("another branch takes its own head");
        outputs.insert(FETCH.into(), record(json!({"commit":null})));
        assert!(
            local_step(&input, &step, &outputs).await.is_err(),
            "a missing branch is refused"
        );
        outputs.insert(
            CHECKOUT.into(),
            record(json!({"branch":"release","head":"2".repeat(40)})),
        );
        outputs.insert(
            format!("{TARGET_COMPOSER}0"),
            record(
                json!({"state":"present","type":"file","size":2,"sha256":"d",
            "content":{"offset":0,"base64":"e30="}}),
            ),
        );
        outputs.insert(TARGET_ENTRY.into(), record(json!({"state":"absent"})));
        let result = report(&input, &outputs).expect("report");
        assert_eq!(result["candidate_commit"], Value::Null);
        assert_eq!(result["commit"], "2".repeat(40));
        assert_eq!(result["profile"]["composer"]["base64"], "e30=");
        assert_eq!(result["profile"]["entry"]["state"], "absent");
    }

    #[test]
    fn composer_json_is_read_in_ranges_up_to_one_mebibyte_from_one_file() {
        use base64::Engine as _;
        let record = |value: Value| route_engine::StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        };
        let range = u64::from(COMPOSER_RANGE);
        let body = vec![b'x'; usize::try_from(range).expect("fits") + 5];
        let chunk = |k: u64, sha: &str| {
            let start = usize::try_from(k * range).expect("fits");
            let end = body
                .len()
                .min(start + usize::try_from(range).expect("fits"));
            record(
                json!({"state":"present","type":"file","size":body.len(),"sha256":sha,
                "content":{"offset":k * range,"base64":base64::engine::general_purpose::STANDARD.encode(&body[start..end])}}),
            )
        };
        let input = json!({"branch":"main", "rust_clone":{"repository":"https://git.test/example.git"},
            "direct_provisioning":{"user":"app","checkout":"/app","application":"/app",
                "home":{"path":"/home/app","state":"/var/lib/example/41"}}});
        let mut outputs = Outputs::from([(format!("{TARGET_COMPOSER}0"), chunk(0, "s"))]);
        let step = |k: u64| {
            Step::host(
                &format!("{TARGET_COMPOSER}{k}"),
                2,
                Action::FileRead,
                vec![],
                1,
                1,
            )
        };
        let second = order(&input, &step(1), &outputs)
            .expect("order")
            .expect("a second range");
        assert_eq!(second["content"]["offset"], range);
        assert!(
            order(&input, &step(2), &outputs).expect("order").is_none(),
            "nothing past the end of the file"
        );
        outputs.insert(format!("{TARGET_COMPOSER}1"), chunk(1, "s"));
        assert_eq!(
            composer_bytes(&outputs).expect("one file").expect("bytes"),
            body
        );
        outputs.insert(format!("{TARGET_COMPOSER}1"), chunk(1, "changed"));
        assert!(
            composer_bytes(&outputs).is_err(),
            "a range from another file is refused"
        );
        outputs.insert(format!("{TARGET_COMPOSER}0"),
            record(json!({"state":"present","type":"file","size":COMPOSER_MOST + 1,"sha256":"s","content":{"offset":0,"base64":""}})));
        assert!(
            composer_bytes(&outputs).is_err(),
            "larger than 1 MiB is refused"
        );
        outputs.insert(
            format!("{TARGET_COMPOSER}0"),
            record(json!({"state":"absent"})),
        );
        assert_eq!(composer_bytes(&outputs).expect("absent"), None);
        assert!(order(&input, &step(1), &outputs).expect("order").is_none());
    }
}

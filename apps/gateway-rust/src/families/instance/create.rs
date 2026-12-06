//! Receipt graph for the admitted non-nested development seed copy.

use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use crate::route_engine::{self, Outputs, Step, observation, text};

pub(crate) const KIND: &str = "instance.create";
pub(crate) const PLAN: &str = "instance.create.r1";
const VACANT: &str = "create-vacant";
const COPY: &str = "create-copy";
const COPY_READ: &str = "create-copy-read";
const ACL: &str = "create-acl";
const ROOT: &str = "create-root";
const NIC: &str = "create-nic";
const PROXY: &str = "create-proxy";
const POOL: &str = "create-pool";
const MANIFEST: &str = "create-manifest";
const PREPARED: &str = "create-prepared";
const BOOT: &str = "create-boot";
const FETCH: &str = "create-fetch";
const BUNDLE: &str = "create-bundle";
const BUNDLE_PUSH: &str = "create-bundle-push";
const BUNDLE_IMPORT: &str = "create-bundle-import";
const CHECKOUT: &str = "create-checkout";
const CHECKOUT_MARK: &str = "create-checkout-mark";
const WORKTREE: &str = "create-worktree";
const ENV_READ: &str = "create-environment-read";
const ENV_MERGE: &str = "create-environment-merge";
const CONN_PROBE: &str = "create-conn-environment";
const CONN_PROJECT: &str = "create-conn-project";
const SESSION_SCOPES: [&str; 7] = [
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];
const GATEWAY_SESSION: &str = "create-conn-gateway-session";
const SWAMP_SESSION: &str = "create-conn-swamp-session";

fn invalid() -> laravel::Error {
    route_engine::invalid("instance.create_plan_invalid")
}

fn container(input: &Value) -> &Value {
    &input["direct_provisioning"]["container"]
}

fn target(c: &Value) -> Value {
    json!({"instance":{"project":c["project"],"name":c["name"]}})
}

fn instance(c: &Value) -> Value {
    json!({"project":c["project"],"name":c["name"],"timeout_seconds":60})
}

fn items(input: &Value) -> laravel::Result<&[Value]> {
    input["rust_create"]["prepare"]
        .as_array()
        .filter(|items| items.len() <= 150)
        .map(Vec::as_slice)
        .ok_or_else(invalid)
}

fn preparation_action(item: &Value) -> laravel::Result<Action> {
    match item["type"].as_str() {
        Some("json") => Ok(Action::JsonEnsure),
        Some("file" | "directory" | "link") => Ok(Action::FileEnsure),
        Some("listing" | "bundle-digest") => Ok(Action::FileRead),
        Some("trust-bundle" | "trust-nss") => Ok(Action::CaTrustEnsure),
        _ => Err(invalid()),
    }
}

fn host(graph: &mut Vec<Step>, node: i64, name: &str, action: Action, after: &[&str]) {
    graph.push(Step::host(
        name,
        node,
        action,
        after.iter().map(|name| (*name).into()).collect(),
        180_000,
        30_000,
    ));
}

pub(crate) fn build(input: &Value) -> laravel::Result<Vec<Step>> {
    let c = container(input);
    let node = input["rust_create"]["node_id"]
        .as_i64()
        .filter(|node| *node > 0)
        .ok_or_else(invalid)?;
    let clone = &c["clone"];
    let t3 = &clone["t3"];
    if c["project"] != "orbit-instances"
        || input["route_id"].is_number()
        || c["inner_volume"].is_object()
        || clone["fleet"] == true
        || clone["ci_hold"].is_object()
        || c["branch_selection"].is_object()
        || c["node_services"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        || text(c, "name")? == text(clone, "source")?
    {
        return Err(invalid());
    }
    text(clone, "snapshot")?;
    text(t3, "condition")?;
    let firewall = c["firewall"].as_array().ok_or_else(invalid)?;
    if firewall.len() > 16 {
        return Err(invalid());
    }

    let mut graph = Vec::new();
    host(&mut graph, node, POOL, Action::IncusPoolRead, &[]);
    host(&mut graph, node, VACANT, Action::IncusInstanceRead, &[]);
    host(
        &mut graph,
        node,
        COPY,
        Action::IncusInstanceEnsure,
        &[POOL, VACANT],
    );
    host(
        &mut graph,
        node,
        COPY_READ,
        Action::IncusInstanceRead,
        &[COPY],
    );
    host(&mut graph, node, MANIFEST, Action::FileRead, &[COPY_READ]);
    graph.push(Step::local(
        "create-check-seed",
        "create.seed.check",
        vec![COPY_READ.into(), MANIFEST.into()],
        30_000,
    ));
    host(
        &mut graph,
        node,
        ACL,
        Action::IncusAclEnsure,
        &["create-check-seed"],
    );
    host(
        &mut graph,
        node,
        ROOT,
        Action::IncusDeviceEnsure,
        &["create-check-seed"],
    );
    host(&mut graph, node, NIC, Action::IncusDeviceEnsure, &[ACL]);
    host(&mut graph, node, PROXY, Action::IncusDeviceEnsure, &[NIC]);
    for (index, _) in firewall.iter().enumerate() {
        host(
            &mut graph,
            node,
            &format!("create-firewall-{index}"),
            Action::UfwEnsureRule,
            &[PROXY],
        );
    }

    host(
        &mut graph,
        node,
        FETCH,
        Action::GitFetch,
        &["create-check-seed"],
    );
    host(
        &mut graph,
        node,
        "create-bundle-folder",
        Action::FileEnsure,
        &[FETCH],
    );
    host(
        &mut graph,
        node,
        BUNDLE,
        Action::GitBundleEnsure,
        &["create-bundle-folder"],
    );

    host(
        &mut graph,
        node,
        "create-machine-id",
        Action::FileEnsure,
        &["create-check-seed"],
    );
    let entries = items(input)?;
    if entries
        .last()
        .is_none_or(|item| item["path"] != t3["condition"] || item["type"] != "file")
    {
        return Err(invalid());
    }
    let mut previous = "create-machine-id".to_owned();
    for (index, item) in entries.iter().enumerate() {
        let name = format!("create-prepare-{index}");
        host(
            &mut graph,
            node,
            &name,
            preparation_action(item)?,
            &[&previous],
        );
        previous = name;
    }
    let mut joins = vec![previous, ROOT.into(), PROXY.into()];
    joins.extend((0..firewall.len()).map(|index| format!("create-firewall-{index}")));
    graph.push(Step::host(
        "create-read-prepared",
        node,
        Action::IncusInstanceRead,
        joins,
        30_000,
        10_000,
    ));
    graph.push(Step::local(
        PREPARED,
        "create.prepared",
        vec!["create-read-prepared".into()],
        30_000,
    ));
    host(
        &mut graph,
        node,
        BOOT,
        Action::IncusInstanceEnsure,
        &[PREPARED],
    );
    host(
        &mut graph,
        node,
        "create-read-running",
        Action::IncusInstanceRead,
        &[BOOT],
    );
    host(
        &mut graph,
        node,
        "create-hostname",
        Action::HostnameEnsure,
        &["create-read-running"],
    );
    host(
        &mut graph,
        node,
        "create-hosts-read",
        Action::FileRead,
        &["create-hostname"],
    );
    host(
        &mut graph,
        node,
        "create-hostname-aliases",
        Action::FileLineEnsure,
        &["create-hosts-read"],
    );
    host(
        &mut graph,
        node,
        "create-private-hosts",
        Action::FileLineEnsure,
        &["create-hostname-aliases"],
    );
    host(
        &mut graph,
        node,
        BUNDLE_PUSH,
        Action::FileEnsure,
        &[BUNDLE, "create-private-hosts"],
    );
    host(
        &mut graph,
        node,
        BUNDLE_IMPORT,
        Action::GitFetch,
        &[BUNDLE_PUSH],
    );
    host(
        &mut graph,
        node,
        CHECKOUT,
        Action::GitCheckout,
        &[BUNDLE_IMPORT],
    );
    host(
        &mut graph,
        node,
        WORKTREE,
        Action::GitWorktreeRead,
        &[CHECKOUT],
    );
    graph.push(Step::local(
        "create-check-worktree",
        "create.worktree.check",
        vec![WORKTREE.into()],
        30_000,
    ));
    host(
        &mut graph,
        node,
        CHECKOUT_MARK,
        Action::FileEnsure,
        &["create-check-worktree"],
    );
    host(
        &mut graph,
        node,
        "create-bundle-remove-guest",
        Action::FileEnsure,
        &[CHECKOUT_MARK],
    );
    host(
        &mut graph,
        node,
        "create-bundle-remove-host",
        Action::FileEnsure,
        &["create-bundle-remove-guest"],
    );
    host(
        &mut graph,
        node,
        ENV_READ,
        Action::FileRead,
        &[CHECKOUT_MARK],
    );
    host(
        &mut graph,
        node,
        ENV_MERGE,
        Action::DotenvGuestMerge,
        &[ENV_READ],
    );
    host(
        &mut graph,
        node,
        "create-exclude-env",
        Action::FileLineEnsure,
        &[ENV_MERGE],
    );
    host(
        &mut graph,
        node,
        "create-conn-unit",
        Action::SystemdUnitEnsure,
        &["create-exclude-env"],
    );
    graph.push(Step::host(
        CONN_PROBE,
        node,
        Action::HttpProbe,
        vec!["create-conn-unit".into()],
        30_000,
        3_000,
    ));
    host(
        &mut graph,
        node,
        CONN_PROJECT,
        Action::ConnProjectEnsure,
        &[CONN_PROBE],
    );
    host(
        &mut graph,
        node,
        GATEWAY_SESSION,
        Action::ConnGuestSessionIssue,
        &[CONN_PROJECT],
    );
    host(
        &mut graph,
        node,
        SWAMP_SESSION,
        Action::ConnGuestSessionIssue,
        &[GATEWAY_SESSION],
    );
    graph.push(Step::local(
        "create-check-conn",
        "create.conn.check",
        vec![GATEWAY_SESSION.into(), SWAMP_SESSION.into()],
        30_000,
    ));
    host(
        &mut graph,
        node,
        "create-stop-failed",
        Action::IncusInstanceEnsure,
        &[COPY],
    );
    host(
        &mut graph,
        node,
        "create-discard-bundle-guest",
        Action::FileEnsure,
        &[BUNDLE_PUSH],
    );
    host(
        &mut graph,
        node,
        "create-discard-bundle-host",
        Action::FileEnsure,
        &[BUNDLE],
    );
    route_engine::validate(&graph)?;
    Ok(graph)
}

fn device(c: &Value, name: &str, config: Value) -> Value {
    json!({"project":c["project"],"instance":c["name"],"device":name,
        "state":"present","timeout_ms":60_000,"config":config})
}

pub(crate) fn order(input: &Value, step: &Step, outputs: &Outputs) -> laravel::Result<Value> {
    let c = container(input);
    let clone = &c["clone"];
    let t3 = &clone["t3"];
    let at = target(c);
    Ok(match step.name.as_str() {
        POOL => json!({"pool":c["root_disk_pool"],"timeout_ms":10_000}),
        COPY => {
            let pool = observation(outputs, POOL)?;
            if observation(outputs, VACANT)?["state"] != "absent"
                || !matches!(pool["driver"].as_str(), Some("btrfs" | "zfs"))
            {
                return Err(invalid());
            }
            let mut placed = instance(c);
            placed["state"] = json!("stopped");
            placed["source"] = json!({"project":c["project"],"instance":clone["source"],"snapshot":clone["snapshot"]});
            placed["config"] = c["config"].clone();
            placed["inherit_snapshot_settings"] = json!(true);
            placed
        }
        VACANT => instance(c),
        COPY_READ | "create-read-prepared" | "create-read-running" => {
            let mut read = instance(c);
            read["expanded"] = json!(true);
            read["devices"] = json!(true);
            read
        }
        "create-machine-id" => {
            let copy = observation(outputs, COPY_READ)?;
            let id = text(&copy["config"], "volatile.uuid")?.replace('-', "");
            if id.len() != 32
                || !id
                    .bytes()
                    .all(|byte| matches!(byte,b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(invalid());
            }
            json!({"at":at,"state":"file","path":"/etc/machine-id","content":route_engine::blob(&format!("{id}\n")),
                "owner":{"uid":0,"gid":0,"mode":"0444"}})
        }
        MANIFEST => {
            json!({"at":at,"path":"/etc/orbit/seed-manifest.json","content":{"offset":0,"length":32_768}})
        }
        ACL => {
            let spec = &c["acl_rules"];
            json!({"project":c["project"],"name":c["acl"],"state":"present","timeout_ms":60_000,
                "description":spec["description"],"ingress":spec["ingress"],"egress":spec["egress"]})
        }
        ROOT => {
            let pool = observation(outputs, POOL)?;
            let mut config = json!({"type":"disk","path":"/","pool":c["root_disk_pool"]});
            if pool["driver"] == "zfs" {
                config["size"] = c["root_disk_size"].clone();
            }
            device(c, "root", config)
        }
        NIC => {
            let copied = observation(outputs, COPY_READ)?;
            let mut nic = copied["expanded_devices"]["eth0"].clone();
            if nic["type"] != "nic" || nic["network"] != c["network"] {
                return Err(invalid());
            }
            nic["ipv4.address"] = c["address"].clone();
            nic["security.acls"] = json!(format!("{},{}", text(c, "nic_acl")?, text(c, "acl")?));
            nic["security.ipv4_filtering"] = json!("true");
            nic["security.mac_filtering"] = json!("true");
            nic["security.acls.default.egress.action"] = json!("reject");
            nic["security.acls.default.ingress.action"] = json!("reject");
            device(c, "eth0", nic)
        }
        PROXY => device(
            c,
            text(t3, "device")?,
            json!({"type":"proxy","nat":"true",
                "listen":format!("tcp:{}:{}", text(t3,"listen")?, number(&t3["port"])?),
                "connect":format!("tcp:{}:{}", text(c,"address")?, number(&t3["internal_port"])?)}),
        ),
        FETCH => {
            let branch = text(c, "branch")?;
            let mut source = json!({"url":c["repository"]});
            let digest = &input["rust_create"]["credential_sha256"];
            if digest.is_string() {
                source["private_credential"] = json!({"blob":{"sha256":digest}});
            }
            json!({"repository":c["mirror"],"ref":format!("refs/heads/{branch}"),
                "into":format!("refs/remotes/origin/{branch}"),"source":{"url":source},"create":true})
        }
        "create-bundle-folder" => {
            if fetched(outputs)?.is_none() {
                return Ok(Value::Null);
            }
            let path = bundle_path(input)?;
            let (folder, _) = path.rsplit_once('/').ok_or_else(invalid)?;
            json!({"state":"directory","path":folder,"owner":route_engine::owner("root","root","0700")})
        }
        BUNDLE => {
            let Some(commit) = fetched(outputs)? else {
                return Ok(Value::Null);
            };
            let branch = text(c, "branch")?;
            if !commit_id(commit.as_str()) {
                return Err(invalid());
            }
            json!({"repository":c["mirror"],"ref":format!("refs/remotes/origin/{branch}"),
                "path":bundle_path(input)?, "mode":"0600"})
        }
        BUNDLE_PUSH => {
            if fetched(outputs)?.is_none() {
                return Ok(Value::Null);
            }
            let bundle = observation(outputs, BUNDLE)?;
            let path = bundle_path(input)?;
            if bundle["path"] != path
                || bundle["heads"][0]["commit"].as_str() != fetched(outputs)?.as_deref()
            {
                return Err(invalid());
            }
            json!({"at":at,"state":"file","path":guest_bundle_path(input)?,"owner":{"uid":2750,"gid":2750,"mode":"0600"},
                "source_sha256":text(&bundle,"sha256")?, "content":{"node_file":path}})
        }
        BUNDLE_IMPORT => {
            if fetched(outputs)?.is_none() {
                return Ok(Value::Null);
            }
            let branch = text(c, "branch")?;
            json!({"at":git_target(c), "repository":c["workspace"],"ref":format!("refs/remotes/origin/{branch}"),
                "into":format!("refs/remotes/origin/{branch}"),"source":{"bundle":{"path":guest_bundle_path(input)?}}})
        }
        CHECKOUT => {
            let commit = expected_commit(input, outputs)?;
            if fetched(outputs)?.is_some()
                && observation(outputs, BUNDLE_IMPORT)?["commit"] != commit
            {
                return Err(invalid());
            }
            json!({"at":git_target(c),"worktree":c["workspace"],"branch":c["branch"],
                "start":commit,"recreate":true})
        }
        WORKTREE => {
            json!({"at":git_target(c),"worktree":c["workspace"],"counts_only":true,"renames":true})
        }
        CHECKOUT_MARK => json!({"at":at,"state":"file","path":"/var/lib/orbit/workspace-checkout",
            "owner":{"uid":0,"gid":0,"mode":"0600"}, "content":route_engine::blob(&format!(
                "{}\n",json!({"instance_id":input["instance_id"],"commit":expected_commit(input,outputs)?}))) }),
        "create-bundle-remove-guest"
        | "create-bundle-remove-host"
        | "create-discard-bundle-guest"
        | "create-discard-bundle-host" => {
            if fetched(outputs)?.is_none() {
                return Ok(Value::Null);
            }
            let mut remove = json!({"state":"absent","path":bundle_path(input)?});
            if step.name.ends_with("-guest") {
                remove["at"] = at;
                remove["path"] = json!(guest_bundle_path(input)?);
            }
            remove
        }
        ENV_READ => json!({"at":at,"path":c["environment_file"]}),
        ENV_MERGE => {
            let held = observation(outputs, ENV_READ)?;
            let mut merged = json!({"at":at,"path":c["environment_file"],"uid":2750,
                "gid":c["workspace_ids"]["group"],"merge":input["environment_clone"],
                "content":{"blob":{"sha256":text(&input["rust_create"],"environment_sha256")?}}});
            match held["state"].as_str() {
                Some("absent") => {}
                Some("present") if held["type"] == "file" => {
                    merged["from_sha256"] = json!(text(&held, "sha256")?);
                }
                _ => return Err(invalid()),
            }
            merged
        }
        "create-exclude-env" => {
            let workspace = text(c, "workspace")?;
            let relative = text(c, "environment_file")?
                .strip_prefix(workspace)
                .and_then(|path| path.strip_prefix('/'))
                .ok_or_else(invalid)?;
            if relative.is_empty() {
                return Err(invalid());
            }
            let mut line = String::from("/");
            for char in relative.chars() {
                if "\\*?[".contains(char) {
                    line.push('\\');
                }
                line.push(char);
            }
            json!({"at":at,"path":format!("{workspace}/.git/info/exclude"),"state":"present","line":line})
        }
        "create-conn-unit" => json!({"at":at,"unit":t3["unit"],"state":"running","enabled":true,
            "strict":true,"reset_failed":true,"budget_ms":30_000}),
        CONN_PROBE => json!({"at":at,"url":format!(
            "http://127.0.0.1:{}/.well-known/t3/environment", number(&t3["internal_port"])?),
            "budget_ms":3_000,"answer":"body","account":{"uid":2750,"gid":2750}}),
        CONN_PROJECT => json!({"at":at,"workspace":c["workspace"],"title":t3["title"],
            "server":conn_target(c,outputs)?,"marker":t3["project_mark"]}),
        GATEWAY_SESSION | SWAMP_SESSION => {
            let mut target = conn_target(c, outputs)?;
            let (peer, label) = if step.name == GATEWAY_SESSION {
                ("gateway", "Orbit Gateway")
            } else {
                ("swamp", "Orbit Swamp")
            };
            target["at"] = at;
            target["verify_port"] = t3["internal_port"].clone();
            target["session"] = json!({"label":label,"subject":format!("instance-create-{}-{peer}", input["instance_id"]),
                "scopes":SESSION_SCOPES, "ttl":"30d",
                "seal_to": input["rust_create"]["seal_to"]});
            target
        }
        "create-hostname" => json!({"at":at,"hostname":text(&c["machine_name"],"hostname")?}),
        "create-hosts-read" => json!({"at":at,"path":"/etc/hosts"}),
        "create-hostname-aliases" => {
            let hostname = text(&c["machine_name"], "hostname")?;
            let alias = hostname.split('.').next().ok_or_else(invalid)?;
            let mut names = Vec::new();
            for name in [hostname, alias, text(c, "name")?] {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            let hosts = observation(outputs, "create-hosts-read")?;
            if hosts["state"] != "present" || hosts["type"] != "file" {
                return Err(invalid());
            }
            json!({"at":at,"path":"/etc/hosts","state":"present","first_key":"127.0.1.1",
                "from_sha256":text(&hosts,"sha256")?, "line":format!("127.0.1.1\t{}", names.join(" "))})
        }
        "create-private-hosts" => {
            let names = match c.get("private_names") {
                Some(rows) => rows.as_array().ok_or_else(invalid)?.as_slice(),
                None => &[],
            };
            let mut block =
                json!({"begin":"# BEGIN Orbit private names","end":"# END Orbit private names"});
            if !names.is_empty() {
                let lines = names
                    .iter()
                    .map(|name| Ok(format!("{} {}", text(name, "host")?, text(name, "name")?)))
                    .collect::<laravel::Result<Vec<_>>>()?;
                block["lines"] = json!(lines);
            }
            json!({"at":at,"path":"/etc/hosts","state":if names.is_empty() {"absent"} else {"present"},"block":block})
        }
        "create-stop-failed" => {
            let mut stop = instance(c);
            stop["state"] = json!("stopped");
            stop["force"] = json!(true);
            stop
        }
        BOOT => {
            let mut boot = instance(c);
            boot["state"] = json!("running");
            boot["unshift"] = json!({"project":c["project"],"instance":clone["source"]});
            boot
        }
        name if name.starts_with("create-firewall-") => {
            let index = suffix(name, "create-firewall-")?;
            let row = &c["firewall"][index];
            if row["rule"] != "allow" || row["proto"] != "tcp" || row["route"] != "yes" {
                return Err(invalid());
            }
            json!({"action":"allow", "ensure":"present", "route":true, "protocol":"tcp",
                "interface_in":row["interface_in"],"interface_out":row["interface_out"],"source":row["from_ip"],
                "destination":row["to_ip"],"port":row["to_port"],"comment":row["comment"]})
        }
        name if name.starts_with("create-prepare-") => {
            let item = items(input)?
                .get(suffix(name, "create-prepare-")?)
                .ok_or_else(invalid)?;
            let mut command = item["input"].clone();
            if !command.is_object() || command["path"] != item["path"] {
                return Err(invalid());
            }
            command["at"] = at;
            if matches!(item["type"].as_str(), Some("trust-bundle" | "json"))
                && item["from_step"].is_string()
            {
                let read = observation(outputs, text(item, "from_step")?)?;
                if read["state"] == "present" {
                    command["from_sha256"] = json!(text(&read, "sha256")?);
                } else if item["type"] == "trust-bundle" {
                    return Err(invalid());
                }
            }
            command
        }
        _ => return Err(invalid()),
    })
}

fn suffix(value: &str, prefix: &str) -> laravel::Result<usize> {
    value
        .strip_prefix(prefix)
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)
}

fn number(value: &Value) -> laravel::Result<u64> {
    value
        .as_u64()
        .filter(|value| *value > 0 && *value <= u64::from(u16::MAX))
        .ok_or_else(invalid)
}

pub(crate) fn check_seed(input: &Value, outputs: &Outputs) -> laravel::Result<()> {
    use base64::Engine as _;
    let c = container(input);
    let clone = &c["clone"];
    let copied = observation(outputs, COPY_READ)?;
    let expected = format!(
        "{}/{}/{}",
        text(c, "project")?,
        text(clone, "source")?,
        text(clone, "snapshot")?
    );
    if copied["state"] != "present"
        || copied["status"] != "Stopped"
        || copied["type"] != "container"
        || copied["ephemeral"] != false
        || copied["config"]["user.source_snapshot"] != expected
    {
        return Err(invalid());
    }
    let read = observation(outputs, MANIFEST)?;
    if read["state"] != "present"
        || read["type"] != "file"
        || read["size"] != read["content"]["length"]
    {
        return Err(invalid());
    }
    let body = base64::engine::general_purpose::STANDARD
        .decode(text(&read["content"], "base64")?)
        .map_err(|_| invalid())?;
    let manifest: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
    let admitted = &input["rust_create"]["seed"];
    if manifest["workspace_clean"] != true
        || manifest["services_digest"] != admitted["services_digest"]
        || !manifest["services_digest"].is_string()
        || !manifest["files"].is_object()
        || manifest["units"] != json!([])
        || (admitted["app_account_digest"].is_string()
            && manifest["files"][text(admitted, "app_account")?]["sha256"]
                != admitted["app_account_digest"])
    {
        return Err(invalid());
    }
    Ok(())
}

fn git_target(container: &Value) -> Value {
    json!({"instance":{"project":container["project"],"name":container["name"]},"user":"agent"})
}

fn bundle_path(input: &Value) -> laravel::Result<String> {
    let path = text(&input["rust_create"], "bundle")?;
    if !path.starts_with("/var/lib/orbit/app-instance-sources/")
        || !path.ends_with("/source.bundle")
        || path.contains("..")
    {
        return Err(invalid());
    }
    Ok(path.to_owned())
}

fn commit_id(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9' | b'a'..=b'f'))
}

fn fetched(outputs: &Outputs) -> laravel::Result<Option<String>> {
    let receipt = observation(outputs, FETCH)?;
    match receipt.get("commit") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(commit)) if commit_id(commit) => Ok(Some(commit.clone())),
        _ => Err(invalid()),
    }
}

fn expected_commit(input: &Value, outputs: &Outputs) -> laravel::Result<String> {
    let value =
        fetched(outputs)?.unwrap_or(text(&container(input)["clone"], "seed_commit")?.to_owned());
    commit_id(&value).then_some(value).ok_or_else(invalid)
}

pub(crate) fn check_worktree(input: &Value, outputs: &Outputs) -> laravel::Result<()> {
    let c = container(input);
    let read = observation(outputs, WORKTREE)?;
    if read["state"] != "present"
        || read["toplevel"] != c["workspace"]
        || read["branch"] != c["branch"]
        || read["head"] != expected_commit(input, outputs)?
    {
        return Err(invalid());
    }
    Ok(())
}

fn guest_bundle_path(input: &Value) -> laravel::Result<String> {
    let id = input["instance_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(invalid)?;
    Ok(format!("/tmp/orbit-workspace-{id}.bundle"))
}

fn conn_target(container: &Value, outputs: &Outputs) -> laravel::Result<Value> {
    let probe = observation(outputs, CONN_PROBE)?;
    let environment: Value = serde_json::from_str(text(&probe, "body")?).map_err(|_| invalid())?;
    let t3 = &container["clone"]["t3"];
    Ok(
        json!({"binary":t3["t3"],"home":"/home/agent/.t3","uid":2750,"gid":2750,
        "environment_id":text(&environment,"environmentId")?,"resolve_links":true}),
    )
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[test]
    fn seeded_create_checks_the_copy_before_network_and_joins_preparation_before_boot() {
        let commit = "1".repeat(40);
        let input = json!({
            "instance_id":4,
            "direct_provisioning":{"container":{
                "project":"orbit-instances","name":"instance-4","root_disk_pool":"inner",
                "clone":{"source":"instance-3","snapshot":"seed","seed_commit":commit,
                    "t3":{"condition":"/etc/orbit/instance.env"}},
                "firewall":[],
                "workspace":"/srv/workspace", "branch":"main"
            }},
            "rust_create":{
                "node_id":1, "seed":{"services_digest":"test-digest"},
                "prepare":[{"type":"file","path":"/etc/orbit/instance.env",
                    "input":{"state":"file","path":"/etc/orbit/instance.env"}}],
            }
        });
        let graph = build(&input).expect("graph");
        let step = |name| graph.iter().find(|step| step.name == name).expect("step");
        assert_eq!(step(COPY).after, [POOL, VACANT]);
        assert_eq!(step("create-check-seed").after, [COPY_READ, MANIFEST]);
        assert_eq!(step(BOOT).after, [PREPARED]);
        assert!(
            step("create-read-prepared")
                .after
                .contains(&"create-prepare-0".to_owned())
        );
        assert_eq!(step(WORKTREE).after, [CHECKOUT]);
        assert_eq!(step(ENV_MERGE).after, [ENV_READ]);
        assert_eq!(step(SWAMP_SESSION).after, [GATEWAY_SESSION]);

        let record = |value: Value| route_engine::StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        };
        use base64::Engine as _;
        let manifest =
            json!({"workspace_clean":true,"services_digest":"test-digest","files":{},"units":[]})
                .to_string();
        let outputs = Outputs::from([
            (POOL.into(), record(json!({"driver":"btrfs"}))),
            (VACANT.into(), record(json!({"state":"absent"}))),
            (
                MANIFEST.into(),
                record(
                    json!({"state":"present","type":"file","size":manifest.len(),
                "content":{"length":manifest.len(),"base64":base64::engine::general_purpose::STANDARD.encode(manifest)}}),
                ),
            ),
            (
                COPY_READ.into(),
                record(
                    json!({"state":"present","status":"Stopped","type":"container","ephemeral":false,
                "config":{"user.source_snapshot":"orbit-instances/instance-3/seed"}}),
                ),
            ),
            (FETCH.into(), record(json!({"commit":null}))),
            (
                WORKTREE.into(),
                record(
                    json!({"state":"present","head":commit,"branch":"main","toplevel":"/srv/workspace"}),
                ),
            ),
        ]);
        check_seed(&input, &outputs).expect("source");
        check_worktree(&input, &outputs).expect("workspace");
        let copy = order(&input, step(COPY), &outputs).expect("copy order");
        assert_eq!(copy["source"]["snapshot"], "seed");
        assert_eq!(
            order(&input, step(BUNDLE), &outputs).expect("seed-only skip"),
            Value::Null
        );
        let mark = order(&input, step(CHECKOUT_MARK), &outputs).expect("workspace mark");
        assert_eq!(mark["owner"]["mode"], "0600");
    }
}

fn check_prepared(input: &Value, outputs: &Outputs) -> laravel::Result<()> {
    let c = container(input);
    let cloned = observation(outputs, "create-read-prepared")?;
    let t3 = &c["clone"]["t3"];
    let devices = &cloned["expanded_devices"];
    let nic = &devices["eth0"];
    let proxy = &devices[text(t3, "device")?];
    if cloned["status"] != "Stopped"
        || devices["root"]["pool"] != c["root_disk_pool"]
        || nic["network"] != c["network"]
        || nic["ipv4.address"] != c["address"]
        || nic["security.acls"] != format!("{},{}", text(c, "nic_acl")?, text(c, "acl")?)
        || nic["security.ipv4_filtering"] != "true"
        || nic["security.mac_filtering"] != "true"
        || proxy["type"] != "proxy"
        || proxy["nat"] != "true"
        || proxy["listen"] != format!("tcp:{}:{}", text(t3, "listen")?, number(&t3["port"])?)
        || proxy["connect"]
            != format!(
                "tcp:{}:{}",
                text(c, "address")?,
                number(&t3["internal_port"])?
            )
    {
        return Err(invalid());
    }
    Ok(())
}

pub(in crate::families) fn report(input: &Value, outputs: &Outputs) -> laravel::Result<Value> {
    let gateway = observation(outputs, GATEWAY_SESSION)?;
    let swamp = observation(outputs, SWAMP_SESSION)?;
    let probe = observation(outputs, CONN_PROBE)?;
    let environment: Value = serde_json::from_str(text(&probe, "body")?).map_err(|_| invalid())?;
    if gateway["session_id"] == swamp["session_id"]
        || gateway["scopes"] != json!(SESSION_SCOPES)
        || swamp["scopes"] != gateway["scopes"]
        || gateway["sealed"].as_str().is_none()
        || swamp["sealed"].as_str().is_none()
    {
        return Err(invalid());
    }
    let commit = expected_commit(input, outputs)?;
    let mut result = json!({
        "ready":true, "instance_id":input["instance_id"], "commit":commit,
        "environment":observation(outputs,ENV_MERGE)?, "route_publication":"deferred",
        "t3":{"environment_id":text(&environment,"environmentId")?,
            "server_version":text(&environment,"serverVersion")?},
    });
    if container(input)["clone"]["seed_commit"] == commit {
        result["services"] = json!("seed");
    }
    Ok(result)
}

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(crate::families::receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(crate::families::receipt_plan::on_receipt(node, line)),
};

pub(crate) async fn plan(
    laravel::axum::Json(input): laravel::axum::Json<Value>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    qualified_steps(&input).await.map(laravel::axum::Json)
}

pub(crate) async fn qualified_steps(
    input: &Value,
) -> Result<Value, laravel::axum::http::StatusCode> {
    use laravel::axum::http::StatusCode;
    let graph = build(input).map_err(|_| StatusCode::PRECONDITION_FAILED)?;
    let first = graph.first().ok_or(StatusCode::PRECONDITION_FAILED)?;
    let report = crate::engine::node_report(first.node_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let has = |group, value| {
        report[group]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == value))
    };
    for action in graph
        .iter()
        .filter(|step| step.node_id > 0)
        .map(|step| step.action.as_str())
    {
        if !has("actions", action) || !has("node_targets", action) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
    }
    for feature in [
        "incus.instance.ensure_config",
        "incus.instance.inherit_snapshot_settings",
        "incus.instance.unshift",
        "incus.instance.read_devices",
        "ufw.ensure_rule_tuple",
        "ufw.ensure_rule_fenced",
        "git.fetch.private_credential",
        "git.checkout.recreate",
        "git.worktree.counts_only",
        "git.worktree.renames",
        "git.at_safe_directory",
        "file.ensure.link_at",
        "file.ensure.private_at",
        "file.read_entries_at",
        "ca.trust.ensure_guest_bundle",
        "ca.trust.ensure_guest_nss",
        "json.ensure_stopped",
        "file.line.ensure_at",
        "file.line.ensure_first_key",
        "hostname.ensure_at",
        "systemd.unit.ensure_at",
        "http.probe.at",
        "http.probe.guest_account",
        "conn.project.guest",
        "conn.guest_session.verify",
    ] {
        if !has("features", feature) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
    }
    let body = graph
        .iter()
        .map(|step| {
            let mode = match step.action.parse::<Action>() {
                _ if step.node_id == 0 => "local",
                Ok(action) if action.read_only() => "read",
                Ok(
                    Action::GitFetch
                    | Action::GitBundleEnsure
                    | Action::GitCheckout
                    | Action::ConnGuestSessionIssue
                    | Action::DotenvGuestMerge,
                ) => "output",
                _ => "applied",
            };
            let cleanup = match step.name.as_str() {
                "create-stop-failed" => Some(COPY),
                "create-discard-bundle-guest" => Some(BUNDLE_PUSH),
                "create-discard-bundle-host" => Some(BUNDLE),
                _ => None,
            };
            json!({"name":step.name,"node":step.node_id,"action":step.action,"target":step.target,
            "after":step.after,"budget_ms":step.budget_ms,"resend_ms":step.resend_ms,"mode":mode,
            "cleanup_after":cleanup})
        })
        .collect::<Vec<_>>();
    Ok(json!({"steps":body}))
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
    let mode = text(spec, "create")?;
    let graph_step = step.spec()?;
    if mode == "read" || mode == "local" {
        engine::schedule_deadline(
            operation,
            &step.name,
            step.sends,
            step.resend_at_ms.unwrap_or_default(),
        )
        .await?;
    }
    let result = if mode == "local" {
        let checked = match step.name.as_str() {
            "create-check-seed" => check_seed(plan, outputs),
            PREPARED => check_prepared(plan, outputs),
            "create-check-worktree" => check_worktree(plan, outputs),
            "create-check-conn" => report(plan, outputs).map(drop),
            _ => Err(invalid()),
        };
        match checked {
            Ok(()) => Receipt::Done(String::new()),
            Err(_) => Receipt::Failed {
                code: "instance.create_evidence_mismatch".into(),
            },
        }
    } else {
        let mut order = match order(plan, &graph_step, outputs) {
            Ok(Value::Null) => return record(operation, step, Receipt::Done(String::new())).await,
            Ok(order) => order,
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

use super::*;
use crate::route_engine::StepOutput;
use laravel::config::database::{ConnectionConfig, Database};
use laravel::db::DatabaseManager;

// Recorded from stock native run 27132167-f83c-4a45-9cf9-91485adb0dfc.
// Swamp SSH descriptors are omitted. Each phase stored identical leaves, nodes
// and root; restore those fields before invoking the worker API.
fn reference() -> (Value, Value, Outputs) {
    let capture: Value = serde_json::from_str(include_str!(
        "../../swamp/route-update/evidence/php-worker-inputs.json"
    ))
    .unwrap();
    let mut plan = capture["plan"].clone();
    for phase in ["publish", "app_url", "retire"] {
        plan[phase]["leaves"] = plan["leaves"].clone();
        plan[phase]["nodes"] = plan["nodes"].clone();
        plan[phase]["root_certificate"] = capture["root_certificate"].clone();
    }
    let mut outputs = Outputs::new();
    for (name, value) in capture["outputs"].as_object().unwrap() {
        if !name.starts_with("lasting-") {
            outputs.insert(
                name.clone(),
                StepOutput {
                    output: value.as_str().map(String::from),
                    done_ms: Some(1),
                },
            );
        }
    }
    outputs.insert(
        "current".into(),
        StepOutput {
            output: Some(current(&plan, &plan, "old.ru.test").unwrap()),
            done_ms: Some(1),
        },
    );
    (plan, capture["orders"].clone(), outputs)
}

// EngineContent uploads content to the target's KV bucket before signing; this
// replaces only its content payload with the digest used on the actual wire.
fn wire_blobs(v: &mut Value) {
    if let Some(content) = v.pointer("/blob/content").and_then(Value::as_str) {
        v["blob"] = json!({"sha256":digest(content)});
    } else if let Some(values) = v.as_object_mut() {
        for value in values.values_mut() {
            wire_blobs(value);
        }
    } else if let Some(values) = v.as_array_mut() {
        for value in values {
            wire_blobs(value);
        }
    }
}

#[test]
fn every_selected_host_input_matches_the_stock_signed_payload() {
    let (plan, mut orders, outputs) = reference();
    let steps = build(&plan).unwrap();
    let mut matched = 0;
    for step in &steps {
        if step.node_id == 0 {
            if ["account.check", "trust.check"].contains(&step.action.as_str()) {
                check(&plan, step, &outputs).unwrap();
            }
            continue;
        }
        let Some(mut value) = input(&plan, step, &outputs).unwrap() else {
            assert!(step.name.ends_with("-unlink-caddy"));
            assert!(orders.get(&step.name).is_none());
            continue;
        };
        // Account directory repair was added after the stock capture. The other orders still match it.
        if let Some((part, mode)) = [
            ("orbitdir", "0755"),
            ("certdir", "0755"),
            ("scopedir", "0755"),
            ("versions", "0700"),
            ("folder", "0700"),
        ]
        .into_iter()
        .find(|(part, _)| step.name.contains(&format!("-{part}-")))
        {
            let (phase_and_part, number) = step.name.rsplit_once('-').unwrap();
            let phase = phase_and_part.strip_suffix(&format!("-{part}")).unwrap();
            let leaf = &plan["leaves"][number.parse::<usize>().unwrap()];
            let scope = leaf["scope"].as_str().unwrap();
            let target = leaf["target"].as_str().unwrap();
            let home = "/home/orbit/.orbit";
            let (path, after) = match part {
                "orbitdir" => (home.to_owned(), "current"),
                "certdir" => (format!("{home}/certificates"), "orbitdir"),
                "scopedir" => (format!("{home}/certificates/{scope}"), "certdir"),
                "versions" => (format!("{home}/certificates/{scope}/versions"), "scopedir"),
                "folder" => (format!("{home}/certificates/{scope}/{target}"), "versions"),
                _ => unreachable!(),
            };
            assert_eq!(step.after, [format!("{phase}-{after}-{number}")]);
            assert_eq!(value["path"], path);
            assert_eq!(step.action, "file.ensure");
            assert_eq!(value["state"], "directory");
            assert_eq!(
                value["owner"],
                json!({"user":"orbit","group":"orbit","mode":mode})
            );
            if part == "folder" {
                let stock = orders.as_object_mut().unwrap().remove(&step.name).unwrap();
                assert_eq!(stock["input"]["path"], value["path"]);
                matched += 1;
            }
            continue;
        }
        wire_blobs(&mut value);
        let wire = orders.as_object_mut().unwrap().remove(&step.name).unwrap();
        assert_eq!(
            json!({"node":step.node_id.to_string(),"target":step.target,"action":step.action,"input":value}),
            wire,
            "{}",
            step.name
        );
        matched += 1;
    }
    assert_eq!(matched, 26);
    for (shared, redundant) in [
        ("site-2-account-0", "lasting-2-account-0"),
        ("site-2-read-trust", "lasting-2-read-trust"),
    ] {
        let (_, original, _) = reference();
        assert_eq!(
            original[shared],
            orders.as_object_mut().unwrap().remove(redundant).unwrap()
        );
    }
    assert!(orders.as_object().unwrap().is_empty());
}

fn find<'a>(steps: &'a [Step], name: &str) -> &'a Step {
    steps.iter().find(|step| step.name == name).unwrap()
}

#[test]
fn both_validations_use_their_own_expectations_and_gate_mutation() {
    let (mut plan, _, mut outputs) = reference();
    plan["retire"]["root_certificate"] = json!("a different root");
    let steps = build(&plan).unwrap();
    let trust = find(&steps, "site-2-trustcheck");
    let later = find(&steps, "lasting-2-trustcheck");
    assert_eq!(trust.after, later.after);
    assert_eq!(
        find(&steps, "site-2-accounts").after,
        find(&steps, "lasting-2-accounts").after
    );
    for name in ["csr-0", "csr-1"] {
        for check in [
            "site-2-accounts",
            "lasting-2-accounts",
            "site-2-trustcheck",
            "lasting-2-trustcheck",
        ] {
            assert!(find(&steps, name).after.contains(&check.to_owned()));
        }
    }
    check(&plan, trust, &outputs).unwrap();
    assert!(check(&plan, later, &outputs).is_err());
    outputs.get_mut("site-2-read-trust").unwrap().output =
        Some(json!({"state":"absent"}).to_string());
    check(&plan, later, &outputs).unwrap();
    outputs.get_mut("site-2-account-0").unwrap().output =
        Some(json!({"state":"absent"}).to_string());
    assert!(check(&plan, find(&steps, "lasting-2-accounts"), &outputs).is_err());
}

#[test]
fn different_accounts_require_distinct_orders() {
    let (mut plan, _, _) = reference();
    plan["publish"]["links"] =
        json!([{"node_id":2,"owner":"app","path":"/srv/link","target":"path"}]);
    plan["retire"]["nodes"]["2"]["account"] = json!("app");
    plan["cleanup"][0]["leaf"]["user"] = json!("app");
    plan["retire"]["links"] =
        json!([{"node_id":2,"owner":"third","path":"/srv/another","target":"path"}]);
    let steps = preflight(&plan, 2).unwrap();
    assert_eq!(
        find(&steps, "lasting-2-accounts").after,
        ["site-2-account-1", "lasting-2-account-1"]
    );
    assert_eq!(
        input(&plan, find(&steps, "lasting-2-account-1"), &Outputs::new()).unwrap(),
        Some(json!({"user":"third"}))
    );
}

#[test]
fn caddy_guards_and_live_sibling_selection() {
    let (plan, _, mut outputs) = reference();
    let mut fresh = plan.clone();
    fresh["retire"]["caddy"][0]["content"] = json!("changed after admission");
    assert!(current(&plan, &fresh, "old.ru.test").is_err());
    let steps = build(&plan).unwrap();
    let unlink = find(&steps, "site-2-unlink-caddy");
    assert!(input(&plan, unlink, &outputs).unwrap().is_none());
    outputs.get_mut("site-2-read-caddy").unwrap().output =
        Some(json!({"state":"present","type":"symlink"}).to_string());
    assert_eq!(
        input(&plan, unlink, &outputs).unwrap(),
        Some(json!({"state":"absent","path":CADDY}))
    );
    let apply = input(&plan, find(&steps, "site-2-caddy"), &outputs)
        .unwrap()
        .unwrap();
    assert!(apply["files"][0].get("from_sha256").is_none());
    let sites = [
        "new.ru.test",
        "z.ru.test",
        "*.ru.test",
        "a.ru.test",
        "old.ru.test",
    ]
    .map(str::to_owned);
    assert_eq!(
        sibling_probe(&sites, Some("10.232.0.2"), "old.ru.test", "new.ru.test").unwrap(),
        Some(json!({"address":"10.232.0.2","domain":"a.ru.test"}))
    );
    assert!(
        sibling_probe(&[], None, "old.ru.test", "new.ru.test")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn reservation_cutover_and_projection_share_the_callers_transaction() -> laravel::Result<()> {
    let db = DatabaseManager::new(&Database::default(), ".")
        .connect(ConnectionConfig::new("sqlite::memory:"))?;
    let mut tx = db.begin().await?;
    for sql in [
        "create table nodes(id integer primary key,tld text)",
        "create table node_roles(node_id integer,role text,status text)",
        "create table routes(id integer primary key,domain text unique,kind text,project_id integer,node_id integer,cluster_id integer,generation_basis_node_id integer,web_root text,provenance text,publication text,status text,replaces_route_id integer,replaced_by_route_id integer,replacement_step text,failed_step text,error_code text,sites_published integer,created_at text,updated_at text)",
        "create table instances(id integer primary key,node_id integer,status text,source_is_laravel integer,development_projection_pending integer,updated_at text)",
        "create table route_targets(route_id integer references routes(id) on delete cascade,instance_id integer,position integer,created_at text,updated_at text)",
        "create table websocket_app_targets(route_id integer)",
        "insert into nodes values(2,'ru.test')",
        "insert into node_roles values(2,'app-dev','active')",
        "insert into instances values(1,2,'active',0,1,null)",
        "insert into routes(id,domain,kind,node_id,provenance,publication,status,sites_published) values(1,'old.ru.test','app',2,'explicit','private','active',1)",
        "insert into route_targets(route_id,instance_id,position) values(1,1,0)",
    ] {
        tx.query(sql).statement().await?;
    }
    assert!(reserve(&mut tx, 1, "outside.example").await.is_err());
    let new = reserve(&mut tx, 1, "new.ru.test").await?;
    assert_eq!(new, 2);
    let intent = json!({"route_id":1,"result_route_id":new});
    assert_eq!(
        tx.query("select status from routes where id=1")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("active")
    );
    assert_eq!(
        tx.query("select instance_id from route_targets where route_id=2")
            .scalar::<i64>()
            .await?,
        Some(1)
    );
    let mut attempt = tx.begin().await?;
    failure(&mut attempt, &intent, "current", "route.publication_stale").await?;
    assert_eq!(
        attempt
            .query("select status from routes where id=2")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("pending")
    );
    failure(&mut attempt, &intent, "sign-0", "certificate.sign_failed").await?;
    assert_eq!(
        attempt
            .query("select status from routes where id=2")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("failed")
    );
    attempt.rollback().await?;
    cutover(&mut tx, &intent).await?;
    let mut attempt = tx.begin().await?;
    failure(&mut attempt, &intent, "withdraw-2-check", "failed").await?;
    assert_eq!(
        attempt
            .query("select status from routes where id=1")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("retiring")
    );
    assert_eq!(
        attempt
            .query("select status from routes where id=2")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("active")
    );
    attempt.rollback().await?;
    assert_eq!(
        settle(&mut tx, &intent).await?,
        json!({"ready":true,"route_id":2})
    );
    assert_eq!(
        tx.query("select count(*) from routes where domain='old.ru.test'")
            .scalar::<i64>()
            .await?,
        Some(0)
    );
    assert_eq!(
        tx.query("select development_projection_pending from instances where id=1")
            .scalar::<i64>()
            .await?,
        Some(0)
    );
    tx.rollback().await
}

#[test]
fn shared_pool_inputs_are_guarded_and_reload_uses_the_installed_content() {
    let (mut plan, _, mut outputs) = reference();
    let phase = &mut plan["publish"];
    let path = "/etc/php/8.5/fpm/pool.d/orbit-scopes.conf";
    phase["php_files"] = json!([{"node_id":2,"path":path,"content":"group=__ORBIT_NODE_GROUP__\nhome=/__ORBIT_NODE_HOME__\n","owner":"root"}]);
    phase["php_tests"] = json!([{"node_id":2,"argv":["/usr/sbin/php-fpm8.5","-t"]}]);
    phase["php_reloads"] = json!([{"node_id":2,"unit":"php8.5-fpm.service"}]);
    let steps = build(&plan).unwrap();
    let old = "b".repeat(64);
    outputs.insert(
        "site-2-read-pool-0".into(),
        StepOutput {
            output: Some(json!({"state":"present","type":"file","sha256":old}).to_string()),
            done_ms: Some(1),
        },
    );
    let install = input(&plan, find(&steps, "site-2-pools"), &outputs)
        .unwrap()
        .unwrap();
    let expected = "group=orbit\nhome=/home/orbit\n";
    assert_eq!(install["files"][0]["content"]["blob"]["content"], expected);
    assert_eq!(install["files"][0]["from_sha256"], old);
    assert_eq!(
        install["validators"],
        json!([{"kind":"php-fpm","version":"8.5"}])
    );
    let reload = input(&plan, find(&steps, "site-2-reload"), &outputs)
        .unwrap()
        .unwrap();
    assert_eq!(reload["files"][0]["from_sha256"], digest(expected));
    assert_eq!(
        reload["units"],
        json!([{"unit":"php8.5-fpm.service","load":"reload"}])
    );
    plan["publish"]["php_tests"] = json!([]);
    assert!(build(&plan).is_err());
}

#[test]
fn refuses_nonordinary_or_malformed_plans_before_binding() {
    let (plan, _, _) = reference();
    for (path, bad) in [
        ("/dns", json!([{"node_id":1}])),
        ("/retire/site_nodes", json!([3])),
        ("/publish/acl", json!([{"node_id":2}])),
        ("/app_url/url_lines", json!([{"node_id":2}])),
        ("/retire/leaf_indexes", json!([999])),
        ("/publish/leaf_indexes", json!([0, 0])),
    ] {
        let mut invalid = plan.clone();
        *invalid.pointer_mut(path).unwrap() = bad;
        assert!(build(&invalid).is_err(), "{path}");
    }
}

//! Gateway decisions for the signed tasks.sync graph bound by TaskSyncEngineFlow.
use serde_json::{Value, json};

use crate::engine::{StepRow, fail};

pub(super) const KIND: &str = "tasks.sync";
// not declared with local_plan!: the signed tasks.sync plan runs on the Node, not in the engine worker.
pub(super) const PLAN: &str = "tasks.sync.signed-v1";
const ROOT: &str = "/srv/workspace";
const SKIP: &str = "not needed";

pub(super) struct LocalFailure {
    pub code: String,
    pub detail: Option<&'static str>,
}

impl LocalFailure {
    fn new(code: &str, detail: &'static str) -> Self {
        Self {
            code: code.into(),
            detail: Some(detail),
        }
    }

    fn import(detail: &'static str) -> Self {
        Self::new("instance.sync_base_failed", detail)
    }

    fn invalid(step: &str) -> Self {
        Self {
            code: format!("engine.{step}_failed"),
            detail: None,
        }
    }
}

pub(super) struct Sync<'a> {
    pub input: &'a Value,
    pub steps: &'a [StepRow],
}

impl Sync<'_> {
    fn step(&self, name: &str) -> Option<&StepRow> {
        self.steps.iter().find(|step| step.name == name)
    }

    fn output(&self, name: &str) -> Value {
        self.step(name)
            .and_then(|step| step.output.as_deref())
            .and_then(|output| serde_json::from_str(output).ok())
            .unwrap_or(Value::Null)
    }

    fn answers(&self, name: &str) -> Value {
        self.output(name)
            .get("answers")
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn first_answer(&self, name: &str) -> laravel::Result<Value> {
        self.answers(name)
            .get(0)
            .cloned()
            .ok_or_else(|| fail("tasks.sync.answer_missing"))
    }

    pub fn needed(&self, name: &str) -> bool {
        let plan = self.output("plan");
        if (name.starts_with("drop-")
            || matches!(
                name,
                "scratch-absent"
                    | "scratch"
                    | "pin-read"
                    | "pin"
                    | "bundle"
                    | "gid"
                    | "guest-absent"
                    | "guest"
                    | "push"
                    | "import"
            ))
            && plan["bundled"] != true
        {
            return false;
        }
        if let Some((prefix, clear)) = cleanup(name) {
            return match clear {
                "pin-read" => self.output(&format!("{prefix}-mirror"))["state"] == "present",
                "unpin" => {
                    let name = format!("{prefix}-pin-read");
                    self.step(&name).and_then(|step| step.output.as_deref()) != Some(SKIP)
                        && self
                            .first_answer(&name)
                            .is_ok_and(|answer| !answer.is_null())
                }
                _ => true,
            };
        }
        match name {
            "move" => plan["changed"] == true,
            "approved" => self.approved_held(),
            _ => true,
        }
    }

    fn approved_held(&self) -> bool {
        let facts = self.answers("facts");
        !facts[4].is_null() && facts[4] != json!([])
    }

    pub fn order(&self, name: &str, digest: &Value) -> laravel::Result<Value> {
        let intent = self.input;
        let instance = intent["instance_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(|| fail("tasks.sync.target_invalid"))?;
        let copy = &intent["copy"];
        let workspace = &intent["workspace"];
        let mirror = copy["mirror"]
            .as_str()
            .ok_or_else(|| fail("tasks.sync.mirror_invalid"))?;
        let branch = workspace["default_branch"]
            .as_str()
            .ok_or_else(|| fail("tasks.sync.branch_invalid"))?;
        let guest = json!({"instance": copy["runtime"]});
        let agent = json!({"instance": copy["runtime"], "user": "agent"});
        let reference = format!("refs/remotes/origin/{branch}");
        let pin = format!("refs/orbit/task-base-{instance}");
        let scratch = format!("/var/tmp/orbit-task-base-{instance}");
        let guest_scratch = format!("/tmp/orbit-task-base-{instance}");
        let bundle_path = format!("{scratch}/base.bundle");
        let guest_bundle = format!("{guest_scratch}/base.bundle");
        let history = |queries: Value| json!({"repository": ROOT, "at": agent, "budget_ms": 10_000, "queries": queries});
        let host_history =
            || json!({"repository": mirror,"budget_ms": 10_000,"queries":[{"ref":pin}]});
        let absent = |path: &str| json!({"state": "absent","path": path,"recursive": true});
        let guest_absent =
            || json!({"at":guest,"state":"absent","path":guest_scratch,"recursive":true});
        if let Some((prefix, action)) = cleanup(name) {
            return Ok(match action {
                "scratch" => absent(&scratch),
                "mirror" => json!({"path":format!("{mirror}/HEAD")}),
                "pin-read" => host_history(),
                "unpin" => json!({"repository":mirror,"ref":pin,"state":"absent",
                    "expect":self.first_answer(&format!("{prefix}-pin-read"))?}),
                "staging" => absent(&format!("{mirror}.seeding")),
                "guest" => guest_absent(),
                _ => return Err(fail("tasks.sync.cleanup_invalid")),
            });
        }
        if name == "fetch" {
            if !digest.as_str().is_some_and(|s| is_hex(s, 64)) {
                return Err(fail("tasks.sync.credential_digest_missing"));
            }
            return Ok(
                json!({"mirror":mirror,"repository":workspace["repository"],"branch":branch,"protocol":"https",
                "credential":{"blob":{"sha256":digest}},"seed":copy["source_mirror"]}),
            );
        }
        let source = self.output("fetch");
        let head = source["commit"]
            .as_str()
            .filter(|value| commit(value))
            .ok_or_else(|| fail("tasks.sync.fetch_receipt_invalid"))?;
        let plan = self.output("plan");
        let approved = copy["approved"].as_str().unwrap_or_default();
        Ok(match name {
            "read-ref" => history(json!([{"ref":reference},{"holds":[head]}])),
            "kept" | "kept-after" => {
                json!({"worktree":ROOT,"at":agent,"budget_ms":10_000,"renames":true,"counts_only":true})
            }
            "scratch-absent" => absent(&scratch),
            "scratch" => {
                json!({"state":"directory","path":scratch,"owner":{"user":"root","group":"root","mode":"0700"}})
            }
            "pin-read" => host_history(),
            "pin" => {
                json!({"repository":mirror,"ref":pin,"state":"present","commit":head,"expect":self.first_answer("pin-read")?})
            }
            "bundle" => {
                let origin = plan["origin"].as_str().filter(|value| !value.is_empty());
                let branch_commit = plan["branch_commit"]
                    .as_str()
                    .ok_or_else(|| fail("tasks.sync.plan_invalid"))?;
                let exclude: Vec<_> = origin
                    .filter(|value| *value != branch_commit)
                    .into_iter()
                    .chain([branch_commit])
                    .collect();
                json!({"repository":mirror,"ref":pin,"exclude":exclude,"path":bundle_path,"mode":"0600"})
            }
            "gid" => json!({"user":"agent","at":guest}),
            "guest-absent" => guest_absent(),
            "guest" => {
                json!({"at":guest,"state":"directory","path":guest_scratch,"owner":{"uid":0,"gid":0,"mode":"0755"}})
            }
            "push" => {
                let sha = self.output("bundle");
                let gid = self.output("gid");
                json!({"at":guest,"state":"file","path":guest_bundle,"content":{"node_file":bundle_path},
                    "source_sha256":sha["sha256"].as_str().ok_or_else(|| fail("tasks.sync.bundle_invalid"))?,
                    "owner":{"uid":0,"gid":gid["gid"].as_i64().ok_or_else(|| fail("tasks.sync.account_invalid"))?,"mode":"0640"}})
            }
            "import" => {
                json!({"repository":ROOT,"at":agent,"ref":pin,"source":{"bundle":{"path":guest_bundle}}})
            }
            "move" => {
                json!({"repository":ROOT,"at":agent,"ref":reference,"state":"present","commit":head,"expect":plan["origin"]})
            }
            "facts" => {
                let mut queries = vec![
                    json!({"ref":reference}),
                    json!({"holds":[copy["start"]]}),
                    json!({"count":{"from":plan["branch_commit"],"to":head}}),
                    json!({"merge_base":[plan["branch_commit"],head]}),
                ];
                if !approved.is_empty() {
                    queries.push(json!({"holds":[approved]}));
                }
                history(json!(queries))
            }
            "approved" => history(json!([{"is_ancestor":[approved,plan["branch_commit"]]}])),
            "paths" => {
                let mut against = vec![json!(head)];
                if let Some(published) = copy["published"].as_array() {
                    against.extend_from_slice(published);
                }
                let facts = self.answers("facts");
                let base = facts[3]
                    .as_str()
                    .ok_or_else(|| fail("tasks.sync.merge_base_missing"))?;
                history(
                    json!([{"common_paths":{"to":plan["branch_commit"],"base":base,
                    "against":{"blob":{"content":json!(against).to_string()}},"names":5}}]),
                )
            }
            _ => return Err(fail("tasks.sync.step_invalid")),
        })
    }

    pub fn local(&self, name: &str) -> Result<String, LocalFailure> {
        let fetch = self.output("fetch");
        if fetch.get("commit").is_some_and(Value::is_null) {
            return Err(LocalFailure::new(
                "tasks.default_branch_missing",
                "the origin has no default branch",
            ));
        }
        let head = fetch["commit"]
            .as_str()
            .filter(|value| commit(value))
            .ok_or_else(|| LocalFailure::invalid(name))?;
        let plan = self.output("plan");
        let facts = self.answers("facts");
        match name {
            "head" => Ok(json!({"commit":head}).to_string()),
            "plan" => {
                let kept = self.output("kept");
                if kept["state"] != "present" || trimmed(&kept["toplevel"]) != ROOT {
                    return Err(LocalFailure::import("the workspace is not the copy's"));
                }
                let branch = &self.input["workspace"]["branch"];
                if branch.as_str() != Some(trimmed(&kept["branch"])) {
                    return Err(LocalFailure::import("the workspace holds another branch"));
                }
                if !kept["head"].as_str().is_some_and(commit) {
                    return Err(LocalFailure::import("git rev-parse: HEAD names no commit"));
                }
                let answers = self.answers("read-ref");
                if answers.get(1).is_none() {
                    return Err(LocalFailure::invalid(name));
                }
                let changed = answers[0] != head;
                Ok(json!({"origin":answers[0].as_str(),"branch_commit":kept["head"],"branch":branch,
                    "branch_exists":kept["branch_exists"],"bundled":changed && answers[1] == json!([]),"changed":changed}).to_string())
            }
            "imported" if plan["bundled"] == true && self.output("import")["commit"] != head => {
                Err(LocalFailure::import(
                    "fetch: the bundle does not hold the head",
                ))
            }
            "imported" => Ok("imported".into()),
            "moved"
                if plan["changed"] == true
                    && self.output("move")["changes"] == 0
                    && self.step("move").is_some_and(|step| step.sends <= 1) =>
            {
                Err(LocalFailure::new(
                    "tasks.base_ref_mismatch",
                    "update-ref: another writer moved the remote ref",
                ))
            }
            "moved" => Ok("moved".into()),
            "base" => {
                if facts.as_array().is_none_or(|answers| answers.len() < 4) {
                    return Err(LocalFailure::invalid(name));
                }
                if facts[0].is_null() {
                    return Err(LocalFailure::import(
                        "git rev-parse: the remote ref is gone",
                    ));
                }
                if facts[0] != head {
                    return Err(LocalFailure::new(
                        "tasks.base_ref_mismatch",
                        "the remote ref does not hold the head",
                    ));
                }
                if facts[1] == json!([]) {
                    return Err(LocalFailure::import(
                        "git cat-file: the copy lacks its start",
                    ));
                }
                if !facts[3].is_string() {
                    return Err(LocalFailure::import("git merge-base: no merge base"));
                }
                Ok("based".into())
            }
            "sync" => self
                .evidence(head, &plan, &facts)
                .map(|result| result.to_string()),
            _ => Err(LocalFailure::invalid(name)),
        }
    }

    fn evidence(&self, head: &str, plan: &Value, facts: &Value) -> Result<Value, LocalFailure> {
        let after = self.output("kept-after");
        if after["state"] != "present"
            || plan["branch"].as_str() != Some(trimmed(&after["branch"]))
            || after["head"] != plan["branch_commit"]
            || after["branch_exists"] != plan["branch_exists"]
        {
            return Err(LocalFailure::import(
                "HEAD or a local branch moved during the import",
            ));
        }
        let paths = self.answers("paths");
        let common = &paths[0];
        let base_count = common
            .get("base_count")
            .ok_or_else(|| LocalFailure::invalid("sync"))?;
        let count = common["count"]
            .as_i64()
            .filter(|value| *value >= 0)
            .ok_or_else(|| LocalFailure::invalid("sync"))?;
        let names = common["names"]
            .as_array()
            .filter(|names| {
                names.len() <= 5
                    && names.len() as i64 <= count
                    && names.iter().all(Value::is_string)
            })
            .ok_or_else(|| LocalFailure::invalid("sync"))?;
        let counted = |name| {
            after[name]
                .as_i64()
                .filter(|value| *value >= 0)
                .ok_or_else(|| LocalFailure::invalid("sync"))
        };
        let modified = counted("modified")?;
        let untracked = counted("untracked")?;
        let stashes = counted("stashes")?;
        let behind = facts[2]
            .as_i64()
            .filter(|value| *value >= 0)
            .ok_or_else(|| LocalFailure::invalid("sync"))?;
        let workspace = &self.input["workspace"];
        let start = &self.input["copy"]["start"];
        if !workspace["default_branch"].is_string()
            || !workspace["branch"].is_string()
            || !start.is_string()
            || !plan["branch_commit"].as_str().is_some_and(commit)
            || !plan["bundled"].is_boolean()
            || !plan["changed"].is_boolean()
        {
            return Err(LocalFailure::invalid("sync"));
        }
        let approved = self.input["copy"]["approved"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(|_| {
                self.approved_held()
                    && self
                        .step("approved")
                        .is_some_and(|step| step.status == "done")
                    && self.answers("approved") == json!([true])
            });
        let dirty = [count, modified, untracked, stashes]
            .into_iter()
            .any(|count| count > 0);
        Ok(
            json!({"default_branch":workspace["default_branch"],"default_commit":head,
            "branch":workspace["branch"],"branch_commit":plan["branch_commit"],"behind_by":behind,
            "start":start,"bundled":plan["bundled"],"changed":plan["changed"],
            "work":{"state": if dirty {"dirty"} else {"clean"},"head":plan["branch_commit"],"default_commit":head,
            "empty":base_count == 0,"paths":{"count":count,"names":names},
            "uncommitted":modified,"untracked":untracked,"stashes":stashes,"approved_held":approved}}),
        )
    }
}

fn cleanup(name: &str) -> Option<(&str, &str)> {
    ["clear_after_failure", "clear", "drop"]
        .into_iter()
        .find_map(|prefix| {
            name.strip_prefix(prefix)?
                .strip_prefix('-')
                .map(|suffix| (prefix, suffix))
        })
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn commit(s: &str) -> bool {
    is_hex(s, 40) || is_hex(s, 64)
}

fn trimmed(value: &Value) -> &str {
    value.as_str().unwrap_or_default().trim()
}

pub(super) fn output_valid(step: &StepRow, output: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(output) else {
        return false;
    };
    let has = |name| value.get(name).is_some();
    match step.action.as_str() {
        "instance.fetch_branch" => {
            value.as_object().is_some_and(|map| map.len() == 1)
                && has("commit")
                && (value["commit"].is_null() || value["commit"].as_str().is_some_and(commit))
        }
        "git.history.read" => value["answers"].is_array(),
        "git.worktree.read" => {
            value["state"] == "absent"
                || (value["state"] == "present"
                    && has("head")
                    && has("branch")
                    && value["branch_exists"].is_boolean()
                    && value["toplevel"].is_string()
                    && ["modified", "untracked", "stashes"]
                        .into_iter()
                        .all(|name| value[name].is_i64()))
        }
        "git.ref.ensure" => {
            has("commit")
                && value["changes"].is_i64()
                && if step.name.ends_with("-unpin") {
                    value["commit"].is_null()
                } else {
                    value["commit"].as_str().is_some_and(commit)
                }
        }
        "git.fetch" => has("commit") && value["changes"].is_i64(),
        "git.bundle.ensure" => value["sha256"].is_string(),
        "account.read" => value["state"].is_string(),
        "file.read" => matches!(value["state"].as_str(), Some("absent" | "present")),
        _ => false,
    }
}

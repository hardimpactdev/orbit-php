#![cfg(target_os = "linux")]
//! The SQLite read helper through the built `orbit-agent` binary, started the way the executor starts it: `orbit-agent
//! sqlite-read`, the request on stdin and an empty environment (docs/reference/executor.md#database-reads).

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

/// The account the helper reads as: the test's own user, or `nobody` when the test runs as root (the helper refuses uid 0),
/// with the file and its directory made readable for it.
fn owner(directory: &std::path::Path, file: &std::path::Path) -> String {
    let id = |arguments: &[&str]| {
        let output = Command::new("id")
            .args(arguments)
            .output()
            .expect("id runs");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    };
    if id(&["-u"]) != "0" {
        return id(&["-un"]);
    }
    let uid: u32 = id(&["-u", "nobody"]).parse().expect("nobody's uid");
    let gid: u32 = id(&["-g", "nobody"]).parse().expect("nobody's gid");
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::os::unix::fs::chown(directory, Some(uid), Some(gid)).expect("chown the directory");
    std::os::unix::fs::chown(file, Some(uid), Some(gid)).expect("chown the file");
    "nobody".to_owned()
}

fn helper(request: &Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_orbit-agent"))
        .arg("sqlite-read")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the helper starts");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(request.to_string().as_bytes())
        .expect("the request is sent");
    let output = child.wait_with_output().expect("the helper ends");
    assert!(
        output.status.success(),
        "exit {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON answer")
}

#[test]
fn orbit_agent_runs_the_sqlite_read_helper() {
    let directory = tempfile::tempdir().expect("a directory");
    let file = directory.path().join("app.sqlite");
    let connection = rusqlite::Connection::open(&file).expect("the file opens");
    connection
        .execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'a/b'), (2, 'é');",
        )
        .expect("the file is filled");
    drop(connection);
    let owner = owner(directory.path(), &file);
    let path = file.to_str().expect("utf-8 path");

    let rows = helper(
        &json!({"path": path, "owner": owner, "mode": "query", "table": null,
        "sql": "select id, name from items order by id"}),
    );
    assert_eq!(
        rows,
        json!({"columns": ["id", "name"], "rows": [["1", "a/b"], ["2", "é"]], "truncated": false})
    );
    let tables = helper(
        &json!({"path": path, "owner": owner, "mode": "tables", "table": null, "sql": null}),
    );
    assert_eq!(tables["rows"], json!([["items"]]));
    let refused = helper(
        &json!({"path": path, "owner": owner, "mode": "query", "table": null,
        "sql": "select load_extension('x')"}),
    );
    assert_eq!(refused, json!({"error": "database.query_failed"}));
    let invalid = helper(
        &json!({"path": "relative.sqlite", "owner": owner, "mode": "tables", "table": null, "sql": null}),
    );
    assert_eq!(invalid, json!({"error": "host.input_invalid"}));
}

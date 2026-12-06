use super::*;

fn answer(columns: &[&str], rows: Value, truncated: bool) -> Value {
    json!({"id":"c","started_at":"t","database":"shop","columns":columns,"rows":rows,"truncated":truncated})
}

#[test]
fn a_query_answers_rows_keyed_by_column_with_nulls() {
    let result = shape(
        "query",
        "",
        &answer(&["id", "note"], json!([["1", null], ["2", "x"]]), false),
    )
    .unwrap();
    assert_eq!(
        result,
        json!({"columns":["id","note"],"rows":[{"id":"1","note":null},{"id":"2","note":"x"}],"row_count":2,"truncated":false})
    );
}

#[test]
fn a_query_keeps_the_executors_truncation_and_cuts_at_the_rows_json_limit() {
    let truncated = shape("query", "", &answer(&["v"], json!([["a"]]), true)).unwrap();
    assert_eq!(truncated["truncated"], true);
    let long = "x".repeat(4_000);
    let rows = json!([[long.clone()], [long.clone()], [long]]);
    let cut = shape("query", "", &answer(&["v"], rows, false)).unwrap();
    assert_eq!(
        (cut["row_count"].as_u64(), cut["truncated"].as_bool()),
        (Some(2), Some(true))
    );
}

#[test]
fn catalog_modes_answer_phps_shapes() {
    let tables = shape(
        "tables",
        "",
        &answer(&["name"], json!([["a"], ["b"]]), false),
    )
    .unwrap();
    assert_eq!(tables, json!({"tables":["a","b"]}));

    let columns = [
        "table_name",
        "name",
        "type",
        "nullable",
        "default_value",
        "is_primary",
    ];
    let rows = json!([
        ["orders", "id", "integer", "f", null, "t"],
        ["orders", "note", "text", "t", "'x'::text", "f"],
        ["users", "id", "int", "0", null, "1"]
    ]);
    let describe = shape(
        "describe",
        "orders",
        &answer(&columns, json!([rows[0], rows[1]]), false),
    )
    .unwrap();
    assert_eq!(
        describe,
        json!({"table":"orders","columns":[
            {"name":"id","type":"integer","nullable":false,"default":null,"primary":true},
            {"name":"note","type":"text","nullable":true,"default":"'x'::text","primary":false}]})
    );
    let schema = shape("schema", "", &answer(&columns, rows, false)).unwrap();
    assert_eq!(schema["tables"][0]["name"], "orders");
    assert_eq!(
        schema["tables"][1]["columns"][0],
        json!({"name":"id","type":"int","nullable":false,"default":null,"primary":true})
    );
}

#[test]
fn refusals_carry_phps_codes() {
    assert_eq!(
        shape("describe", "gone", &answer(&["name"], json!([]), false)),
        Err("database.table_missing")
    );
    assert_eq!(
        shape("query", "", &answer(&["a", "b"], json!([["1"]]), false)),
        Err("database.query_failed")
    );
    assert_eq!(
        shape("query", "", &answer(&["a"], json!([[1]]), false)),
        Err("database.query_failed")
    );
    assert_eq!(
        shape("other", "", &answer(&["a"], json!([]), false)),
        Err("database.query_failed")
    );
    let wide: Vec<String> = (0..=ROW_LIMIT).map(|n| format!("c{n}")).collect();
    let wide: Vec<&str> = wide.iter().map(String::as_str).collect();
    assert_eq!(
        shape("query", "", &answer(&wide, json!([]), false)),
        Err("database.query_failed")
    );
    let names: Vec<Value> = (0..2_000)
        .map(|n| json!([format!("table_{n:05}")]))
        .collect();
    assert_eq!(
        shape("tables", "", &answer(&["name"], Value::Array(names), false)),
        Err("database.query_failed")
    );
}

#[test]
fn php_json_length_counts_escaped_slashes_and_unicode() {
    assert_eq!(php_json_len(&json!("a/b")), "\"a\\/b\"".len());
    assert_eq!(php_json_len(&json!("é")), "\"\\u00e9\"".len());
    assert_eq!(php_json_len(&json!("😀")), "\"\\ud83d\\ude00\"".len());
}

#[test]
fn redaction_removes_the_password_and_secret_patterns() {
    let redacted = redact(
        json!({"rows":[{"p":"pw-123 and more","url":"https://user:pw@host/x"}]}),
        "pw-123",
    );
    assert_eq!(redacted["rows"][0]["p"], "[REDACTED] and more");
    assert!(!redacted.to_string().contains("user:pw@"));
}

#[test]
fn each_read_takes_its_own_fence() {
    let read = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        read_fence(&json!({"read": read})).as_deref(),
        Some("database_read:0123456789abcdef0123456789abcdef")
    );
    for bad in [
        json!({}),
        json!({"read":"short"}),
        json!({"read":"zz23456789abcdef0123456789abcdef"}),
    ] {
        assert!(read_fence(&bad).is_none(), "{bad}");
    }
}

#[test]
fn the_read_step_fails_on_another_run_or_database() {
    let intent = json!({"mode":"tables","table":null,"database":"shop"});
    let proof = json!({"id":"c","started_at":"t"});
    let outcome = |value: Value| Outcome::Output {
        stdout: value.to_string(),
    };
    let ok = verdict(
        READ_STEP,
        &intent,
        Some(&proof),
        outcome(answer(&["name"], json!([["a"]]), false)),
    );
    assert!(matches!(ok, Verdict::Proof(result) if result == json!({"tables":["a"]})));
    let mut other_run = answer(&["name"], json!([]), false);
    other_run["id"] = json!("d");
    assert!(matches!(
        verdict(READ_STEP, &intent, Some(&proof), outcome(other_run)),
        Verdict::Failed {
            code: "database.query_failed",
            ..
        }
    ));
    let mut other_database = answer(&["name"], json!([]), false);
    other_database["database"] = json!("other");
    assert!(matches!(
        verdict(READ_STEP, &intent, Some(&proof), outcome(other_database)),
        Verdict::Failed {
            code: "database.query_failed",
            ..
        }
    ));
}

#[test]
fn the_read_step_row_keeps_only_counts() {
    let query = json!({"columns":["id","v"],"rows":[{"id":"1","v":"secret"}],"row_count":1,"truncated":false});
    let record = step_record(READ_STEP, &query);
    assert_eq!(record, json!({"row_count":1,"truncated":false,"columns":2}));
    assert!(!record.to_string().contains("secret"));
    assert_eq!(
        step_record(READ_STEP, &json!({"tables":["a","b"]})),
        json!({"row_count":2,"truncated":false,"columns":0})
    );
    let inspect = json!({"id":"c","started_at":"t"});
    assert_eq!(step_record("inspect-container", &inspect), inspect);
}

#[test]
fn an_external_answer_must_say_so() {
    let intent = json!({"external":true,"mode":"tables","table":null,"database":"shop"});
    let outcome = |value: Value| Outcome::Output {
        stdout: value.to_string(),
    };
    let answer = json!({"external":true,"database":"shop","columns":["name"],"rows":[["a"]],"truncated":false});
    assert!(matches!(
        verdict(READ_STEP, &intent, None, outcome(answer)),
        Verdict::Proof(_)
    ));
    let managed = json!({"id":"c","started_at":"t","database":"shop","columns":["name"],"rows":[["a"]],"truncated":false});
    assert!(matches!(
        verdict(READ_STEP, &intent, None, outcome(managed)),
        Verdict::Failed { .. }
    ));
}

#[test]
fn a_connection_without_a_password_redacts_only_credential_shapes() {
    assert_eq!(stored_password(None).ok().as_deref(), Some(""));
    assert_eq!(stored_password(Some("")).ok().as_deref(), Some(""));
    let rows = json!({"rows":[{"name":"items"}]});
    assert_eq!(redact(rows.clone(), ""), rows);
}

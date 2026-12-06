use super::*;

#[test]
fn a_query_is_the_callers_statement_without_its_trailing_semicolon() {
    assert_eq!(
        statement(Driver::Pgsql, Mode::Query, Some(" select 1 ; "), None).unwrap(),
        "select 1"
    );
    for (sql, table) in [
        (None, None),
        (Some("   "), None),
        (Some(";"), None),
        (Some("select 1"), Some("t")),
        (Some("select \0"), None),
    ] {
        assert!(
            statement(Driver::Mysql, Mode::Query, sql, table).is_err(),
            "{sql:?} {table:?}"
        );
    }
    assert!(statement(
        Driver::Pgsql,
        Mode::Query,
        Some(&"x".repeat(SQL_MAX + 1)),
        None
    )
    .is_err());
}

#[test]
fn catalog_reads_take_the_fixed_statement_and_a_checked_table() {
    assert!(statement(Driver::Pgsql, Mode::Tables, None, None)
        .unwrap()
        .contains("pg_catalog.pg_tables"));
    assert!(statement(Driver::Mysql, Mode::Tables, None, None)
        .unwrap()
        .contains("information_schema.TABLES"));
    assert!(!statement(Driver::Pgsql, Mode::Schema, None, None)
        .unwrap()
        .contains("c.relname = '"));
    let describe = statement(Driver::Mysql, Mode::Describe, None, Some("orders_2")).unwrap();
    assert!(describe.contains(" AND c.TABLE_NAME = 'orders_2' "));
    assert!(
        statement(Driver::Pgsql, Mode::Describe, None, Some("orders"))
            .unwrap()
            .contains(" AND c.relname = 'orders' ")
    );
    for (mode, sql, table) in [
        (Mode::Tables, Some("select 1"), None),
        (Mode::Schema, None, Some("t")),
        (Mode::Describe, None, None),
        (Mode::Describe, None, Some("x'; drop table t; --")),
        (Mode::Describe, Some("select 1"), Some("t")),
    ] {
        assert!(
            statement(Driver::Pgsql, mode, sql, table).is_err(),
            "{mode:?} {sql:?} {table:?}"
        );
    }
}

#[test]
fn table_names_follow_the_gateway_rule() {
    for good in ["t", "_t", "Orders_2", &"a".repeat(64)] {
        assert!(table_name(good), "{good}");
    }
    for bad in ["", "2t", "a-b", "a.b", "a b", "a'", &"a".repeat(65)] {
        assert!(!table_name(bad), "{bad}");
    }
}

#[test]
fn rows_stop_at_the_row_and_byte_limits() {
    let mut rows = Answer::default();
    for _ in 0..ROW_LIMIT {
        assert!(rows.push(vec![Some("v".into()), None]));
    }
    assert!(!rows.push(vec![None]));
    assert!(rows.truncated);
    assert_eq!(rows.rows.len(), ROW_LIMIT);

    let mut rows = Answer::default();
    assert!(rows.push(vec![Some("a".repeat(OUTPUT_LIMIT))]));
    assert!(!rows.push(vec![Some("b".into())]));
    assert!(rows.truncated && rows.rows.len() == 1);
}

#[test]
fn values_that_are_not_utf8_are_replaced() {
    assert_eq!(text(b"plain"), "plain");
    assert_eq!(text(&[0x61, 0xff, 0x62]), "a\u{fffd}b");
}

#[test]
fn an_order_input_with_its_sealed_secret_deserializes() {
    let input: ReadInput = serde_json::from_value(serde_json::json!({
        "run": {"id": "c", "started_at": "t", "container_port": 3306, "host": "10.45.0.2", "port": 3306, "user": "shop"},
        "driver": "mysql", "database": "shop", "mode": "query", "table": null, "sealed": "box"
    }))
    .unwrap();
    assert_eq!((input.mode, input.table), (Mode::Query, None));
    assert!(serde_json::from_value::<ReadInput>(serde_json::json!({
        "run": {"id": "c", "started_at": "t", "container_port": 3306, "host": "10.45.0.2", "port": 3306, "user": "shop"},
        "driver": "mysql", "database": "shop", "mode": "query", "sealed": "box", "sql": "select 1"
    }))
    .is_err(), "SQL never rides the order input");
}

#[test]
fn an_external_server_is_one_host_port_and_login() {
    let external = |host: &str, port: u16, user: &str| External {
        host: host.into(),
        port,
        user: user.into(),
    };
    for good in [
        external("db.example.com", 5432, "shop"),
        external("10.0.0.9", 3306, "shop"),
        external("[::1]", 5432, "u"),
    ] {
        assert!(validate_external(&good).is_ok(), "{good:?}");
    }
    for bad in [
        external("", 5432, "shop"),
        external("db example", 5432, "shop"),
        external("-db.example", 5432, "shop"),
        external("db.example.com", 0, "shop"),
        external("db.example.com", 5432, ""),
        external("db.example.com", 5432, "a\nb"),
        external("db.example.com/x", 5432, "shop"),
    ] {
        assert!(validate_external(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn an_order_names_its_external_server() {
    let input: ReadInput = serde_json::from_value(serde_json::json!({
        "external": {"host": "db.example.com", "port": 5432, "user": "shop"},
        "driver": "pgsql", "database": "shop", "mode": "tables", "table": null, "sealed": "box"
    }))
    .unwrap();
    assert!(input.run.is_none() && input.external.is_some());
}

#[test]
fn a_read_takes_the_gateways_database_names() {
    for name in ["shop", "_shop", "shop$2", "a1_b$", "7"] {
        assert!(database_name(name), "{name}");
    }
    for name in [
        "",
        "1shop",
        "shop-1",
        "shop name",
        "shop;",
        "$shop",
        "1234",
        &"a".repeat(65),
    ] {
        assert!(!database_name(name), "{name}");
    }
}

use super::*;

fn request(mode: &str, table: Option<&str>, sql: Option<&str>) -> Request {
    Request {
        path: "/home/shop/app/database.sqlite".into(),
        owner: "shop".into(),
        mode: mode.into(),
        table: table.map(str::to_owned),
        sql: sql.map(str::to_owned),
    }
}

#[test]
fn a_request_is_one_absolute_file_one_account_and_one_read() {
    assert!(validate(&request("query", None, Some("select 1"))).is_ok());
    assert!(validate(&request("tables", None, None)).is_ok());
    assert!(validate(&request("describe", Some("users"), None)).is_ok());
    for bad in [
        Request {
            path: "relative.sqlite".into(),
            ..request("tables", None, None)
        },
        Request {
            path: "/a\0b".into(),
            ..request("tables", None, None)
        },
        Request {
            owner: "root\n".into(),
            ..request("tables", None, None)
        },
        Request {
            owner: "Shop".into(),
            ..request("tables", None, None)
        },
        request("query", None, None),
        request("tables", None, Some("select 1")),
        request("describe", None, None),
        request("describe", Some("a'b"), None),
        request("write", None, None),
        request("query", None, Some("   ")),
    ] {
        assert!(validate(&bad).is_err(), "{bad:?}");
    }
}

fn session() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x', score REAL, data BLOB);
             INSERT INTO users VALUES (1, 'a/b', 1.5, X'61FF62'), (2, 'é', NULL, NULL);",
        )
        .unwrap();
    connection
}

fn guarded() -> Connection {
    let mut connection = session();
    connection.execute_batch("PRAGMA query_only = 1").unwrap();
    connection
        .set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
        .unwrap();
    connection.authorizer(Some(authorize)).unwrap();
    connection
}

#[test]
fn a_read_answers_rows_as_the_cli_printed_them() {
    let answer = read(
        &guarded(),
        "select id, name, score, data from users order by id",
    )
    .unwrap();
    assert_eq!(answer.columns, ["id", "name", "score", "data"]);
    assert_eq!(
        answer.rows[0],
        [
            Some("1".into()),
            Some("a/b".into()),
            Some("1.5".into()),
            Some("a\u{fffd}b".into())
        ]
    );
    assert_eq!(
        answer.rows[1],
        [Some("2".into()), Some("é".into()), None, None]
    );
}

#[test]
fn the_catalog_reads_run_under_the_guard() {
    let connection = guarded();
    let tables = read(
        &connection,
        &statement(&request("tables", None, None)).unwrap(),
    )
    .unwrap();
    assert_eq!(tables.rows, [[Some("users".to_owned())]]);
    let describe = read(
        &connection,
        &statement(&request("describe", Some("users"), None)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        describe.columns,
        [
            "table_name",
            "name",
            "type",
            "nullable",
            "default_value",
            "is_primary"
        ]
    );
    assert_eq!(
        describe.rows[0],
        [
            Some("users".into()),
            Some("id".into()),
            Some("INTEGER".into()),
            Some("1".into()),
            None,
            Some("1".into())
        ]
    );
    assert_eq!(describe.rows[1][4], Some("'x'".into()));
}

#[test]
fn the_guard_refuses_what_a_read_may_not_do() {
    let connection = guarded();
    for sql in [
        "insert into users (id, name) values (3, 'c')",
        "update users set name = 'z'",
        "delete from users",
        "create table t (a)",
        "drop table users",
        "attach database '/tmp/other.sqlite' as other",
        "detach database main",
        "vacuum",
        "vacuum into '/tmp/copy.sqlite'",
        "pragma journal_mode = delete",
        "pragma writable_schema = 1",
        "pragma query_only = 0",
        "select load_extension('x')",
        "select readfile('/etc/passwd')",
        "select 1; select 2",
        "begin",
        "reindex",
        "analyze",
        "-- comment\nreindex",
        "/* x */ vacuum",
    ] {
        assert!(read(&connection, sql).is_err(), "{sql}");
    }
    assert_eq!(
        read(&connection, "select count(*) from users")
            .unwrap()
            .rows,
        [[Some("2".to_owned())]]
    );
    assert!(read(&connection, "with recursive n(i) as (select 1 union all select i + 1 from n where i < 3) select i from n").is_ok());
}

#[test]
fn the_gateways_read_pragmas_pass_the_guard() {
    let connection = guarded();
    for sql in [
        "pragma table_info(users)",
        "pragma index_list(users)",
        "pragma database_list",
        "pragma table_list",
        "select name from pragma_table_info('users')",
    ] {
        assert!(read(&connection, sql).is_ok(), "{sql}");
    }
    assert!(read(&connection, "pragma journal_mode").is_err());
}

#[test]
fn reals_print_as_sqlite_printed_them() {
    for (number, printed) in [
        (1.5, "1.5"),
        (10.0, "10.0"),
        (0.1 + 0.2, "0.3"),
        (-2.25, "-2.25"),
        (1e20, "1.0e+20"),
        (1.5e-5, "1.5e-05"),
        (123_456_789_012_345.0, "123456789012345.0"),
        (0.0, "0.0"),
    ] {
        assert_eq!(real(number), printed, "{number}");
    }
}

#[test]
fn the_verb_is_the_first_keyword_after_comments() {
    assert_eq!(verb("  SELECT 1"), "select");
    assert_eq!(
        verb("-- note\n/* block */ With x as (select 1) select * from x"),
        "with"
    );
    assert_eq!(verb("/* only a comment"), "");
}

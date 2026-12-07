//! The SQLite read of `database.read`: one bounded read of a connection's SQLite file, as the file's owner, in a helper process.
//!
//! The executor runs as root and is multi-threaded, so it never drops privileges itself. It starts its own binary again as
//! `orbit-executor sqlite-read` ([`spawn`]); that process is single-threaded, reads one request from standard input, drops to
//! the owner's account (`setgroups`, `setgid`, `setuid`; uid 0 is refused, and it checks it cannot become root again) and only
//! then opens the file ([`helper`]). So the file and any side files SQLite needs (`-wal`, `-shm`) are opened and created with
//! the owner's rights, as the `sudo -u <owner> sqlite3 -readonly -safe` it replaces did, never as root.
//!
//! The open and the read, in layers:
//! - the path is absolute; `openat2` with `RESOLVE_NO_SYMLINKS` proves no component is a symbolic link and the file is a regular
//!   file; SQLite opens it `READ_ONLY | NOFOLLOW`, and the same device and inode are read again after the open;
//! - `PRAGMA query_only = 1`, at most 0 attached databases (`SQLITE_LIMIT_ATTACHED`), extension loading off (rusqlite's default);
//! - an allow-list authorizer: `SELECT`, column reads, `WITH RECURSIVE`, the functions that are not on the deny list, and the
//!   read-only pragmas the catalog reads use; everything else, `ATTACH`, `DETACH` and every write among it, is denied;
//! - the statement starts with `SELECT`, `WITH`, `VALUES`, `EXPLAIN` or `PRAGMA`, is one statement and is read-only
//!   (`sqlite3_stmt_readonly`), which also refuses `VACUUM`, `REINDEX` and `ANALYZE`;
//! - a 10-second busy timeout, as the CLI's `.timeout 10000`, and the row and byte limits of every read.
//!
//! Values come back as the CLI printed them: integers in decimal, reals as `%!.15g`, text as it is, a BLOB's bytes with each
//! invalid UTF-8 sequence replaced by U+FFFD, and NULL as null.

use std::ffi::CString;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use rustix::fs::{Mode, OFlags, ResolveFlags, CWD};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::sql_read::{table_name, Answer};
use crate::{invalid, Failure};

/// The subcommand the executor answers with [`helper`].
pub const SUBCOMMAND: &str = "sqlite-read";
/// The longest a helper may run, from its start to its answer: the busy timeout and the read around it.
const HELPER_BUDGET: Duration = Duration::from_secs(30);
/// The most the helper may write: the bounded rows as JSON, with room for escapes.
const ANSWER_MAX: usize = 4 * crate::sql_read::OUTPUT_LIMIT + 65_536;
/// The longest request the helper reads: the SQL and the file's name.
const REQUEST_MAX: usize = 32_768;
/// Functions a read may never call, even where SQLite would offer them.
const DENIED_FUNCTIONS: &[&str] = &[
    "load_extension",
    "readfile",
    "writefile",
    "edit",
    "fts3_tokenizer",
];
/// Pragmas a read may use: the Gateway's read pragmas (`sql_validation.rs`), which only read the catalog whatever their argument.
/// `table_info` and `table_xinfo` also serve the catalog reads.
const READ_PRAGMAS: &[&str] = &[
    "collation_list",
    "compile_options",
    "database_list",
    "foreign_key_list",
    "function_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "module_list",
    "pragma_list",
    "table_info",
    "table_list",
    "table_xinfo",
];

/// One read of a SQLite file, sent to the helper on its standard input.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) path: String,
    pub(crate) owner: String,
    pub(crate) mode: String,
    pub(crate) table: Option<String>,
    pub(crate) sql: Option<String>,
}

/// Starts the helper, hands it the request and reads its answer: `{"columns","rows","truncated"}` or `{"error": code}`.
pub(crate) fn spawn(request: &Request) -> Result<Answer, Failure> {
    let answer = exchange(request, failed)?;
    let columns = answer["columns"]
        .as_array()
        .ok_or_else(failed)?
        .iter()
        .map(|name| name.as_str().map(str::to_owned).ok_or_else(failed))
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows = Vec::new();
    for row in answer["rows"].as_array().ok_or_else(failed)? {
        let values = row
            .as_array()
            .filter(|values| values.len() == columns.len())
            .ok_or_else(failed)?;
        rows.push(
            values
                .iter()
                .map(|value| match value {
                    Value::Null => Ok(None),
                    Value::String(text) => Ok(Some(text.clone())),
                    _ => Err(failed()),
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    let mut read = Answer::from_parts(columns, rows);
    read.truncated = answer["truncated"] == true;
    Ok(read)
}

/// Runs the owner-dropped helper and returns only a completed write's typed count.
pub(crate) fn spawn_write(path: String, owner: String, sql: &str) -> Result<u64, Failure> {
    let answer = exchange(
        &Request {
            path,
            owner,
            mode: "write".to_owned(),
            table: None,
            sql: Some(sql.to_owned()),
        },
        crate::sql_write::unknown,
    )?;
    answer["row_count"]
        .as_u64()
        .ok_or_else(crate::sql_write::unknown)
}

fn exchange(request: &Request, no_answer: fn() -> Failure) -> Result<Value, Failure> {
    validate(request)?;
    let executable = std::env::current_exe().map_err(|_| failed())?;
    let mut child = Command::new(executable)
        .arg(SUBCOMMAND)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    let body = serde_json::to_vec(request).map_err(|_| no_answer())?;
    if let Some(mut stdin) = child.stdin.take() {
        // A helper that refused early may have closed its input; its answer says why.
        let _ = stdin.write_all(&body);
    }
    let mut stdout = child.stdout.take().ok_or_else(no_answer)?;
    let reader = std::thread::spawn(move || {
        let mut answer = Vec::new();
        let _ = (&mut stdout)
            .take(limit(ANSWER_MAX))
            .read_to_end(&mut answer);
        answer
    });
    let deadline = Instant::now() + HELPER_BUDGET;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(no_answer());
            }
        }
    }
    let answer = reader.join().map_err(|_| no_answer())?;
    if answer.len() > ANSWER_MAX {
        return Err(no_answer());
    }
    let answer: Value = serde_json::from_slice(&answer).map_err(|_| no_answer())?;
    if let Some(code) = answer["error"].as_str() {
        let code = match code {
            "database.connect_failed" => "database.connect_failed",
            "database.write_outcome_unknown" if request.mode == "write" => {
                "database.write_outcome_unknown"
            }
            _ => "database.query_failed",
        };
        return Err(Failure::new(code, "The SQLite helper failed"));
    }
    Ok(answer)
}

/// A `take` limit one byte past `max`, so a longer stream is seen as too long.
fn limit(max: usize) -> u64 {
    u64::try_from(max).map_or(u64::MAX, |max| max.saturating_add(1))
}

/// The request's own rules, checked on both sides: an absolute path without NUL, one account name, a known mode.
fn validate(request: &Request) -> Result<(), Failure> {
    let account = |name: &str| {
        (1..=32).contains(&name.len())
            && name
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
    };
    if !request.path.starts_with('/')
        || request.path.len() > 4096
        || request.path.contains('\0')
        || !account(&request.owner)
        || !matches!(
            request.mode.as_str(),
            "query" | "tables" | "schema" | "describe" | "write"
        )
        || matches!(request.mode.as_str(), "query" | "write") != request.sql.is_some()
        || (request.mode == "describe") != request.table.as_deref().is_some_and(table_name)
        || request
            .sql
            .as_ref()
            .is_some_and(|sql| sql.trim().is_empty() || sql.len() > 16_384 || sql.contains('\0'))
    {
        return Err(invalid("the SQLite read is not one file, owner and read"));
    }
    Ok(())
}

/// The helper's whole life: read the request, drop to the owner, read, answer. Single-threaded from start to end.
///
/// # Errors
///
/// Only when the answer cannot be written; every refusal is an answer.
pub fn helper() -> Result<(), String> {
    let mut body = Vec::new();
    std::io::stdin()
        .take(limit(REQUEST_MAX))
        .read_to_end(&mut body)
        .map_err(|error| error.to_string())?;
    let answer = run(&body).unwrap_or_else(|code| json!({"error": code}));
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &answer).map_err(|error| error.to_string())?;
    stdout.flush().map_err(|error| error.to_string())
}

fn run(body: &[u8]) -> Result<Value, &'static str> {
    if body.len() > REQUEST_MAX {
        return Err("host.input_invalid");
    }
    let request: Request = serde_json::from_slice(body).map_err(|_| "host.input_invalid")?;
    validate(&request).map_err(|_| "host.input_invalid")?;
    drop_to(&request.owner)?;
    if request.mode == "write" {
        let sql = request.sql.as_deref().ok_or("host.input_invalid")?;
        return write(&request.path, sql).map(|row_count| json!({"row_count": row_count}));
    }
    let connection = open(&request.path)?;
    let statement = statement(&request).ok_or("host.input_invalid")?;
    let answer = read(&connection, &statement)?;
    Ok(json!({"columns": answer.columns, "rows": answer.rows, "truncated": answer.truncated}))
}

/// Becomes the owner's account for good: no supplementary groups, its group, then its user; never uid 0.
fn drop_to(owner: &str) -> Result<(), &'static str> {
    let name = CString::new(owner).map_err(|_| "host.input_invalid")?;
    // SAFETY: `passwd` is a plain C struct; all zero bytes (null pointers, zero ids) is a valid value.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0_u8; 16_384];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call; the buffer outlives `entry`'s use below.
    let status = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &raw mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &raw mut found,
        )
    };
    if status != 0 || found.is_null() || entry.pw_uid == 0 {
        return Err("database.connect_failed");
    }
    let (uid, gid) = (entry.pw_uid, entry.pw_gid);
    // A helper that already runs as the owner (not root: the owner is never uid 0) has nothing to drop.
    // SAFETY: these and the calls below are plain system calls with no pointers but a null, empty group list, made by this
    // single-threaded process before any thread or runtime exists. A process that can become root again was not dropped.
    let already = unsafe { libc::getuid() } == uid
        // SAFETY: see above.
        && unsafe { libc::geteuid() } == uid;
    let dropped = already
        // SAFETY: see above.
        || unsafe { libc::setgroups(0, std::ptr::null()) } == 0
        // SAFETY: see above.
        && unsafe { libc::setgid(gid) } == 0
        // SAFETY: see above.
        && unsafe { libc::setuid(uid) } == 0;
    // SAFETY: see above.
    let held = unsafe { libc::getuid() } == uid
        // SAFETY: see above.
        && unsafe { libc::geteuid() } == uid
        // SAFETY: see above.
        && (already || unsafe { libc::getegid() } == gid)
        // SAFETY: see above.
        && unsafe { libc::setuid(0) } != 0;
    if dropped && held {
        Ok(())
    } else {
        Err("database.connect_failed")
    }
}

/// Opens the file as the owner: no symbolic link anywhere in its path, a regular file, read only, and the same inode after
/// SQLite's own open. Then the session's limits and the authorizer.
fn open(path: &str) -> Result<Connection, &'static str> {
    let file = rustix::fs::openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|_| "database.connect_failed")?;
    let checked = std::fs::File::from(file)
        .metadata()
        .map_err(|_| "database.connect_failed")?;
    if !checked.is_file() {
        return Err("database.connect_failed");
    }
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "database.connect_failed")?;
    let reopened = std::fs::symlink_metadata(path).map_err(|_| "database.connect_failed")?;
    if (reopened.dev(), reopened.ino()) != (checked.dev(), checked.ino()) {
        return Err("database.connect_failed");
    }
    connection
        .busy_timeout(Duration::from_secs(10))
        .map_err(|_| "database.query_failed")?;
    connection
        .execute_batch("PRAGMA query_only = 1")
        .map_err(|_| "database.query_failed")?;
    connection
        .set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
        .map_err(|_| "database.query_failed")?;
    connection
        .authorizer(Some(authorize))
        .map_err(|_| "database.query_failed")?;
    Ok(connection)
}

/// The allow-list: reads, functions not denied, recursive CTEs and the read pragmas. Everything else is denied.
pub(crate) fn authorize(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Recursive => {
            Authorization::Allow
        }
        AuthAction::Function { function_name }
            if !DENIED_FUNCTIONS
                .iter()
                .any(|denied| denied.eq_ignore_ascii_case(function_name)) =>
        {
            Authorization::Allow
        }
        AuthAction::Pragma { pragma_name, .. }
            if READ_PRAGMAS
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(pragma_name)) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

/// The one statement a mode runs on SQLite: the caller's SQL, or PHP's catalog reads.
fn statement(request: &Request) -> Option<String> {
    let filter = |table: Option<&str>| {
        table.map_or_else(String::new, |table| format!(" AND m.name = '{table}'"))
    };
    Some(match request.mode.as_str() {
        "query" => request.sql.as_deref()?.trim().trim_end_matches(';').trim_end().to_owned(),
        "tables" => "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name".to_owned(),
        "schema" | "describe" => format!(
            "SELECT m.name AS table_name, p.name AS name, p.type AS type, NOT p.\"notnull\" AS nullable, \
             p.dflt_value AS default_value, p.pk > 0 AS is_primary FROM sqlite_master m JOIN pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'{} ORDER BY m.name, p.cid",
            filter(request.table.as_deref().filter(|_| request.mode == "describe"))
        ),
        _ => return None,
    })
}

/// The statement kinds a read may run, by their first keyword: queries, `EXPLAIN` and the read pragmas the authorizer allows.
const READ_VERBS: &[&str] = &["select", "with", "values", "explain", "pragma"];

/// The first keyword of a statement, after any leading comments.
fn verb(sql: &str) -> String {
    let mut rest = sql.trim_start();
    loop {
        if let Some(line) = rest.strip_prefix("--") {
            rest = line
                .split_once('\n')
                .map_or("", |(_, after)| after)
                .trim_start();
        } else if let Some(block) = rest.strip_prefix("/*") {
            rest = block
                .split_once("*/")
                .map_or("", |(_, after)| after)
                .trim_start();
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Prepares one read-only statement and collects its rows within the limits.
fn read(connection: &Connection, sql: &str) -> Result<Answer, &'static str> {
    if !READ_VERBS.contains(&verb(sql).as_str()) {
        return Err("database.query_failed");
    }
    let mut prepared = connection
        .prepare(sql)
        .map_err(|_| "database.query_failed")?;
    if !prepared.readonly() {
        return Err("database.query_failed");
    }
    let columns: Vec<String> = prepared.column_names().map(str::to_owned).collect();
    let count = columns.len();
    let mut answer = Answer::from_parts(columns, Vec::new());
    let mut rows = prepared.raw_query();
    while let Some(row) = rows.next().map_err(|_| "database.query_failed")? {
        let values = (0..count)
            .map(|index| row.get_ref(index).map(text))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "database.query_failed")?;
        if !answer.push(values) {
            break;
        }
    }
    Ok(answer)
}

/// One value as the sqlite3 CLI printed it.
pub(crate) fn text(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(real(number)),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(crate::sql_read::text(bytes)),
    }
}

/// SQLite's `%!.15g`: 15 significant digits, trailing zeros dropped, a decimal point always shown, exponent form below 1e-4
/// or from 1e15.
pub(crate) fn real(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Inf" } else { "-Inf" }.to_owned();
    }
    if number == 0.0 {
        return if number.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let scientific = format!("{number:.14e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |digits: &str| {
        let digits = if digits.contains('.') {
            digits.trim_end_matches('0')
        } else {
            digits
        };
        if digits.ends_with('.') {
            format!("{digits}0")
        } else if digits.contains('.') {
            digits.to_owned()
        } else {
            format!("{digits}.0")
        }
    };
    if !(-4..15).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa), exponent.abs());
    }
    let decimals = usize::try_from(14 - exponent).unwrap_or(0);
    trim(&format!("{number:.decimals$}"))
}

fn failed() -> Failure {
    Failure::new("database.query_failed", "the SQLite read helper failed")
}

#[cfg(test)]
#[path = "sqlite_read_tests.rs"]
mod tests;

/// Open a SQLite file inside its checked parent, as the dropped owner. SQLite's unix VFS also opens the journal,
/// WAL and shared-memory files without following symlinks.
fn open_write(path: &str) -> Result<Connection, &'static str> {
    use rustix::io::Errno;
    use std::path::Path;

    const REFUSED: &str = "database.connect_failed";
    let resolve = ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
    let owner = rustix::process::geteuid().as_raw();
    let path = Path::new(path);
    if path
        .as_os_str()
        .as_encoded_bytes()
        .split(|byte| *byte == b'/')
        .any(|part| matches!(part, b"." | b".."))
    {
        return Err(REFUSED);
    }
    let parent = path.parent().ok_or(REFUSED)?;
    let name = path.file_name().ok_or(REFUSED)?;
    let directory = rustix::fs::openat2(
        CWD,
        parent,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        resolve,
    )
    .map_err(|_| REFUSED)?;
    let parent_identity = rustix::fs::fstat(&directory).map_err(|_| REFUSED)?;
    let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;

    // Check sidecars before opening or creating the database. SQLite manages their normal lifetime under the same uid.
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = name.to_os_string();
        sidecar.push(suffix);
        match rustix::fs::openat2(
            &directory,
            sidecar.as_os_str(),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            resolve,
        ) {
            Ok(file) => {
                let stat = rustix::fs::fstat(&file).map_err(|_| REFUSED)?;
                if rustix::fs::FileType::from_raw_mode(stat.st_mode)
                    != rustix::fs::FileType::RegularFile
                    || stat.st_uid != owner
                    || stat.st_nlink != 1
                {
                    return Err(REFUSED);
                }
            }
            Err(Errno::NOENT) => {}
            Err(_) => return Err(REFUSED),
        }
    }

    let file = match rustix::fs::openat2(&directory, name, flags, Mode::empty(), resolve) {
        Ok(file) => file,
        Err(Errno::NOENT) => rustix::fs::openat2(
            &directory,
            name,
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
            resolve,
        )
        .map_err(|_| REFUSED)?,
        Err(_) => return Err(REFUSED),
    };
    let checked = std::fs::File::from(file).metadata().map_err(|_| REFUSED)?;
    if !checked.is_file() || checked.uid() != owner || checked.nlink() != 1 {
        return Err(REFUSED);
    }

    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| REFUSED)?;
    let reopened = std::fs::symlink_metadata(path).map_err(|_| REFUSED)?;
    let live_parent = std::fs::symlink_metadata(parent).map_err(|_| REFUSED)?;
    if (reopened.dev(), reopened.ino()) != (checked.dev(), checked.ino())
        || (live_parent.dev(), live_parent.ino())
            != (parent_identity.st_dev, parent_identity.st_ino)
    {
        return Err(REFUSED);
    }
    connection
        .busy_timeout(Duration::from_secs(10))
        .map_err(|_| REFUSED)?;
    connection
        .set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
        .map_err(|_| REFUSED)?;
    connection
        .execute_batch("PRAGMA trusted_schema = OFF; PRAGMA temp_store = MEMORY")
        .map_err(|_| REFUSED)?;
    connection
        .authorizer(Some(authorize_write))
        .map_err(|_| REFUSED)?;
    Ok(connection)
}

fn authorize_write(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Insert { .. }
        | AuthAction::Update { .. }
        | AuthAction::Delete { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateTable { .. }
        | AuthAction::CreateTrigger { .. }
        | AuthAction::CreateView { .. }
        | AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. }
        | AuthAction::DropIndex { .. }
        | AuthAction::DropTable { .. }
        | AuthAction::DropTrigger { .. }
        | AuthAction::DropView { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. }
        | AuthAction::AlterTable { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::Analyze { .. }
        | AuthAction::Transaction { .. }
        | AuthAction::Savepoint { .. } => Authorization::Allow,
        AuthAction::CreateVtable { module_name, .. }
        | AuthAction::DropVtable { module_name, .. }
            if ["fts3", "fts4", "fts5", "rtree", "rtree_i32"].contains(&module_name) =>
        {
            Authorization::Allow
        }
        AuthAction::Pragma { pragma_name, .. }
            if [
                "application_id",
                "auto_vacuum",
                "cache_size",
                "defer_foreign_keys",
                "foreign_keys",
                "ignore_check_constraints",
                "journal_mode",
                "journal_size_limit",
                "locking_mode",
                "recursive_triggers",
                "synchronous",
                "user_version",
                "wal_autocheckpoint",
                "wal_checkpoint",
            ]
            .iter()
            .any(|name| pragma_name.eq_ignore_ascii_case(name)) =>
        {
            Authorization::Allow
        }
        _ => authorize(context),
    }
}

fn write(path: &str, sql: &str) -> Result<u64, &'static str> {
    use rusqlite::fallible_iterator::FallibleIterator as _;

    const FAILED: &str = "database.query_failed";
    let mut connection = open_write(path)?;
    let end = Instant::now() + Duration::from_secs(20);
    connection
        .progress_handler(1_000, Some(move || Instant::now() >= end))
        .map_err(|_| FAILED)?;
    let mut batch = rusqlite::Batch::new(&connection, sql);
    let mut statement = batch.next().map_err(|_| FAILED)?.ok_or(FAILED)?;
    if batch.next().map_err(|_| FAILED)?.is_some() {
        return Err(FAILED);
    }
    {
        let mut rows = statement.raw_query();
        while rows
            .next()
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _)
                    if code.code == rusqlite::ErrorCode::SystemIoFailure =>
                {
                    "database.write_outcome_unknown"
                }
                _ => FAILED,
            })?
            .is_some()
        {}
    }
    Ok(connection.changes())
}

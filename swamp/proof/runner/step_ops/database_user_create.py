"""Live SQL facts for database:user:create. Credentials travel through stdin and stay out of evidence."""

import json
import secrets
import shlex

from clone_lifecycle import wait_for
from steps import Infra, fleet_module, newest_operation, registry

PROGRAM = r"""
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

function failFixture(string $message): never {
    fwrite(STDERR, "Fixture: ".$message."\n");
    exit(4);
}
function connectTo($server, string $database, string $username, string $password): PDO {
    $driver = $server->driver->value;
    if (!in_array($driver, PDO::getAvailableDrivers(), true)) {
        failFixture("missing PDO extension ".$driver);
    }
    $host = $server->node->wireguard_ip;
    $dsn = $driver === 'pgsql'
        ? "pgsql:host={$host};port={$server->port};dbname={$database};sslmode=prefer;connect_timeout=4"
        : "mysql:host={$host};port={$server->port};dbname={$database}";
    $options = [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_TIMEOUT => 4];
    if ($driver === 'mysql') {
        $options += [Pdo\Mysql::ATTR_SSL_CIPHER => 'HIGH', Pdo\Mysql::ATTR_SSL_VERIFY_SERVER_CERT => false];
    }
    return new PDO($dsn, $username, $password, $options);
}
function login($server, $record, string $username, string $password): bool {
    try {
        return connectTo($server, $record->database, $username, $password)->query('SELECT 1')->fetchColumn() == 1;
    } catch (PDOException) {
        return false;
    }
}

function plantLogin(PDO $pdo, string $username, string $password): void {
    $verifier = App\Domain\DatabaseServers\DatabaseStatements::scram($password, random_bytes(16));
    $pdo->beginTransaction();
    $pdo->exec("SET LOCAL log_statement = 'none'; SET LOCAL log_min_duration_statement = -1;
        SET LOCAL log_min_error_statement = 'panic'; SET LOCAL log_min_messages = 'panic'");
    $pdo->exec("CREATE ROLE {$username} LOGIN PASSWORD ".$pdo->quote($verifier));
    $pdo->commit();
}

$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$mode = $input['mode'];
if ($mode === 'record-counts') {
    echo json_encode([
        'activity' => App\Models\Activity::query()->where('command', 'database:user:create')->count(),
        'intent' => App\Models\DatabaseExecutionIntent::query()->count(),
    ], JSON_THROW_ON_ERROR);
    exit;
}
$slug = (string) ($input['connection'] ?? '');
$username = (string) ($input['username'] ?? '');
if (($slug !== '' && !preg_match('/\Aproof-dbuc-[a-z0-9-]+\z/D', $slug)) ||
    ($username !== '' && !preg_match('/\A[a-z0-9_]{1,32}\z/D', $username))) {
    failFixture('invalid disposable fixture identity');
}
$record = $slug === '' ? null : App\Models\DatabaseConnection::query()->where('slug', $slug)->first();
$server = $record?->server ?? App\Models\DatabaseServer::query()->where('slug', $input['server'] ?? '')->first();
if (!$server || !$server->process_id || !in_array($server->driver->value, ['pgsql', 'mysql'], true)) {
    failFixture('expected a product-created managed SQL server and Process');
}
$driver = $server->driver->value;
try {
    if ($mode === 'lock') {
        $kind = $input['kind'];
        App\Models\Operation::create([
            'kind' => $kind, 'target_type' => 'database_server', 'target_id' => $server->id, 'node_id' => $server->node_id,
            'status' => 'queued', 'input' => ['connection_id' => $record->id, 'server_id' => $server->id],
            'state' => ['engine' => ['owner' => 'rust']],
            'lock_key' => $kind === 'database_user.create' ? 'database_user:'.$server->id : null,
        ]);
        echo '{"ok":true}';
        exit;
    }
    $admin = $driver === 'pgsql' ? 'postgres' : 'root';
    $catalog = $driver === 'pgsql' ? 'postgres' : 'mysql';
    $database = in_array($mode, ['arm-login-fault', 'arm-login-delay', 'check-login-fault', 'clear-rotation-fault', 'check-login-delay'], true) ? $record->database : $catalog;
    $pdo = connectTo($server, $database, $admin, (string) $server->root_password);
    $accountHost = $input['account_host'] ?? '%';
    if (!in_array($accountHost, ['%', 'localhost'], true)) {
        failFixture('invalid disposable MySQL account host');
    }
    $account = $pdo->quote($username).'@'.$pdo->quote($accountHost);
    if (in_array($mode, ['arm-mysql-login-fault', 'clear-mysql-login-fault'], true)) {
        if ($driver !== 'mysql' || $username !== 'proof_mysql_rollback') {
            failFixture('MySQL login fault requires the dedicated proof account');
        }
        // Labelled fault: the SQL executor does not present a client certificate.
        $requirement = $mode === 'arm-mysql-login-fault' ? 'X509' : 'NONE';
        $pdo->exec("ALTER USER {$account} REQUIRE {$requirement}");
        echo '{"ok":true}';
        exit;
    }
    if (in_array($mode, ['arm-login-fault', 'arm-login-delay'], true)) {
        $role = $pdo->quote($username);
        $action = $mode === 'arm-login-delay'
            ? "PERFORM pg_sleep(2);"
            : "RAISE EXCEPTION 'labelled proof login refusal';";
        $pdo->exec('CREATE SCHEMA IF NOT EXISTS proof_login_fault');
        $pdo->exec('CREATE SEQUENCE IF NOT EXISTS proof_login_fault.once');
        $pdo->exec('ALTER SEQUENCE proof_login_fault.once RESTART');
        $pdo->exec("CREATE FUNCTION proof_login_fault.reject_once() RETURNS event_trigger
            LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, proof_login_fault AS \$fixture\$
            BEGIN
                IF session_user = {$role} AND nextval('proof_login_fault.once') = 1 THEN
                    {$action}
                END IF;
            END \$fixture\$");
        $pdo->exec('CREATE EVENT TRIGGER proof_reject_login ON login EXECUTE FUNCTION proof_login_fault.reject_once()');
        echo '{"ok":true}';
        exit;
    }
    if ($mode === 'set-logical') {
        if (!str_starts_with($server->slug, 'proof-dbuc-')) {
            failFixture('WAL fault requires a dedicated disposable server');
        }
        $pdo->exec("ALTER SYSTEM SET wal_level = 'logical'");
        echo json_encode(['ok' => true, 'container' => (new App\Infrastructure\Processes\DockerProcessRenderer)->containerName($server->process)]);
        exit;
    }
    if ($mode === 'wal') {
        echo json_encode(['wal_level' => $pdo->query('SHOW wal_level')->fetchColumn()]);
        exit;
    }
    if ($mode === 'external') {
        if ($driver !== 'pgsql' || $username !== 'proof_dbuc_external') {
            failFixture('outside PostgreSQL fixture identity differs');
        }
        plantLogin($pdo, $username, $input['password']);
        $pdo->exec("CREATE DATABASE {$username} OWNER {$username}");
        echo json_encode(['host' => $server->node->wireguard_ip, 'port' => $server->port]);
        exit;
    }

    if ($mode === 'plant-foreign') {
        if ($driver === 'pgsql') {
            plantLogin($pdo, $username, $input['password']);
            $pdo->exec("COMMENT ON ROLE {$username} IS 'labelled foreign test role'");
            $pdo->exec("GRANT CONNECT ON DATABASE ".$record->database." TO ".$username);
        } else {
            $pdo->exec('SET SESSION sql_log_off = 1; SET SESSION long_query_time = 31536000');
            $pdo->exec("CREATE USER {$account} IDENTIFIED BY ".$pdo->quote($input['password'])
                ." ATTRIBUTE '{\"proof\":\"labelled foreign account\"}'");
            $database = str_replace('_', '\\_', $record->database);
            $pdo->exec("GRANT SELECT ON `{$database}`.* TO {$account}");
        }
        echo '{"ok":true}';
        exit;
    }

    $found = $pdo->prepare($driver === 'pgsql'
        ? 'SELECT COUNT(*) FROM pg_roles WHERE rolname = ?'
        : 'SELECT COUNT(*) FROM mysql.user WHERE User = ?');
    $found->execute([$username]);
    $count = (int) $found->fetchColumn();
    $user = App\Models\DatabaseUser::query()->where('database_connection_id', $record->id)->where('username', $username)->first();
    $answer = ['roles' => $count, 'user_id' => $user?->id, 'privileges' => $user?->privileges];
    if (isset($input['operation'])) {
        $operation = App\Models\Operation::findOrFail($input['operation']);
        $answer['attempt'] = $operation->input['create_attempt'] ?? null;
        $answer['engine'] = $operation->state['engine']['owner'] ?? null;
        $answer['actions'] = Illuminate\Support\Facades\DB::table('operation_engine_steps')
            ->where('operation_id', $operation->id)->orderBy('id')->pluck('action')->all();
        if ($driver === 'pgsql' && $count) {
            $tag = $pdo->prepare("SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = ?");
            $tag->execute([$username]);
            $answer['tag_matches'] = $tag->fetchColumn() === $answer['attempt'];
        }
    }
    if ($mode === 'verify-foreign') {
        if ($driver === 'pgsql') {
            $tag = $pdo->prepare("SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = ?");
            $tag->execute([$username]);
            $answer['foreign'] = $tag->fetchColumn() === 'labelled foreign test role'
                && login($server, $record, $username, $input['password']);
        } else {
            $tag = $pdo->prepare("SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.proof'))
                FROM information_schema.USER_ATTRIBUTES WHERE USER = ? AND HOST = ?");
            $tag->execute([$username, $accountHost]);
            $grants = $pdo->query("SHOW GRANTS FOR {$account}")->fetchAll(PDO::FETCH_COLUMN);
            $answer['foreign'] = $tag->fetchColumn() === 'labelled foreign account'
                && count($grants) === 2
                && str_starts_with($grants[1], 'GRANT SELECT ON ')
                && ($accountHost !== '%' || login($server, $record, $username, $input['password']));
        }
    }
    if (in_array($mode, ['check-login-fault', 'clear-rotation-fault', 'check-login-delay'], true)) {
        $answer['seen'] = (bool) $pdo->query('SELECT is_called FROM proof_login_fault.once')->fetchColumn();
        $pdo->exec('DROP EVENT TRIGGER proof_reject_login');
        if ($mode === 'check-login-fault') {
            $role = $pdo->prepare('SELECT rolreplication FROM pg_roles WHERE rolname = ?');
            $role->execute([$username]);
            $answer['replication'] = (bool) $role->fetchColumn();
        }
    }
    if ($mode === 'verify-login' && $user) {
        $answer['login'] = login($server, $record, $username, $input['password']);
        $answer['old_login'] = isset($input['old_password']) ? login($server, $record, $username, $input['old_password']) : null;
    }
    if ($mode === 'verify-login' && array_key_exists('read_only', $input) && $answer['login']) {
        $owner = connectTo($server, $record->database, $record->username, $record->password);
        $owner->exec('CREATE TABLE IF NOT EXISTS proof_user_grants (value integer)');
        $live = connectTo($server, $record->database, $username, $input['password']);
        $answer['select'] = $live->query('SELECT count(*) FROM proof_user_grants')->fetchColumn() !== false;
        try {
            $live->exec('INSERT INTO proof_user_grants VALUES (1)');
            $answer['write'] = true;
        } catch (PDOException $error) {
            if (!in_array($error->getCode(), ['42501', '42000'], true)) {
                throw $error;
            }
            $answer['write'] = false;
        }
        if ($driver === 'pgsql') {
            $role = $live->query("SELECT rolreplication, rolsuper OR rolcreatedb OR rolcreaterole AS admin
                FROM pg_roles WHERE rolname = current_user")->fetch(PDO::FETCH_ASSOC);
            $answer['replication'] = $role && (bool) $role['rolreplication'];
            $answer['admin'] = $role && (bool) $role['admin'];
        }
    }
    echo json_encode($answer, JSON_THROW_ON_ERROR);
} catch (PDOException $error) {
    failFixture("SQLSTATE ".$error->getCode());
}
"""


def php_facts(run, request):
    command = f"cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec " + shlex.join(
        ["runuser", "-u", "orbit", "--", "php", "-r", PROGRAM]
    )
    result = run.fleet.sh("gateway", command, stdin_text=json.dumps(request), timeout=28)
    if result.returncode:
        reason = next((line for line in result.stderr.splitlines() if line.startswith("Fixture: ")), "")
        raise Infra(f"database user fixture: exit {result.returncode} {reason}".rstrip())
    return json.loads(result.stdout)


def candidate_passwords(run):
    return run.__dict__.setdefault("user_fixture_passwords", {})


def database_api(run, method, path, body, key=None, follow=False):
    return run.fleet.api({"method": method, "path": "/api/v1/" + path, "body": body,
                          "headers": {"Idempotency-Key": key} if key else {},
                          "follow": "data.id" if follow else None, "seconds": 115}, timeout=135)


@registry.step("database_user_case_api", ("setup", "act"), {"connection", "username", "http"},
               {"read_only", "replication", "status", "code", "key", "credential", "replay", "request", "save", "mcp"},
               binds=lambda args: (args["save"], args["save"] + "_request") if "save" in args else ())
def user_api(run, args):
    connection, username = args["connection"], args["username"]
    if username == "connection-owner":
        reply = database_api(run, "GET", f"database-connections/{connection}", None)
        username = (reply.get("body") or {}).get("data", {}).get("username")
        if reply.get("status") != 200 or not username:
            raise Infra("database user fixture could not read the recorded owner username")
    credential = args.get("credential", "current")
    password = candidate_passwords(run).setdefault(credential, secrets.token_urlsafe(27))
    last_id = newest_operation(run) if args.get("request") == "none" else None
    counts_before = (php_facts(run, {"mode": "record-counts"})
                     if args.get("code") == "database.executor_unavailable" else None)
    body = {"username": username, "password": password, "read_only": args.get("read_only", False),
            "replication": args.get("replication", False)}
    if args.get("mcp"):
        request = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "database-user-create", "arguments": {
                       "database_connection": connection, **body}}}
        answer = run.fleet.api({"method": "POST", "path": "/mcp", "body": request,
                                "headers": {}, "follow": None}, timeout=20)
        document = answer.get("tool") or {}
        body = document
    else:
        answer = database_api(run, "POST", f"database-connections/{connection}/users", body,
                              key=args.get("key"), follow="status" in args)
        body = answer.get("body") or {}
        document = body.get("data") or {}
    operation = answer.get("operation") or {}
    facts = {"http": answer.get("status"), "status": operation.get("status"),
             "code": (body.get("error") or {}).get("code") or operation.get("error_code"),
             "operation_id": document.get("id"), "operation_kind": document.get("kind"),
             "operation_poll_failed": bool(answer.get("operation_error"))}
    if args.get("save"):
        run.names[args["save"]] = facts["operation_id"]
        run.names[args["save"] + "_request"] = answer.get("request_id") or (body.get("meta") or {}).get("request_id")
    run.evidence_text(f"user-call-{len(run.log)}.json", json.dumps(facts, indent=2) + "\n")
    failures = [f"database-user request expected {field}={args[field]!r}, got {facts[field]!r}"
                for field in ("http", "status", "code") if field in args and args[field] != facts[field]]
    if args.get("mcp") and not (answer.get("body") or {}).get("result", {}).get("isError"):
        failures.append("MCP did not report the operation refusal as a tool error")
    if args.get("status") and (facts["operation_kind"] != "database_user.create" or facts["operation_poll_failed"]):
        failures.append("the API did not return a pollable database_user.create Operation")
    if args.get("replay") and facts["operation_id"] != run.user_fixture_last_operation:
        failures.append("idempotency replay did not return the same operation")
    if last_id is not None and newest_operation(run) > last_id:
        failures.append("database-user admission created an unexpected operation")
    if counts_before is not None and php_facts(run, {"mode": "record-counts"}) != counts_before:
        failures.append("database-user executor refusal recorded Activity or an execution intent")
    run.user_fixture_last_operation = facts["operation_id"]
    return failures


@registry.step("database_user_case_facts", ("setup", "act", "expect"), {"mode"},
               {"connection", "server", "username", "roles", "wal", "user", "kind", "credential", "old",
                "operation", "tag", "save_attempt", "same_attempt", "save_user", "same_user", "read_only", "replication", "account_host"}, lock="global",
               binds=lambda args: [args[key] for key in ("save_attempt", "save_user") if key in args])
def user_facts(run, args):
    mode = args["mode"]
    request = {key: value for key, value in args.items() if key in {"mode", "connection", "server", "username", "kind", "operation", "read_only", "account_host"}}
    if mode in {"verify-login", "plant-foreign", "verify-foreign"}:
        passwords = candidate_passwords(run)
        request["password"] = passwords.setdefault(args.get("credential", "current"), secrets.token_urlsafe(27))
        if "old" in args:
            request["old_password"] = passwords[args["old"]]
    result = php_facts(run, request)
    if mode == "set-logical":
        name = result["container"]
        inspected = run.fleet.sh("app-dev", shlex.join(["docker", "container", "inspect", "--format", "{{.Id}}", name]))
        container_id = inspected.stdout.strip()
        if inspected.returncode or len(container_id) != 64:
            raise Infra("database user fixture could not attest the dedicated PostgreSQL container ID")
        restarted = run.fleet.sh("app-dev", shlex.join(["docker", "container", "restart", container_id]))
        if restarted.returncode:
            raise Infra(f"dedicated PostgreSQL WAL fixture restart: exit {restarted.returncode}")
        def logical_wal():
            try:
                current = php_facts(run, {**request, "mode": "wal"})
            except Infra as error:
                if "SQLSTATE 08006" not in str(error):
                    raise
                return None
            return current if current.get("wal_level") == "logical" else None

        result = wait_for(logical_wal, "the restarted PostgreSQL server did not report logical WAL", 40, interval=1)
    run.evidence_text(f"user-facts-{len(run.log)}.json", json.dumps(result, indent=2) + "\n")
    failures = []
    if "wal" in args and result.get("wal_level") != args["wal"]:
        failures.append(f"expected WAL level {args['wal']}, observed {result.get('wal_level')}")
    if "roles" in args and result.get("roles") != args["roles"]:
        failures.append(f"expected {args['roles']} live roles, observed {result.get('roles')}")
    if "user" in args and bool(result.get("user_id")) != args["user"]:
        failures.append(f"expected database user presence {args['user']}, observed {result.get('user_id')}")
    if mode in {"check-login-fault", "clear-rotation-fault", "check-login-delay"} and not result.get("seen"):
        failures.append("the labelled PostgreSQL login trigger did not fire")
    if "operation" in args:
        if result.get("engine") != "rust":
            failures.append("the operation was not Rust-owned")
        actions = result.get("actions", [])
        if actions[:2] != ["docker.container.read", "database.role.read"]:
            failures.append("the operation did not inspect and read the role through signed actions")
        if result.get("tag_matches") is not None and "tag" in args and result["tag_matches"] != args["tag"]:
            failures.append("the role's live attempt tag did not match the Operation")
        if args.get("tag") and "database.role.ensure" not in actions:
            failures.append("the Operation did not plan the signed role ensure")
    for field in ("attempt", "user"):
        value = result.get("attempt" if field == "attempt" else "user_id")
        if args.get(f"save_{field}"):
            run.names[args[f"save_{field}"]] = value
        if f"same_{field}" in args and (not value or value != args[f"same_{field}"]):
            failures.append(f"the retry changed the recorded {field}")
    if mode == "verify-foreign" and not result.get("foreign"):
        failures.append("the foreign login or label changed")
    if "read_only" in args and (not result.get("select") or result.get("write") != (not args["read_only"])):
        failures.append("the login did not have the requested live read and write permissions")
    if "replication" in args and (result.get("replication") != args["replication"] or result.get("admin")):
        failures.append("the PostgreSQL role did not have the expected attributes")
    if mode == "verify-login" and (not result.get("login") or result.get("old_login")):
        failures.append("the live login did not match the current credential")
    return failures


@registry.step("database_user_external_fixture", ("setup",), set(), set(), lock="global")
def external_fixture(run, args):
    username = "proof_dbuc_external"
    password = secrets.token_urlsafe(27)
    outside = php_facts(run, {"mode": "external", "server": "proof-pgsql", "username": username, "password": password})
    reply = database_api(
        run, "POST", "database-connections",
        {"slug": "proof-dbuc-external", "driver": "pgsql", "host": outside["host"], "port": outside["port"],
         "database": username, "username": username, "password": password},
    )
    return [] if reply.get("status") == 201 else [f"external fixture registration returned HTTP {reply.get('status')}"]

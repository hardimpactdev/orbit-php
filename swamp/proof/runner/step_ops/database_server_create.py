"""Database Server create case inputs and secret-free runtime readbacks."""

import json
import shlex

from steps import Infra, check_json, fleet_module, registry


def gateway_php(run, program, *args):
    command = (
        f"cd {fleet_module.NODE_CHECKOUT}/apps/gateway && "
        + shlex.join([
            "runuser", "-u", "orbit", "--", "php", "-r",
            r"""
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
""" + program,
            *args,
        ])
    )
    result = run.fleet.sh("gateway", command, timeout=30)
    if result.returncode:
        # The program never prints credentials. Avoid framework exception context.
        error = next((line for line in result.stderr.splitlines() if line.startswith("Fixture: ")), "")
        raise Infra(f"database server input: exit {result.returncode} {error}".rstrip())
    return result.stdout.strip()


@registry.step("server_create_case_input", ("setup",), {"slug", "state"}, set(), lock="global")
def case_input(run, args):
    value = gateway_php(run, r"""
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
if (!$server || !$server->process_id || !str_starts_with($server->slug, 'proof-dbsc-')) {
    fwrite(STDERR, "Fixture: expected a product-created proof-dbsc server and Process\n");
    exit(4);
}
switch ($argv[2]) {
    case 'removing':
        $server->update(['status' => 'removing']);
        echo $server->id;
        break;
    default:
        exit(5);
}
""", args["slug"], args["state"])
    if not value.isdecimal():
        raise Infra("database server input: expected the proof record id")
    return []


@registry.step("server_create_start_fault", ("setup",), {"slug", "port", "save"}, set(), lock="global")
def start_fault(run, args):
    port = int(args["port"])
    # The listener models a non-Orbit process. It leaves no file or credential on the Node.
    program = (
        "import socket, sys, time; "
        "s = socket.socket(); s.bind(('0.0.0.0', int(sys.argv[1]))); s.listen(); "
        "print('ready', flush=True); time.sleep(210)"
    )
    node = "app-dev"
    node_id = run.fleet.nodes[node]["node_id"]
    marker = f"orbit-proof-dbsc-start-fault-{port}"
    listener = run.fleet.background(
        node, shlex.join(["python3", "-c", program, str(port), marker]),
        shlex.join(["pkill", "-f", f"[o]{marker[1:]}$"]),
    )
    run.background.append(listener)
    # Check the held port independently before issuing the product request.
    probe = run.fleet.sh(node, f"ss -H -ltn 'sport = :{port}'")
    if probe.returncode or not probe.stdout.strip():
        probe = run.fleet.sh(node, f"timeout 5 sh -c 'while ! ss -H -ltn sport = :{port} | grep -q .; do sleep .2; done'")
        if probe.returncode:
            raise Infra(f"database server input: outside listener on {port} did not bind")
    try:
        answer = run.fleet.api({
            "method": "POST", "path": "/api/v1/database-servers",
            "body": {"slug": args["slug"], "node_id": node_id, "driver": "mysql", "tag": "8.4", "port": port},
            "headers": {}, "follow": "data.id", "seconds": 160,
        }, timeout=190)
        operation = answer.get("operation") or {}
        facts = {
            "http": answer.get("status"), "status": operation.get("status"),
            "error_code": operation.get("error_code"), "failed_step": operation.get("failed_step"),
            "operation_error": answer.get("operation_error"),
        }
        run.evidence_text("start-fault.json", json.dumps(facts, indent=2) + "\n")
        if facts["http"] != 202 or facts["status"] != "failed" or facts["error_code"] != "database.server_start_failed":
            return [f"database server start fault: {facts}"]
        run.names[args["save"]["operation"]] = operation["id"]
    finally:
        listener.finish(5)
        run.background.remove(listener)
    return []


@registry.step("server_create_facts", ("setup", "act", "expect"), {"slug", "expect"}, {"operation", "save", "changed"}, lock="global")
def server_create_facts(run, args):
    """Read the recorded server and Process, exact Docker run and live admin login. No password reaches the runner."""
    record = json.loads(gateway_php(run, r"""
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
if (!$server) {
    echo json_encode(['recorded' => false, 'process_count' => App\Models\Process::query()->where('name', $argv[1])->count()]);
    return;
}
$process = $server->process;
$driver = $server->driver->value;
$credential = (string) $server->root_password;
$config = json_encode($process?->runtime_config ?? []);
$op = $argv[2] !== '' ? App\Models\Operation::find((int) $argv[2]) : null;
$leaked = $credential === '' || str_contains($config, $credential)
    || ($op !== null && str_contains(json_encode($op->getAttributes()), $credential));
$login = null;
$wrong = null;
$peer = null;
if ($server->status->value === 'active' && $driver !== 'redis') {
    $host = App\Models\Node::findOrFail($server->node_id)->wireguard_ip;
    $admin = $driver === 'pgsql' ? 'postgres' : 'root';
    $database = $driver === 'pgsql' ? 'postgres' : 'mysql';
    $dsn = "$driver:host=$host;port={$server->port};dbname=$database";
    $options = [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_TIMEOUT => 8];
    if ($driver === 'mysql') {
        $options += [Pdo\Mysql::ATTR_SSL_CIPHER => 'HIGH', Pdo\Mysql::ATTR_SSL_VERIFY_SERVER_CERT => false];
    }
    try {
        $pdo = new PDO($dsn, $admin, $credential, $options);
        $login = (int) $pdo->query('SELECT 1')->fetchColumn() === 1;
        if ($driver === 'pgsql') {
            $peer = (int) $pdo->query("SELECT count(*) FROM pg_hba_file_rules WHERE type = 'local' AND auth_method = 'peer'")->fetchColumn() > 0;
        }
    } catch (Throwable) {
        $login = false;
    }
    try {
        new PDO($dsn, $admin, 'orbit-wrong-password', $options);
        $wrong = false;
    } catch (PDOException $error) {
        $wrong = in_array((string) $error->getCode(), ['28P01', '28000', '1045'], true)
            || preg_match('/password authentication failed|access denied for user/i', $error->getMessage()) === 1;
    }
}
echo json_encode([
    'recorded' => true, 'server' => $server->id, 'status' => $server->status->value,
    'process' => $process?->id, 'process_name' => $process?->name, 'process_status' => $process?->status->value,
    'image' => $process?->runtime_config['image'] ?? null, 'driver' => $driver,
    'safe_records' => !$leaked && !str_contains($config, 'MYSQL_ROOT_PASSWORD') && !str_contains($config, 'POSTGRES_PASSWORD'),
    'admin_login' => $login, 'wrong_password_refused' => $wrong, 'pg_peer' => $peer,
    'engine_owner' => $op?->state['engine']['owner'] ?? null,
    'native_run' => $op !== null && ($op->state['swamp_run_id'] ?? null) === 'engine-'.$op->id,
]);
""", args["slug"], str(args.get("operation", ""))))
    probe = run.fleet.sh("app-dev", shlex.join([
        "python3", "-c", DOCKER_FACTS,
        args["slug"], str(record.get("process") or ""), record.get("process_name") or "",
    ]), timeout=30)
    if probe.returncode:
        raise Infra("database server facts: Docker readback failed")
    record.update(json.loads(probe.stdout))
    run.evidence_text(f"database-server-{args['slug']}-{args.get('operation', 'record')}.json", json.dumps(record, indent=2))
    for key, name in (args.get("save") or {}).items():
        run.names[name] = record[key]
    failures = check_json(record, args["expect"])
    for key, previous in (args.get("changed") or {}).items():
        if record.get(key) == previous:
            failures.append(f"database server fact {key} remained unchanged")
    return failures


DOCKER_FACTS = r"""
import ipaddress, json, os, re, subprocess, sys
slug, process, name = sys.argv[1:]
def inspect(kind, value):
    checked = subprocess.run(['docker', kind, 'inspect', value], text=True, capture_output=True)
    return json.loads(checked.stdout)[0] if checked.returncode == 0 else None
found = inspect('container', 'orbit-process-'+process+'-'+name) if process else None
if not found:
    name = 'orbit-'+slug+'-data'
    print(json.dumps({'running': False, 'volume_present': inspect('volume', name) is not None}))
    sys.exit(0)
config = found['Config']
labels = config['Labels']
sensitive = re.compile(r'^(MYSQL_ROOT_PASSWORD|POSTGRES_PASSWORD)(?:_FILE)?=')
mount = next((mount for mount in found['Mounts'] if mount.get('Type') == 'volume'), {})
volume_name = mount.get('Name')
volume = inspect('volume', volume_name) if volume_name else None
volume_labels = (volume or {}).get('Labels') or {}
ports = found['HostConfig']['PortBindings']
acl = os.path.join(mount.get('Source', '/dev/null'), 'users.acl')
saved = ''
if os.path.isfile(acl):
    with open(acl, encoding='utf-8') as file:
        saved = file.read(65536)
print(json.dumps({
    'running': found['State']['Running'], 'healthy': found['State']['Health']['Status'] == 'healthy',
    'run_id': found['Id'], 'started_at': found['State']['StartedAt'],
    'owned': labels.get('orbit.managed') == 'true' and labels.get('orbit.container.kind') == 'process'
        and labels.get('orbit.process.id') == process,
    'volume_present': volume is not None, 'volume': volume_name, 'dedicated': bool(volume_labels.get('orbit.database.volume.token')),
    'pinned': bool(re.fullmatch(r'[^@]+@sha256:[0-9a-f]{64}', config['Image'])),
    'private_ports': all(ipaddress.ip_address(binding['HostIp']).is_private
        for bindings in ports.values() for binding in bindings),
    'password_env_absent': not any(sensitive.match(entry) for entry in config['Env']),
    'acl_hash_only': bool(re.search(r'^user default on #[a-f0-9]{64} ', saved, re.M))
        and not bool(re.search(r'\s>', saved)),
    'drift_saved': 'user proof-outside-drift ' in saved,
}))
"""


# This client lives in the Gateway guest. It reads the product-generated credential in-process,
# reports its connection ID, and keeps the same socket across a second product create.
VALKEY_CLIENT = r"""
function sendProof($stream, string ...$parts): string {
    $wire = '*'.count($parts)."\r\n";
    foreach ($parts as $part) {
        $wire .= '$'.strlen($part)."\r\n".$part."\r\n";
    }
    if (fwrite($stream, $wire) !== strlen($wire)) { exit(4); }
    return rtrim(fgets($stream) ?: '', "\r\n");
}
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->firstOrFail();
$node = App\Models\Node::findOrFail($server->node_id);
$stream = @stream_socket_client("tcp://{$node->wireguard_ip}:{$server->port}", $number, $error, 5);
if (!$stream) { exit(4); }
stream_set_timeout($stream, 5);
if (!str_starts_with(sendProof($stream, 'PING'), '-NOAUTH')
    || sendProof($stream, 'AUTH', 'default', (string) $server->root_password) !== '+OK'
    || sendProof($stream, 'PING') !== '+PONG') { exit(4); }
if ($argv[2] === 'probe') { echo 'ok'; return; }
if ($argv[2] === 'block-reload') {
    // Labelled outside input. Valkey still serves, but the recorded credential cannot send ACL LOAD.
    $outside = hash('sha256', random_bytes(32));
    if (sendProof($stream, 'ACL', 'SETUSER', 'default', 'resetpass', '#'.$outside) !== '+OK'
        || sendProof($stream, 'ACL', 'SAVE') !== '+OK') { exit(4); }
    echo 'ok';
    return;
}
if (sendProof($stream, 'ACL', 'SETUSER', 'proof-outside-drift', 'off') !== '+OK'
    || sendProof($stream, 'ACL', 'SAVE') !== '+OK') { exit(4); }
$id = sendProof($stream, 'CLIENT', 'ID');
if (!preg_match('/^:\d+$/', $id)) { exit(4); }
file_put_contents($argv[3].'.ready', $id);
$until = microtime(true) + 145;
while (!file_exists($argv[3].'.check') && microtime(true) < $until) {
    usleep(100000);
}
if (!file_exists($argv[3].'.check') || sendProof($stream, 'PING') !== '+PONG'
    || sendProof($stream, 'CLIENT', 'ID') !== $id
    || !in_array(sendProof($stream, 'ACL', 'GETUSER', 'proof-outside-drift'), ['*-1', '$-1'], true)) { exit(4); }
file_put_contents($argv[3].'.result', $id);
"""


@registry.step("server_create_valkey", ("setup", "act", "expect"), {"slug", "check"}, set(), lock="global")
def server_create_valkey(run, args):
    """Read NOAUTH and authenticated PING, or test a labelled drift and a client held across a repeat create."""
    check = args["check"]
    if check in {"login", "block-reload"}:
        mode = "probe" if check == "login" else check
        return [] if gateway_php(run, VALKEY_CLIENT, args["slug"], mode) == "ok" else [f"Valkey {check} failed"]
    mark = f"/tmp/orbit-dbserver-{args['slug']}-{run.evidence.name}"
    if check == "plant-and-hold":
        program = (
            "require 'vendor/autoload.php'; $app = require 'bootstrap/app.php';"
            "$app->make(Illuminate\\Contracts\\Console\\Kernel::class)->bootstrap();" + VALKEY_CLIENT
        )
        command = f"cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec " + shlex.join([
            "runuser", "-u", "orbit", "--", "php", "-r", program, args["slug"], "hold", mark,
        ])
        cleanup = shlex.join(["pkill", "-f", f"[o]{mark[mark.index('orbit') + 1:]}"])
        listener = run.fleet.background("gateway", command, f"{cleanup} || true; " + shlex.join([
            "rm", "-f", mark + ".ready", mark + ".check", mark + ".result",
        ]))
        run.background.append(listener)
        verified = run.fleet.sh("gateway", f"timeout 12 sh -c 'until test -s \"$1\"; do sleep .2; done' sh {shlex.quote(mark + '.ready')}")
        return [] if verified.returncode == 0 else ["Valkey drift fixture did not hold a client"]
    if check != "held-client":
        raise Infra("unknown Valkey server check")
    verified = run.fleet.sh("gateway",
        "touch " + shlex.quote(mark + ".check") + " && timeout 12 sh -c "
        + shlex.quote('until test -s "$2"; do sleep .2; done; cmp -s "$1" "$2"')
        + " sh " + shlex.join([mark + ".ready", mark + ".result"]))
    return [] if verified.returncode == 0 else ["Valkey reload did not preserve the client and remove live drift"]


@registry.step("server_create_counts", ("setup", "expect"), {"mark"}, {"compare"}, lock="global")
def server_create_counts(run, args):
    """Refusals and replays add no create kind Operation, command Activity, Server or Process."""
    facts = json.loads(gateway_php(run, r"""
echo json_encode([
    App\Models\DatabaseServer::count(), App\Models\Process::count(),
    App\Models\Operation::where('kind', 'database_server.create')->count(),
    App\Models\Activity::where('command', 'database:server:create')->count(),
]);
"""))
    if args.get("compare"):
        return [] if facts == run.names[args["mark"]] else ["server create changed its record counts"]
    run.names[args["mark"]] = facts
    return []

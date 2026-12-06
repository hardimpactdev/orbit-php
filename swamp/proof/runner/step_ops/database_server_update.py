"""Historical case inputs and Valkey readback for database:server:update."""

import json
import os
import re
import select
import shlex
import time

from steps import Infra, fleet_module, registry

PROGRAM = r"""
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

function failFixture(string $message): never {
    fwrite(STDERR, "Fixture: ".$message."\n");
    exit(4);
}
function command($stream, string ...$parts): string {
    $request = '*'.count($parts)."\r\n";
    foreach ($parts as $part) {
        $request .= '$'.strlen($part)."\r\n".$part."\r\n";
    }
    if (@fwrite($stream, $request) !== strlen($request)) {
        failFixture('could not send a Valkey fixture command');
    }
    $line = fgets($stream);
    if ($line === false) {
        failFixture('Valkey closed the connection or timed out');
    }
    return rtrim($line, "\r\n");
}

$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
if (!$server || !$server->process_id || $server->driver->value !== 'redis'
    || !str_starts_with($server->slug, 'proof-dbcl-')) {
    failFixture('expected a product-created proof-dbcl Valkey server');
}
$mode = $argv[2];
if ($mode === 'process') {
    echo json_encode(['id' => $server->process_id], JSON_THROW_ON_ERROR);
    exit;
}
if ($mode === 'legacy-connection') {
    Illuminate\Support\Facades\DB::table('database_connections')->insert([
        'slug' => 'proof-dbcl-legacy-client', 'driver' => 'redis', 'node_id' => $server->node_id,
        'database_server_id' => $server->id, 'port' => $server->port, 'database' => '0',
        'username' => 'default', 'password' => null, 'created_at' => now(), 'updated_at' => now(),
    ]);
    echo 'ok';
    exit;
}
if ($mode === 'invalid-admin-credential') {
    Illuminate\Support\Facades\DB::table('database_servers')->where('id', $server->id)
        ->update(['root_password' => 'proof-invalid-ciphertext']);
    echo 'ok';
    exit;
}
if ($mode === 'hold-fence') {
    App\Models\Operation::create([
        'kind' => 'database_server.create', 'target_type' => 'database_server',
        'target_id' => $server->id, 'node_id' => $server->node_id,
        'status' => 'queued', 'input' => ['server_id' => $server->id, 'process_id' => $server->process_id],
        'state' => ['engine' => ['owner' => 'rust']], 'lock_key' => 'process:'.$server->process_id,
    ]);
    echo 'ok';
    exit;
}

$node = App\Models\Node::find($server->node_id);
$stream = @stream_socket_client("tcp://{$node->wireguard_ip}:{$server->port}", $number, $error, 5);
if (!$stream) {
    failFixture('Valkey socket: '.$error);
}
stream_set_timeout($stream, 5);
$expectedOpen = in_array($mode, ['verify-open', 'hold-open', 'deny-config'], true);
$plain = command($stream, 'PING');
if ($expectedOpen ? $plain !== '+PONG' : !str_starts_with($plain, '-NOAUTH')) {
    failFixture('passwordless PING did not match the fixture access state');
}

if (!$expectedOpen) {
    if (command($stream, 'AUTH', 'default', (string) $server->root_password) !== '+OK'
        || command($stream, 'PING') !== '+PONG') {
        failFixture('the recorded Valkey admin login did not work');
    }
}

if ($mode === 'adopt-open') {
    if (command($stream, 'ACL', 'SETUSER', 'default', 'on', 'nopass') !== '+OK'
        || command($stream, 'ACL', 'SAVE') !== '+OK') {
        failFixture('the labelled historical default ACL could not be saved');
    }
    $server->update(['default_open' => true]);
}
if ($mode === 'deny-config' && command($stream, 'ACL', 'SETUSER', 'default', '-config') !== '+OK') {
    failFixture('the labelled live ACL fault could not be applied');
}

if ($mode === 'hold-open' || $mode === 'hold-closed') {
    $id = command($stream, 'CLIENT', 'ID');
    if (!preg_match('/^:[0-9]+$/D', $id)) {
        failFixture('the connected default client has no numeric connection ID');
    }
    $until = microtime(true) + 175;
    do {
        if (command($stream, 'PING') !== '+PONG') {
            failFixture('PING failed on the held default client connection');
        }
        echo json_encode(['id' => (int) substr(command($stream, 'CLIENT', 'ID'), 1),
            'time' => microtime(true), 'ping' => true], JSON_THROW_ON_ERROR)."\n";
        flush();
        usleep(300000);
    } while (microtime(true) < $until);
} else {
    echo 'ok';
}
"""


def php_command(slug, mode, marker):
    return (
        f"cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec "
        + shlex.join(["runuser", "-u", "orbit", "--", "php", "-r", PROGRAM, slug, mode, marker])
    )


@registry.step("server_close_fixture", ("setup", "expect"), {"slug", "mode"}, set(), lock="global")
def fixture(run, args):
    result = run.fleet.sh("gateway", php_command(args["slug"], args["mode"], "prep"), timeout=30)
    if result.returncode or result.stdout.strip() != "ok":
        error = next((line for line in result.stderr.splitlines() if line.startswith("Fixture: ")), "")
        raise Infra(f"database server close fixture: exit {result.returncode} {error}".rstrip())
    return []


@registry.step("server_close_worker_unavailable", ("setup",), set(), set(), lock="global")
def worker_unavailable(run, _args):
    """Deny the listener's worker socket access while leaving the public listener running."""
    socket = "/run/orbit-gateway-rust-worker/public-engine.sock"
    acl = "setfacl -m u:orbit-gateway-listener:"
    check = f"test -S {socket} && getfacl -cp {socket} | grep -Fx 'user:orbit-gateway-listener:rw-'"
    if run.fleet.sh("gateway", check).returncode:
        raise Infra("database server close fixture: expected the listener's worker socket ACL")
    fault = run.fleet.background("gateway", "exec sleep 300", f"{acl}rw- {socket}")
    run.background.append(fault)
    if run.fleet.sh("gateway", f"{acl}--- {socket}").returncode:
        raise Infra("database server close fixture: could not deny worker socket access")
    return []


def heartbeat(holder, after):
    fd = holder.process.stdout.fileno()
    data = b""
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        ready, _, _ = select.select([fd], [], [], max(0, deadline - time.monotonic()))
        if not ready:
            break
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        data += chunk
        while b"\n" in data:
            line, data = data.split(b"\n", 1)
            if line.startswith(b"Fixture: "):
                raise Infra(line.decode())
            if not line.startswith(b"{"):
                continue
            row = json.loads(line)
            if row["time"] >= after:
                return row
    raise Infra("the default client did not report a live PING on the original connection")


@registry.step("server_close_hold_default", ("setup",), {"slug", "access"}, set(), lock="global")
def hold_default(run, args):
    slug = args["slug"]
    marker = f"orbit-proof-dbclose-client-{slug}"
    holder = run.fleet.background("gateway", php_command(slug, f"hold-{args['access']}", marker),
                                 shlex.join(["pkill", "-f", f"[o]{marker[1:]}$"]))
    run.background.append(holder)
    first = heartbeat(holder, time.time() - 3)
    run.close_client = (holder, first["id"])
    run.evidence_text("default-client-before.json", json.dumps(first) + "\n")
    return []


@registry.step("server_close_default_survives", ("expect",), set(), set(), lock="global")
def default_survives(run, _args):
    holder, original_id = run.close_client
    last = heartbeat(holder, run.acted)
    run.evidence_text("default-client-after.json", json.dumps(last) + "\n")
    return [] if last["id"] == original_id and last["ping"] else ["default client connection changed or stopped responding"]


@registry.step("server_close_runtime", ("setup", "expect"), {"slug", "mode"}, set(), lock="global")
def runtime(run, args):
    """Match the owned Docker run, volume and saved ACL before and after the close."""
    slug, mode = args["slug"], args["mode"]
    process = run.fleet.sh("gateway", php_command(slug, "process", "proof"), timeout=30)
    if process.returncode:
        raise Infra("database server close runtime: the Gateway did not supply the Process")
    process_id = json.loads(process.stdout)["id"]
    if type(process_id) is not int or process_id <= 0:
        raise Infra("database server close runtime: invalid Process id")
    ids = run.fleet.sh(
        "app-dev",
        f"docker ps -q --no-trunc --filter label=orbit.managed=true"
        f" --filter label=orbit.container.kind=process --filter label=orbit.process.id={process_id}",
    )
    container = ids.stdout.strip()
    if ids.returncode or not re.fullmatch(r"[a-f0-9]{64}", container):
        raise Infra("database server close runtime: expected one owned running container")
    result = run.fleet.sh(
        "app-dev",
        "docker inspect --format '{{json .State.StartedAt}} {{json .Mounts}}' " + container,
    )
    if result.returncode:
        raise Infra("database server close runtime: Docker inspect failed")
    started, mounts = result.stdout.strip().split(" ", 1)
    volumes = [entry for entry in json.loads(mounts) if entry["Type"] == "volume" and entry["Destination"] == "/data"]
    if len(volumes) != 1:
        raise Infra("database server close runtime: expected one Valkey data volume")
    volume = volumes[0]
    script = r"""
import json, re, sys
from pathlib import Path

path = Path(sys.argv[1])
mode = sys.argv[2]
lines = path.read_text().splitlines()
default = [line.split()[2:] for line in lines if line.split()[:2] == ['user', 'default']]
if len(default) != 1:
    raise SystemExit(4)
tokens = default[0]
passwords = [token for token in tokens if re.fullmatch(r'#[a-f0-9]{64}', token)]
if mode == 'drift':
    if len(passwords) != 1:
        raise SystemExit(4)
    for index, line in enumerate(lines):
        if line.split()[:2] == ['user', 'default']:
            lines[index] = line.replace(passwords[0], 'nopass')
    path.write_text('\n'.join(lines) + '\n')
facts = path.stat()
print(json.dumps({
    'open': 'nopass' in tokens, 'password': len(passwords) == 1, 'mtime_ns': facts.st_mtime_ns,
    'inode': facts.st_ino,
}))
"""
    path = volume["Source"] + "/users.acl"
    result = run.fleet.sh("app-dev", shlex.join(["python3", "-I", "-c", script, path, mode]))
    if result.returncode:
        raise Infra("database server close runtime: saved ACL readback failed")
    facts = json.loads(result.stdout)
    facts.update(id=container, started_at=json.loads(started), volume=volume["Name"])
    run.evidence_text(f"valkey-runtime-{mode}-{run.calls}.json", json.dumps(facts) + "\n")
    if mode in {"before", "drift"}:
        if not hasattr(run, "close_runtimes"):
            run.close_runtimes = {}
        run.close_runtimes[slug] = facts
        return []
    baseline = run.close_runtimes[slug]
    if any(facts[field] != baseline[field] for field in ("id", "started_at", "volume")):
        return ["the Valkey container run or data volume changed"]
    if mode == "unchanged" and facts != baseline:
        return ["the saved ACL changed during a read-only close"]
    if mode in {"closed", "unchanged", "repaired"} and (facts["open"] or not facts["password"]):
        return ["the saved default ACL does not require the admin password"]
    if mode == "repaired" and facts["inode"] == baseline["inode"]:
        return ["the drifted ACL file was not replaced"]
    if mode == "open" and (not facts["open"] or facts["password"]):
        return ["the saved default ACL did not remain open"]
    return []

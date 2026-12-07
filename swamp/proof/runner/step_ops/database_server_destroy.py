"""Case inputs and independent readbacks for Database Server removal."""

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


def docker(run, *args):
    return run.fleet.sh("app-dev", shlex.join(["docker", *args]), timeout=35)


def runtime_name(slug, process):
    if not slug.startswith("proof-dbsd-") or not str(process).isdecimal():
        raise Infra("database server destroy fixture requires a proof-dbsd slug and Process id")
    return f"orbit-process-{process}-{slug}"


def container_facts(run, name, process):
    fmt = ('{{.Id}}|{{index .Config.Labels "orbit.process.id"}}|'
           '{{index .Config.Labels "orbit.managed"}}|{{index .Config.Labels "orbit.container.kind"}}|'
           '{{index .Config.Labels "proof.outside"}}|{{.Image}}')
    inspected = docker(run, "container", "inspect", "--format", fmt, name)
    if inspected.returncode:
        if "No such" in inspected.stderr:
            return {"present": False}
        raise Infra(f"docker container inspect: exit {inspected.returncode}, {inspected.stderr.strip()}")
    fields = inspected.stdout.strip().split("|")
    if len(fields) != 6 or len(fields[0]) != 64:
        raise Infra("docker container inspect did not return a container ID")
    container_id, process_label, managed, kind, outside, image = fields
    return {"present": True, "owned": process_label == str(process) and managed == "true" and kind == "process",
            "foreign": outside == "true", "id": container_id, "image": image}


@registry.step(
    "server_destroy_runtime", ("setup", "act", "expect"), {"slug", "process", "state"},
    {"fault", "save", "original", "same"}, lock="global",
    binds=lambda args: [args["save"]] if "save" in args else [],
)
def runtime(run, args):
    slug, process = args["slug"], args["process"]
    name = runtime_name(slug, process)
    volume = f"orbit-{slug}-data"
    current = container_facts(run, name, process)
    if args.get("fault"):
        if not current.get("owned"):
            raise Infra("cannot plant outside runtime change without the product-created container")
        fmt = '{{index .Config.Labels "orbit.process.id"}}'
        attested = docker(run, "container", "inspect", "--format", fmt, current["id"])
        if attested.returncode or attested.stdout.strip() != str(process):
            raise Infra("outside fixture refused to remove a container whose Process label differs")
        removed = docker(run, "container", "rm", "--force", current["id"])
        if removed.returncode:
            raise Infra(f"outside fixture remove: exit {removed.returncode}, {removed.stderr.strip()}")
        if args["fault"] == "foreign":
            foreign_volume = f"{name}-outside"
            created = docker(run, "volume", "create", "--label", "proof.outside=true", foreign_volume)
            if created.returncode or created.stdout.strip() != foreign_volume:
                raise Infra("foreign fixture could not create its labelled volume")
            made = docker(run, "run", "--detach", "--name", name, "--label", "proof.outside=true",
                          "--mount", f"source={foreign_volume},target=/outside",
                          "--pull=never", "--entrypoint", "/bin/sleep", current["image"], "600")
            if made.returncode:
                raise Infra(f"foreign fixture start: exit {made.returncode}, {made.stderr.strip()}")
        elif args["fault"] == "auto-remove":
            made = docker(run, "run", "--detach", "--rm", "--name", name,
                          "--label", "orbit.managed=true", "--label", "orbit.container.kind=process",
                          "--label", f"orbit.process.id={process}", "--label", "proof.outside=true",
                          "--pull=never", "--entrypoint", "/bin/sleep", current["image"], "600")
            if made.returncode:
                raise Infra(f"legacy auto-remove fixture start: exit {made.returncode}, {made.stderr.strip()}")
        current = container_facts(run, name, process)
    wanted = args["state"]
    matches = not current["present"] if wanted == "absent" else current.get(wanted)
    if "save" in args:
        run.names[args["save"]] = current.get("id")
    if "same" in args:
        matches = matches and current.get("id") == args["same"]
    if "original" in args:
        original = container_facts(run, args["original"], process)
        current["original_absent"] = not original["present"]
        matches = matches and current["original_absent"]
    if wanted == "foreign":
        foreign_volume = f"{name}-outside"
        fmt = '{{range .Mounts}}{{if eq .Destination "/outside"}}{{.Name}}{{end}}{{end}}'
        mount = docker(run, "inspect", "--format", fmt, name)
        label = docker(run, "volume", "inspect", "--format", '{{index .Labels "proof.outside"}}', foreign_volume)
        current["outside_volume_retained"] = (mount.returncode == 0 and mount.stdout.strip() == foreign_volume
                                               and label.returncode == 0 and label.stdout.strip() == "true")
        matches = matches and current["outside_volume_retained"]
    volume_check = docker(run, "volume", "inspect", "--format", "{{.Name}}", volume)
    current["volume_present"] = volume_check.returncode == 0 and volume_check.stdout.strip() == volume
    run.evidence_text(f"runtime-{wanted}.json", json.dumps(current, indent=2) + "\n")
    if not matches or not current["volume_present"]:
        return [f"{slug}: expected container {wanted} and retained volume, found {current}"]
    return []


@registry.step(
    "server_destroy_lock_input", ("setup",), {"slug", "kind", "save"}, set(),
    lock="global", binds=lambda args: [args["save"]],
)
def lock_input(run, args):
    result = gateway_php(run, r"""
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
if (!$server || !$server->process_id || !str_starts_with($server->slug, 'proof-dbsd-')) {
    fwrite(STDERR, "Fixture: expected a product-created proof-dbsd server and Process\n");
    exit(4);
}
$process = $argv[2] === 'process.restart';
$held = App\Models\Operation::create([
    'kind' => $argv[2], 'target_type' => $process ? 'process' : 'database_server',
    'target_id' => $process ? $server->process_id : $server->id, 'node_id' => $server->node_id,
    'status' => 'queued', 'input' => ['server_id' => $server->id, 'process_id' => $server->process_id],
    'state' => ['proof_case_input' => 'held'], 'lock_key' => $process ? 'process:'.$server->process_id : null,
]);
echo $held->id;
""", args["slug"], args["kind"])
    if not result.isdecimal():
        raise Infra("database server destroy input did not hold the queued operation")
    run.names[args["save"]] = int(result)
    return []


@registry.step("server_destroy_non_docker_input", ("setup",), {"slug"}, set(), lock="global")
def non_docker_input(run, args):
    gateway_php(run, r"""
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
if (!$server || !str_starts_with($server->slug, 'proof-dbsd-') || $server->process?->runtime->value !== 'docker') {
    fwrite(STDERR, "Fixture: expected a product-created proof-dbsd Docker Process\n");
    exit(4);
}
Illuminate\Support\Facades\DB::table('processes')->where('id', $server->process_id)->update(['runtime' => 'systemd']);
""", args["slug"])
    return []


@registry.step("server_destroy_records", ("expect",), {"slug", "expect"}, {"process"}, lock="read")
def records(run, args):
    facts = json.loads(gateway_php(run, r"""
$server = App\Models\DatabaseServer::query()->where('slug', $argv[1])->first();
echo json_encode([
    'status' => $server?->status->value,
    'error_code' => $server?->error_code,
    'linked_process' => $server?->process_id,
    'process_exists' => $argv[2] !== '' && App\Models\Process::query()->whereKey($argv[2])->exists(),
    'activity_count' => App\Models\Activity::query()->where('command', 'database:server:destroy')
        ->where('properties->path', 'api/v1/database-servers/'.$argv[1])->count(),
], JSON_THROW_ON_ERROR);
""", args["slug"], str(args.get("process", ""))))
    run.evidence_text("server-records.json", json.dumps(facts, indent=2) + "\n")
    return check_json(facts, args["expect"])



@registry.step("server_destroy_reverb_ready", ("act",), {"operation"}, set())
def reverb_ready(run, args):
    operation = int(args["operation"])
    # The paused engine usually relays these notices. Drain the same product relay
    # here while settlement is held, so the subscriber can join before resuming.
    gateway_php(run, r"app(App\Infrastructure\Engine\RustFirewallNotices::class)->relay();")
    marker = f"{run.event_capture}.operation-{operation}.ready"
    command = shlex.join([
        "timeout", "15", "sh", "-c", 'until test -f "$1"; do sleep 0.2; done', "sh", marker,
    ])
    if run.fleet.sh("gateway", command, timeout=20).returncode:
        raise Infra("database server destroy: the private Operation subscription did not hold")
    return []

"""Read back live Process activation, container identity and volume/health state."""
import json
import re
import shlex
import time

import registry
from steps import Infra, check_json, json_value, nodes_of

from step_ops.process_destroy import gateway_rows, owned_process, process_id, proof_name

SYSTEMD_PROPERTIES = {
    'ActiveState': 'state', 'InvocationID': 'invocation', 'MainPID': 'main_pid',
    'ControlPID': 'control_pid', 'ControlGroup': 'cgroup', 'Job': 'job',
    'UnitFileState': 'boot_policy', 'LoadState': 'load_state',
}
DOCKER_FORMAT = (
    'Id={{.Id}}\nImage={{.Image}}\nState={{.State.Status}}\n'
    '{{with index .State "Health"}}Health={{.Status}}{{end}}\n'
    '{{with index .Config "Healthcheck"}}Healthcheck=true{{end}}\n'
    '{{range .Mounts}}{{if eq .Type "volume"}}{{println "Volume=" .Name}}{{end}}{{end}}'
)


@registry.step('process_runtime_facts', ('setup', 'act', 'expect'), {'on', 'runtime', 'name'}, {'expect', 'save', 'different'}, lock='read', names_node=True)
def process_runtime_facts(run, args):
    """Read allowlisted fields only. Docker's environment and health-check arguments never enter output."""
    node = nodes_of(run, 'process_runtime_facts', args['on'])[0]
    name = str(args['name'])
    runtime = args['runtime']
    if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._@-]{0,219}', name):
        raise Infra('process_runtime_facts: invalid runtime name')
    if runtime == 'systemd' and name.endswith('.service'):
        argv = ['systemctl', 'show', *[f'--property={key}' for key in SYSTEMD_PROPERTIES], '--', name]
        done = run.fleet.sh(node, shlex.join(argv))
        values = dict(line.split('=', 1) for line in done.stdout.splitlines() if '=' in line)
        if done.returncode and values.get('LoadState') != 'not-found':
            raise Infra(f'process_runtime_facts: systemd read failed on {node} (exit {done.returncode})')
        facts = {field: values.get(key) for key, field in SYSTEMD_PROPERTIES.items()}
        for field in ('main_pid', 'control_pid'):
            facts[field] = int(facts[field] or 0)
    elif runtime == 'docker':
        script = (
            'rows=$(docker container ls -a --no-trunc --format "{{.ID}} {{.Names}}"); '
            "id=$(printf '%s\\n' \"$rows\" | awk -v name=\"$1\" '$1 == name || $2 == name {print $1}'); "
            'if [ -z "$id" ]; then echo Present=false; '
            'else echo Present=true; docker container inspect --format "$2" -- "$id"; fi'
        )
        done = run.fleet.sh(node, shlex.join(['sh', '-ec', script, 'sh', name, DOCKER_FORMAT]))
        if done.returncode:
            raise Infra(f'process_runtime_facts: Docker read failed on {node} (exit {done.returncode})')
        pairs = [line.split('=', 1) for line in done.stdout.splitlines() if '=' in line]
        values = dict(pairs)
        facts = {'present': values.get('Present') == 'true', 'id': values.get('Id'), 'image_id': values.get('Image'),
                 'state': values.get('State'), 'health': values.get('Health'), 'healthcheck': values.get('Healthcheck') == 'true',
                 'volumes': sorted(value.strip() for key, value in pairs if key == 'Volume')}
    else:
        raise Infra('process_runtime_facts: expected a systemd service or Docker name/id')
    for key, label in (args.get('save') or {}).items():
        run.names[label] = json_value(facts, key)
    run.evidence_text(f'process-runtime-{name}-{run.calls}.json', json.dumps(facts, indent=2))
    failures = [f'process_runtime_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]
    for key, previous in (args.get('different') or {}).items():
        if json_value(facts, key) == previous:
            failures.append(f'process_runtime_facts: {key} did not change')
    return failures


@registry.step('process_unread_reply', ('setup', 'act'), {'on', 'process', 'name', 'method', 'key'}, names_node=True)
def process_unread_reply(run, args):
    """Submit one fixture request, withholding its response from the case like a lost HTTP reply."""
    node = nodes_of(run, 'process_unread_reply', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    owned_process(run, node, pid, name)
    method, key = args['method'], args['key']
    if method not in ('PATCH', 'DELETE') or not isinstance(key, str) or not re.fullmatch(r'prep-[a-z0-9-]{1,60}', key):
        raise Infra('process_unread_reply: expected PATCH or DELETE and a proof idempotency key')
    body = {'command': ['/bin/sleep', '3600']} if method == 'PATCH' else None
    answer = run.fleet.api({'method': method, 'path': f'/api/v1/processes/{pid}', 'body': body,
                            'headers': {'Idempotency-Key': key}, 'follow': None, 'seconds': 30})
    if answer.get('status') != 202:
        return [f'process_unread_reply: request returned HTTP {answer.get("status")}']
    return []


@registry.step('process_image_fixture_facts', ('setup', 'expect'), {'on', 'images'}, lock='read', names_node=True)
def process_image_fixture_facts(run, args):
    """Report which fixture image references are already present, without pulling or changing Docker."""
    node = nodes_of(run, 'process_image_fixture_facts', args['on'])[0]
    images = args['images']
    if (not isinstance(images, list) or not images or any(
        not isinstance(image, str) or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._/:@-]{0,249}', image) for image in images
    )):
        raise Infra('process_image_fixture_facts: expected fixture image references')
    command = 'docker image ls --no-trunc --digests --format "{{.Repository}} {{.Tag}} {{.Digest}}"'
    done = run.fleet.sh(node, command)
    if done.returncode:
        raise Infra(f'process_image_fixture_facts: Docker listing failed on {node} (exit {done.returncode})')
    present = set()
    for line in done.stdout.splitlines():
        repo, tag, digest = line.split()
        if tag != '<none>':
            present.add(f'{repo}:{tag}')
        if digest != '<none>':
            present.add(f'{repo}@{digest}')
    facts = {image: image in present for image in images}
    run.evidence_text(f'process-image-cache-{node}-{run.calls}.json', json.dumps(facts, indent=2))
    return []


@registry.step('process_update_facts', ('setup', 'act', 'expect'), {'process'}, {'expect', 'save'}, lock='read')
def process_update_facts(run, args):
    """Report only the Process's recovery fields and update count."""
    pid = process_id(args['process'])
    rows = gateway_rows(run, f"""
        SELECT runtime, retired_runtime, desired_state, status,
            systemd_activation_pending AS activation_pending,
            (SELECT COUNT(*) FROM operations
            WHERE kind='process.update' AND target_type='process' AND target_id={pid}) AS updates,
            (SELECT MAX(id) FROM operations
            WHERE kind='process.update' AND target_type='process' AND target_id={pid}) AS latest
        FROM processes WHERE id={pid}
    """)
    if len(rows) != 1:
        raise Infra('process_update_facts: expected one installed Process')
    facts = rows[0]
    facts['activation_pending'] = bool(facts['activation_pending'])
    for key, label in (args.get('save') or {}).items():
        run.names[label] = json_value(facts, key)
    run.evidence_text(f'process-update-{pid}-{run.calls}.json', json.dumps(facts, indent=2))
    return [f'process_update_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


def checkpoint_rows(run, operation):
    return gateway_rows(run, f"""
        SELECT o.status AS operation, s.name, s.status AS step FROM operations o
        LEFT JOIN operation_engine_steps s ON s.operation_id=o.id
        WHERE o.id={operation} ORDER BY s.id
    """)


@registry.step('process_operation_checkpoint', ('setup', 'act', 'expect'), {'operation'}, {'step', 'status', 'seconds'}, lock='read')
def process_operation_checkpoint(run, args):
    """Assert a product Operation is held at the expected point. Arm the independent blocker before admitting it."""
    operation = process_id(args['operation'])
    step = args.get('step')
    wanted = args.get('status') or ('sent' if step else 'running')
    seconds = args.get('seconds', 20)
    if type(seconds) is not int or not 1 <= seconds <= 120:
        raise Infra('process_operation_checkpoint: seconds must be an integer from 1 to 120')
    end = time.monotonic() + seconds
    while True:
        rows = checkpoint_rows(run, operation)
        actual = next((row['step'] for row in rows if row['name'] == step), None) if step else (
            rows[0]['operation'] if rows else None)
        if actual == wanted:
            return []
        terminal = rows and rows[0]['operation'] in ('succeeded', 'failed', 'cancelled')
        if terminal or time.monotonic() >= end:
            return [f'Operation {operation} {step or "status"} was {actual!r}, expected held at {wanted!r}']
        run.sleep(0.25)


ENV_COMPATIBILITY = r"""
import hashlib
import json
import os
import re
import stat
import subprocess
import sys

process, name, mode = sys.argv[1:]
expected = json.load(sys.stdin)
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
root = os.open('/etc/orbit/processes', flags)
try:
    folder = os.open(process, flags, dir_fd=root)
    try:
        candidates = [leaf for leaf in os.listdir(folder)
                      if re.fullmatch(r'[0-9a-f]{64}\.env', leaf)]
        if len(candidates) != 1:
            raise RuntimeError('expected one digest file')
        leaf = candidates[0]
        fd = os.open(leaf, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=folder)
        with os.fdopen(fd, 'rb') as current:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise RuntimeError('expected a regular digest file')
            content = current.read(512 * 1024 + 1)
        if len(content) > 512 * 1024:
            raise RuntimeError('unexpected Process environment size')
        legacy = hashlib.sha256(content).hexdigest() + '.env'
        if mode == 'plant-legacy' and leaf != legacy:
            if os.path.lexists(f'/proc/self/fd/{folder}/{legacy}'):
                raise RuntimeError('legacy destination exists')
            os.rename(leaf, legacy, src_dir_fd=folder, dst_dir_fd=folder)
            leaf = legacy
        actual = subprocess.run(
            ['docker', 'inspect', '--format', '{{json .Config.Env}}', '--', name],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True,
        )
        lines = set(content.decode().splitlines())
        wanted = {f'{key}={value}' for key, value in expected.items()}
        matches = wanted <= lines and wanted <= set(json.loads(actual.stdout))
        print(json.dumps({'format': 'legacy' if leaf == legacy else 'keyed', 'matches': matches}))
    finally:
        os.close(folder)
finally:
    os.close(root)
"""


@registry.step('process_env_compatibility', ('setup', 'expect'),
               {'on', 'process', 'name', 'format', 'environment'},
               {'plant_legacy'}, names_node=True)
def process_env_compatibility(run, args):
    """Check the format and effective contents without retaining values or either filename."""
    node = nodes_of(run, 'process_env_compatibility', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    owned_process(run, node, pid, name)
    mode = 'plant-legacy' if args.get('plant_legacy') else 'read'
    cmd = ['python3', '-I', '-c', ENV_COMPATIBILITY, str(pid), f'orbit-process-{pid}-{name}', mode]
    done = run.fleet.sh(node, shlex.join(cmd), stdin_text=json.dumps(args['environment']))
    if done.returncode:
        raise Infra(f'process_env_compatibility: verification failed on {node} (exit {done.returncode})')
    facts = json.loads(done.stdout)
    run.evidence_text(f'process-env-compatibility-{pid}-{run.calls}.json', json.dumps(facts))
    return check_json(facts, [{'path': 'format', 'equals': args['format']}, {'path': 'matches', 'equals': True}])

"""Read back live Process activation, container identity and volume/health state."""
import json
import re
import shlex

import registry
from steps import Infra, check_json, json_value, listener_alive, nodes_of

from step_ops.process_destroy import owned_process, process_id, proof_name

SYSTEMD_PROPERTIES = {
    'ActiveState': 'state', 'InvocationID': 'invocation', 'MainPID': 'main_pid',
    'ControlPID': 'control_pid', 'ControlGroup': 'cgroup', 'Job': 'job',
    'UnitFileState': 'boot_policy', 'LoadState': 'load_state',
    'SubState': 'sub_state',
}
DOCKER_FORMAT = (
    'Id={{.Id}}\nImage={{.Image}}\nState={{.State.Status}}\n'
    '{{with index .State "Health"}}Health={{.Status}}{{end}}\n'
    '{{with index .Config "Healthcheck"}}Healthcheck=true{{end}}\n'
    '{{range .Mounts}}{{if eq .Type "volume"}}{{println "Volume=" .Name}}{{end}}{{end}}'
)


@registry.step('process_runtime_facts', ('setup', 'expect'), {'on', 'runtime', 'name'}, {'expect', 'save'}, lock='read', names_node=True)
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
        boot = f'/etc/systemd/system/multi-user.target.wants/{name}'
        check_link = run.fleet.sh(node, shlex.join(['sh', '-c', 'test -L "$1" || test -e "$1"', 'sh', boot]))
        if check_link.returncode not in (0, 1):
            raise Infra('process_runtime_facts: could not read the boot link')
        facts['boot_link'] = check_link.returncode == 0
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
    return [f'process_runtime_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


@registry.step('process_operation_subscription', ('act',), {'operation'}, set(), lock='global')
def process_operation_subscription(run, args):
    """Wait for Reverb to acknowledge this Operation's private channel before releasing execution."""
    capture = getattr(run, 'event_capture', None)
    if capture is None:
        raise Infra('process_operation_subscription needs events_listen in setup')
    operation = process_id(args['operation'])
    marker = f'{capture}.operation-{operation}.ready'
    listener_alive(run, capture)
    command = shlex.join(['timeout', '15', 'sh', '-c', 'until test -f "$1"; do sleep 0.25; done', 'sh', marker])
    if run.fleet.sh('gateway', command, timeout=20).returncode:
        listener_alive(run, capture)
        raise Infra(f'private-operation.{operation} Reverb subscription did not become ready in 15 seconds')
    return []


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

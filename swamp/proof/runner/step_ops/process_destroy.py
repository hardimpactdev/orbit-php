"""Historical and outside inputs for cleanup of a Process made by the public API."""
import json
import re
import shlex

import fleet as fleet_module
import registry
from steps import Infra, check_json, json_value, nodes_of

# The only writable namespace here is one proof Process's directory. The old
# files hold at most the systemd owner marker, with no environment values.
ENV_DIRECTORY = '/etc/orbit/processes'
ENV_SCRIPT = r"""
import os
import re
import stat
import sys
import json

root, process, kind, *fixture_names = sys.argv[1:]
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
try:
    if kind != 'read':
        os.makedirs(root, mode=0o755, exist_ok=True)
    root_fd = os.open(root, flags)
except FileNotFoundError:
    print('{"present":false,"digests":0,"other":0}')
    sys.exit(0)
try:
    if kind != 'read':
        try:
            os.mkdir(process, mode=0o700, dir_fd=root_fd)
        except FileExistsError:
            pass
    folder = os.open(process, flags, dir_fd=root_fd)
except FileNotFoundError:
    print('{"present":false,"digests":0,"other":0}')
    sys.exit(0)
try:
    digest = '0' * 64 + '.env'
    if kind == 'clear-unexpected-file':
        os.unlink('outside.txt', dir_fd=folder)
    elif kind == 'digest-link':
        # A symlink to a known unrelated file. The runner never reads it.
        os.symlink('/etc/hostname', digest, dir_fd=folder)
    elif kind == 'digest-directory':
        os.mkdir(digest, mode=0o700, dir_fd=folder)
    elif kind != 'read':
        names = fixture_names or (['outside.txt'] if kind == 'unexpected-file' else [digest])
        for name in names:
            file = os.open(name, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600, dir_fd=folder)
            with os.fdopen(file, 'w') as stream:
                if fixture_names:
                    stream.write(f'# Orbit Process {process}\n')
    entries = os.listdir(folder)
    digests = sum(
        bool(re.fullmatch(r'[0-9a-f]{64}\.env', name))
        and stat.S_ISREG(os.stat(name, dir_fd=folder, follow_symlinks=False).st_mode)
        for name in entries
    )
    print(json.dumps({'present': True, 'digests': digests, 'other': len(entries) - digests}))
finally:
    os.close(folder)
    os.close(root_fd)
"""


def process_id(value):
    if type(value) is int and value > 0:
        return value
    if isinstance(value, str) and re.fullmatch(r'[1-9][0-9]{0,17}', value):
        return int(value)
    raise Infra('expected a positive proof Process id')


def proof_name(value, extra=()):
    if isinstance(value, str) and value in extra:
        return value
    if not isinstance(value, str) or not re.fullmatch(r'proof-[a-z0-9-]{1,48}', value):
        raise Infra('expected a proof- Process name')
    return value


def gateway_rows(run, sql):
    done = run.fleet.sh('gateway', shlex.join([
        'runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd', '.timeout 3000',
        '-json', '/home/orbit/.orbit/gateway.sqlite',
    ]), stdin_text=sql, timeout=15)
    if done.returncode:
        raise Infra(f'proof fixture database read/write failed (exit {done.returncode})')
    return json.loads(done.stdout or '[]')


def owned_process(run, node, pid, name):
    name = proof_name(name, extra=('mailpit',))
    node_id = process_id(run.fleet.nodes[node]['node_id'])
    rows = gateway_rows(run, f"""
        SELECT runtime, retired_runtime FROM processes
        WHERE id={pid} AND owner_id={node_id} AND name='{name}'
        AND owner_type IN ('node', 'App' || char(92) || 'Models' || char(92) || 'Node')
    """)
    if len(rows) != 1:
        raise Infra('the fixture is not the named proof Process on the selected Node')
    return rows[0]


def env_directory(run, node, pid, kind, names=()):
    done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', ENV_SCRIPT, ENV_DIRECTORY, str(pid), kind, *names]))
    if done.returncode:
        raise Infra(f'process env fixture {kind} failed on {node} (exit {done.returncode})')
    return json.loads(done.stdout)


@registry.step('process_env_plant', ('setup', 'act'), {'on', 'process', 'name', 'kind'}, names_node=True)
def process_env_plant(run, args):
    """Labelled historical digest or foreign entry. Never writes environment values."""
    node = nodes_of(run, 'process_env_plant', args['on'])[0]
    pid = process_id(args['process'])
    name = proof_name(args['name'])
    kind = args['kind']
    if kind not in ('historic-digest', 'historic-digests', 'digest-link', 'digest-directory', 'unexpected-file', 'clear-unexpected-file'):
        raise Infra('process_env_plant: unknown fixture kind')
    owned_process(run, node, pid, name)
    names = fixture_env_names(run, pid) if kind == 'historic-digests' else ()
    env_directory(run, node, pid, kind, names)
    return []


def fixture_env_names(run, pid):
    helper = f'{fleet_module.NODE_CHECKOUT}/tools/swamp-proof-guest/process-env-fixture-names.php'
    command = shlex.join(['runuser', '-u', 'orbit', '--', 'env', f'HOME={fleet_module.NODE_HOME}', 'php', helper, str(pid)])
    done = run.fleet.sh('gateway', command)
    if done.returncode:
        raise Infra('process env fixture could not render both filename forms')
    names = json.loads(done.stdout)
    if len(set(names)) != 2 or any(not re.fullmatch(r'[0-9a-f]{64}\.env', name) for name in names):
        raise Infra('process env fixture expected distinct legacy and keyed names')
    return names


@registry.step('process_env_facts', ('setup', 'act', 'expect'), {'on', 'process'}, {'expect', 'save'}, lock='read', names_node=True)
def process_env_facts(run, args):
    """Read presence and entry counts without reading filenames or file contents."""
    node = nodes_of(run, 'process_env_facts', args['on'])[0]
    pid = process_id(args['process'])
    facts = env_directory(run, node, pid, 'read')
    run.evidence_text(f'process-env-{pid}-{run.calls}.json', json.dumps(facts, indent=2))
    for key, name in (args.get('save') or {}).items():
        run.names[name] = json_value(facts, key)
    return [f'process_env_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


@registry.step('process_retired_fixture', ('setup',), {'on', 'process', 'name', 'action'}, lock='global', names_node=True)
def process_retired_fixture(run, args):
    """Save a product-created systemd unit before a switch. Restore it as a labelled historical retired runtime after it."""
    node = nodes_of(run, 'process_retired_fixture', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    row = owned_process(run, node, pid, name)
    action = args['action']
    unit = f'orbit-process-{pid}-{name}.service'
    path = '/etc/systemd/system/' + unit
    saved = run.__dict__.setdefault('process_retired_units', {})
    if action == 'capture' and row['runtime'] == 'systemd' and row['retired_runtime'] is None:
        done = run.fleet.sh(node, shlex.join(['cat', '--', path]))
        if done.returncode or f'X-Orbit-Process-ID={pid}' not in done.stdout.splitlines():
            raise Infra('process_retired_fixture: missing owned source unit')
        saved[node, pid] = done.stdout
        return []
    if action != 'restore' or row['runtime'] != 'docker' or row['retired_runtime'] is not None or (node, pid) not in saved:
        raise Infra('process_retired_fixture: restore needs a completed Docker switch and a captured owned unit')
    script = 'test ! -e "$1" && test ! -L "$1" && (set -C; umask 022; cat > "$1") && systemctl daemon-reload && systemctl enable --now "$2"'
    done = run.fleet.sh(node, shlex.join(['sh', '-ec', script, 'sh', path, unit]), stdin_text=saved[node, pid])
    if done.returncode:
        raise Infra(f'process_retired_fixture: restoring the captured unit failed (exit {done.returncode})')
    rows = gateway_rows(run, f"""
        UPDATE processes SET retired_runtime='systemd'
        WHERE id={pid} AND name='{name}' AND runtime='docker' AND retired_runtime IS NULL
        RETURNING id
    """)
    if rows != [{'id': pid}]:
        raise Infra('process_retired_fixture: the switched Process changed during the fixture setup')
    del saved[node, pid]
    return []


@registry.step('process_unit_start_fault', ('setup', 'act'), {'on', 'process', 'name', 'action'}, names_node=True)
def process_unit_start_fault(run, args):
    """Labelled external drop-in: force the next unit start to fail, or clear this exact drop-in."""
    node = nodes_of(run, 'process_unit_start_fault', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    owned_process(run, node, pid, name)
    unit = f'orbit-process-{pid}-{name}.service'
    folder = '/etc/systemd/system/' + unit + '.d'
    path = folder + '/99-proof-start-fault.conf'
    action = args['action']
    if action == 'install':
        script = 'test ! -L "$1" && mkdir -p -- "$1" && (set -C; umask 022; cat > "$2") && systemctl daemon-reload'
        content = '[Service]\nExecStartPre=/bin/false\n'
    elif action == 'clear':
        script = 'test ! -L "$1" && rm -f -- "$2" && (rmdir -- "$1" 2>/dev/null || :) && systemctl daemon-reload'
        content = None
    else:
        raise Infra('process_unit_start_fault: action must be install or clear')
    done = run.fleet.sh(node, shlex.join(['sh', '-ec', script, 'sh', folder, path]), stdin_text=content)
    if done.returncode:
        raise Infra(f'process_unit_start_fault: {action} failed on {node} (exit {done.returncode})')
    return []


@registry.step('process_destroy_facts', ('setup', 'expect'), {'process', 'expect'}, {'save'}, lock='read')
def process_destroy_facts(run, args):
    """Read the deletion record and count its Operations and events, with no intent or environment data."""
    pid = process_id(args['process'])
    rows = gateway_rows(run, f"""
        SELECT
            (SELECT status FROM processes WHERE id={pid}) AS process_status,
            (SELECT error_code FROM processes WHERE id={pid}) AS process_error,
            COUNT(*) AS operations,
            MAX(id) AS operation_id
        FROM operations WHERE kind='process.destroy' AND target_type='process' AND target_id={pid}
    """)
    facts = rows[0]
    capture = getattr(run, 'event_capture', None)
    if capture:
        done = run.fleet.sh('gateway', shlex.join(['cat', '--', capture]))
        frames = [json.loads(line) for line in done.stdout.splitlines()]
        facts['deleted_events'] = sum(frame.get('event') == 'process.deleted'
                                      and (frame.get('data') or {}).get('id') == pid for frame in frames)
        facts['created_events'] = sum(frame.get('event') == 'operation.created'
                                      and (frame.get('data') or {}).get('data', {}).get('target_id') == pid
                                      and (frame.get('data') or {}).get('data', {}).get('kind') == 'process.destroy' for frame in frames)
    for field, name in (args.get('save') or {}).items():
        run.names[name] = json_value(facts, field)
    run.evidence_text(f'process-destroy-{pid}-{run.calls}.json', json.dumps(facts, indent=2))
    return [f'process_destroy_facts: {failure}' for failure in check_json(facts, args['expect'])]


@registry.step('process_volume_present', ('expect',), {'on', 'name'}, lock='read', names_node=True)
def process_volume_present(run, args):
    """Check that the proof's named volume survives the container removal."""
    node = nodes_of(run, 'process_volume_present', args['on'])[0]
    name = proof_name(args['name'])
    done = run.fleet.sh(node, shlex.join(['docker', 'volume', 'inspect', '--format', '{{.Name}}', '--', name]))
    return [] if done.returncode == 0 and done.stdout.strip() == name else [f'volume {name} disappeared']


@registry.step('process_stop_hold', ('setup', 'act', 'expect'), {'on', 'process', 'name', 'action'}, names_node=True)
def process_stop_hold(run, args):
    """Labelled external drop-in: keep the actual systemd stop job open until the test releases it."""
    node = nodes_of(run, 'process_stop_hold', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    unit = f'orbit-process-{pid}-{name}.service'
    folder = f'/etc/systemd/system/{unit}.d'
    drop_in = f'{folder}/99-proof-stop-hold.conf'
    gate = f'/run/proof-process-stop-{pid}'
    action = args['action']
    if action == 'install':
        owned_process(run, node, pid, name)
        command = 'test ! -L "$1" && mkdir -p -- "$1" && (set -C; umask 022; cat > "$2") && systemctl daemon-reload'
        content = f"[Service]\nExecStop=/bin/sh -c 'while [ ! -e {gate} ]; do sleep 0.1; done'\n"
    elif action == 'wait':
        command = 'for i in $(seq 1 50); do [ "$(systemctl show -p ActiveState --value "$3")" = deactivating ] && exit 0; sleep 0.1; done; exit 1'
        content = None
    elif action == 'release':
        command, content = 'touch -- "$4"', None
    elif action == 'clear':
        command = 'test ! -L "$1" && rm -f -- "$2" "$4" && (rmdir -- "$1" 2>/dev/null || :) && systemctl daemon-reload'
        content = None
    else:
        raise Infra('process_stop_hold: unknown action')
    done = run.fleet.sh(node, shlex.join(['sh', '-ec', command, 'sh', folder, drop_in, unit, gate]), stdin_text=content)
    if done.returncode:
        raise Infra(f'process_stop_hold: {action} failed on {node} (exit {done.returncode})')
    return []


@registry.step('process_external_env_fixture', ('setup',), {'on', 'process', 'name'}, names_node=True)
def process_external_env_fixture(run, args):
    """Labelled historical unit: an outside environment source is present before destroy."""
    node = nodes_of(run, 'process_external_env_fixture', args['on'])[0]
    pid, name = process_id(args['process']), proof_name(args['name'])
    owned_process(run, node, pid, name)
    unit_path = f'/etc/systemd/system/orbit-process-{pid}-{name}.service'
    script = 'test ! -L "$1" && test -f /etc/hostname && sed -i "/^\\[Service\\]$/a EnvironmentFile=-/etc/hostname" "$1" && systemctl daemon-reload'
    done = run.fleet.sh(node, shlex.join(['sh', '-ec', script, 'sh', unit_path]))
    if done.returncode:
        raise Infra(f'process_external_env_fixture failed (exit {done.returncode})')
    return []

"""Shared observations and labelled case inputs for app-dev Instance fixtures."""
import json
import re
import shlex
import time

import registry
from steps import Infra, check_json, json_value

from step_ops.process_destroy import gateway_rows, process_id

GUEST_PROJECTS = ('orbit-instances', 'orbit-instances-nested')
DOTENV_CASES = {
    'missing-mailer', 'ambiguous-mailer', 'crlf-mailer', 'foreign-env-link',
    'malformed-env', 'foreign-mail-unit', 'old-app-account', 'nested-app-memberships',
}
DOTENV_SCRIPT = r"""
import os
import re
import stat
import sys
from pathlib import Path

path = Path(sys.argv[1])
kind = sys.argv[2]
if kind == 'foreign-env-link':
    target = path.with_name('.env.proof-outside')
    if target.exists() or target.is_symlink() or not stat.S_ISREG(path.lstat().st_mode):
        sys.exit('fixture needs a regular product .env and a free outside target')
    path.rename(target)
    path.symlink_to(target.name)
    sys.exit(0)

fd = os.open(path, os.O_RDWR | os.O_NOFOLLOW)
with os.fdopen(fd, 'r+b') as env:
    if not stat.S_ISREG(os.fstat(env.fileno()).st_mode):
        sys.exit('fixture needs a regular product .env')
    data = env.read()
    rows = data.splitlines(keepends=True)
    found = [i for i, row in enumerate(rows) if re.match(rb'^MAIL_MAILER=', row)]
    if kind == 'malformed-env':
        data = data + b'\nPROOF_UNTERMINATED="\n'
    elif len(found) != 1:
        sys.exit('fixture needs exactly one product MAIL_MAILER assignment')
    elif kind == 'missing-mailer':
        rows.pop(found[0])
        data = b''.join(rows)
    elif kind == 'ambiguous-mailer':
        data = data + b'\n' + rows[found[0]].rstrip(b'\r\n') + b'\n'
    elif kind == 'crlf-mailer':
        data = b'\r\n'.join(data.splitlines()) + b'\r\n'
    else:
        sys.exit('unknown historical dotenv input')
    env.seek(0)
    env.write(data)
    env.truncate()
"""


def guest_target(run, instance):
    """Use only the canonical product runtime selected by the nested Gateway."""
    instance = process_id(instance)
    rows = gateway_rows(run, f"""
        SELECT node_id, incus_project, container_name
        FROM instance_runtimes WHERE instance_id={instance}
    """)
    name = f'instance-{instance}'
    if len(rows) != 1 or rows[0]['incus_project'] not in GUEST_PROJECTS or rows[0]['container_name'] != name:
        raise Infra('Instance fixture requires a canonical Incus runtime')
    hosts = [host for host, node in run.fleet.nodes.items() if node['node_id'] == rows[0]['node_id']]
    if len(hosts) != 1 or hosts[0] != 'app-dev':
        raise Infra('Instance fixture requires its own app-dev runtime')
    return hosts[0], rows[0]['incus_project'], name


def guest_command(run, instance, argv, stdin=None, timeout=30, check=True):
    host, project, name = guest_target(run, instance)
    argv = ['incus', 'exec', '--project', project, name, '--', *argv]
    done = run.fleet.sh(host, shlex.join(argv), timeout=timeout, stdin_text=stdin)
    if check and done.returncode:
        # Keep files, guest command output, and environment values out of the verdict.
        raise Infra(f'Instance fixture {name} failed (exit {done.returncode})')
    return done


@registry.step('instance_guest_plant', ('setup', 'act'), {'instance', 'kind'}, lock='global')
def instance_guest_plant(run, args):
    """Inject only a labelled historical file shape or outside change into a product guest."""
    kind = args['kind']
    if kind not in DOTENV_CASES:
        raise Infra('instance_guest_plant: unknown fixture kind')
    instance = args['instance']
    if kind == 'foreign-mail-unit':
        script = ('set -C; umask 022; cat > /etc/systemd/system/orbit-mail-1025.socket; '
                  'systemctl daemon-reload')
        content = '# Outside proof socket; owned by the fixture\n[Socket]\nListenStream=127.0.0.1:1025\n'
        guest_command(run, instance, ['sh', '-ec', script], stdin=content)
    elif kind == 'old-app-account':
        script = ('test ! -e /etc/orbit/apparmor-off && test -z "$(getent passwd orbit)" && test -z "$(getent passwd 1000)" && '
                  'groupadd --gid 1000 orbit; useradd --uid 1000 --gid orbit --no-create-home --shell /usr/sbin/nologin orbit')
        guest_command(run, instance, ['sh', '-ec', script])
    elif kind == 'nested-app-memberships':
        script = ('test -f /etc/orbit/apparmor-off; id -nG agent | grep -qw www-data; '
                  'gpasswd -d agent www-data')
        guest_command(run, instance, ['sh', '-ec', script])
    else:
        guest_command(run, instance, ['python3', '-I', '-c', DOTENV_SCRIPT, '/srv/workspace/.env', kind])
    return []


MAIL_STATE = r"""
def mail_state(rows):
    mail = [row for row in rows if re.match(rb'^MAIL_MAILER=', row)]
    if not mail:
        return 'missing'
    if len(mail) > 1:
        return 'ambiguous'
    smtp = (b'MAIL_MAILER=smtp', b'MAIL_MAILER="smtp"', b"MAIL_MAILER='smtp'")
    return 'smtp' if mail[0] in smtp else 'other'
"""


@registry.step('instance_guest_facts', ('setup', 'expect'), {'instance'}, {'units', 'expect', 'save'}, lock='read')
def instance_guest_facts(run, args):
    """Read guest env metadata and app memberships. Expose mailer state but no env values or digest."""
    units = args.get('units', [])
    if not isinstance(units, list) or not all(isinstance(unit, str) and re.fullmatch(r'[A-Za-z0-9._@-]+\.service', unit) for unit in units):
        raise Infra('instance_guest_facts: units must be service names')
    script = MAIL_STATE + r"""
import grp
import json
import os
import pwd
import re
import stat
import subprocess
import sys

path = '/srv/workspace/.env'
facts = {'env': {'type': 'absent'}, 'old_app_account': 'orbit' in [item.pw_name for item in pwd.getpwall()],
         'units': {}, 'nested': os.path.exists('/etc/orbit/apparmor-off')}
for user in ('agent', 'www-data'):
    item = pwd.getpwnam(user)
    facts[user] = {'uid': item.pw_uid, 'groups': sorted(grp.getgrgid(gid).gr_name for gid in os.getgrouplist(user, item.pw_gid))}
try:
    meta = os.lstat(path)
except FileNotFoundError:
    pass
else:
    env = {'uid': meta.st_uid, 'gid': meta.st_gid, 'mode': oct(stat.S_IMODE(meta.st_mode)),
           'type': 'file' if stat.S_ISREG(meta.st_mode) else 'link' if stat.S_ISLNK(meta.st_mode) else 'other'}
    if env['type'] == 'file':
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), 'rb') as stream:
            rows = stream.read().splitlines()
        env['mail_state'] = mail_state(rows)
    facts['env'] = env
for unit in sys.argv[1:]:
    result = subprocess.run(['systemctl', 'show', '-p', 'ActiveState', '-p', 'InvocationID', '--', unit],
                            capture_output=True, text=True, check=True)
    facts['units'][unit] = dict(line.split('=', 1) for line in result.stdout.splitlines())
print(json.dumps(facts))
"""
    facts = json.loads(guest_command(run, args['instance'], ['python3', '-I', '-c', script, *units]).stdout)
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(facts, path)
    return [f'instance_guest_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


def checkpoint_rows(run, operation):
    return gateway_rows(run, f"""
        SELECT o.status AS operation, s.name, s.status AS step FROM operations o
        LEFT JOIN operation_engine_steps s ON s.operation_id=o.id
        WHERE o.id={operation} ORDER BY s.id
    """)


@registry.step('fixture_operation_checkpoint', ('setup', 'act', 'expect'), {'operation'}, {'step', 'status', 'seconds'}, lock='read')
def fixture_operation_checkpoint(run, args):
    """Assert a product Operation is held at the expected point. Arm the independent blocker before admitting it."""
    operation = process_id(args['operation'])
    step = args.get('step')
    wanted = args.get('status') or ('sent' if step else 'running')
    seconds = args.get('seconds', 20)
    if type(seconds) is not int or not 1 <= seconds <= 120:
        raise Infra('fixture_operation_checkpoint: seconds must be an integer from 1 to 120')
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


@registry.step('instance_guest_refresh_fault', ('setup', 'act'), {'instance', 'action'}, lock='global')
def instance_guest_refresh_fault(run, args):
    """Fail the next start of the already-running web unit, after dotenv and cache work."""
    instance, action = args['instance'], args['action']
    unit = 'orbit-frankenphp.service'
    folder = '/etc/systemd/system/' + unit + '.d'
    drop_in = folder + '/99-proof-refresh-fault.conf'
    if action == 'install':
        guest_command(run, instance, ['systemctl', 'is-active', '--quiet', unit])
        script = 'test ! -L "$1" && mkdir -p -- "$1" && (set -C; umask 022; cat > "$2") && systemctl daemon-reload'
        content = '[Service]\nExecStartPre=/bin/false\n'
    elif action == 'clear':
        script = 'test ! -L "$1" && rm -f -- "$2" && systemctl daemon-reload'
        content = None
    else:
        raise Infra('instance_guest_refresh_fault: expected install or clear')
    guest_command(run, instance, ['sh', '-ec', script, 'sh', folder, drop_in], stdin=content)
    return []

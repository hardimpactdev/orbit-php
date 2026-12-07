"""SMTP and outside Mailpit faults for the development mail proof."""
import json
import re
import secrets
import shlex
import time

import registry
from steps import (
    Infra,
    api,
    check_json,
    events,
    fleet_module,
    json_value,
    listener_alive,
    nodes_of,
)


def process_id(value):
    if type(value) is int and value > 0:
        return value
    if isinstance(value, str) and re.fullmatch(r'[1-9][0-9]{0,17}', value):
        return int(value)
    raise Infra('expected a positive proof Process id')


def gateway_rows(run, sql):
    done = run.fleet.sh('gateway', shlex.join([
        'runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd', '.timeout 3000',
        '-json', '/home/orbit/.orbit/gateway.sqlite',
    ]), stdin_text=sql, timeout=15)
    if done.returncode:
        raise Infra(f'proof fixture database read/write failed (exit {done.returncode})')
    return json.loads(done.stdout or '[]')


def owned_process(run, node, pid, name):
    if name != "mailpit":
        raise Infra("expected the disposable Mailpit process")
    node_id = process_id(run.fleet.nodes[node]['node_id'])
    rows = gateway_rows(run, f"""
        SELECT runtime, retired_runtime FROM processes
        WHERE id={pid} AND owner_id={node_id} AND name='{name}'
        AND owner_type IN ('node', 'App' || char(92) || 'Models' || char(92) || 'Node')
    """)
    if len(rows) != 1:
        raise Infra('the fixture is not the named proof Process on the selected Node')
    return rows[0]


SMTP_SCRIPT = r"""
import smtplib
import sys
from email.message import EmailMessage

port, subject, action = sys.argv[1:]
with smtplib.SMTP('127.0.0.1', int(port), timeout=8) as smtp:
    if action == 'send':
        message = EmailMessage()
        message['From'] = 'runner@example.test'
        message['To'] = 'mailpit@example.test'
        message['Subject'] = subject
        message.set_content('Orbit proof fixture')
        smtp.send_message(message)
    elif smtp.noop()[0] != 250:
        sys.exit(1)
"""


@registry.step('mailpit_smtp', ('setup', 'expect'), {'instance', 'port'}, {'save'})
def mailpit_smtp(run, args):
    """Check SMTP on the guest loopback or deliver one distinct proof message."""
    port = args['port']
    if port not in (1025, 2525):
        raise Infra('mailpit_smtp: expected one of the two Orbit mail ports')
    save = (args.get('save') or {}).get('subject')
    subject = 'orbit-proof-' + secrets.token_hex(8) if save else ''
    done = guest_command(run, args['instance'], ['python3', '-I', '-c', SMTP_SCRIPT, str(port), subject,
                                                  'send' if save else 'probe'], check=False)
    if done.returncode:
        return [f'mailpit_smtp: port {port} did not accept SMTP']
    if save:
        run.names[save] = subject
    return []


@registry.step('mailpit_inbox', ('expect',), {'on', 'subject'}, lock='read', names_node=True)
def mailpit_inbox(run, args):
    """The product Mailpit fixture publishes its API only on the Node loopback at port 18025."""
    node = nodes_of(run, 'mailpit_inbox', args['on'])[0]
    subject = args['subject']
    if not isinstance(subject, str) or not subject.startswith('orbit-proof-'):
        raise Infra('mailpit_inbox: expected a saved proof subject')
    script = ('import json,sys,urllib.parse,urllib.request; '
              'query=urllib.parse.urlencode({"query":"subject:"+sys.argv[1]}); '
              'answer=json.load(urllib.request.urlopen("http://127.0.0.1:18025/api/v1/search?"+query, timeout=5)); '
              'sys.exit(not any(m.get("Subject")==sys.argv[1] for m in answer.get("messages",[])))')
    for _ in range(10):
        done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', script, subject]), timeout=8)
        if not done.returncode:
            return []
        run.sleep(0.5)
    return ['mailpit_inbox: the proof subject did not arrive']


@registry.step('mailpit_dnat_fault', ('setup', 'act'), {'on', 'process', 'action'}, lock='global', names_node=True)
def mailpit_dnat_fault(run, args):
    """Remove and restore the exact Docker DNAT rule of the disposable proof Mailpit container."""
    node = nodes_of(run, 'mailpit_dnat_fault', args['on'])[0]
    pid = process_id(args['process'])
    name = 'mailpit'
    rows = owned_process(run, node, pid, name)
    if rows['runtime'] != 'docker':
        raise Infra('mailpit_dnat_fault: expected the fixture Docker Process')
    action = args['action']
    key = node, pid
    held = run.__dict__.setdefault('mailpit_rules', {})
    if action == 'install' and key not in held:
        container = f'orbit-process-{pid}-{name}'
        script = ('import json,shlex,subprocess,sys\n'
                  'inspect=subprocess.check_output(["docker","inspect","-f","{{json .NetworkSettings.Networks}}",sys.argv[1]])\n'
                  'targets={v["IPAddress"]+":1025" for v in json.loads(inspect).values() if v["IPAddress"]}\n'
                  'lines=subprocess.check_output(["iptables","-t","nat","-S","DOCKER"],text=True).splitlines()\n'
                  'rules=[shlex.split(line)[2:] for line in lines if line.startswith("-A DOCKER ")]\n'
                  'def has(rule,key,value):\n'
                  '    return key in rule and rule[rule.index(key)+1] in value\n'
                  'matches=[(i,r) for i,r in enumerate(rules,1) if has(r,"--dport",{"1025"}) and has(r,"--to-destination",targets)]\n'
                  'if len(matches)!=1: sys.exit(1)\n'
                  'i,rule=matches[0]\n'
                  'subprocess.run(["iptables","-w","-t","nat","-D","DOCKER",*rule],check=True)\n'
                  'print(json.dumps([i,rule]))')
        done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', script, container]))
        if done.returncode:
            raise Infra('mailpit_dnat_fault: fixture did not have one exact Docker SMTP translation')
        held[key] = json.loads(done.stdout)
    elif action == 'clear' and key in held:
        index, rule = held[key]
        done = run.fleet.sh(node, shlex.join(['iptables', '-w', '-t', 'nat', '-I', 'DOCKER', str(index), *rule]))
        if done.returncode:
            raise Infra('mailpit_dnat_fault: could not restore the Docker SMTP translation')
        del held[key]
    else:
        raise Infra('mailpit_dnat_fault: expected install on a new fault or clear on an installed fault')
    return []


GUEST_PROJECTS = ('orbit-instances', 'orbit-instances-nested')
GUEST_CASES = {
    'missing-mailer', 'ambiguous-mailer', 'crlf-mailer', 'foreign-env-link',
    'malformed-env', 'foreign-mail-unit', 'old-app-account', 'nested-app-memberships',
    'oversized-env', 'missing-proxy', 'socket-listen-drift',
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
    if kind == 'oversized-env':
        env.truncate(2 * 1024 * 1024)
        sys.exit(0)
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


@registry.step('mail_guest_plant', ('setup', 'act'), {'instance', 'kind'}, lock='global')
def mail_guest_plant(run, args):
    """Inject only a labelled historical file shape or outside change into a product guest."""
    kind = args['kind']
    if kind not in GUEST_CASES:
        raise Infra('mail_guest_plant: unknown fixture kind')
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
    elif kind == 'missing-proxy':
        script = ('file=/usr/lib/systemd/systemd-socket-proxyd; test -x "$file"; '
                  'test ! -e "$file.proof-held"; mv -- "$file" "$file.proof-held"')
        guest_command(run, instance, ['sh', '-ec', script])
    elif kind == 'socket-listen-drift':
        script = ('directory=/run/systemd/system/socket.d; mkdir -p "$directory"; set -C; '
                  'cat > "$directory/99-proof-mail-listen.conf"; systemctl daemon-reload')
        guest_command(run, instance, ['sh', '-ec', script],
                      stdin='[Socket]\nListenStream=\nListenStream=/run/proof-mail-%N.sock\n')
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


@registry.step('mail_guest_facts', ('setup', 'expect'), {'instance'}, {'units', 'expect', 'save'}, lock='read')
def mail_guest_facts(run, args):
    """Read guest env metadata and app memberships. Expose mailer state but no env values or digest."""
    units = args.get('units', [])
    if not isinstance(units, list) or not all(isinstance(unit, str) and re.fullmatch(r'[A-Za-z0-9._@-]+\.(service|socket)', unit) for unit in units):
        raise Infra('mail_guest_facts: units must be service names')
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
for user in ('agent', 'www-data', 'orbit'):
    if user == 'orbit' and not facts['old_app_account']:
        continue
    item = pwd.getpwnam(user)
    facts[user] = {'uid': item.pw_uid, 'gid': item.pw_gid, 'groups': sorted(grp.getgrgid(gid).gr_name for gid in os.getgrouplist(user, item.pw_gid))}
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
        env['keys'] = {match[1].decode('ascii'): True for row in rows
                       if (match := re.match(rb'^([A-Za-z_][A-Za-z0-9_]*)=', row))}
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
    failures = []
    for assertion in args.get('expect') or []:
        if set(assertion) == {'path', 'contains'}:
            path = assertion['path']
            values = json_value(facts, path)
            if not isinstance(values, list) or assertion['contains'] not in values:
                failures.append(f"{path} lacks {assertion['contains']}")
        else:
            failures.extend(check_json(facts, [assertion]))
    return [f'mail_guest_facts: {failure}' for failure in failures]


def checkpoint_rows(run, operation):
    return gateway_rows(run, f"""
        SELECT o.status AS operation, s.name, s.status AS step FROM operations o
        LEFT JOIN operation_engine_steps s ON s.operation_id=o.id
        WHERE o.id={operation} ORDER BY s.id
    """)


@registry.step('mail_operation_checkpoint', ('setup', 'act', 'expect'), {'operation'}, {'step', 'status', 'seconds'}, lock='read')
def mail_operation_checkpoint(run, args):
    """Assert a product Operation is held at the expected point. Arm the independent blocker before admitting it."""
    operation = process_id(args['operation'])
    step = args.get('step')
    wanted = args.get('status') or ('sent' if step else 'running')
    seconds = args.get('seconds', 20)
    if type(seconds) is not int or not 1 <= seconds <= 120:
        raise Infra('mail_operation_checkpoint: seconds must be an integer from 1 to 120')
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        rows = checkpoint_rows(run, operation)
        actual = next((row['step'] for row in rows if row['name'] == step), None) if step else (
            rows[0]['operation'] if rows else None)
        if actual == wanted:
            return []
        terminal = rows and rows[0]['operation'] in ('succeeded', 'failed', 'cancelled')
        if terminal or time.monotonic() >= end:
            return [f'Operation {operation} {step or "status"} was {actual!r}, expected held at {wanted!r}']
        run.sleep(0.25)
    return [f'Operation {operation} did not reach {step or "status"}={wanted!r}']


@registry.step('mail_operation_deadline', ('act',), {'operation'}, lock='read')
def mail_operation_deadline(run, args):
    """Wait past the admitted deadline while the engine is paused."""
    operation = process_id(args['operation'])
    rows = gateway_rows(run, f"""
        select json_extract(state,'$.engine.deadline_ms') as deadline
        from operations where id={operation} and kind='instance.mail_update' and status='queued'
    """)
    if len(rows) != 1 or type(rows[0]['deadline']) is not int:
        raise Infra('the queued mail Operation has no deadline')
    seconds = (rows[0]['deadline'] - time.time() * 1000) / 1000
    if not 0 < seconds <= 125:
        raise Infra('the queued mail Operation is outside its expected budget')
    run.sleep(seconds + 0.25)
    return []


@registry.step('mail_guest_refresh_fault', ('setup', 'act'), {'instance', 'action'}, lock='global')
def mail_guest_refresh_fault(run, args):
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
        script = 'test ! -L "$1" && rm -f -- "$2" && systemctl daemon-reload && systemctl start orbit-frankenphp.service'
        content = None
    else:
        raise Infra('mail_guest_refresh_fault: expected install or clear')
    guest_command(run, instance, ['sh', '-ec', script, 'sh', folder, drop_in], stdin=content)
    return []

LISTENER = r"""
import socket
import sys
import time

family, port = sys.argv[1:]
with socket.socket(socket.AF_INET6 if family == 'v6' else socket.AF_INET) as listener:
    if family == 'v6':
        listener.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
    listener.bind(('::1' if family == 'v6' else '127.0.0.1', int(port)))
    listener.listen()
    time.sleep(600)
"""

def fixture_port(value):
    if type(value) is not int or not (value in (1025, 2525) or 18000 <= value <= 18999):
        raise Infra('guest fixture port must be an Orbit mail port or a 18xxx test port')
    return str(value)


@registry.step('mail_guest_listener', ('setup', 'act'), {'instance', 'port', 'family', 'action'}, lock='global')
def mail_guest_listener(run, args):
    """A labelled outside TCP listener, with bounded lifetime and a readiness check."""
    port = fixture_port(args['port'])
    family, action = args['family'], args['action']
    if family not in ('v4', 'v6'):
        raise Infra('mail_guest_listener: family must be v4 or v6')
    instance = args['instance']
    unit = f'orbit-proof-listener-{family}-{port}.service'
    if action == 'clear':
        guest_command(run, instance, ['systemctl', 'stop', unit])
        return []
    if action != 'install':
        raise Infra('mail_guest_listener: action must be install or clear')
    guest_command(run, instance, ['systemd-run', '--quiet', '--collect', '--unit', unit,
                                  '--property=RuntimeMaxSec=600', '/usr/bin/python3', '-I', '-c', LISTENER, family, port])
    # Verify this unit owns the socket. An already-live foreign listener is
    # not proof that the transient unit started or bound.
    script = ('pid=$(systemctl show -p MainPID --value "$1"); '
              'test "$pid" -gt 0 && ss -H -ltnp "$2" | grep -q "pid=$pid,"')
    for _ in range(20):
        done = guest_command(run, instance, ['sh', '-ec', script, 'sh', unit, 'sport = :' + port], check=False)
        if not done.returncode:
            return []
        run.sleep(0.25)
    return ['mail_guest_listener: the transient unit did not bind the proof port']


@registry.step('mail_guest_power_fixture', ('setup', 'act'), {'instance', 'state'}, lock='global')
def mail_guest_power_fixture(run, args):
    """Labelled outside guest stop/start on the exact product runtime, like a host event."""
    state = args['state']
    if state not in ('start', 'stop'):
        raise Infra('mail_guest_power_fixture: state must be start or stop')
    host, project, name = guest_target(run, args['instance'])
    argv = ['incus', state, '--project', project, name]
    if state == 'stop':
        argv.extend(['--timeout', '30'])
    done = run.fleet.sh(host, shlex.join(argv), timeout=40)
    if done.returncode:
        raise Infra(f'mail_guest_power_fixture: {state} failed (exit {done.returncode})')
    return []



@registry.step('mail_operation_subscribed', ('act',), {'operation'}, lock='global')
def mail_operation_subscribed(run, args):
    """Relay the committed created notice while the engine is paused, then wait for the private acknowledgment."""
    capture = getattr(run, 'event_capture', None)
    if capture is None:
        raise Infra('mail_operation_subscribed needs events_listen')
    operation = process_id(args['operation'])
    listener_alive(run, capture)
    code = ("require 'vendor/autoload.php'; $app = require 'bootstrap/app.php'; "
            "$app->make(Illuminate\\Contracts\\Console\\Kernel::class)->bootstrap(); "
            "app(App\\Infrastructure\\Engine\\RustFirewallNotices::class)->relay();")
    command = 'cd ' + shlex.quote(fleet_module.NODE_CHECKOUT + '/apps/gateway') + ' && ' + shlex.join([
        'runuser', '-u', 'orbit', '--', 'env', 'HOME=' + fleet_module.NODE_HOME, 'php', '-r', code,
    ])
    if run.fleet.sh('gateway', command, timeout=15).returncode:
        raise Infra('the product mail Operation notice relay failed')
    marker = f'{capture}.operation-{operation}.ready'
    wait = shlex.join(['timeout', '15', 'sh', '-c', 'until test -f "$1"; do sleep 0.25; done', 'sh', marker])
    if run.fleet.sh('gateway', wait, timeout=20).returncode:
        listener_alive(run, capture)
        raise Infra(f'private-operation.{operation} subscription was not acknowledged')
    return []


def mail_event(name, channel, fields):
    return {'event': name, 'where': [
        {'path': 'channel', 'equals': channel},
        *[{'path': f'data.{key}', 'equals': value} for key, value in fields.items()],
    ]}


@registry.step('mail_operation_facts', ('expect',), {'instance'}, {
    'operation', 'expected', 'cache_calls', 'restarts', 'operations', 'activities',
}, lock='read')
def mail_operation_facts(run, args):
    """Check durable mail Operations, Activity and Reverb events, without reading private values."""
    instance = process_id(args['instance'])
    expected = args.get('expected', 'succeeded')
    failures = []
    count = args.get('operations', 0 if 'operation' not in args else None)
    if count is not None:
        rows = gateway_rows(run, f"select count(*) as count from operations where kind='instance.mail_update' and target_id={instance}")
        if rows != [{'count': count}]:
            failures.append(f'expected {count} mail Operations')
    activity_count = args.get('activities', 0 if 'operation' not in args else None)
    if activity_count is not None:
        rows = gateway_rows(run, "select count(*) as count from activity_log where command='instance:mail:update'")
        if rows != [{'count': activity_count}]:
            failures.append(f'expected {activity_count} mail Activity rows')
    if 'operation' not in args:
        forbidden = [
            mail_event(name, 'private-orbit', {'data.kind': 'instance.mail_update'})
            for name in ('operation.created', 'operation.updated')
        ] + [
            mail_event(name, 'private-orbit', {'data.command': 'instance:mail:update'})
            for name in ('activity.created', 'activity.updated')
        ]
        return failures + events(run, {'has': [], 'none': forbidden})
    operation = process_id(args['operation'])
    rows = gateway_rows(run, f"""
        select status,error_code,request_id,json_extract(state,'$.engine.owner') as owner,
            coalesce(json_extract(state,'$.swamp_run_id'),'') as run,
            json_type(result,'$.mailer.before_sha256') as revision
        from operations where id={operation} and kind='instance.mail_update' and target_id={instance}
    """)
    steps = gateway_rows(run, f"""
        select name,action,status,error_code,first_sent_ms,done_ms,done_ms-first_sent_ms as elapsed_ms
        from operation_engine_steps where operation_id={operation} order by id
    """)
    run.evidence_text(f'mail-operation-{operation}-primitives.json', json.dumps(steps, indent=2))
    wanted = {'status': expected, 'owner': 'rust', 'revision': None}
    if len(rows) != 1 or any(rows[0][key] != value for key, value in wanted.items()) or rows[0]['run'] not in ('', f'engine-{operation}'):
        return failures + ['the mail Operation does not have the expected Rust-owned outcome']
    cache = sum(step['action'] == 'laravel.config.clear' for step in steps)
    restarts = sum(step['name'].startswith('mailer-unit-') and '-restart-' in step['name'] for step in steps)
    if cache != args.get('cache_calls', cache):
        failures.append(f'Artisan cache clears ordered: {cache}')
    if restarts != args.get('restarts', restarts):
        failures.append(f'PHP restarts ordered: {restarts}')
    terminal = {'id': operation, 'data.status': expected}
    activity = {'data.command': 'instance:mail:update', 'data.request_id': rows[0]['request_id']}
    return failures + events(run, {'has': [
        mail_event('operation.created', 'private-orbit', {'id': operation}),
        mail_event('operation.updated', 'private-orbit', terminal),
        mail_event('operation.updated', f'private-operation.{operation}', terminal),
        mail_event('activity.created', 'private-orbit', activity),
        mail_event('activity.updated', 'private-orbit', {**activity, 'data.status': 'succeeded'}),
    ]})


@registry.step('mail_monorepo_root_file', ('setup',), {'instance'}, lock='global')
def mail_monorepo_root_file(run, args):
    """Label the historical workspace-root location using the product-rendered application .env."""
    script = ('set -eu; cd /srv/workspace; test -f packages/backend/.env && test ! -L packages/backend/.env; '
              'test ! -e .env && test ! -L .env; cp -a -- packages/backend/.env .env')
    guest_command(run, args['instance'], ['sh', '-c', script])
    return []


@registry.step('mail_file_preserved', ('setup', 'expect'), {'instance', 'phase'}, lock='read')
def mail_file_preserved(run, args):
    """Compare every unrelated dotenv byte and its metadata across the exact mail edit."""
    script = r"""
import hashlib, json, os, re, stat
name = '/srv/workspace/.env'
with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NOATIME), 'rb') as stream:
    data = stream.read()
    entry = os.fstat(stream.fileno())
    attrs = {key: hashlib.sha256(os.getxattr(stream.fileno(), key)).hexdigest() for key in os.listxattr(stream.fileno())}
normalized = re.sub(rb'(?m)^(MAIL_MAILER=["\x27]?)(?:log|smtp)(?=["\x27]?\r?$)', rb'\1__MAIL__', data)
print(json.dumps({'unrelated bytes': hashlib.sha256(normalized).hexdigest(), 'mode': stat.S_IMODE(entry.st_mode),
    'uid': entry.st_uid, 'gid': entry.st_gid, 'mtime': entry.st_mtime_ns, 'extended attributes': attrs}))
"""
    snapshot = json.loads(guest_command(run, args['instance'], ['python3', '-I', '-c', script]).stdout)
    instance = process_id(args['instance'])
    held = run.__dict__.setdefault('mail_env_revisions', {})
    if args['phase'] == 'before':
        held[instance] = snapshot
    elif args['phase'] == 'after':
        # PHP and other application readers can advance atime after the edit publishes.
        if instance not in held:
            raise Infra('mail_file_preserved needs a before snapshot')
        changed = [key for key, value in snapshot.items() if held[instance][key] != value]
        if changed:
            return ['the mail update changed dotenv ' + ', '.join(changed)]
    else:
        raise Infra('mail_file_preserved needs before or after')
    return []


@registry.step('mail_reserved_port', ('act',), {'instance', 'key'}, lock='global')
def mail_reserved_port(run, args):
    """Set a labelled deployment configuration on the disposable Rust Gateway, then use its HTTP route."""
    instance = process_id(args['instance'])
    token = secrets.token_hex(6)
    script = r"""
set -eu
units='orbit-gateway-engine.service orbit-gateway-rust-worker.service orbit-gateway-rust.service'
for unit in $units; do
    directory="/run/systemd/system/$unit.d"
    override="$directory/99-proof-mail-reserved-port-$2.conf"
    if test "$1" = install; then
        mkdir -p "$directory"
        (set -C; printf '[Service]\nEnvironment=ORBIT_INSTANCES_MAILPIT_PORT=5173\n' > "$override")
    else
        rm -f -- "$override"
    fi
done
systemctl daemon-reload
for unit in $units; do
    if systemctl is-active --quiet "$unit"; then systemctl restart "$unit"; fi
done
"""

    def configure(mode):
        done = run.fleet.sh('gateway', shlex.join(['sh', '-c', script, 'sh', mode, token]), timeout=90)
        if done.returncode:
            raise Infra(f'the reserved mail port fixture could not {mode} the Rust Gateway configuration')

    try:
        configure('install')
        return api(run, {'method': 'POST', 'path': f'instances/{instance}/mail', 'body': {}, 'key': args['key'],
                         'expect': {'status': 422, 'code': 'instance.dev_band_reserved', 'request_id': True, 'request': 'none'}})
    finally:
        configure('clear')

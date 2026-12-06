"""Outside SQL locks and redacted receipt observations for database.write cases."""

import ipaddress
import json
import re
import shlex

import registry
from steps import Infra

SQLITE_LOCK = '''
import sqlite3
import sys
import time

with sqlite3.connect(sys.argv[1]) as db:
    db.execute('BEGIN IMMEDIATE')
    print('locked', flush=True)
    time.sleep(120)
'''

MYSQL_LOGIN = '''
$options = [PDO::ATTR_TIMEOUT => 5, Pdo\\Mysql::ATTR_SSL_CIPHER => 'HIGH', Pdo\\Mysql::ATTR_SSL_VERIFY_SERVER_CERT => false];
$db = new PDO("mysql:host={$argv[1]};port={$argv[2]};dbname={$argv[3]}", $argv[3], $argv[4], $options);
'''

MYSQL_LOCK = MYSQL_LOGIN + '''
$db->beginTransaction();
$db->query('SELECT id FROM items WHERE id = 1 FOR UPDATE');
echo "locked\\n";
sleep(90);
'''

MYSQL_ACTIVE = MYSQL_LOGIN + '''
$query = $db->prepare('SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID <> CONNECTION_ID() AND INFO LIKE ?');
$end = microtime(true) + 10;
do {
    $query->execute(['%' . $argv[5] . '%']);
    $active = (int) $query->fetchColumn() > 0;
    $query->closeCursor();
    if ($active === ($argv[6] === 'present')) {
        sleep((int) $argv[7]);
        exit(0);
    }
    if ($argv[6] === 'absent') {
        exit(1);
    }
    usleep(100000);
} while (microtime(true) < $end);
exit(1);
'''


@registry.step('database_write_sqlite_lock', ('setup', 'act'), {'path', 'state'})
def database_write_sqlite_lock(run, args):
    """An outside SQLite client holds its real write lock until released or cleaned up."""
    path = str(args['path'])
    match = re.fullmatch(r'/home/orbit/write-proof/([a-z0-9-]+)\.sqlite', path)
    if match is None:
        raise Infra('database_write_sqlite_lock needs a write-proof fixture path')
    locks = run.__dict__.setdefault('database_write_sqlite_locks', {})
    if args['state'] == 'release':
        handle = locks.pop(path, None)
        if handle is None:
            raise Infra('database_write_sqlite_lock did not acquire the requested path')
        handle.finish(5)
        run.background.remove(handle)
        return []
    if args['state'] != 'acquire' or path in locks:
        raise Infra('database_write_sqlite_lock needs a fresh acquire or a release')
    unit = 'orbit-proof-lock-' + match[1]
    command = shlex.join(['systemd-run', '--quiet', '--wait', '--pipe', '--collect', '--unit', unit,
                          '--uid=orbit', 'python3', '-I', '-c', SQLITE_LOCK, path])
    handle = run.fleet.background('app-dev', command, shlex.join(['systemctl', 'stop', unit]))
    run.background.append(handle)
    locks[path] = handle
    if not handle.started(10):
        raise Infra('the outside SQLite client did not acquire its lock')
    return []


@registry.step('database_write_mysql_lock', ('setup', 'act'), {'database', 'state'}, {'host', 'port', 'password'})
def database_write_mysql_lock(run, args):
    """Hold an InnoDB row lock using the external fixture's own login."""
    database = str(args['database'])
    if not re.fullmatch(r'dbw_[a-z0-9_]+', database):
        raise Infra('database_write_mysql_lock needs an external write-proof database')
    handle = getattr(run, 'database_write_mysql_lock', None)
    if args['state'] == 'release' and handle is not None:
        handle.finish(5)
        run.background.remove(handle)
        run.database_write_mysql_lock = None
        return []
    if args['state'] != 'acquire' or handle is not None:
        raise Infra('database_write_mysql_lock needs a fresh acquire or a release')
    unit = 'orbit-proof-lock-' + database.replace('_', '-')
    command = shlex.join(['systemd-run', '--quiet', '--wait', '--pipe', '--collect', '--unit', unit,
                          '--uid=orbit', 'php', '-r', MYSQL_LOCK, *mysql_login(args)])
    handle = run.fleet.background('gateway', command, shlex.join(['systemctl', 'stop', unit]))
    run.background.append(handle)
    run.database_write_mysql_lock = handle
    if not handle.started(10) or handle.ended() is not None:
        raise Infra('the outside MySQL client did not acquire its lock')
    return []


def mysql_login(args):
    host = str(ipaddress.IPv4Address(args['host']))
    port = int(args['port'])
    database = str(args['database'])
    password = str(args['password'])
    if not 0 < port <= 65535 or not re.fullmatch(r'dbw_[a-z0-9_]+', database) or not re.fullmatch(r'dbw-synthetic-[a-z0-9-]+', password):
        raise Infra('the MySQL fault needs an external write-proof login')
    return [host, str(port), database, password]


@registry.step('database_write_mysql_active', ('act', 'expect'), {'database', 'host', 'port', 'password', 'marker', 'state'}, {'quiet_seconds'}, lock='read')
def database_write_mysql_active(run, args):
    """Use the fixture login to check whether its own server still lists the marked write."""
    state = args['state']
    quiet = int(args.get('quiet_seconds', 0))
    if state not in ('present', 'absent') or not 0 <= quiet <= 30 or not re.fullmatch(r'[a-z0-9 -]+', args['marker']):
        raise Infra('database_write_mysql_active needs a fixture marker and a bounded state check')
    command = shlex.join(['runuser', '-u', 'orbit', '--', 'php', '-r', MYSQL_ACTIVE,
                          *mysql_login(args), args['marker'], state, str(quiet)])
    done = run.fleet.sh('gateway', command, timeout=quiet + 25)
    if done.returncode not in (0, 1):
        raise Infra('the MySQL fixture login could not inspect its sessions')
    return [f'the marked MySQL write was not {state}'] if done.returncode else []


JOURNAL_FACTS = '''
import json
import sys
import time

operation, expected = sys.argv[1:]
end = time.monotonic() + 15
while True:
    records = []
    with open('/var/lib/orbit/executor/journal', 'rb') as journal:
        for line in journal.read().split(b'\\n'):
            # The journal's reader also skips unreadable or torn lines.
            try:
                row = json.loads(line)
            except (ValueError, UnicodeError):
                continue
            if isinstance(row, dict) and row.get('action') == 'database.sql.write' and row.get('operation', '').startswith(operation + ':'):
                records.append(row)
    kinds = [row['record'] for row in records]
    claims = {row['nonce'] for row in records if row['record'] == 'open'}
    identities = {(row['operation'], row['target']) for row in records}
    matches = not records if expected == 'absent' else expected in kinds
    if matches or time.monotonic() >= end or expected == 'absent':
        print(json.dumps({'matched': matches, 'claims': len(claims), 'identities': len(identities)}))
        break
    time.sleep(0.1)
'''


@registry.step('database_write_journal', ('act', 'expect'), {'operation', 'wait'}, {'interrupt', 'on'})
def database_write_journal(run, args):
    """Observe an order's journal state without exporting any order input or result. The crash is a case input."""
    operation = str(args['operation'])
    state = args['wait']
    node = args.get('on', 'app-dev')
    if not operation.isdecimal() or state not in ('open', 'done', 'absent') or node not in ('app-dev', 'gateway'):
        raise Infra('database_write_journal needs an Operation id and open, done or absent')
    command = shlex.join(['python3', '-I', '-c', JOURNAL_FACTS, operation, state])
    result = run.fleet.sh(node, command, timeout=20)
    if result.returncode:
        raise Infra('database_write_journal could not read the executor journal')
    facts = json.loads(result.stdout)
    run.evidence_text(f'database-write-journal-{operation}-{state}.json', json.dumps(facts))
    if not facts['matched'] or facts['claims'] > 1 or facts['identities'] > 1:
        raise Infra(f'database_write_journal expected one identity in state {state}: {facts}')
    if args.get('interrupt'):
        if state != 'open':
            raise Infra('database_write_journal can only interrupt an open order')
        stopped = run.fleet.sh(node, 'systemctl kill --signal=SIGKILL orbit-executor.service')
        if stopped.returncode:
            raise Infra('the executor crash fault could not be applied')
        started = run.fleet.sh(node, 'systemctl start orbit-executor.service')
        if started.returncode:
            raise Infra('the executor could not be restarted after its crash')
    return []


@registry.step('database_write_events_redacted', ('expect',), {'absent'}, lock='read')
def database_write_events_redacted(run, args):
    """Check the captured frames for a synthetic SQL or connection credential marker."""
    capture = getattr(run, 'event_capture', None)
    if not capture:
        raise Infra('database_write_events_redacted needs events_listen')
    result = run.fleet.sh('gateway', shlex.join(['grep', '-qF', '--', str(args['absent']), capture]))
    if result.returncode not in (0, 1):
        raise Infra('database_write_events_redacted could not read the capture')
    return ['write event exposed the synthetic input marker'] if result.returncode == 0 else []


@registry.step('database_write_follow', ('act',), {'operation'}, lock='read')
def database_write_follow(run, args):
    """Wait for Reverb to acknowledge the private Operation subscription before releasing a held write."""
    capture = getattr(run, 'event_capture', None)
    operation = str(args['operation'])
    if not capture or not operation.isdecimal():
        raise Infra('database_write_follow needs an Operation id and events_listen')
    command = shlex.join(['timeout', '5', 'sh', '-c', 'until test -f "$1"; do sleep 0.1; done',
                          'wait-reverb', f'{capture}.operation-{operation}.ready'])
    if run.fleet.sh('gateway', command, timeout=10).returncode:
        raise Infra('Reverb did not confirm the private Operation subscription')
    return []

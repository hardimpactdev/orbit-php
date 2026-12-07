"""Standalone runner fixture steps for Conn revocation on the migration base."""
import ipaddress
import json
import shlex
from pathlib import Path

import fleet
import registry
import steps
from clone_lifecycle import ProofFailure
from clone_lifecycle import wait_for as wait_for_condition

PROVIDER_SOURCE = Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest/conn-revoke-provider.ts'
DB = '/home/orbit/.orbit/gateway.sqlite'


def require(condition, message):
    if not condition:
        raise steps.Failed(message)


def guest(run, argv, stdin=None):
    command = shlex.join(str(word) for word in argv)
    reply = run.fleet.sh('gateway', command, stdin_text=stdin)
    require(reply.returncode == 0, f'Conn fixture {argv[0]} failed (exit {reply.returncode})')
    return reply.stdout


def stub(run, path, body=None, admin=None):
    argv = ['curl', '--silent', '--fail', '--noproxy', '*', '--max-time', '5']
    payload = ''
    if admin is not None:
        argv += ['--config', '-']
        payload = 'header = "Authorization: Bearer ' + admin + '"\n'
    if body is not None:
        argv += ['-H', 'Content-Type: application/json', '--data-binary', '@-']
        payload = json.dumps(body)
    return json.loads(guest(run, [*argv, run.conn_url + path], stdin=payload))


def sql(run, query):
    return json.loads(guest(run, ['runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd',
                                  '.timeout 3000', '-json', DB, query]) or '[]')


def api(run, method, path, status, body=None, follow=False):
    request = {'method': method, 'path': '/api/v1/' + path,
               'body': body, 'follow': 'data.id' if follow else None, 'seconds': 45}
    reply = run.fleet.api(request)
    document = reply.get('body') or {}
    code = (document.get('error') or {}).get('code') if isinstance(document, dict) else None
    require(reply['status'] == status, f'Conn fixture {method} {path}: HTTP {reply["status"]} ({code}), expected {status}')
    if follow:
        operation = reply.get('operation') or {}
        require(operation.get('status') == 'succeeded',
                f'Conn fixture {path}: setup Operation {operation.get("status")} ({operation.get("error_code")})')
    if method == 'POST' and path == 'conn/environments':
        run.names['registration_request'] = document['meta']['request_id']
        require(body['admin_session'] not in json.dumps(document), 'registration response exposed its admin credential')
    return document.get('data')


def environment(run):
    key = run.names['env']
    rows = sql(run, f"""SELECT id, node_id, cleanup_version AS revision, cleanup_completed_version AS completed,
                             julianday(admin_session_expires_at) > julianday('now') AS admin_active
                      FROM conn_environments WHERE environment_id = '{key}'""")
    require(len(rows) == 1, 'Conn fixture registration row is missing')
    return rows[0]


def wait_for(predicate, message, seconds=100):
    try:
        return wait_for_condition(predicate, message, seconds, interval=0.5)
    except ProofFailure as error:
        raise steps.Failed(str(error)) from error


def wait_clean(run):
    def clean():
        value = environment(run)
        return value['revision'] == value['completed']

    wait_for(clean, 'Conn fixture registration cleanup did not settle')


def register(run, admin):
    env = run.names['env']
    api(run, 'POST', 'conn/environments', 200, {
        'environment_id': env, 'label': env, 'url': run.conn_url, 'admin_session': admin,
    })
    require(environment(run)['admin_active'], 'registered admin session is not active')


def mint(run, name):
    return stub(run, '/fixture/mint', {'id': name})['token']


@registry.step('conn_cleanup_fixture', ('setup',), {'slot', 'shape'}, set(), lock='global',
               binds=lambda args: ('env', 'environment_id'))
def conn_cleanup_fixture(run, args):
    shape = args['shape']
    if not api(run, 'GET', 'extensions', 200).get('conn'):
        api(run, 'POST', 'extensions/conn/enable', 200, {})
    slot = int(args['slot'])
    require(0 < slot < 100, 'Conn fixture slot is out of range')
    env = f'proof-conn-revoke-{slot}'
    run.names['env'] = env
    host = str(ipaddress.ip_address(run.fleet.nodes['gateway']['bridge']))
    port = 25300 + slot
    run.conn_url = f'http://{host}:{port}'
    unit = f'orbit-proof-conn-revoke-{slot}'
    source = f'/run/{unit}.ts'
    guest(run, ['sh', '-ec', 'cat > "$1"', 'sh', source], PROVIDER_SOURCE.read_text())
    deno = guest(run, ['sh', '-ec', 'command -v deno']).strip()
    guest(run, ['systemd-run', '--quiet', '--collect', '--property=RuntimeMaxSec=25min', '--unit', unit,
                deno, 'run', '--quiet', '--allow-net', source, env, host, port])
    def provider_ready():
        try:
            return stub(run, '/fixture/facts')
        except steps.Failed:
            return None

    wait_for(provider_ready, 'Conn proof provider did not open its fixture listener', seconds=5)
    if shape in {'revision', 'lost'}:
        mint(run, 'old-admin')
    run.conn_admin = mint(run, 'current-admin')
    stub(run, '/fixture/input', {'sessions': [
        {'id': 'outside', 'subject': 'mcp-client', 'label': 'Outside client'},
        {'id': 'similar', 'subject': 'mcp-client', 'label': 'Orbit Gateway backup'},
    ], 'links': ['outside-link'], 'faults': {
        'lost': ['old-admin'], 'revision': ['hold-old-admin'],
    }.get(shape, [])})
    if shape in {'rotation', 'blocked', 'unavailable'}:
        register(run, run.conn_admin)
        wait_clean(run)
        row = environment(run)
        require(row['completed'] == 1, 'initial cleanup did not complete')
        run.conn_admin = mint(run, 'next-admin')
        if shape == 'blocked':
            run.conn_blocker = plant_blocker(run, row)
    return []


def plant_blocker(run, row, *, bump_revision=False):
    run.evidence_text('blocked-case-input.txt', 'Labelled historical open conn.pairing_create\n')
    env = int(row['id'])
    node = int(run.fleet.nodes['gateway']['node_id'])
    insert = f"""INSERT INTO operations (kind, target_type, target_id, node_id, status, input, created_at, updated_at)
                 VALUES ('conn.pairing_create', 'conn_environment', {env}, {node}, 'queued',
                 json_object('conn_environment_id',{env},'proof_case_input',true), CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
                 RETURNING id;"""
    if bump_revision:
        insert = f"""BEGIN IMMEDIATE;
                    {insert}
                    UPDATE conn_environments SET cleanup_version=cleanup_version+1 WHERE id={env};
                    COMMIT;"""
    return sql(run, insert)[0]['id']


def operations(run):
    env = int(environment(run)['id'])
    return sql(run, f"""SELECT o.id, o.status, o.error_code, o.sequence,
        json_extract(o.input,'$.cleanup_version') AS revision,
        json_extract(o.result,'$.revoked_sessions') AS revoked_sessions,
        json_extract(o.state,'$.engine.owner') AS owner,
        json_extract(o.state,'$.swamp_run_id') = 'engine-' || o.id AS engine_run,
        json_type(o.input,'$.execution_secrets') IS NULL AND json_type(o.state,'$.engine.conn_admin_snapshot') IS NULL AS secret_free,
        s.action, s.first_order_expires_ms IS NOT NULL AS signed, s.status AS step_status,
        json_extract(s.output,'$.revision') AS receipt_revision
        FROM operations o LEFT JOIN operation_engine_steps s ON s.operation_id=o.id AND s.name='revoke-access'
        WHERE o.kind='conn.gateway_sessions_revoke' AND o.target_id={env} ORDER BY o.id""")


def wait_operation(run, revision, index):
    def found():
        return len([op for op in operations(run) if op['revision'] == revision]) > index
    wait_for(found, 'Conn cleanup did not record its Operation', seconds=35)
    return [op for op in operations(run) if op['revision'] == revision][index]


def private_channel_ready(run, operation):
    capture = shlex.quote(f'{run.event_capture}.operation-{int(operation)}.ready')
    ready = run.fleet.sh('gateway', f'timeout 10 sh -c "until test -e {capture}; do sleep .2; done"', timeout=15)
    require(ready.returncode == 0, 'Conn cleanup private Operation subscription did not open')


def reconcile(run):
    guest(run, ['runuser', '-u', 'orbit', '--', 'php',
                f'{fleet.NODE_CHECKOUT}/apps/gateway/artisan', 'conn:owed-work:advance'])


def expect_admission_refusal(run, row, code, deferred):
    # Registration and owed work both handle this private response without returning it to the caller.
    result = guest(run, ['runuser', '-u', 'orbit', '--', 'php', '-r', r'''
chdir($argv[1]);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$environment = Orbit\Extensions\Conn\Models\ConnEnvironment::query()->findOrFail((int) $argv[2]);
$caller = App\Models\Node::query()->findOrFail((int) $argv[3]);
try {
    $app->make(Orbit\Extensions\Conn\Actions\AdmitConnCleanupAction::class)
        ->execute($environment, $caller, $argv[4] === '1');
} catch (App\Domain\Shared\ResourceOperationException $error) {
    echo "$error->status $error->errorCode";
}
''', f'{fleet.NODE_CHECKOUT}/apps/gateway', row['id'], row['node_id'], int(deferred)])
    require(result == f'409 {code}', f'private Conn cleanup admission did not refuse with 409 {code}')


@registry.step('conn_cleanup_run', ('act',), {'from', 'revision', 'status'}, {'index', 'fault', 'refusal'}, lock='global',
               binds=lambda args: ('op', 'environment_id', 'registration_request'))
def conn_cleanup_run(run, args):
    start = args['from']
    status = args['status']
    revision = int(args['revision'])
    index = int(args.get('index', 0))
    if start == 'reconcile' and status == 'unchanged':
        before = operations(run)
        reconcile(run)
        require(operations(run) == before, 'reconcile changed a settled cleanup')
        return []
    if status != 'deferred' and args.get('fault') != 'revision':
        stub(run, '/fixture/input', {'pauseSnapshot': True})
    if start == 'register':
        register(run, run.conn_admin)
    elif start == 'reconcile':
        reconcile(run)
    elif start == 'hold-session-blocker':
        sql(run, f"UPDATE operations SET kind='conn.session_hold' WHERE id={int(run.conn_blocker)} AND json_extract(input,'$.proof_case_input')=1")
        reconcile(run)
    elif start == 'release-pairing':
        sql(run, f"UPDATE operations SET status='failed' WHERE id={int(run.conn_blocker)} AND json_extract(input,'$.proof_case_input')=1")
        reconcile(run)
    elif start == 'recover-lost':
        op = wait_operation(run, revision, 0)
        # Labelled elapsed-backoff input. The product reconcile still starts the retry.
        sql(run, f"UPDATE operations SET finished_at=datetime('now','-16 minutes') WHERE id={int(op['id'])}")
        stub(run, '/fixture/input', {'clearFaults': ['old-admin']})
        reconcile(run)
    else:
        raise steps.Failed('Unknown Conn cleanup trigger')
    row = environment(run)
    run.names['environment_id'] = row['id']
    if status == 'deferred':
        expect_admission_refusal(run, row, args['refusal'], deferred=start != 'register')
        require(not any(op['revision'] == revision for op in operations(run)), 'deferred cleanup recorded an Operation')
        require(row['revision'] == revision and row['completed'] < revision, 'deferred revision is missing or settled')
        return []
    op = wait_operation(run, revision, index)
    run.names['op'] = op['id']
    if args.get('fault') == 'revision':
        wait_for(lambda: stub(run, '/fixture/facts')['heldReplies'] == ['old-admin'],
                 'provider did not hold the earlier cleanup receipt', seconds=20)
        try:
            private_channel_ready(run, op['id'])
            # Labelled input for a revision changed after the old write but before its receipt.
            run.conn_blocker = plant_blocker(run, row, bump_revision=True)
        finally:
            stub(run, '/fixture/input', {'release': ['old-admin']})
    else:
        try:
            private_channel_ready(run, op['id'])
        finally:
            stub(run, '/fixture/input', {'pauseSnapshot': False})
    wait_for(lambda: any(item['id'] == op['id'] and item['status'] == status for item in operations(run)),
             f'Conn cleanup Operation did not become {status}')
    return []


@registry.step('conn_cleanup_facts', ('expect',), {'expect'}, set(), lock='read')
def conn_cleanup_facts(run, args):
    provider = stub(run, '/fixture/facts')
    provider['admin_usable'] = stub(run, '/api/auth/session', admin=run.conn_admin)['authenticated']
    facts = {'environment': environment(run), 'provider': provider, 'operations': operations(run)}
    run.calls += 1
    run.evidence_text(f'conn-cleanup-facts-{run.calls}.json', json.dumps(facts, indent=2))
    return steps.check_json(facts, args['expect'])


@registry.step('conn_cleanup_missing_executor', ('setup',), set(), set(), lock='global')
def conn_cleanup_missing_executor(run, args):
    require(steps.capabilities_wait(run, 'gateway', has=False, action='conn.access.revoke'),
            'Gateway still reported conn.access.revoke')
    return []


@registry.step('conn_cleanup_restore_executor', ('act',), set(), set(), lock='global')
def conn_cleanup_restore_executor(run, args):
    steps.restore_executor_families(run)
    require(steps.capabilities_wait(run, 'gateway', has=True, action='conn.access.revoke'),
            'restored Gateway did not report conn.access.revoke')
    return []

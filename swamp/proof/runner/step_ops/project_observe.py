"""The hourly maintenance tick, watched PRs and the one-shot provision handoff."""
import datetime
import json

import registry
from steps import (
    DETECT_PROJECT,
    DETECT_STATE,
    Infra,
    api,
    detect_clear_groups,
    detect_fixture,
    detect_plant,
    detect_stub,
    events,
    fleet_module,
    subscribe_events,
)

GATE = f'{DETECT_STATE}/observe-gate'
SHAPES = (
    'merged-pr', 'open-pr', 'capacity-pending', 'capacity-resume', 'state-moved', 'settings-changed',
    'too-many', 'foreign-pr', 'maintenance-off', 'executor-unavailable', 'retry-live', 'findings-current',
    'maintenance-unavailable', 'invalid-tick', 'token-unavailable', 'policy-mismatch', 'idempotency',
)


def guest(run, mode, **values):
    checkout = fleet_module.NODE_CHECKOUT
    done = run.fleet.sh('gateway', f'cd {checkout}/apps/gateway && exec runuser -u orbit -- php {checkout}/tools/swamp-proof-guest/project-observe.php',
                        stdin_text=json.dumps({'mode': mode, **values}), timeout=75)
    if done.returncode:
        reason = next((line for line in done.stderr.splitlines() if line.startswith('Observe fixture failed:')), '')
        raise Infra(f'observe {mode}: exit {done.returncode} {reason}'.rstrip())
    return json.loads(done.stdout)


def group_facts(run, operation=None):
    return guest(run, 'facts', group=run.observe_group, operation=operation)


def hour(run, attempt=0):
    # Unique keys, after the base's hourly fires. Labelled prior routine admission is set with the group fixture.
    slot = SHAPES.index(run.observe_shape) * 2 + attempt
    return (datetime.datetime(2035, 1, 1, minute=17) + datetime.timedelta(hours=slot)).strftime('%Y-%m-%dT%H:%M')


def stub(run, state):
    hold = 'commit' if run.observe_shape.startswith('capacity-') else 'pull'
    if state == 'token-unavailable':
        hold = 'mint'
    command = f'rm -f {GATE}.entered {GATE}.release && mkfifo {GATE}.release && cat > {DETECT_STATE}/observe-pull.json'
    done = run.fleet.sh('gateway', command, stdin_text=json.dumps({'state': state, 'hold': hold}))
    if done.returncode:
        raise Infra('could not set the fixture forge result')


def git_reads(run):
    document = run.fleet.sh('gateway', f'cat {DETECT_STATE}/requests.log').stdout
    rows = [json.loads(line) for line in document.splitlines() if line]
    return [row for row in rows if row['service'] == 'github' and
            (row.get('scope') in ('contents,pull_requests', 'contents') or '/pulls/' in row['path'])]


@registry.step('observe_fixture', ('setup',), {'shape'}, {'state'}, lock='global')
def fixture(run, args):
    shape = args['shape']
    if shape not in SHAPES:
        raise Infra('unknown observe fixture shape')
    run.observe_shape = shape
    detect_fixture(run, {'head': 'a', 'releases': 'p2'})
    if fleet_module.engine_kinds_environment(('project.observe',)):
        fleet_module.restart_rust_gateway('selecting project.observe')
    detect_clear_groups(run)
    run.observe_group = guest(run, 'seed', shape=shape)['id']
    run.observe_next = DETECT_PROJECT + 1 if shape == 'executor-unavailable' else None
    if run.observe_next is not None:
        detect_plant(run, {'project': run.observe_next})
    stub(run, args.get('state', 'open'))
    return []


@registry.step('observe_tick', ('act',), set(), {'attempt', 'unheld'}, lock='global')
def tick(run, args):
    run.observe_before = group_facts(run)
    started = guest(run, 'tick', hour=hour(run, int(args.get('attempt', 0))))
    run.evidence_text(f'observe-hour-{run.calls}.json', json.dumps(started, indent=2))
    if started['failure'] or started['id'] is None or started['refusals'] or started['terminal']['status'] != 'recorded':
        raise Infra(f'expected an Observe Operation from the tick, got {started}')
    run.names['observe'] = started['id']
    run.observe_private_listener = None
    if args.get('unheld'):
        # Policy mismatch settles before HTTP. Only the fleet channel can subscribe before admission.
        return []
    held = run.fleet.sh('gateway', f"timeout 25 sh -c 'until test -e {GATE}.entered; do sleep .1; done'", timeout=30)
    if held.returncode:
        current = group_facts(run, started['id'])['operation']
        raise Infra(f'the Observe run did not reach its held forge request (status {current["status"]})')
    run.observe_fleet_listener = (run.event_listener, run.event_capture)
    subscribe_events(run, f'private-operation.{started["id"]}')
    run.observe_private_listener = (run.event_listener, run.event_capture)
    run.event_listener, run.event_capture = run.observe_fleet_listener
    return []


@registry.step('observe_change', ('setup', 'act', 'expect'), {'change'}, set(), lock='global')
def change(run, args):
    mode = args['change']
    if mode == 'findings-current':
        # Observe captured the old revision and is waiting on its PR read. A real inspection wins publication.
        detect_stub(run, 'b', 'p2', False)
        result = inspect(run, 'observe-findings-newer')
        run.observe_winner = group_facts(run)['inspection']
        detect_stub(run, 'a', 'p2', False)
        return result
    if mode == 'retry-closed':
        stub(run, 'closed')
        return []
    guest(run, 'move', group=run.observe_group, change=mode)
    return []


def inspect(run, key):
    return api(run, {'method': 'POST', 'path': f'projects/{DETECT_PROJECT}/maintenance/inspect', 'key': key, 'body': {},
                     'expect': {'status': 202, 'operation': [{'path': 'status', 'equals': 'succeeded'}]}})


@registry.step('observe_seed_findings', ('setup',), set(), set(), lock='global')
def seed_findings(run, args):
    return inspect(run, 'observe-findings-old')


def event(name, channel, op, status=None):
    where = [{'path': 'channel', 'equals': channel}, {'path': 'data.id', 'equals': op}]
    if status is not None:
        where.append({'path': 'data.data.status', 'equals': status})
    return {'event': name, 'where': where}


@registry.step('observe_settle', ('act', 'expect'), set(),
               {'error', 'state', 'number', 'finish', 'blocked', 'resume', 'published', 'reads', 'mint_attempts'}, lock='global')
def settle(run, args):
    if run.observe_private_listener is not None:
        released = run.fleet.sh('gateway', f"timeout 5 sh -c 'printf x > {GATE}.release'")
        if released.returncode:
            raise Infra('could not release the held forge read')
    op = run.names['observe']
    status = 'failed' if args.get('error') else 'succeeded'
    answer = run.fleet.api({'method': 'GET', 'path': f'/api/v1/operations/{op}', 'follow': 'data.id', 'seconds': 70, 'headers': {}})
    operation = answer.get('operation') or {}
    run.evidence_text(f'observe-operation-{op}.json', json.dumps(operation, indent=2))
    facts = group_facts(run, op)
    run.evidence_text(f'observe-facts-{op}.json', json.dumps(facts, indent=2))
    failures = []
    if answer['status'] != 200 or operation.get('status') != status or operation.get('error_code') != args.get('error'):
        failures.append(f'Observe expected {status} {args.get("error")}, got {operation.get("status")} {operation.get("error_code")}')
    if facts['operation'] != {'id': op, 'kind': 'project.observe', 'status': status, 'owner': 'rust', 'swamp_run': False, 'has_token': False}:
        failures.append('Observe lacks Rust ownership, has a Swamp run, or has token material in its record')
    result = operation.get('result') or {}
    group = facts['group']
    if status == 'succeeded':
        expected = [group['id']] if args.get('resume') else []
        if result.get('resume_group_ids') != expected or group['resume'] != (op if expected else None):
            failures.append('resume_group_ids and the live one-shot request do not agree')
        if result.get('admission_blocked') != args.get('blocked'):
            failures.append(f'unexpected admission_blocked: {result.get("admission_blocked")}')
        if result.get('project_id') != DETECT_PROJECT or result.get('requests') != []:
            failures.append('Observe result lost its project identity or returned unexpected requests')
    elif group != run.observe_before['group'] or facts['inspection'] != run.observe_before['inspection']:
        failures.append('failed Observe changed its task group or findings')
    if 'state' in args and (group['state'], group['number']) != (args['state'], args.get('number')):
        failures.append(f'the group records {(group["state"], group["number"])}')
    if args.get('finish'):
        if (len(facts['finish']) != 1 or facts['finish'][0]['status'] != 'succeeded' or group['status'] != 'completed' or not group['ended_at']
                or facts['finish'][0]['result'] != {'group_id': group['id'], 'instance_id': None, 'released': True}):
            failures.append('the watched PR did not settle one eligible finish')
    elif facts['finish']:
        failures.append('Observe started an unexpected finish')
    if args.get('published') == 'newer':
        if facts['inspection'] != run.observe_winner or facts['inspection']['source_commit'] != 'b' * 40:
            failures.append('Observe overwrote the newer inspection revision')
    elif args.get('published') and (facts['inspection'] or {}).get('source_commit') != args['published'] * 40:
        failures.append('Observe failed to publish refreshed findings')
    if 'reads' in args:
        requests = git_reads(run)
        pulls = [row for row in requests if '/pulls/' in row['path']]
        mints = [row for row in requests if row.get('scope') == 'contents,pull_requests' and row['path'].endswith('/access_tokens')]
        run.evidence_text(f'observe-forge-{op}.json', json.dumps(requests, indent=2))
        if (len(mints) != args.get('mint_attempts', args['reads']) or len(pulls) != args['reads'] or
                any(row['credential'] != 'token' or row['scope'] != 'contents,pull_requests' or
                    row['path'] != '/repos/orbit--proof/detect-fixture/pulls/42' for row in pulls)):
            failures.append('the fixture forge did not receive the exact scoped PR reads')
    fleet_channel = 'private-orbit'
    failures += events(run, {'has': [event('operation.created', fleet_channel, op),
                                     event('operation.updated', fleet_channel, op, status)]})
    if run.observe_private_listener is not None:
        private_channel = f'private-operation.{op}'
        run.event_listener, run.event_capture = run.observe_private_listener
        try:
            failures += events(run, {'has': [event('operation.updated', private_channel, op, status)]})
        finally:
            run.event_listener, run.event_capture = run.observe_fleet_listener
    return failures


@registry.step('observe_replay', ('expect',), set(), set(), lock='global')
def replay(run, args):
    op = run.names['observe']
    before = group_facts(run, op)
    reads = git_reads(run)
    subscribe_events(run, 'private-orbit')
    repeated = guest(run, 'tick', hour=hour(run))
    same = guest(run, 'guard', hour=hour(run))
    guest(run, 'move', group=run.observe_group, change='settings-changed')
    try:
        different = guest(run, 'guard', hour=hour(run))
    finally:
        guest(run, 'move', group=run.observe_group, change='restore-settings')
    run.evidence_text('observe-replay.json', json.dumps({'tick': repeated, 'same': same, 'different': different}, indent=2))
    failures = []
    if repeated['failure'] or repeated['refusals'] or repeated['id'] != op or same != {'id': op}:
        failures.append('the same scheduled key and input did not replay the original Operation')
    if different != {'code': 'operation.idempotency_conflict', 'status': 409}:
        failures.append('the same Observe key accepted a different project identity')
    if before != group_facts(run, op) or reads != git_reads(run):
        failures.append('the replay or conflict recorded work or called the forge')
    return failures + events(run, {'has': [], 'none': [event('operation.created', 'private-orbit', op),
                                                     event('operation.updated', 'private-orbit', op)], 'seconds': 1})


@registry.step('observe_refusal', ('act',), {'code', 'status'}, {'skipped', 'invalid_tick'}, lock='global')
def refusal(run, args):
    before = group_facts(run)
    invalid = args.get('invalid_tick', False)
    direct = None if invalid else guest(run, 'guard')
    answer = guest(run, 'tick', hour=hour(run), next=run.observe_next, invalid_key=invalid)
    after = group_facts(run)
    run.evidence_text('observe-refusal.json', json.dumps({'direct': direct, 'tick': answer, 'unchanged': before == after}, indent=2))
    expected = [] if invalid or args.get('skipped') else [{'project_id': DETECT_PROJECT, 'mode': 'observe', 'error': args['code']}]
    error = {'code': args['code'], 'status': args['status']}
    failures = []
    if (answer['failure'] if invalid else direct) != error or answer['refusals'] != expected:
        failures.append('the typed refusal or the tick warning did not match')
    if answer['id'] is not None or before != after or git_reads(run):
        failures.append('the refused observe wrote an Operation, changed its group, or called the forge')
    terminal = answer['terminal'] or {}
    if invalid:
        if terminal.get('run_id') == f'observe-proof-{hour(run)}':
            failures.append('the invalid tick was recorded')
    elif answer['failure'] or terminal.get('status') != 'recorded' or (run.observe_next is not None and not answer['continued']):
        failures.append('the tick did not commit or skipped the other project')
    failures += events(run, {'has': [], 'none': [{'event': 'operation.created', 'where': [
        {'path': 'data.data.kind', 'equals': 'project.observe'},
        {'path': 'data.data.target_id', 'equals': DETECT_PROJECT},
    ]}], 'seconds': 1})
    return failures


@registry.step('observe_sweep', ('setup', 'expect'), set(), {'waiting'}, lock='global')
def sweep(run, args):
    first = guest(run, 'sweep')
    group = group_facts(run)['group']
    later = guest(run, 'sweep')
    after = group_facts(run)['group']
    run.evidence_text('observe-sweep.json', json.dumps({'first': first, 'group': group, 'later': later, 'after': after}, indent=2))
    if args.get('waiting'):
        return [] if not first['output'] and not later['output'] and group['capacity'] and group['pending'] else [
            'the minute sweep retried a capacity wait before observe']
    outcomes = [
        group['provision'] is not None and group['copies'] == [group['provision']] and not group['pending'] and group['capacity'] is None,
        group['pending'] is True and bool(group['capacity']) and not group['assistance'] and not group['copies'],
        (group['assistance'] or '').startswith('Maintenance provision admission refused: ') and not group['copies'],
    ]
    if (first['exit'] != 0 or later['exit'] != 0 or not first['output'] or later['output']
            or group['resume'] is not None or group != after or sum(outcomes) != 1):
        return ['the minute sweep did not consume exactly one provision, capacity wait or assistance outcome']
    return []

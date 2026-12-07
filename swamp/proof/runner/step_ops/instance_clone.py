"""Fixtures and live assertions for production clone members."""

import re
import shlex
from contextlib import ExitStack

import registry
from clone_lifecycle import EXECUTOR_UNIT, require, wait_for
from production_clone import PROD
from steps import Infra, check_reply, cli, events, mcp, reply_call


def lane_for(run):
    lane = getattr(run, 'clone_lane', None)
    if lane is None or not hasattr(lane, 'targets'):
        raise Infra('clone member proof needs prod_clone_fixture first')
    return lane


@registry.step('prod_clone_member_project', ('setup',), {'save'})
def prod_clone_member_project(run, args):
    """Expose the Project and candidate for public fixture requests."""
    lane = lane_for(run)
    saved = args['save']
    run.names[saved['project']] = lane.project
    run.names[saved['candidate']] = lane.candidates['main']['instance']
    return []


def event_for(event, field, value, *, channel='private-orbit', status=None):
    where = [{'path': 'channel', 'equals': channel}, {'path': field, 'equals': value}]
    if status:
        where.append({'path': 'data.data.status', 'equals': status})
    return {'event': event, 'where': where}


@registry.step('prod_clone_member_run', ('act',), {'name'}, {'fault', 'status', 'code', 'owner', 'replay'})
def prod_clone_member_run(run, args):
    """Follow clone admission through its real preview, holding the executor until Reverb joins the private channel."""
    lane = lane_for(run)
    name = args['name']
    owner = args.get('owner', 'rust')
    status = args.get('status', 'succeeded')
    with ExitStack() as release:
        def after_admit(operation):
            marker = f'{run.event_capture}.operation-{operation}.ready'
            wait_for(lambda: run.fleet.sh('gateway', shlex.join(['test', '-f', marker])).returncode == 0,
                     'The clone Reverb subscription did not acknowledge the private channel', 20, interval=0.25)
            release.close()

        if owner == 'rust':
            lane.systemctl(PROD, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
            release.callback(lane.systemctl, PROD, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
        lane.clone_run(name, fault=args.get('fault'), expect=status, code=args.get('code'), expected_owner=owner,
                       after_admit=after_admit if owner == 'rust' else None, replay=args.get('replay', False))
    operation = lane.targets[name]['operation']
    if owner != 'rust':
        return []
    request = lane.db(f'SELECT request_id FROM operations WHERE id={operation}')[0]['request_id']
    run.calls += 1
    return events(run, {'has': [
        event_for('operation.created', 'data.id', operation),
        event_for('operation.updated', 'data.id', operation, status=status),
        event_for('operation.updated', 'data.id', operation, channel=f'private-operation.{operation}', status=status),
        event_for('activity.created', 'data.data.request_id', request),
    ]})


def member_identity(lane, name):
    instance = int(lane.targets[name]['instance'])
    process, = lane.db(f'''SELECT id, name, status, error_code, desired_state, source_definition_id FROM processes
                          WHERE owner_id={instance} AND owner_type IN ('instance', 'App\\Models\\Instance')''')
    schedule, = lane.db(f'''SELECT id, status, error_code, desired_timer_state, trigger, source_definition_id FROM schedules
                           WHERE target_id={instance} AND target_type IN ('instance', 'App\\Models\\Instance') AND trigger='node' ''')
    require(process['name'] == 'clone-worker' and re.fullmatch(r'[0-9a-f-]{36}', schedule['id']), 'unexpected clone member names')
    return process, schedule


def member_paths(process, schedule):
    pid, sid = int(process['id']), schedule['id']
    return (f'orbit-process-{pid}-clone-worker.service', f'orbit-schedule-{sid}.service', f'orbit-schedule-{sid}.timer',
            f'/etc/orbit/processes/{pid}')


UNIT_FACTS = r'''
    set -eu
    for u in "$1" "$2" "$3"; do
      p=/etc/systemd/system/$u
      test -f "$p" && test ! -L "$p"
      test "$(stat -c '%u:%g %a' "$p")" = '0:0 644'
      test "$(systemctl show -p LoadState --value -- "$u")" = loaded
      test "$(systemctl show -p ActiveState --value -- "$u")" = inactive
      state=$(systemctl show -p UnitFileState --value -- "$u")
      if [ "$u" = "$2" ]; then test "$state" = static; else test "$state" = disabled; fi
    done
    f=/etc/systemd/system/$1
    grep -qxF "X-Orbit-Process-ID=$5" "$f"
    grep -qxF "X-Orbit-Schedule-ID=$6" "/etc/systemd/system/$2"
    grep -qxF "X-Orbit-Schedule-ID=$6" "/etc/systemd/system/$3"
    grep -qxF 'OnCalendar=*-*-* 03:00:00' "/etc/systemd/system/$3"
    grep '^ExecStart=' "$f" | grep -qwF -- "$7"
    grep -qxF "EnvironmentFile=-$4" "$f"
    grep -qxE 'CLONE_PROOF_VALUE="?fixture"?' "$4"
'''


@registry.step('prod_clone_member_facts', ('act', 'expect'), {'name', 'command'})
def prod_clone_member_facts(run, args):
    """Check durable member rows, marker lines, systemd states and the Process's Instance env reference."""
    lane = lane_for(run)
    name = args['name']
    process, schedule = member_identity(lane, name)
    identity = (process['id'], schedule['id'])
    require(run.__dict__.setdefault('clone_member_identity', identity) == identity, 'retry replaced the member records')
    target = lane.targets[name]
    expected_status = 'active' if target['status'] == 'succeeded' else 'failed'
    for member in (process, schedule):
        require(member['source_definition_id'] and member['status'] == expected_status
                and member['error_code'] == target['error_code'], 'clone member did not settle with its parent')
    require(process['desired_state'] == 'stopped' and schedule['desired_timer_state'] == 'disabled', 'clone member desired state changed')
    unit, service, timer, _ = member_paths(process, schedule)
    lane.guest(PROD, 'sh', '-eu', '-c', UNIT_FACTS, 'sh', unit, service, timer, f'/home/orbit-app-{lane.project}/.env',
               process['id'], schedule['id'], args['command'])
    lane.record(f'members-{target["operation"]}', {'process': process, 'schedule': schedule, 'operation': target['operation']})
    return []


# Leave one sibling unit absent, so the conflict proves the ownership check preceded writes to any member.
PLANT = r'''
    set -eu
    mv -- "$2" "$2.proof-aside"
    case "$4" in
      unit) sed -i '/^X-Orbit-Process-ID=/d' "$1" ;;
      mode) mkdir -p "${3%/*}"; mkdir -m 0755 -- "$3" ;;
      owner) mkdir -m 0700 -- "$3"; chown 65534:65534 -- "$3" ;;
      symlink) mkdir -m 0700 -- "$3.proof-aside"; ln -s -- "$3.proof-aside" "$3" ;;
      *) exit 2 ;;
    esac
    systemctl daemon-reload
'''


RESTORE = r'''
    set -eu
    mv -- "$2.proof-aside" "$2"
    case "$4" in
      mode|owner) rmdir -- "$3" ;;
      *) exit 2 ;;
    esac
    systemctl daemon-reload
'''


SNAPSHOT = r'''
    set -eu
    for p in "$1" "$2" "$3"; do
      if [ -e "$p" ] || [ -L "$p" ]; then stat -c '%F %u:%g %a %i %y' -- "$p"; else echo absent; fi
    done
    sha256sum -- "$1"
    env=$3
    if [ -L "$env" ]; then
      test "$(readlink -- "$env")" = "$env.proof-aside"
      env=$env.proof-aside
    fi
    find "$env" -maxdepth 1 -printf '%f %y %U:%G %m %T@\n' | sort
'''


@registry.step('prod_clone_member_conflict', ('act', 'expect'), {'name', 'kind', 'phase'})
def prod_clone_member_conflict(run, args):
    """Plant a labelled outside fault, assert all paths stayed unchanged, or restore a directory before the next fault."""
    lane = lane_for(run)
    unit, _, timer, env = member_paths(*member_identity(lane, args['name']))
    paths = (f'/etc/systemd/system/{unit}', f'/etc/systemd/system/{timer}', env, args['kind'])
    phase = args['phase']
    if phase == 'plant':
        lane.guest(PROD, 'sh', '-eu', '-c', PLANT, 'sh', *paths)
    if phase == 'restore':
        lane.guest(PROD, 'sh', '-eu', '-c', RESTORE, 'sh', *paths)
        return []
    snapshot = lane.guest(PROD, 'sh', '-eu', '-c', SNAPSHOT, 'sh', *paths)
    require(snapshot.splitlines()[1] == 'absent', 'the isolated sibling timer is present')
    if phase == 'plant':
        run.clone_member_snapshot = snapshot
    else:
        require(phase == 'check' and snapshot == run.clone_member_snapshot, 'the refused clone changed member paths')
    return []


def project_counts(lane):
    project = int(lane.project)
    return lane.db(f'''SELECT
        (SELECT count(*) FROM operations WHERE kind='instance.clone') AS operations,
        (SELECT count(*) FROM activity_log WHERE command='instance:clone') AS activities,
        (SELECT count(*) FROM instances WHERE project_id={project}) AS instances,
        (SELECT count(*) FROM routes WHERE project_id={project}) AS routes,
        (SELECT count(*) FROM processes) AS processes,
        (SELECT count(*) FROM schedules) AS schedules''')[0]


@registry.step('prod_clone_member_refused', ('act',), {'name'}, {'mask_only', 'caller'})
def prod_clone_member_refused(run, args):
    """Mask the target host actions and verify that the caller's refusal records nothing."""
    lane = lane_for(run)
    lane.set_family('host', False)
    try:
        if args.get('mask_only'):
            return []
        before = project_counts(lane)
        source = lane.candidates['main']['instance']
        key = f'{lane.prefix}-{args["name"]}-refused'
        code = 'instance.executor_unavailable'
        body = {'node_id': lane.prod_id, 'name': args['name'], 'preview_name': f'refused-{lane.prefix[-8:]}'}
        caller = args.get('caller', 'http')
        if caller == 'http':
            check = {'expect': {'status': 409, 'code': code, 'request_id': True}}
            answer, _ = reply_call(run, 'clone with members', check, {
                'method': 'POST', 'path': f'/api/v1/instances/{source}/clone', 'headers': {'Idempotency-Key': key}, 'body': body,
            })
            failures = check_reply(run, 'clone with members', check, answer, answer.get('body'))
        elif caller == 'mcp':
            failures = mcp(run, {'tool': 'instance-clone', 'is_error': True,
                                 'arguments': {'candidate': source, 'Idempotency-Key': key, **body},
                                 'expect': {'code': code, 'json': [{'path': 'status', 'equals': 409}]}})
        elif caller == 'cli':
            failures = cli(run, {'run': ['instance:clone', source, lane.prod_id, body['name'],
                                         f'--preview-name={body["preview_name"]}', f'--idempotency-key={key}'],
                                 'expect': {'exit': 1, 'code': code}})
        else:
            raise Infra(f'unknown clone caller: {caller}')
        after = project_counts(lane)
        lane.record(f'member-refusal-{caller}', {'before': before, 'after': after})
        return failures + (['refused clone recorded state'] if before != after else [])
    finally:
        lane.set_family('host', True)

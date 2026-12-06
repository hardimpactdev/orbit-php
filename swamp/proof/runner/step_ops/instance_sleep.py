"""Live guest, receipt and fault checks for the instance:sleep proof job."""

import json
import shlex

import registry
from clone_lifecycle import anonymous_origin, require, wait_for
from conn_renew import RenewLane
from steps import (
    Failed,
    Infra,
    api_from,
    capabilities_wait,
    check_json,
    events,
    fleet_module,
    json_value,
    subscribe_events,
)


def lane_for(run):
    lane = getattr(run, 'clone_lane', None)
    if lane is None or not hasattr(lane, 'renewed'):
        raise Infra('sleep needs its product fixture first')
    return lane


def facts(run, args, data):
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(data, path)
    run.evidence_text(f'sleep-facts-{run.calls}.json', json.dumps(data, indent=2))
    run.calls += 1
    return check_json(data, args.get('expect') or [])


class SleepLane(RenewLane):
    def converge(self, node):
        op = self.admitted('POST', f"nodes/{self.run.fleet.nodes[node]['node_id']}/converge", {'full': True}, f'sleep-converge-{node}')
        self.terminal(int(op['id']), seconds=600)

    def setup_nested(self, repository, branch):
        self.enable_conn()
        code, project, error = self.api('POST', 'projects', {'slug': self.prefix, 'type': 'laravel-package',
                                                              'repository_url': anonymous_origin(repository),
                                                              'default_branch': branch, 'root': self.ROOT})
        require(code == 201, f'nested Project admission: HTTP {code} {error}')
        self.project = int(project['id'])
        applied = case_input(self, 'allow-nested-project', self.project)
        require(applied['nested'] is True, 'the product did not enable the Project’s nested fleet setting')
        code, _, error = self.api('PATCH', f'nodes/{self.node_id}', {'nested_fleet': True})
        require(code == 200, f'nested fleet host setting: HTTP {code} {error}')
        self.converge(self.node)
        self.default = self.nested_default()
        self.renewed = self.instance('sleep-nested')
        self.container = self.runtime(self.renewed)
        require(self.container['incus_project'] == 'orbit-instances-nested', 'the product did not provision a nested guest')
        return {'instance': self.renewed}

    def nested_default(self):
        pool = json.loads(self.guest(self.node, 'incus', 'query', '/1.0/storage-pools/orbit-instances'))
        if pool['driver'] == 'btrfs':
            # This proof Node cannot create the current ZFS-backed inner volume. Keep the reservation as a labelled
            # historical input and let the normal retry provision it using the supported directory layout.
            args = {'project_id': self.project, 'node_id': self.node_id, 'name': 'default'}
            admitted = self.admitted('POST', 'instances', args, 'nested-default-volume')
            op, instance = int(admitted['id']), int(admitted['target_id'])
            failed = self.terminal(op, expect='failed', seconds=900)
            recovery = (failed.get('result') or {}).get('recovery') or {}
            require(failed['error_code'] == 'instance.container_container_failed' and failed.get('failed_step') == 'container'
                    and recovery.get('state') == 'retained_for_retry',
                    f"nested default did not retain a container reservation ({failed['error_code']}, {failed.get('failed_step')})")
            project_args = ('--project', 'orbit-instances-nested', '-c', 'n', '-f', 'csv')
            volumes = self.guest(self.node, 'incus', 'storage', 'volume', 'list', 'orbit-instances', *project_args).splitlines()
            guests = self.guest(self.node, 'incus', 'list', *project_args).splitlines()
            require(f'inner-{instance}' not in volumes and f'instance-{instance}' not in guests,
                    'the nested reservation already owns a live guest or volume')
            saved = case_input(self, 'legacy-nested-default', instance, op)
            require(saved['instance'] == instance, 'the historical input changed the default identity')
            self.record('legacy-nested-default', {'instance': instance, 'failed_create': op, 'layout': 'directory'})
            ready = self.instance('default', seed=True)
            require(ready == instance, 'the default retry changed the historical Instance identity')
            return ready
        return self.instance('default', seed=True)


@registry.step('sleep_fixture', ('setup',), {'repository', 'branch'}, {'web', 'nested', 'save'}, lock='global')
def sleep_fixture(run, args):
    lane = SleepLane(run, fleet_module)
    run.clone_lane = lane
    if args.get('nested'):
        names = lane.setup_nested(args['repository'], args['branch'])
    else:
        web = args.get('web')
        names = lane.setup(args['repository'], args['branch'],
                           project_type='laravel-app' if web else 'laravel-package', root='public' if web else None)
    return facts(run, args, names)


def measured_outcome(data, previous_pid):
    row = data['operation']
    anon = row['residual_anon_bytes']
    require(type(anon) is int and anon >= 0, 'sleep did not measure anonymous memory after reclaim')
    if anon > 32 << 20:
        require(row['sleep'] == 'stopped' and row['prepared'] == 'skipped' and data['status'] == 'Stopped' and data['pid'] == 0,
                f'{anon} anonymous bytes remained, but the guest did not stop')
    else:
        require(row['sleep'] == 'frozen' and data['freeze'] == '1' and data['pid'] == previous_pid,
                f'{anon} anonymous bytes remained, but the guest did not stay frozen')


@registry.step('sleep_facts', ('setup', 'expect'), set(), {'operation', 'timer', 'measured_pid', 'save', 'expect'})
def sleep_facts(run, args):
    lane = lane_for(run)
    instance = lane.renewed
    project, name = (lane.container[key] for key in ('incus_project', 'container_name'))
    guest = json.loads(lane.guest(lane.node, 'incus', 'query', f'/1.0/instances/{name}?project={project}&recursion=1'))
    pid = int((guest.get('state') or {}).get('pid') or 0)
    marker = f'/data/caddy/orbit/hibernation/app-instance-{instance}.asleep'
    data = {'status': guest['status'], 'uuid': guest['config']['volatile.uuid'], 'pid': pid, 'project': project,
            'marker': run.fleet.sh(lane.node, f'test -f {marker}').returncode == 0}
    if pid:
        path = lane.guest(lane.node, 'cat', f'/proc/{pid}/cgroup').split('::', 1)[1]
        # The init can run in a systemd scope below the Incus payload root.
        parent, marker, leaf = path.partition('/lxc.payload.')
        if not marker:
            raise Infra('the guest init is outside its Incus payload cgroup')
        root = '/sys/fs/cgroup' + parent + marker + leaf.split('/', 1)[0]
        data['cgroup'] = root
        data['freeze'] = lane.guest(lane.node, 'cat', root + '/cgroup.freeze')
        data['swap_max'] = lane.guest(lane.node, 'cat', root + '/memory.swap.max')
    if 'timer' in args and pid:
        timer = f'orbit-schedule-{args["timer"]}.timer'
        target = f'/proc/{pid}/root/etc/systemd/system/timers.target.wants/{timer}'
        data['timer_enabled'] = run.fleet.sh(lane.node, 'test -L ' + shlex.quote(target)).returncode == 0
    data.update(lane.db(f'SELECT id AS runtime_id,power_state,fleet_start_pending FROM instance_runtimes WHERE instance_id={instance}')[0])
    if 'operation' in args:
        op = int(args['operation'])
        row = lane.db(f"""SELECT status, error_code, triggered_by, parent_operation_id, lock_key,
            json_extract(state,'$.engine.owner') AS owner,
            json_extract(input,'$.sleep_plan.uuid') AS signed_uuid,
            json_extract(result,'$.t3_turn') AS t3_turn,
            json_extract(result,'$.executor.delivery') AS delivery,
            json_extract(result,'$.executor.receipt.residual_anon_bytes') AS residual_anon_bytes,
            json_extract(result,'$.executor.receipt.reclaim_us') AS reclaim_us,
            json_extract(result,'$.prepared_restore.status') AS prepared,
            json_extract(result,'$.sleep') AS sleep
            FROM operations WHERE id={op} AND kind='instance.sleep' AND target_id={instance}""")
        if len(row) != 1:
            raise Failed(f'Operation {op} does not own sleep of Instance {instance}')
        data['operation'] = row[0]
        data['steps'] = [dict(step, output=None) for step in lane.steps(op)]
        journal = [line for line in lane.journal(op) if line['action'] == 'sleep']
        data['open_count'] = sum(line['record'] == 'open' for line in journal)
        data['done_count'] = sum(line['record'] == 'done' for line in journal)
        if 'measured_pid' in args:
            measured_outcome(data, int(args['measured_pid']))
    return facts(run, args, data)


@registry.step('sleep_route', ('setup',), set(), {'save'})
def sleep_route(run, args):
    lane = lane_for(run)
    published = lane.db(f"""SELECT routes.domain FROM routes JOIN route_targets ON route_targets.route_id=routes.id
        WHERE route_targets.instance_id={lane.renewed} AND routes.sites_published=1""")
    require(len(published) == 1, 'Instance creation did not publish its Route')
    return facts(run, args, published[0])


@registry.step('sleep_missing_route_rule', ('act',), set(), {'save'})
def sleep_missing_route_rule(run, args):
    """Case input: the owning Node's loaded Caddy config lacks this guest's marker check."""
    lane = lane_for(run)
    marker = f'/app-instance-{lane.renewed}.asleep'
    config = lane.guest(lane.node, 'curl', '--fail', '--silent', 'http://127.0.0.1:2019/config/')
    require(marker in config, 'the published Caddy config lacks the marker before the fault')

    def load(body):
        lane.guest(lane.node, 'curl', '--fail', '--silent', '--header', 'Content-Type: application/json',
                   '--data-binary', '@-', 'http://127.0.0.1:2019/load', stdin=body)

    try:
        load(config.replace(marker, marker + '.proof-fault'))
        op = int(lane.admitted('POST', f'instances/{lane.renewed}/sleep', {}, 'unready-route')['id'])
        failed = lane.terminal(op, expect='failed')
        require(failed['error_code'] == 'instance.sleep_route_unready', f'route refusal was {failed["error_code"]}')
    finally:
        load(config)
    return facts(run, args, {'operation': op})


def case_input(lane, mode, *args):
    cmd = 'cd ' + shlex.quote(lane.gateway_app) + ' && exec ' + shlex.join([
        'runuser', '-u', 'orbit', '--', 'php', lane.node_checkout + '/tools/swamp-proof-guest/instance-sleep-fault.php',
        mode, *map(str, args),
    ])
    result = lane.run.fleet.sh('gateway', cmd)
    stdout = result.stdout.decode(errors='replace') if isinstance(result.stdout, bytes) else result.stdout
    lines = stdout.strip().splitlines()
    try:
        message = json.loads(lines[-1]) if lines else None
    except ValueError:
        message = None
    if not isinstance(message, dict) or type(message.get('ok')) is not bool:
        raise Infra(f'sleep fixture {mode}: exit {result.returncode}, no JSON result')
    if result.returncode or not message['ok']:
        raise Infra(f"sleep fixture {mode}: exit {result.returncode}, {message.get('error', 'command failed')}")
    if 'data' not in message or (message['data'] is not None and not isinstance(message['data'], dict)):
        raise Infra(f'sleep fixture {mode}: invalid result data')
    return message['data']


def consumer(lane, verb, stream):
    case_input(lane, verb, stream, lane.node_id)


@registry.step('sleep_receipt_fault', ('act',), {'fault'}, {'save'})
def sleep_receipt_fault(run, args):
    """Case input: hold receipts to drop the exact result, or hold the order until after expiry."""
    lane = lane_for(run)
    path = f'instances/{lane.renewed}/sleep'
    fault = args['fault']
    if fault not in ('drop', 'expire'):
        raise Infra('sleep_receipt_fault requires drop or expire')
    stream = 'receipts' if fault == 'drop' else 'orders'
    consumer(lane, 'pause', stream)
    saved = run.event_capture, run.event_listener
    try:
        op = int(lane.admitted('POST', path, {}, fault + '-receipt')['id'])
        if fault == 'drop':
            captured = wait_for(lambda: case_input(lane, 'drop-receipt', lane.node_id, op, lane.renewed),
                                'sleep did not leave its receipt on JetStream', 60, interval=0.25)
            require(not captured['kept'], f"sleep returned {captured['line']['status']} before the receipt could be dropped")
            subscribe_events(run, f'private-operation.{op}')
            held = check_sleep_hold(lane, path, op, fault)
            lane.terminal(op, seconds=150)
            failures = events(run, {'has': [{'event': 'operation.updated', 'where': [
                {'path': 'channel', 'equals': f'private-operation.{op}'},
                {'path': 'data.id', 'equals': op},
                {'path': 'data.data.status', 'equals': 'succeeded'},
            ]}]})
            if failures:
                return failures
            pending = None
        else:
            pending = wait_for(lambda: case_input(lane, 'pending-order', lane.node_id, op, lane.renewed),
                               'sleep did not publish its signed order', 30, interval=0.25)
            expiry = pending['line']['expires_ms']
            # A request to the paused executor cannot settle the order. The new deadline proves that a reconciliation
            # ran after the signed expiry, when an absent journal could otherwise have released the fence.
            unit = 'orbit-executor.service'
            lane.systemctl(lane.node, 'kill', '--kill-whom=main', '--signal=STOP', unit)
            try:
                def rescheduled():
                    rows = lane.db(f"SELECT first_order_expires_ms, sends, first_sent_ms, resend_ms, resend_at_ms "
                                   f"FROM operation_engine_steps WHERE operation_id={op} AND name='sleep'")
                    if not rows or rows[0]['resend_at_ms'] is None:
                        return None
                    row = rows[0]
                    if row['resend_at_ms'] <= row['first_sent_ms'] + row['resend_ms']:
                        return None
                    require(row['first_order_expires_ms'] == expiry and row['sends'] == 1,
                            'journal recovery changed the signed order')
                    return row

                captured = wait_for(rescheduled, 'missing journal read did not leave a recovery deadline', 120, interval=1)
                held = check_sleep_hold(lane, path, op, fault)
            finally:
                lane.systemctl(lane.node, 'kill', '--kill-whom=main', '--signal=CONT', unit)
            failed = lane.terminal(op, expect='failed', seconds=45)
            require(failed['error_code'] == 'engine.order_not_run', 'sleep absence did not settle the order')
    finally:
        run.event_capture, run.event_listener = saved
        consumer(lane, 'resume', stream)
    return facts(run, args, {'operation': op, 'order': pending, 'observation': captured, 'held': held})


def check_sleep_hold(lane, path, op, fault):
    held = lane.db(f'SELECT status, lock_key FROM operations WHERE id={op}')[0]
    replay = lane.admitted('POST', path, {}, fault + '-receipt')
    require(held['status'] == 'running' and held['lock_key'] == f'instance:{lane.renewed}'
            and replay['id'] == op, 'the operation lost its fence or replay record while the receipt was missing')
    code, _, error = lane.api('POST', path, {}, 'beside')
    require((code, error) == (409, 'operation.target_busy'), 'another sleep could take the hold')
    return held


@registry.step('sleep_refusal', ('act',), {'code'}, {'as', 'no_activity'})
def sleep_refusal(run, args):
    lane = lane_for(run)
    instance = lane.renewed
    before = lane.db(f"SELECT count(*) AS n FROM operations WHERE kind='instance.sleep' AND target_id={instance}")
    if args['code'] == 'instance.executor_unavailable' and not capabilities_wait(run, lane.node, has=False, action='sleep'):
        raise Infra('the executor still reports power')
    request = {'method': 'POST', 'path': f'/api/v1/instances/{instance}/sleep', 'headers': {}}
    # A Node agent verifies the Gateway using the CA supplied by converge.
    response = api_from(run, args['as'], {**request, 'ca': '/etc/orbit/agent/ca.pem'}) if args.get('as') else run.fleet.api(request)
    run.evidence_text(f"sleep-refusal-{args['code']}.json", json.dumps(response, indent=2))
    error = (response.get('body') or {}).get('error') or {}
    require(response['status'] == (403 if args['code'] == 'node_access.required' else 409) and error.get('code') == args['code'],
            f'sleep refused with HTTP {response["status"]} {error.get("code")}')
    request_id = response.get('request_id')
    require(request_id, 'sleep refusal returned no X-Orbit-Request-Id')
    require(before == lane.db(f"SELECT count(*) AS n FROM operations WHERE kind='instance.sleep' AND target_id={instance}"),
            'sleep refusal recorded an Operation')
    if args.get('no_activity'):
        require(not lane.db(f"SELECT id FROM activity_log WHERE request_id='{request_id}' AND command='instance:sleep'"),
                'sleep refusal recorded Activity')
    return []


@registry.step('sleep_timer', ('setup',), set(), {'save'})
def sleep_timer(run, args):
    lane = lane_for(run)
    result = case_input(lane, 'container-timer', lane.renewed)
    lane.terminal(result['operation'], seconds=240)
    row = lane.db(f"SELECT id,trigger,desired_timer_state FROM schedules WHERE target_id={lane.renewed} AND name='sleep-proof'")
    require(len(row) == 1 and row[0]['trigger'] == 'container' and row[0]['desired_timer_state'] == 'enabled',
            'the product did not create an enabled container Schedule')
    return facts(run, args, {'timer': row[0]['id']})


@registry.step('sleep_reclaim_fault', ('act',), {'cgroup'}, {'save'})
def sleep_reclaim_fault(run, args):
    """Case input: writes to this guest's memory.reclaim fail after the guest freezes."""
    lane = lane_for(run)
    cgroup = str(args['cgroup'])
    leaf = f'lxc.payload.{lane.container["incus_project"]}_{lane.container["container_name"]}'
    if not cgroup.startswith('/sys/fs/cgroup/') or cgroup.rsplit('/', 1)[1] != leaf:
        raise Infra('refusing to alter reclaim outside the fixture guest')
    path = cgroup + '/memory.reclaim'
    lane.guest(lane.node, 'mount', '--bind', '/dev/full', path)
    try:
        op = int(lane.admitted('POST', f'instances/{lane.renewed}/sleep', {}, 'reclaim-fault')['id'])
        result = lane.terminal(op, expect='failed')
        require(result['error_code'] == 'instance.container_sleep_incomplete', f'incomplete freeze was {result["error_code"]}')
    finally:
        lane.guest(lane.node, 'umount', path)
    return facts(run, args, {'operation': op})


@registry.step('sleep_held_anon', ('setup',), set(), set())
def sleep_held_anon(run, args):
    """Case input: try to hold 48 MiB of guest anonymous memory resident through reclaim."""
    lane = lane_for(run)
    name = 'orbit-proof-held-anon'
    program = """import ctypes, mmap, time
size = 48 << 20
pages = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
for offset in range(0, size, 4096):
    pages[offset] = 1
address = ctypes.addressof(ctypes.c_char.from_buffer(pages))
if ctypes.CDLL(None).mlock(ctypes.c_void_p(address), ctypes.c_size_t(size)):
    raise SystemExit(1)
print('resident', flush=True)
time.sleep(300)
"""
    lane.guest(lane.node, 'incus', '--project', lane.container['incus_project'], 'exec', lane.container['container_name'], '--',
               'systemd-run', f'--unit={name}', '--property=LimitMEMLOCK=64M', '/usr/bin/python3', '-c', program)
    wait_for(lambda: 'resident' in lane.guest(
        lane.node, 'incus', '--project', lane.container['incus_project'], 'exec', lane.container['container_name'], '--',
        'journalctl', '--unit', name, '--output=cat', '--no-pager'), 'guest did not lock anonymous memory', 10)
    return []


@registry.step('sleep_idle_sweep', ('act',), set(), {'save'})
def sleep_idle_sweep(run, args):
    lane = lane_for(run)
    timer = 'orbit-runtime-hibernator.timer'
    active = run.fleet.sh('gateway', f'systemctl is-active --quiet {timer}').returncode == 0
    if active:
        lane.systemctl('gateway', 'stop', timer)
    try:
        lane.systemctl('gateway', 'stop', 'orbit-runtime-hibernator.service')
        result = case_input(lane, 'idle-sweep', lane.renewed, last_http(lane))
        require(result['operation'] is not None,
                f"the scoped sweep did not admit sleep ({result['initial_reason']}, {result.get('reason')})")
        lane.terminal(result['operation'])
    finally:
        if active:
            lane.systemctl('gateway', 'start', timer)
    return facts(run, args, result)


def last_http(lane):
    path = f'/data/caddy/orbit/hibernation/app-instance-{lane.renewed}.log'
    result = lane.guest(lane.node, 'sh', '-ec', 'if [ -e "$1" ]; then stat -c %Y "$1"; else printf "absent\\n"; fi', 'sh', path)
    return result if result == 'absent' else int(result)


@registry.step('sleep_caller_input', ('act',), {'state'}, {'save'})
def sleep_caller_input(run, args):
    """Case input: a stale active task or a cancelled Conn launch with an already settled owned wake."""
    lane = lane_for(run)
    state = args['state']
    if state not in ('active-task', 'conn-restore'):
        raise Infra('sleep_caller_input requires active-task or conn-restore')
    result = case_input(lane, state, lane.renewed, last_http(lane)) if state == 'conn-restore' else case_input(lane, state, lane.renewed)
    if state == 'conn-restore':
        launch = int(result['launch'])
        op = wait_for(lambda: lane.db(f"""SELECT id FROM operations WHERE kind='instance.sleep'
            AND target_id={lane.renewed} AND idempotency_key LIKE 'conn-launch:{launch}:restore-wake:%'"""),
                      'the Conn cleanup worker did not admit its restore-wake sleep', 15)[0]['id']
        lane.terminal(op)
        result['operation'] = op
    return facts(run, args, result)

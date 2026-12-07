"""Case inputs and readback for the route-free instance:unregister job."""
import json
import re
import secrets
import shlex
import time
from urllib.parse import urlencode

import fleet
import registry
import steps

HOST_PROBE = fleet.NODE_CHECKOUT + '/tools/swamp-proof-guest/instance-unregister-host.sh'


def guest(run, mode, **values):
    program = fleet.NODE_CHECKOUT + '/tools/swamp-proof-guest/instance-unregister.php'
    command = 'exec runuser -u orbit -- env HOME=' + shlex.quote(fleet.NODE_HOME) + ' ' + shlex.join(['php', program])
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps({'mode': mode, **values}))
    if done.returncode or not done.stdout.strip():
        raise steps.Infra(f'unregister {mode}: exit {done.returncode}, {done.stderr.strip()[-300:]}')
    return steps.json_line(done.stdout.strip().splitlines()[-1])


def host(run, node, script, *args, timeout=60):
    done = run.fleet.sh(node, shlex.join(['sh', '-ec', script, 'sh', *(str(arg) for arg in args)]), timeout=timeout)
    if done.returncode:
        raise steps.Failed(f'unregister on {node}: exit {done.returncode}, {done.stderr.strip()[-200:]}')
    return done.stdout.strip()


def hashes(run, path):
    return host(run, 'app-dev',
                'cd "$1"; find . -type f ! -name "*.fires" -print0 | sort -z | xargs -0 sha256sum', path)


@registry.step('unregister_checkout', ('setup',), {'name', 'save'}, {'records', 'production', 'commitless'}, lock='global',
               binds=lambda args: (args['save'], args['save'] + '_path'))
def unregister_checkout(run, args):
    """Historical case input: a checkout with a real Git baseline and retained user files."""
    steps.env_host_fixture(run, {'name': args['name'], 'save': args['save'], 'env': 'APP_NAME=proof\n'})
    instance = run.names[args['save']]
    facts = guest(run, 'checkout', instance=instance)
    path = facts['checkout']
    commit = host(run, 'app-dev', '''
        root=$1
        repo=$2
        runuser -u orbit -- sh -ec '
            cd "$1"
            git init -q --initial-branch=main
            git remote add origin "$2"
            printf "retained checkout\n" >README.md
            mkdir -p vendor
            printf "retained dependency\n" >vendor/proof.txt
            git add README.md
            git -c user.name=Orbit -c user.email=orbit@example.test commit --no-gpg-sign -qm baseline
            git rev-parse HEAD
        ' sh "$root" "$repo"
        runuser -u orbit -- python3 -c "import sqlite3, sys; db = sqlite3.connect(sys.argv[1]); db.execute('create table kept (id integer)'); db.execute('insert into kept values (7)'); db.commit()" "$root/database.sqlite"
    ''', path, facts['repository'])
    placement = {'production_node': run.fleet.nodes['app-prod']['node_id']} if args.get('production') else {}
    guest(run, 'finish-checkout', instance=instance, commit=commit, records=args.get('records', False),
          commitless=args.get('commitless', False), **placement)
    if placement and not steps.capabilities_wait(run, 'app-prod', True, 'file.ensure'):
        raise steps.Infra('the production refusal needs an app-prod Node advertising host actions')
    run.names[args['save'] + '_path'] = path
    run.unregister_hashes = getattr(run, 'unregister_hashes', {})
    run.unregister_hashes[path] = hashes(run, path)
    return []


@registry.step('unregister_checkout_kept', ('expect',), {'path'}, set(), lock='read')
def unregister_checkout_kept(run, args):
    before = run.unregister_hashes[args['path']]
    after = hashes(run, args['path'])
    return [] if before == after else [f"unregister changed the kept checkout {args['path']}"]


def timer_callback_reply(run, node, schedule):
    # Replay the service's key on its own Node and pin the request to this proof fleet.
    url = f'https://gateway.orbit/api/v1/schedules/{schedule}/run'
    service = f'orbit-schedule-{schedule}.service'
    wire = host(run, node, r'''
        key=$(systemctl show -p InvocationID --value "$1")
        test -n "$key"
        exec runuser -u orbit -- /usr/bin/curl --disable --silent --show-error --max-time 10 --proto '=https' \
            --noproxy '*' --cacert /etc/orbit/agent/ca.pem --resolve "gateway.orbit:443:$3" --request POST \
            --header "Idempotency-Key: $key" --header 'Accept: application/json' --write-out '\n%{http_code}' "$2"
    ''', service, url, fleet.NESTED_GATEWAY)
    body, _, status = wire.rpartition('\n')
    try:
        code = steps.json_value(json.loads(body), 'error.code')
    except (ValueError, steps.Infra):
        code = None
    return f'callback {url}: HTTP {status}' + (f' {code}' if code else '')


@registry.step('unregister_timer', ('setup',), {'instance', 'on', 'save'}, {'foreign'}, lock='global', names_node=True,
               binds=lambda args: (args['save'], args['save'] + '_digest') if args.get('foreign') else (args['save'],))
def unregister_timer(run, args):
    """A historical Node-timer row is a case input. The public Schedule API installs and starts its actual units."""
    node = args['on']
    node_id = run.fleet.nodes[node]['node_id']
    name = 'proof-unregister-' + secrets.token_hex(4)
    calendar = '*-*-* *:*:00/10'
    fire_file = '/home/orbit/' + name + '.fires'
    command = 'echo fired >>' + fire_file
    schedule = guest(run, 'legacy-timer', node=node_id, name=name, calendar=calendar, command=command)['id']
    failures = steps.api(run, {
        'method': 'POST', 'path': 'schedules', 'key': name,
        'body': {'target_type': 'node', 'target_id': node_id, 'name': name, 'calendar': calendar,
                 'command': command, 'timeout_seconds': 15, 'start': True},
        'expect': {'status': 202, 'operation': [{'path': 'status', 'equals': 'succeeded'}]},
    })
    if failures:
        return failures
    timer = f'orbit-schedule-{schedule}.timer'
    host(run, node, 'systemctl is-active --quiet "$1"; systemctl is-enabled --quiet "$1"', timer)
    if not args.get('foreign'):
        try:
            host(run, node, 'sh "$1" initial-fire 110 "$2"', HOST_PROBE, fire_file, timeout=120)
        except steps.Failed as failure:
            try:
                reply = timer_callback_reply(run, node, schedule)
            except (fleet.FleetError, steps.Failed) as error:
                reply = f'callback response could not be read: {error}'
            raise steps.Failed(f'{failure}; {reply}') from failure
    guest(run, 'move-timer-target', instance=args['instance'], schedule=schedule)
    run.names[args['save']] = schedule
    run.unregister_timers = getattr(run, 'unregister_timers', {})
    run.unregister_timers[schedule] = (node, fire_file)
    if args.get('foreign'):
        # Case input: same filename and timer, but a different Schedule marker.
        path = f'/etc/systemd/system/{timer}'
        host(run, node, 'sed -i "s/^X-Orbit-Schedule-ID=.*/X-Orbit-Schedule-ID=00000000-0000-4000-8000-000000000001/" "$1"', path)
        run.names[args['save'] + '_digest'] = host(run, node, 'sha256sum "$1" | cut -d" " -f1', path)
    return []


@registry.step('unregister_timer_check', ('expect',), {'schedule'}, {'digest'}, lock='read')
def unregister_timer_check(run, args):
    schedule = args['schedule']
    node, fire_file = run.unregister_timers[schedule]
    timer = f'orbit-schedule-{schedule}.timer'
    service = f'orbit-schedule-{schedule}.service'
    if 'digest' in args:
        sha = host(run, node, 'systemctl is-active --quiet "$1"; sha256sum "/etc/systemd/system/$1" | cut -d" " -f1', timer)
        return [] if sha == args['digest'] else ['the refused unregister changed the foreign timer']
    host(run, node, '''
        timer=$1
        service=$2
        for path in "/etc/systemd/system/$timer" "/etc/systemd/system/$service" \
                    "/etc/systemd/system/timers.target.wants/$timer" "/etc/orbit/schedules/$3.sh" "/etc/orbit/schedules/$3.complete"; do
            if [ -e "$path" ] || [ -L "$path" ]; then exit 1; fi
        done
        test "$(systemctl show -p LoadState --value "$timer")" = not-found
        test "$(systemctl show -p LoadState --value "$service")" = not-found
    ''', timer, service, schedule)
    # The calendar has a slot every ten seconds and systemd may coalesce wakeups for up to a minute.
    before, after = host(run, node, 'sh "$1" quiet 74 "$2"', HOST_PROBE, fire_file, timeout=85).splitlines()
    return [] if before == after else [f'unregistered timer still fired on {node}']


def operation_history(run, path):
    reply, _ = steps.reply_call(run, 'unregister cron history', {},
                                {'method': 'GET', 'path': '/api/v1/operations' + path, 'body': None})
    if reply['status'] != 200:
        raise steps.Failed(f"unregister cron history {path}: HTTP {reply['status']}")
    return steps.json_value(reply.get('body'), 'data')


@registry.step('unregister_cron_fire', ('setup', 'expect'), {'instance', 'schedule', 'path', 'phase'}, set(), lock='global')
def unregister_cron_fire(run, args):
    path = args['path'] + '/cron.fires'
    schedule = args['schedule']
    if args['phase'] == 'before':
        host(run, 'app-dev', 'sh "$1" initial-fire 135 "$2"', HOST_PROBE, path, timeout=140)
        query = urlencode({'kind': 'schedule.run', 'target_type': 'instance_schedules', 'target_id': args['instance']})
        # Swamp reconciliation may take a full minute after the command writes its marker.
        deadline = time.monotonic() + 135
        while time.monotonic() < deadline:
            rows = operation_history(run, '?' + query)
            if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
                raise steps.Infra('unregister cron history: expected an Operations list at data')
            fires = []
            for row in rows:
                if row.get('triggered_by') != 'schedule' or not row.get('finished_at'):
                    continue
                operation = steps.json_value(row, 'id')
                if steps.json_value(operation_history(run, f'/{operation}'), 'input.id') == schedule:
                    fires.append(operation)
            if fires:
                run.unregister_cron_history = fires
                return []
            run.sleep(5)
        return [f'cron Schedule {schedule} wrote its marker but no finished fire reached Operation history in 135 seconds']
    # Let the next complete minute and Swamp's trigger scan pass.
    before, after = host(run, 'app-dev', 'sh "$1" quiet 72 "$2"', HOST_PROBE, path, timeout=85).splitlines()
    failures = [] if before == after else ['the legacy cron workflow fired again after unregister']
    for operation in run.unregister_cron_history:
        failures += steps.api(run, {
            'method': 'GET', 'path': f'operations/{operation}',
            'expect': {'status': 200, 'json': [
                {'path': 'data.id', 'equals': operation},
                {'path': 'data.triggered_by', 'equals': 'schedule'},
                {'path': 'data.input.id', 'equals': schedule},
            ]},
        })
    return failures


@registry.step('unregister_facts', ('act', 'expect'), {'instance', 'expect'}, {'operation', 'save', 'skip_confirmed'}, lock='read',
               binds=lambda args: (args.get('save') or {}).values())
def unregister_facts(run, args):
    facts = guest(run, 'facts', instance=args['instance'], **({'operation': args['operation']} if 'operation' in args else {}))
    for path, name in (args.get('save') or {}).items():
        run.names[name] = steps.json_value(facts, path)
    run.calls += 1
    run.evidence_text(f'unregister-facts-{run.calls}.json', json.dumps(facts, indent=2))
    failures = steps.check_json(facts, args['expect'])
    if 'skip_confirmed' in args:
        confirmed = set(args['skip_confirmed'])
        if not any(group.startswith('route-node-') for group in confirmed):
            failures.append('the first withdrawal did not confirm a Route Node')
        repeated = confirmed.intersection((facts['operation'] or {}).get('cleanup_groups', []))
        if repeated:
            failures.append(f'the retry planned confirmed cleanup groups: {sorted(repeated)}')
    return failures


@registry.step('unregister_refusal', ('act',), {'instance', 'key', 'status', 'code'}, set())
def unregister_refusal(run, args):
    route = f"/api/v1/instances/{args['instance']}/unregister"
    before = guest(run, 'facts', instance=args['instance'])
    answer, _ = steps.reply_call(run, 'unregister refusal', {},
                                 {'method': 'POST', 'path': route, 'body': None,
                                  'headers': {'Idempotency-Key': args['key']}})
    failures = steps.check_reply(run, 'unregister refusal', {'expect': {'status': args['status'], 'code': args['code']}},
                                 answer, answer.get('body'))
    if not answer.get('request_id'):
        failures.append('the refusal did not carry X-Orbit-Request-Id')
    after = guest(run, 'facts', instance=args['instance'])
    if after != before:
        failures.append('the refusal changed the checkout removal or its owned records')
    return failures


@registry.step('unregister_process_absent', ('expect',), {'unit'}, {'docker'}, lock='read')
def unregister_process_absent(run, args):
    unit = args['unit']
    if not re.fullmatch(r'orbit-process-[0-9]+-[a-z0-9-]+\.service', unit):
        raise steps.Infra('expected a proof Process unit name')
    host(run, 'app-dev', '''
        test "$(systemctl show -p LoadState --value "$1")" = not-found
        test ! -e "/etc/systemd/system/$1" && test ! -L "/etc/systemd/system/$1"
        test ! -e "/etc/systemd/system/multi-user.target.wants/$1" && test ! -L "/etc/systemd/system/multi-user.target.wants/$1"
    ''', unit)
    if 'docker' in args:
        host(run, 'app-dev', 'test -z "$(docker ps -aq --no-trunc --filter "id=$1")"', args['docker'])
    return []


@registry.step('unregister_docker_id', ('setup',), {'process', 'save'}, set(), binds=lambda args: (args['save'],))
def unregister_docker_id(run, args):
    value = host(run, 'app-dev', 'docker inspect -f "{{.Id}}" -- "$1"', args['process'])
    if not re.fullmatch(r'[0-9a-f]{64}', value):
        raise steps.Failed('Docker did not return an immutable ID for the proof Process')
    run.names[args['save']] = value
    return []


@registry.step('unregister_fault', ('setup', 'act'), {'unit', 'phase'}, set(), lock='global')
def unregister_fault(run, args):
    """Case input: change an owned unit after its stop begins, then restore the admitted revision for retry."""
    unit = args['unit']
    path = '/etc/systemd/system/' + unit
    saved = '/run/' + unit + '.unregister-proof'
    if args['phase'] == 'restore':
        host(run, 'app-dev', 'install -o root -g root -m 0644 "$2" "$1"; rm "$2"; systemctl daemon-reload', path, saved)
        return []
    host(run, 'app-dev', r'sed -i "/^\[Service\]$/a ExecStop=/bin/sleep 10" "$1"; cp "$1" "$2"; systemctl daemon-reload',
         path, saved)
    if args['phase'] == 'hold':
        return []
    command = shlex.join(['sh', HOST_PROBE, 'unit-change', unit, path])
    run.background.append(run.fleet.background('app-dev', command, 'true'))
    return []

"""Observations and labelled case inputs for metrics:exporter:disable."""
import json
import shlex
import time

import fleet
import registry
from steps import CAPTURE, EVENT_SECONDS, Infra, check_json, nodes_of

DATABASE = '/home/orbit/.orbit/gateway.sqlite'
PACKAGE = 'prometheus-node-exporter'
PROMETHEUS = 'orbit-metrics-prometheus'


@registry.step('exporter_disable_facts', ('setup', 'expect'), {'on', 'expect'}, {'operation'}, lock='read')
def exporter_disable_facts(run, args):
    node = nodes_of(run, 'exporter_disable_facts', args['on'])[0]
    member = int(run.fleet.nodes[node]['node_id'])
    package = run.fleet.sh(node, "dpkg-query -W -f='${db:Status-Status}' " + PACKAGE)
    if package.returncode not in (0, 1):
        raise Infra(f'{node}: cannot read the exporter package state')
    select = f"""SELECT key, value FROM settings WHERE scope_type = 'node' AND scope_id = {member}
        AND key IN ('metrics.exporter.preference', 'metrics.exporter.package_installed');"""
    done = run.fleet.incus_exec('gateway', ['sqlite3', '-readonly', '-json', DATABASE, select])
    if done.returncode:
        raise Infra('cannot read the exporter preference and ownership record')
    settings = {row['key']: row['value'] for row in json.loads(done.stdout or '[]')}
    facts = {'package_present': package.stdout == 'installed', 'package_owner': settings.get('metrics.exporter.package_installed'),
             'preference': settings.get('metrics.exporter.preference')}
    if 'operation' in args:
        op = int(args['operation'])
        query = f"""SELECT json_extract(state,'$.engine.owner') AS owner, json_extract(state,'$.engine.local_plan') AS local_plan,
            (SELECT COUNT(*) FROM operation_engine_steps WHERE operation_id = {op}) AS orders,
            (SELECT node_id FROM operation_engine_steps WHERE operation_id = {op} AND name = 'verify-scrape-withdrawal') AS scraper,
            (SELECT node_id FROM operation_engine_steps WHERE operation_id = {op} AND name = 'reload-systemd') AS member,
            (SELECT COUNT(*) FROM operation_engine_steps WHERE operation_id = {op} AND name = 'publish-prometheus') AS publications,
            (SELECT status FROM operation_engine_steps WHERE operation_id = {op} AND name = 'reload-prometheus') AS reload
            FROM operations WHERE id = {op};"""
        result = run.fleet.incus_exec('gateway', ['sqlite3', '-readonly', '-json', DATABASE, query])
        if result.returncode or not result.stdout.strip():
            raise Infra(f'cannot read exporter Operation {op}')
        facts['operation'] = json.loads(result.stdout)[0]
        order = f"""SELECT name, status, first_sent_ms, done_ms FROM operation_engine_steps WHERE operation_id = {op} ORDER BY id;"""
        result = run.fleet.incus_exec('gateway', ['sqlite3', '-readonly', '-json', DATABASE, order])
        if result.returncode:
            raise Infra(f'cannot read exporter receipts for Operation {op}')
        rows = json.loads(result.stdout or '[]')
        receipts = {row['name']: row for row in rows if row['status'] == 'done'}
        scrape = receipts.get('verify-scrape-withdrawal')
        stop = receipts.get('stop-unit-0')
        facts['operation']['withdrawn_before_stop'] = bool(scrape and stop and scrape['done_ms'] <= stop['first_sent_ms'])
    return check_json(facts, args['expect'])


@registry.step('exporter_disable_input', ('setup', 'act'), {'on', 'input'}, {'source', 'address'})
def exporter_disable_input(run, args):
    node = nodes_of(run, 'exporter_disable_input', args['on'])[0]
    if args['input'] == 'operator-service':
        # The distro package is the operator's, with a different default listener in a separate drop-in.
        command = """apt-get -o DPkg::Lock::Timeout=60 install -y prometheus-node-exporter >/dev/null &&
mkdir -p /etc/systemd/system/prometheus-node-exporter.service.d &&
cat > /etc/systemd/system/prometheus-node-exporter.service.d/10-operator.conf &&
systemctl daemon-reload && systemctl restart prometheus-node-exporter"""
        body = '[Service]\nExecStart=\nExecStart=/usr/bin/prometheus-node-exporter --web.listen-address=127.0.0.1:9100\n'
    elif args['input'] == 'tagged-legacy-rule':
        command = shlex.join(['ufw', 'allow', 'in', 'on', 'orbit', 'proto', 'tcp', 'from', args['source'],
                              'to', args['address'], 'port', '9100', 'comment', 'orbit:metrics-node-exporter'])
        body = None
    else:
        verbs = {
            'rename-scraper': ['rename', PROMETHEUS, 'proof-hidden-prometheus'],
            'restore-scraper': ['rename', 'proof-hidden-prometheus', PROMETHEUS],
            'pause-scraper': ['kill', '--signal=STOP', PROMETHEUS],
            'resume-scraper': ['kill', '--signal=CONT', PROMETHEUS],
        }
        if args['input'] not in verbs:
            raise Infra('unknown exporter disable case input')
        command = shlex.join(['docker', *verbs[args['input']]])
        body = None
    done = run.fleet.sh(node, command, timeout=100, stdin_text=body)
    if done.returncode:
        raise Infra(f"cannot apply exporter disable case input {args['input']} on {node}")
    return []


@registry.step('exporter_disable_events', ('setup',), set(), set())
def exporter_disable_events(run, _args):
    capture = f'{CAPTURE}/{run.evidence.name}-{int(time.time() * 1000)}.jsonl'
    peer = fleet.NESTED_GATEWAY
    command = (f'mkdir -p {CAPTURE} && chown orbit {CAPTURE} && cd {fleet.NODE_CHECKOUT}/apps/gateway '
               f'&& exec runuser -u orbit -- env HOME={fleet.NODE_HOME} '
               + shlex.join(['php', fleet.NODE_CHECKOUT + '/tools/swamp-proof-guest/reverb-capture.php',
                             capture, f'https://{peer}', peer, peer, fleet.NODE_HOME + '/.orbit/ca/root.pem',
                             'metrics.exporter_disable']))
    listener = run.fleet.background('gateway', command,
                                    f'pkill -f {shlex.quote(capture)}; rm -f {shlex.quote(capture)}.ready {shlex.quote(capture)}.closed')
    run.background.append(listener)
    ready = run.fleet.sh('gateway', f'timeout {EVENT_SECONDS} sh -c "until [ -e {capture}.ready ]; do sleep 0.2; done"',
                         timeout=EVENT_SECONDS + 10)
    if ready.returncode:
        raise Infra('exporter_disable_events: the Reverb subscription did not hold')
    run.event_listener = listener
    run.event_capture = capture
    return []

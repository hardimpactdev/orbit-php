"""Fixtures and evidence for the synchronous Cluster activation endpoint."""

import ipaddress
import json
import shlex

import registry
from clone_lifecycle import anonymous_origin, wait_for
from route_lifecycle import RouteLane
from steps import (
    SHIM_DIR,
    Infra,
    fleet_module,
    install_shim,
    remove_shim,
    restore_caddy,
    ufw_rows,
)

ROUTER = 'app-prod'
SQLITE = '/home/orbit/.orbit/gateway.sqlite'
RETIRED_RULE = 'orbit:router-lan-https:2147483647'
FOREIGN_RULE = 'proof-cluster-foreign'
REPAIR_UNIT = 'orbit-proof-cluster-route-http'
REPAIR_ADDRESS = f'{fleet_module.NESTED_GATEWAY}:18091'
CADDY_DELAY_UNIT = 'orbit-proof-cluster-caddy-delay'
CADDY_DELAY_LOCK = '/run/orbit-proof-cluster-caddy.lock'
CADDY_DELAY = f"""#!/bin/sh
# Delay validation only. The publication worker and existing Caddy listener keep running.
if [ "$1" = validate ]; then
    exec /usr/bin/flock -s {CADDY_DELAY_LOCK} /usr/bin/caddy.proof-real "$@"
fi
exec /usr/bin/caddy.proof-real "$@"
"""


def call(fleet, method, path, body=None, follow=None, *, key=None, seconds=300, url=None):
    headers = {'Idempotency-Key': key} if key else {}
    target = {'url': url} if url else {}
    return fleet.api({'method': method, 'path': '/api/v1/' + path, 'body': body,
                      'headers': headers, 'follow': follow, 'seconds': seconds, **target}, timeout=seconds + 65)


def require(answer, status, label):
    body = answer.get('body') or {}
    if answer['status'] != status:
        raise Infra(f'{label}: HTTP {answer["status"]} {(body.get("error") or {}).get("code")}')
    return body.get('data')


def rows(fleet, sql):
    done = fleet.incus_exec('gateway', ['sqlite3', '-readonly', '-json', '-cmd', '.timeout 3000', SQLITE, sql])
    if done.returncode:
        raise Infra(f'Cluster activation facts: {done.stderr.strip()}')
    return json.loads(done.stdout or '[]')


def shell(fleet, node, command):
    done = fleet.sh(node, command)
    if done.returncode:
        raise Infra(f'{node}: Cluster activation fixture failed: {done.stderr.strip()}')
    return done.stdout


def succeeded(answer, label):
    require(answer, 202, label)
    operation = answer.get('operation') or {}
    if operation.get('status') != 'succeeded':
        raise Infra(f'{label}: {operation.get("status")} {operation.get("failed_step")} {operation.get("error_code")}')
    return operation


def repair_instance(fleet, project, name):
    answer = call(fleet, 'POST', 'instances', {'project_id': project, 'name': name,
                                               'node_id': int(fleet.nodes['app-dev']['node_id'])},
                  follow='data.id', key=f'activation-repair-instance-{name}', seconds=200)
    operation = succeeded(answer, f'provision repair Instance {name}')
    completion = (operation.get('result') or {}).get('completion_operation_id')
    if completion:
        def complete():
            record = require(call(fleet, 'GET', f'operations/{int(completion)}', seconds=6), 200, 'repair Instance completion')
            return record if record['status'] in ('succeeded', 'failed', 'cancelled', 'interrupted') else None

        terminal = wait_for(complete, 'the repair Instance did not complete', 105, interval=1)
        if terminal['status'] != 'succeeded':
            raise Infra(f'repair Instance completion: {terminal.get("error_code")}')
    return int(operation['target_id'])


def repair_certificate_parents(run):
    fleet = run.fleet
    parent = '/home/orbit/.orbit/certificates'
    metadata = shlex.join(['stat', '-c', '%U:%G %a', '/home/orbit/.orbit', parent])
    before = shell(fleet, 'app-dev', metadata).strip().splitlines()
    node_id = int(fleet.nodes['app-dev']['node_id'])
    seeded = rows(fleet, f"""SELECT i.id, i.project_id FROM instances i JOIN route_targets t ON t.instance_id=i.id
        JOIN routes r ON r.id=t.route_id WHERE i.node_id={node_id} AND i.name='default' AND r.status='active'
        AND r.provenance='generated' AND r.kind='app' AND r.publication='private'""")
    if len(seeded) != 1:
        raise Infra('the proof base must have one disposable generated app Route on app-dev')
    seed = seeded[0]
    project = require(call(fleet, 'POST', 'projects', {
        'slug': 'activation-certificate-repair', 'type': 'laravel-package', 'root': 'src',
        'repository_url': anonymous_origin('https://github.com/laravel/prompts.git'), 'default_branch': 'main',
    }), 201, 'create repair Project')['id']
    repair_instance(fleet, project, 'default')
    instance = repair_instance(fleet, project, 'certificate-repair')
    # Scope Rust Route selection to a temporary HTTP process on the disposable Gateway.
    # The normal listener and its dependent Caddy publisher keep the proof base configuration.
    serve = ['systemd-run', '--quiet', '--collect', f'--unit={REPAIR_UNIT}', '--uid=orbit',
             f'--working-directory={fleet_module.NODE_CHECKOUT}/apps/gateway', '--property=RuntimeMaxSec=350',
             '/usr/bin/env', 'ORBIT_RUST_FAMILIES=route', f'ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS=[{int(seed["project_id"])}]', '/usr/bin/php', '-S', REPAIR_ADDRESS, '-t', 'public', 'public/index.php']
    shell(fleet, 'gateway', shlex.join(serve))
    url = f'http://{REPAIR_ADDRESS}'
    try:
        probe = shlex.join(['curl', '--noproxy', '*', '-fsS', '--max-time', '1', '-o', '/dev/null', f'{url}/up'])
        wait_for(lambda: fleet.sh('gateway', probe).returncode == 0, 'the Rust Route fixture listener did not start', 10)
        answer = call(fleet, 'POST', 'routes', {'instance_id': instance, 'domain': 'activation-certificate-repair.nested-dev'},
                      follow='data.id', key='activation-repair-publication', seconds=120, url=url)
        operation = succeeded(answer, 'upgrade repair via Rust Route create')
        # The generated seed is outside Rust Route update. Replace it only in this disposable case
        # through the ordinary default-removal API, so activation converges the supported Route just published.
        succeeded(call(fleet, 'DELETE', f'instances/{int(seed["id"])}', {'force': True}, follow='data.id',
                       key='activation-remove-generated-fixture', seconds=180, url=url), 'remove the generated fixture Instance')
    finally:
        shell(fleet, 'gateway', shlex.join(['systemctl', 'stop', REPAIR_UNIT]))
    operation_id = int(operation['id'])
    owner = rows(fleet, f"SELECT json_extract(state,'$.engine.owner') AS owner FROM operations WHERE id={operation_id}")[0]['owner']
    after = shell(fleet, 'app-dev', metadata).strip().splitlines()
    run.evidence_text('cluster-activation-upgrade-repair.json', json.dumps({
        'operation': operation_id, 'engine': owner, 'before': before, 'after': after, 'removed_generated_instance': seed['id'],
    }, indent=2))
    if owner != 'rust' or after != ['orbit:orbit 755', 'orbit:orbit 755']:
        raise Infra('the product Rust Route publication did not repair the managed certificate parents')
    route = {'instance': instance, 'route': int(operation['target_id']), 'domain': 'activation-certificate-repair.nested-dev'}
    # The disposable package has no web application. Use the proof runner's known 200 responder.
    RouteLane(run, fleet_module).serve_known(route)


def input_rule(fleet, source, comment):
    # Labelled case input: an older Orbit member rule or an unrelated operator rule already on the Router.
    address = str(ipaddress.IPv4Address(fleet.nodes[ROUTER]['bridge']))
    shell(fleet, ROUTER, shlex.join(['ufw', 'allow', 'proto', 'tcp', 'from', source, 'to', address,
                                    'port', '443', 'comment', comment]))
    if comment not in shell(fleet, ROUTER, 'ufw status numbered'):
        raise Infra(f'Router did not report the planted {comment} rule')


def stall_firewall(run, verb):
    # Labelled case input: the real UFW command is held by the runner's existing fault shim.
    install_shim(run, ROUTER)
    shell(run.fleet, ROUTER, f'''printf '%s\n' {shlex.quote(verb)} > {SHIM_DIR}/stall.match
        touch {SHIM_DIR}/stall
        setsid nohup flock -x {SHIM_DIR}/stall sleep 100 </dev/null >/dev/null 2>&1 &
        echo $! > {SHIM_DIR}/holder.pid
        for attempt in 1 2 3 4 5; do
            flock -n {SHIM_DIR}/stall true || exit 0
            sleep 0.1
        done
        exit 1''')


def hold_caddy_validation(run):
    # Labelled case input: hold a validation process, with a timed release if the proof stops.
    node = 'app-dev'
    shell(run.fleet, node, shlex.join(['systemd-run', '--quiet', '--collect', f'--unit={CADDY_DELAY_UNIT}',
                                      '/usr/bin/flock', '-x', CADDY_DELAY_LOCK, '/usr/bin/sleep', '95']))
    wait_for(lambda: run.fleet.sh(node, shlex.join(['flock', '-n', CADDY_DELAY_LOCK, 'true'])).returncode == 1,
             'the validation fault did not take its lock', 5)
    done = run.fleet.sh(node, 'test ! -e /usr/bin/caddy.proof-real && mv /usr/bin/caddy /usr/bin/caddy.proof-real && '
                             'cat > /usr/bin/caddy && chmod 755 /usr/bin/caddy', stdin_text=CADDY_DELAY)
    if done.returncode:
        raise Infra('cannot install the Caddy validation delay')


def fixture(fleet, member):
    router = int(fleet.nodes[ROUTER]['node_id'])
    member_id = int(fleet.nodes[member]['node_id'])
    cluster = require(call(fleet, 'POST', 'clusters', {'name': 'activation-proof'}), 201, 'create Cluster')['id']
    for role, node_id in [(ROUTER, router), (member, member_id)]:
        address = str(ipaddress.IPv4Address(fleet.nodes[role]['bridge']))
        require(call(fleet, 'PATCH', f'nodes/{node_id}', {'lan_ip': address}), 200, f'set {role} LAN address')
        require(call(fleet, 'PUT', f'clusters/{cluster}/nodes/{node_id}'), 200, f'attach {role}')
    answer = call(fleet, 'PUT', f'clusters/{cluster}/router/{router}', follow='data.id')
    require(answer, 202, 'assign Router')
    operation = answer.get('operation') or {}
    if operation.get('status') != 'succeeded':
        raise Infra(f'Router assignment {operation.get("status")}: {operation.get("failed_step")} {operation.get("error_code")}')
    routes = rows(fleet, f"""SELECT id, domain FROM routes WHERE status = 'active'
        AND publication = 'private' AND kind = 'app' AND node_id = {member_id} ORDER BY id""")
    if member == 'app-dev' and not routes:
        raise Infra('the product fixture has no active private app Route on app-dev')
    if member == 'gateway' and routes:
        raise Infra('the Router-only fixture unexpectedly has a private app Route')
    return {'cluster': cluster, 'router': router, 'member': member_id, 'routes': routes}


@registry.step('cluster_activation_fixture', ('setup',), {'member'}, {'stale_rule'}, lock='global')
def cluster_activation_fixture(run, args):
    if args['member'] == 'app-dev':
        repair_certificate_parents(run)
    record = fixture(run.fleet, args['member'])
    input_rule(run.fleet, '203.0.113.11', FOREIGN_RULE)
    if args.get('stale_rule'):
        input_rule(run.fleet, '203.0.113.12', RETIRED_RULE)
    run.names.update({f'activation_{field}': value for field, value in record.items()})
    run.evidence_text('cluster-activation-fixture.json', json.dumps(record, indent=2))
    return []


def activate(run, label, mcp=False):
    cluster = int(run.names['activation_cluster'])
    if mcp:
        request = {'method': 'POST', 'path': '/mcp', 'headers': {}, 'body': {
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
            'params': {'name': 'cluster-activate', 'arguments': {'cluster': cluster}},
        }}
        answer = run.fleet.api(request, timeout=65)
        body = answer.get('tool') or {}
        status = body.get('status', answer['status'])
        request_id = (body.get('meta') or {}).get('request_id') or answer.get('request_id')
    else:
        answer = call(run.fleet, 'POST', f'clusters/{cluster}/activate')
        body = answer.get('body') or {}
        status, request_id = answer['status'], answer.get('request_id')
    result = {'status': status, 'elapsed': answer['secs'], 'request_id': request_id,
              'state': (body.get('data') or {}).get('state'), 'code': (body.get('error') or {}).get('code')}
    run.evidence_text(f'cluster-activation-{label}.json', json.dumps(result, indent=2))
    run.names[f'activation_{label}_request'] = request_id
    return result


def cluster_state(run):
    cluster = int(run.names['activation_cluster'])
    return rows(run.fleet, f'SELECT state FROM clusters WHERE id={cluster}')[0]['state']


def firewall_comments(run):
    return shell(run.fleet, ROUTER, 'ufw status numbered')


def check_timeout(run, result, state):
    failures = []
    if result['status'] != 504 or result['code'] != 'cluster.activation_timeout' or result['elapsed'] >= 60 or not result['request_id']:
        failures.append(f'expected typed activation timeout before the client deadline: {result}')
    if cluster_state(run) != state:
        failures.append(f'Cluster should be {state} after the timeout')
    return failures


def check_activation(run, result):
    if result['status'] != 200 or result['state'] != 'active' or cluster_state(run) != 'active':
        return [f'expected completed activation: {result}']
    return []


@registry.step('cluster_activation_firewall_timeout', ('act',), {'stall'}, set(), lock='global')
def cluster_activation_firewall_timeout(run, args):
    verb = args['stall']
    state = 'inactive' if verb == 'allow' else 'active'
    try:
        stall_firewall(run, verb)
        result = activate(run, 'timeout', mcp=verb == 'delete')
        failures = check_timeout(run, result, state)
        if verb == 'delete' and RETIRED_RULE not in firewall_comments(run):
            failures.append('the stalled prune removed the historical rule before the response')
    finally:
        remove_shim(run, ROUTER)
    if failures:
        return failures
    return check_activation(run, activate(run, 'retry'))


def only_route(run):
    routes = run.names['activation_routes']
    if len(routes) != 1:
        raise Infra('the Cluster activation fixture requires one movable Route')
    return routes[0]


def route_state(run):
    route = int(only_route(run)['id'])
    return rows(run.fleet, f'''SELECT node_id, cluster_id, replacement_step, transition_node_id, transition_cluster_id, transition_dns_moved_at
        FROM routes WHERE id={route}''')[0]


def probe_route(run, ip, node=None):
    domain = only_route(run)['domain']
    ca = '/etc/ssl/certs/ca-certificates.crt' if node else fleet_module.outer_ca()
    probe = ['curl', '--noproxy', '*', '--max-time', '6', '-sS', '--cacert', ca,
             '--resolve', f'{domain}:443:{ip}', '-o', '/dev/null', '-w', '%{http_code}', f'https://{domain}/']
    if node:
        return shell(run.fleet, node, shlex.join(probe)).strip()
    return run.fleet.must(probe, 'activated Route TLS probe', timeout=9).stdout.strip()


@registry.step('cluster_activation_grace_timeout', ('act',), set(), set(), lock='global')
def cluster_activation_grace_timeout(run, _args):
    cluster = int(run.names['activation_cluster'])
    # Labelled case input: spend part of the forward budget in the real Cluster lock, leaving less than DNS TTL.
    lock = f'/home/orbit/.orbit/locks/cluster-router/cluster-{cluster}.lock'
    shell(run.fleet, 'gateway', f'''setsid nohup flock -x {lock} sleep 22 </dev/null >/dev/null 2>&1 &
        for attempt in 1 2 3 4 5; do
            flock -n {lock} true || exit 0
            sleep 0.1
        done
        exit 1''')
    failures = check_timeout(run, activate(run, 'timeout'), 'inactive')
    placement = route_state(run)
    run.evidence_text('cluster-activation-grace.json', json.dumps(placement, indent=2))
    member = int(run.names['activation_member'])
    if placement['cluster_id'] != cluster or placement['transition_node_id'] != member or not placement['transition_dns_moved_at']:
        return failures + ['the Route must retain the old placement and the DNS move time when grace cannot finish']
    member_ip = str(ipaddress.IPv4Address(run.fleet.nodes['app-dev']['bridge']))
    if probe_route(run, member_ip) != '200':
        failures.append('the old placement no longer serves during DNS grace')
    return failures + check_activation(run, activate(run, 'retry'))


def caddy_publications(run, cursor):
    member = int(run.names['activation_member'])
    return rows(run.fleet, f'''SELECT id, status, json_extract(result, '$.version') AS version FROM operations
        WHERE id>{cursor} AND kind='route.caddy_converge' AND node_id={member} ORDER BY id''')


@registry.step('cluster_activation_caddy_timeout', ('act',), set(), set(), lock='global')
def cluster_activation_caddy_timeout(run, _args):
    cursor = int(rows(run.fleet, 'SELECT max(id) AS id FROM operations')[0]['id'])
    try:
        hold_caddy_validation(run)
        failures = check_timeout(run, activate(run, 'timeout'), 'inactive')
        builds = caddy_publications(run, cursor)
        checkpoint = route_state(run)
        run.evidence_text('cluster-activation-caddy-checkpoint.json', json.dumps({'route': checkpoint, 'builds': builds}, indent=2))
        if (len(builds) != 1 or builds[0]['status'] not in ('queued', 'running', 'waiting')
                or checkpoint['replacement_step'] != 'workload-certificate'
                or checkpoint['node_id'] != run.names['activation_member']
                or checkpoint['transition_cluster_id'] != run.names['activation_cluster']):
            failures.append('expected the staged Route placement and one forward Caddy Operation before Cluster cutover')
    finally:
        shell(run.fleet, 'app-dev', shlex.join(['systemctl', 'stop', CADDY_DELAY_UNIT]))
        restore_caddy(run, 'app-dev')
    if failures:
        return failures
    def completed_publication():
        prior = caddy_publications(run, cursor)[0]
        if prior['status'] in ('succeeded', 'failed', 'cancelled', 'interrupted'):
            return prior
        return None

    prior = wait_for(completed_publication, 'the restored Caddy Operation did not end', 120, interval=1)
    if prior['status'] != 'succeeded' or not prior['version']:
        return [f'the restored Caddy Operation did not publish: {prior}']
    retry = activate(run, 'retry')
    if retry['status'] == 504:
        # The real DNS grace and later cleanup build can consume a second budget on a busy fleet.
        # Require the retry to have passed the original Caddy step before allowing one more attempt.
        failures = check_timeout(run, retry, 'inactive')
        progress = route_state(run)
        run.evidence_text('cluster-activation-caddy-retry-checkpoint.json', json.dumps(progress, indent=2))
        if (progress['cluster_id'] != run.names['activation_cluster']
                or progress['transition_node_id'] != run.names['activation_member']
                or progress['replacement_step'] not in ('database-cutover', 'cleanup')
                or not progress['transition_dns_moved_at']):
            failures.append('the first retry did not advance past the original Caddy publication to DNS cutover')
        if failures:
            return failures
        retry = activate(run, 'cleanup-retry')
    failures = check_activation(run, retry)
    if sum(build['version'] == prior['version'] for build in caddy_publications(run, cursor)) != 1:
        failures.append('the retry republished the already completed Caddy revision')
    return failures


@registry.step('cluster_activation_facts', ('expect',), set(), set(), lock='global')
def cluster_activation_facts(run, _args):
    cluster = int(run.names['activation_cluster'])
    member = int(run.names['activation_member'])
    _, live = ufw_rows(run, ROUTER)
    comments = [row['comment'] for row in live]
    failures = [f'missing or duplicate Router LAN rule {prefix}:{member}' for prefix in
                ('orbit:router-lan-https', 'orbit:router-lan-dns-udp', 'orbit:router-lan-dns-tcp')
                if comments.count(f'{prefix}:{member}') != 1]
    if FOREIGN_RULE not in comments or RETIRED_RULE in comments:
        failures.append('the Router should keep the foreign rule and remove the old managed rule')
    if rows(run.fleet, "SELECT id FROM operations WHERE kind='cluster.activate'"):
        failures.append('activation wrote an Operation')
    if not run.names['activation_routes']:
        return failures
    route = route_state(run)
    if route['cluster_id'] != cluster or route['node_id'] is not None or route['transition_node_id'] is not None:
        failures.append(f'Route did not settle on the Cluster: {route}')
    failures += router_dns_facts(run, 'private')
    router_lan = str(ipaddress.IPv4Address(run.fleet.nodes[ROUTER]['bridge']))
    reached = probe_route(run, router_lan, node='app-dev')
    if reached != '200':
        failures.append(f'the activated Route returned HTTP {reached}')
    return failures


def router_dns_facts(run, label):
    domain = only_route(run)['domain']
    router = rows(run.fleet, f'SELECT wireguard_ip FROM nodes WHERE id={int(run.names["activation_router"])}')[0]['wireguard_ip']
    router_lan = str(ipaddress.IPv4Address(run.fleet.nodes[ROUTER]['bridge']))
    external = shell(run.fleet, 'gateway', shlex.join(['dig', '+short', '+time=2', '+tries=1', f'@{fleet_module.NESTED_GATEWAY}', domain, 'A']))
    # The member uses the real WireGuard resolver. The app-dev image has no dig binary.
    member = shell(run.fleet, 'app-dev', shlex.join(['resolvectl', 'query', '--type=A', '--legend=no', '--cache=no', '--interface=orbit', domain]))
    answers = {'gateway': external.splitlines(), 'app-dev': [line.split()[3] for line in member.splitlines()
                                                           if line.split()[1:3] == ['IN', 'A']]}
    run.evidence_text(f'cluster-activation-dns-answers-{label}.json', json.dumps(answers, indent=2))
    return [f'private DNS did not select Router address {expected} for {node}: {answers[node]}'
            for node, expected in [('gateway', router), ('app-dev', router_lan)] if answers[node] != [expected]]


@registry.step('cluster_activation_shared_ingress_dns', ('expect',), set(), set(), lock='global')
def cluster_activation_shared_ingress_dns(run, _args):
    router = int(run.names['activation_router'])
    succeeded(call(run.fleet, 'POST', f'nodes/{router}/roles', {'role': 'ingress'}, follow='data.id', seconds=180),
              'assign Ingress to the Cluster Router')
    route = int(only_route(run)['id'])
    # Labelled case input: an already published public Route on this Router and Ingress.
    # Only DNS is under test here. The private fixture already proved the live Caddy sites.
    shell(run.fleet, 'gateway', shlex.join(['sqlite3', '-cmd', '.timeout 3000', SQLITE,
                                          f"UPDATE routes SET publication='public', replacement_step='public-activated' WHERE id={route}"]))
    failures = check_activation(run, activate(run, 'public-dns-retry'))
    return failures + router_dns_facts(run, 'public')

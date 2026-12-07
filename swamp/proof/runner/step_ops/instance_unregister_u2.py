"""Route fixture preparation for unregister's routed checkout cases."""
import ipaddress
import json
import re
import secrets
import shlex
import subprocess

import api_call
import fleet
import registry
import steps

from step_ops.instance_unregister import guest, hashes, host

SOURCE = 'https://github.com:443/laravel/react-starter-kit.git'
BRANCH = 'main'
SHARED_PHP = '8.4'


def fixture_id(value):
    if type(value) is int and value > 0:
        return value
    if isinstance(value, str) and re.fullmatch(r'[1-9][0-9]{0,17}', value):
        return int(value)
    raise steps.Infra('expected a positive fixture ID')


@registry.step('unregister_route_checkout', ('setup', 'act'), {'name', 'save'}, {'pooled'}, lock='global',
               binds=lambda args: (args['save'], args['save'] + '_path'))
def unregister_route_checkout(run, args):
    """Plant an older checkout record against a public Laravel Project created through the API."""
    label = args['name']
    if not isinstance(label, str) or not re.fullmatch(r'[a-z]{1,24}', label):
        raise steps.Infra('unregister_route_checkout needs a lowercase fixture label')
    if not hasattr(run, 'unregister_route_project'):
        answer = run.fleet.api({
            'method': 'POST', 'path': '/api/v1/projects', 'headers': {}, 'follow': None, 'seconds': 60,
            'body': {'slug': 'proof-env-' + secrets.token_hex(4), 'type': 'laravel-app',
                     'repository_url': SOURCE, 'default_branch': BRANCH, 'root': 'public'},
        })
        if answer.get('status') != 201:
            raise steps.Infra(f'unregister route Project admission answered {answer.get("status")}')
        run.unregister_route_project = fixture_id(answer['body']['data']['id'])
    run.env_project = run.unregister_route_project
    name = args['save']
    failures = steps.env_host_fixture(run, {'name': label, 'save': name, 'laravel': True})
    if failures:
        return failures
    instance = fixture_id(run.names[name])
    facts = guest(run, 'checkout', instance=instance)
    path = facts['checkout']
    if not re.fullmatch(r'/home/orbit/proof-env-[a-f0-9]{8}-' + label, path) or facts['repository'] != SOURCE:
        raise steps.Infra('unregister_route_checkout requires its disposable checkout and public Project')
    commit = host(run, 'app-dev', '''
        runuser -u orbit -- git clone --quiet --single-branch --branch "$3" -- "$2" "$1"
        runuser -u orbit -- git -C "$1" rev-parse HEAD
    ''', path, SOURCE, BRANCH, timeout=120)
    pool = {}
    if args.get('pooled'):
        host(run, 'app-dev', 'systemctl is-active --quiet "php$1-fpm.service"', SHARED_PHP)
        pool['php_version'] = SHARED_PHP
    guest(run, 'finish-checkout', instance=instance, commit=commit, **pool)
    answer = run.fleet.api({'method': 'PUT', 'path': f'/api/v1/instances/{instance}/environment/APP_NAME',
                            'headers': {}, 'body': {'value': 'unregister-u2-proof'}, 'follow': None, 'seconds': 60})
    if answer.get('status') != 200:
        raise steps.Infra(f'unregister route environment update answered {answer.get("status")}')
    run.names[name + '_path'] = path
    run.unregister_hashes = getattr(run, 'unregister_hashes', {})
    run.unregister_hashes[path] = hashes(run, path)
    return []


@registry.step('unregister_route_shared_pools', ('setup',), {'first', 'second'}, set(), lock='read')
def unregister_route_shared_pools(run, args):
    """Verify both historical checkouts have live pools in the same version file."""
    first, second = fixture_id(args['first']), fixture_id(args['second'])
    if first == second:
        raise steps.Infra('unregister shared pools requires two checkouts')
    host(run, 'app-dev', '''
        file="/etc/php/$1/fpm/pool.d/orbit-scopes.conf"
        for id in "$2" "$3"; do
            grep -Fxq -- "[orbit-app-instance-$id]" "$file"
            test -S "/run/php/orbit-app-instance-$id.sock"
        done
    ''', SHARED_PHP, first, second)
    run.evidence_text('unregister-shared-pools.json', json.dumps({'version': SHARED_PHP, 'checkouts': [first, second]}))
    return []


@registry.step('unregister_route_cluster_activate', ('setup',), {'cluster', 'key'}, set(), lock='global')
def unregister_route_cluster_activate(run, args):
    """Activate through the product API and verify the stored Cluster state."""
    cluster = fixture_id(args['cluster'])
    path = f'/api/v1/clusters/{cluster}'
    request = {'url': f'https://{fleet.NESTED_GATEWAY}', 'ca': fleet.outer_ca(), 'seconds': 240}
    try:
        answer = api_call.request_api({**request, 'method': 'POST', 'path': f'{path}/activate',
                                       'headers': {'Idempotency-Key': args['key']}})
    except (RuntimeError, subprocess.TimeoutExpired):
        raise steps.Infra('Cluster activation request failed before a reply') from None

    status = answer['status']
    body = answer.get('body') or {}
    code = api_call.at(body, 'error.code')
    run.evidence_text('unregister-cluster-activate.json', json.dumps({'status': status, 'code': code,
                                                                      'request_id': answer.get('request_id')}))
    if status == 202:
        operation = fixture_id(api_call.at(body, 'data.id'))
        result, error = api_call.follow(request, operation)
        outcome = (result or {}).get('status')
        run.evidence_text('unregister-cluster-activate-operation.json', json.dumps({'id': operation, 'status': outcome,
                                                                                   'error': error}))
        if error or outcome != 'succeeded':
            return [f'Cluster activation Operation {operation}: {error or outcome}']
    elif status != 200:
        return [f'Cluster activation returned HTTP {status} {code}']

    stored = api_call.request_api({**request, 'method': 'GET', 'path': path})
    if stored['status'] != 200 or api_call.at(stored.get('body'), 'data.state') != 'active':
        return [f'Cluster {cluster} did not read back active']
    return []


ROUTE_FACTS = r"""
import json
import pathlib
import subprocess
import sys

domain = sys.argv[1]
config = pathlib.Path('/etc/caddy/Caddyfile')
body = config.read_text() if config.is_file() else ''
admin = subprocess.run(['curl', '--noproxy', '*', '--silent', '--fail', '--max-time', '4',
                        'http://127.0.0.1:2019/config/'], capture_output=True, text=True)
print(json.dumps({'configured': domain in body, 'load_readable': admin.returncode == 0,
                  'loaded': '"' + domain + '"' in admin.stdout}))
"""


@registry.step('unregister_route_site_facts', ('setup', 'expect'), {'on', 'domain', 'expect'}, set(), lock='read', names_node=True)
def unregister_route_site_facts(run, args):
    """Record the exact disposable hostname's presence in Caddy's file and loaded config."""
    domain = args['domain']
    if not isinstance(domain, str) or not re.fullmatch(r'u2-[a-z0-9-]+[.][a-z0-9.-]+', domain):
        raise steps.Infra('unregister_route_site_facts requires a fixture hostname')
    node = steps.nodes_of(run, 'unregister_route_site_facts', args['on'])[0]
    done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', ROUTE_FACTS, domain]))
    if done.returncode:
        raise steps.Infra(f'unregister route readback on {node} failed (exit {done.returncode})')
    facts = json.loads(done.stdout)
    run.evidence_text(f'unregister-site-{node}-{domain}.json', json.dumps(facts))
    return steps.check_json(facts, args['expect'])


@registry.step('unregister_route_history', ('setup',), {'route', 'checkout', 'case'}, {'other_node', 'sibling'}, lock='global')
def unregister_route_history(run, args):
    """Model a partial publication or old placement only on a product-created proof Route."""
    route = fixture_id(args['route'])
    checkout = fixture_id(args['checkout'])
    case = args['case']
    owned = f"""
        WHERE id={route} AND domain GLOB 'u2-*' AND kind='app' AND status='active'
        AND EXISTS (SELECT 1 FROM route_targets WHERE route_id={route} AND instance_id={checkout})
        AND (SELECT count(*) FROM route_targets WHERE route_id={route})=1
    """
    if case == 'failed-publication':
        sql = "UPDATE routes SET status='failed',sites_published=0,failed_step='probe',error_code='route.probe_failed'"
        sql += owned + ' RETURNING id'
    elif case == 'retained-placement':
        other_node = fixture_id(args['other_node'])
        sql = f'UPDATE routes SET transition_node_id={other_node}' + owned + ' RETURNING id'
    elif case == 'public-ingress':
        sql = "UPDATE routes SET publication='public',replacement_step='public-activated'"
        sql += owned + " AND publication='private' AND cluster_id IS NOT NULL AND node_id IS NULL RETURNING id"
    elif case == 'shared-target':
        sibling = fixture_id(args['sibling'])
        sql = f"""
            INSERT INTO route_targets (route_id, instance_id, position)
            SELECT id, {sibling}, 1 FROM routes {owned}
              AND EXISTS (SELECT 1 FROM instances
                  WHERE id={sibling} AND project_id=routes.project_id AND name GLOB 'proof-env-*')
            RETURNING route_id AS id
        """
    else:
        raise steps.Infra('unknown unregister Route history input')
    command = ['runuser', '-u', 'orbit', '--', 'sqlite3', '-json', '/home/orbit/.orbit/gateway.sqlite']
    done = run.fleet.sh('gateway', shlex.join(command), stdin_text=sql, timeout=15)
    if done.returncode or json.loads(done.stdout or '[]') != [{'id': route}]:
        raise steps.Infra('unregister Route history expected its one active product Route')
    return []


@registry.step('unregister_foreign_caddy_revision', ('setup',), {'on', 'domain'}, set(), lock='global', names_node=True)
def unregister_foreign_caddy_revision(run, args):
    """Label an outside edit after the exact Route is visible in the product Caddyfile."""
    domain = args['domain']
    if not isinstance(domain, str) or not re.fullmatch(r'u2-[a-z0-9-]+[.][a-z0-9.-]+', domain):
        raise steps.Infra('unregister_foreign_caddy_revision requires a fixture hostname')
    node = steps.nodes_of(run, 'unregister_foreign_caddy_revision', args['on'])[0]
    host(run, node, '''
        file=/etc/caddy/Caddyfile
        test -f "$file" && test ! -L "$file"
        grep -Fq -- "$1" "$file"
        printf '\\n# Outside edit for unregister proof\\n' >> "$file"
    ''', domain)
    return []


@registry.step('unregister_route_record_lan', ('setup',), {'on'}, set(), lock='global', names_node=True)
def unregister_route_record_lan(run, args):
    """Record the proof Node's actual LAN address through the product Node update."""
    node = steps.nodes_of(run, 'unregister_route_record_lan', args['on'])[0]
    done = run.fleet.sh(node, 'ip -4 -j address show dev eth0 scope global')
    if done.returncode:
        raise steps.Infra(f'unregister Route LAN address on {node} was unreadable')
    addresses = [address['local'] for link in json.loads(done.stdout) for address in link['addr_info']]
    if len(addresses) != 1:
        raise steps.Infra(f'unregister Route fixture needs one LAN address on {node}')
    address = str(ipaddress.IPv4Address(addresses[0]))
    node_id = fixture_id(run.fleet.nodes[node]['node_id'])
    answer = run.fleet.api({'method': 'PATCH', 'path': f'/api/v1/nodes/{node_id}',
                            'headers': {}, 'body': {'lan_ip': address}, 'follow': None, 'seconds': 60})
    row = (answer.get('body') or {}).get('data') or {}
    if answer.get('status') != 200 or row.get('lan_ip') != address:
        return [f'unregister Route LAN address was not recorded on {node}: HTTP {answer.get("status")}']
    return []


@registry.step('unregister_route_lan_facts', ('setup', 'expect'), {'on', 'source', 'present'}, set(), lock='read', names_node=True)
def unregister_route_lan_facts(run, args):
    """Read the real ruleset for the exact Router-to-workload TCP 443 allowance."""
    try:
        source = str(ipaddress.IPv4Address(str(args['source'])))
    except ipaddress.AddressValueError:
        raise steps.Infra('unregister Route LAN fixture needs the recorded IPv4 Router address') from None
    node = steps.nodes_of(run, 'unregister_route_lan_facts', args['on'])[0]
    text, rows = steps.ufw_rows(run, node)
    if 'Status: active' not in text.splitlines():
        raise steps.Infra(f'UFW on {node} was inactive or unreadable')
    owned = [row for row in rows if row['action'] == 'ALLOW' and row['from'] == source
             and ((row['to'] == '443/tcp' and not row['comment'])
                  or (re.fullmatch(r'orbit:route-[1-9][0-9]*-lan', row['comment'])
                      and re.fullmatch(r'[0-9.]+ 443/tcp', row['to'])))]
    run.evidence_text(f'unregister-route-lan-{node}.json', json.dumps({'source': source, 'rules': owned}))
    return [] if bool(owned) is args['present'] else [f'unregister Route LAN rule presence on {node}: observed {len(owned)}']


@registry.step('unregister_route_ingress_rules', ('setup', 'expect'), {'on', 'present'}, set(), lock='read', names_node=True)
def unregister_route_ingress_rules(run, args):
    node = steps.nodes_of(run, 'unregister_route_ingress_rules', args['on'])[0]
    text, rows = steps.ufw_rows(run, node)
    if 'Status: active' not in text.splitlines():
        raise steps.Infra(f'UFW on {node} was inactive or unreadable')
    ports = {'orbit:ingress-http': '80/tcp', 'orbit:ingress-https': '443/tcp'}
    owned = [row for row in rows if row['comment'] in ports]
    run.evidence_text(f'unregister-route-ingress-rules-{node}.json', json.dumps(owned))
    if not args['present']:
        return [f'Ingress UFW rules remain on {node}'] if owned else []
    observed = {row['comment'] for row in owned if row['action'] == 'ALLOW'
                and row['to'].removesuffix(' (v6)') == ports[row['comment']]}
    return [] if observed == set(ports) else [f'Ingress UFW rules are incomplete on {node}']


@registry.step('unregister_route_update_open', ('setup',), {'operation'}, set(), lock='read')
def unregister_route_update_open(run, args):
    """Confirm the real competing update is open before the case starts unregister."""
    operation = fixture_id(args['operation'])
    answer = run.fleet.api({'method': 'GET', 'path': f'/api/v1/operations/{operation}',
                            'headers': {}, 'body': None, 'follow': None, 'seconds': 30})
    row = (answer.get('body') or {}).get('data') or {}
    if answer.get('status') == 200 and row.get('kind') == 'route.update' and row.get('status') in ('queued', 'waiting', 'running'):
        return []
    return [f'unregister Route update was not open: HTTP {answer.get("status")} state {row.get("status")}']


@registry.step('unregister_routed', ('act',), {'instance', 'key', 'save'}, {'status'}, lock='global',
               binds=lambda args: (args['save'],))
def unregister_routed(run, args):
    """Hold the Caddy write until Reverb has acknowledged the Operation subscription."""
    from clone_lifecycle import wait_for
    from route_lifecycle import RouteLane

    instance = fixture_id(args['instance'])
    path = guest(run, 'checkout', instance=instance)['checkout']
    run.unregister_hashes[path] = hashes(run, path)
    key = args['key']
    wanted = args.get('status', 'succeeded')
    lane = RouteLane(run, fleet)
    lane.hold_publication()
    try:
        answer, _ = steps.reply_call(run, 'unregister routed checkout', {}, {
            'method': 'POST', 'path': f'/api/v1/instances/{instance}/unregister',
            'headers': {'Idempotency-Key': key}, 'body': None,
        })
        failed = steps.check_reply(run, 'unregister', {'expect': {'status': 202, 'json': [
            {'path': 'data.kind', 'equals': 'instance.unregister'},
            {'path': 'data.target_id', 'equals': instance},
        ]}}, answer, answer.get('body'))
        if failed:
            return failed
        operation = fixture_id(answer['body']['data']['id'])
        run.names[args['save']] = operation
        if not answer.get('request_id'):
            return ['The admitted unregister did not carry X-Orbit-Request-Id']
        capture = getattr(run, 'event_capture', None)
        if capture:
            marker = f'{capture}.operation-{operation}.ready'
            wait_for(lambda: run.fleet.sh('gateway', shlex.join(['test', '-f', marker])).returncode == 0,
                     'The unregister Operation subscription did not acknowledge', 15, interval=0.25)
    finally:
        lane.release_publication()

    return steps.mcp(run, {
        'tool': 'instance-unregister', 'arguments': {'instance': instance, 'Idempotency-Key': key},
        'is_error': False,
        'expect': {'json': [{'path': 'operation.id', 'equals': operation},
                            {'path': 'poll.tool', 'equals': 'operation-show'}],
                   'operation': [{'path': 'status', 'equals': wanted},
                                 {'path': 'result.removed', 'equals': wanted == 'succeeded'}]},
    })


@registry.step('unregister_route_artifacts', ('setup', 'expect'), {'on', 'domain', 'scope', 'present'}, {'dns', 'pool'},
               lock='read', names_node=True)
def unregister_route_artifacts(run, args):
    """Read the exact private leaf, DNS owner and PHP socket of the fixture Route.

    With dns: observe, record DNS without assuming the parallel publisher reached it.
    """
    domain, scope = args['domain'], args['scope']
    if not re.fullmatch(r'u2-[a-z0-9-]+[.][a-z0-9.-]+', domain) or not re.fullmatch(
            r'(?:app-instance-[0-9]+|route-[0-9]+(?:-router|-ingress)?)', scope):
        raise steps.Infra('unregister_route_artifacts requires fixture Route identities')
    node = steps.nodes_of(run, 'unregister_route_artifacts', args['on'])[0]
    facts = {'leaf': host(run, node, 'test -e "/etc/caddy/orbit-certificates/$1/current" && echo yes || echo no', scope) == 'yes'}
    dns = args.get('dns', False)
    if dns:
        facts['dns'] = host(run, 'gateway', '''
            if grep -Fq -- "host-record=$1," /etc/dnsmasq.d/orbit-records.conf ||
                jq -e --arg key "$1" '.records | has($key)' /var/lib/orbit/private-dns/catalog.json >/dev/null; then
                echo yes
            else
                echo no
            fi
        ''', domain) == 'yes'
    if args.get('pool', False):
        facts['pool'] = host(run, node, 'test -S "/run/php/orbit-$1.sock" && echo yes || echo no', scope) == 'yes'
    run.calls += 1
    run.evidence_text(f'unregister-artifacts-{node}-{domain}-{run.calls}.json', json.dumps(facts))
    if dns == 'observe':
        del facts['dns']
    return [f'{domain} {name} has presence {value}, wanted {args["present"]}'
            for name, value in facts.items() if value is not args['present']]

"""Historical Analytics inputs and guarded observations for instance:analytics:disable."""
import json
import re
import secrets
import shlex
from contextlib import ExitStack
from pathlib import Path

import registry
from clone_lifecycle import wait_for
from route_lifecycle import RouteLane
from steps import (
    Infra,
    analytics_processes,
    api_from,
    check_json,
    fleet_module,
    newest_operation,
)

CADDY = '/etc/caddy/Caddyfile'
RECORDS = '/etc/dnsmasq.d/orbit-records.conf'
CATALOG = '/var/lib/orbit/private-dns/catalog.json'
ENGINE = 'orbit-gateway-engine.service'
CONTAINER = re.compile(r'^orbit-process-[1-9][0-9]*-plausible$')
HOST = re.compile(r'^[a-z0-9-]+(?:\.[a-z0-9-]+)+$')


def lane(run):
    if any(run.fleet.nodes[node]['instance'] != f'nested-{node}' for node in ('gateway', 'app-dev', 'app-prod')):
        raise Infra('Analytics case inputs require the disposable nested fleet')
    # The batch already installed the delivery and enrolled the fleet. Only reuse the guest and signed-order helpers.
    return RouteLane(run, fleet_module)


def call(run, method, path, body=None, key=None, follow=None, seconds=150):
    headers = {'Idempotency-Key': key} if key else {}
    return run.fleet.api({'method': method, 'path': '/api/v1/' + path, 'body': body, 'headers': headers,
                          'follow': follow, 'seconds': seconds}, timeout=seconds + 40)



def mcp_replay(run, target, key, operation, status):
    payload = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
               'params': {'name': 'instance-analytics-disable',
                          'arguments': {'instance': target, 'Idempotency-Key': key}}}
    answer = run.fleet.api({'method': 'POST', 'path': '/mcp', 'body': payload, 'headers': {},
                           'follow': 'operation.id', 'seconds': 70})
    tool = answer.get('tool') or {}
    followed = answer.get('operation') or {}
    run.evidence_text('analytics-mcp-replay.json', json.dumps({'tool': tool, 'status': followed.get('status')}, indent=2))
    if (answer.get('status') != 200 or tool.get('operation', {}).get('id') != operation
            or tool.get('poll', {}).get('tool') != 'operation-show' or followed.get('status') != status):
        return ['The MCP replay did not return the same Operation and its terminal poll result']
    return []

def instance(run, helper):
    rows = helper.db("SELECT id FROM instances WHERE node_id=" + str(helper.node_id) + " AND status in ('active','source_resolved') ORDER BY id")
    if len(rows) != 1:
        raise Infra('analytics disable needs the base snapshot’s one app-dev Instance')
    run.names['analytics_instance'] = int(rows[0]['id'])
    return run.names['analytics_instance']


def require_operation(answer, label):
    operation = answer.get('operation') or {}
    if answer.get('status') != 202 or operation.get('status') != 'succeeded':
        error = operation.get('error_code') or (answer.get('body') or {}).get('error', {}).get('code')
        raise Infra(f'{label}: HTTP {answer.get("status")} Operation {operation.get("status")} '
                    f'{operation.get("failed_step")} {error}')
    return operation


def provider(run, helper, site):
    """Provider-side account and site fixture. Only the public credential API writes Orbit's credentials."""
    if not HOST.fullmatch(site):
        raise Infra('analytics provider site is not a DNS name')
    process = int(run.names['plausible'])
    container = f'orbit-process-{process}-plausible'
    if not CONTAINER.fullmatch(container):
        raise Infra('analytics provider fixture has no Plausible container')
    run.names['analytics_provider_container'] = container
    run.names['analytics_provider_site'] = site
    if getattr(run.fleet, 'analytics_proof_site', None) == site and provider_facts(run, helper)['site']:
        return
    email = f'proof-{secrets.token_hex(5)}@example.test'
    password, key = secrets.token_hex(20), secrets.token_hex(24)
    rows = helper.db(f"""SELECT json_extract(runtime_config, '$.environment') AS environment
        FROM processes WHERE id={process} AND name='plausible' AND runtime='docker' AND owner_id={helper.node_id}""")
    if len(rows) != 1 or not rows[0]['environment']:
        raise Infra('the Plausible Process has no stored environment')
    # PATCH replaces the environment map. Preserve the role's storage and runtime values.
    environment = json.loads(rows[0]['environment'])
    environment.update(FIXTURE_EMAIL=email, FIXTURE_PASSWORD=password, FIXTURE_STATS_KEY=key)
    require_operation(call(run, 'PATCH', f'processes/{process}', {'environment': environment},
                           follow='data.id', seconds=330), 'Plausible fixture Process update')
    health = shlex.join(['curl', '--noproxy', '*', '--max-time', '5', '-fsS', '-o', '/dev/null',
                         run.names['analytics_health']])
    wait_for(lambda: run.fleet.sh('app-dev', health, timeout=8).returncode == 0,
             'the updated Plausible Process did not become healthy', 90, interval=2)
    has_fixture_env = 'IO.puts(Enum.all?(~w(FIXTURE_EMAIL FIXTURE_PASSWORD FIXTURE_STATS_KEY), &System.get_env/1))'
    if helper.guest('app-dev', 'docker', 'exec', container, '/app/bin/plausible', 'rpc', has_fixture_env) != 'true':
        raise Infra('the running Plausible VM did not receive the fixture environment')
    source = (Path(fleet_module.CHECKOUT) / 'apps/gateway-rust/swamp/analytics/enable/fixture/provider.exs').read_text()
    source = source.replace('shop.fixture.test', site)
    result = helper.guest('app-dev', 'docker', 'exec', '-i', container, 'sh', '-ec',
                          'exec /app/bin/plausible rpc "$(cat)"', stdin=source, timeout=55)
    if result != 'provider seeded':
        raise Infra('Plausible could not seed the historical provider account')
    answer = call(run, 'PUT', 'analytics/credentials', {
        'management_email': email, 'management_password': password, 'api_key': key,
    })
    # The proof evidence keeps only the outcome of the credential write.
    run.evidence_text('analytics-credentials.json', json.dumps({'status': answer.get('status')}))
    if answer.get('status') not in (200, 204):
        raise Infra('the product credential write was refused')
    run.fleet.analytics_proof_site = site


@registry.step('analytics_disable_input', ('setup',), {'kind'}, {'save'}, lock='global')
def analytics_disable_input(run, args):
    helper = lane(run)
    target = instance(run, helper)
    kind = args['kind']
    if name := (args.get('save') or {}).get('instance'):
        run.names[name] = target
    if kind == 'empty':
        return []
    if kind == 'binding':
        helper.db(f"""INSERT INTO settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
            VALUES ('gateway',0,'analytics.site.{target}', '{{"domain":"historical.proof.test","timezone":"UTC","goals":[]}}',0,datetime('now'),datetime('now'))""")
        return []
    if kind not in ('private', 'failed_enable', 'transition', 'public', 'foreign', 'canonical_dns'):
        raise Infra('unknown Analytics case input')

    cluster = public_cluster(run, helper) if kind == 'public' else None
    primary = helper.db(f"""SELECT r.domain FROM routes r JOIN route_targets t ON t.route_id=r.id
        WHERE t.instance_id={target} AND r.kind='app' AND r.status='active' AND r.sites_published=1 ORDER BY t.position,r.id LIMIT 1""")
    if not primary:
        require_operation(call(run, 'POST', 'routes', {'instance_id': target, 'domain': 'owner.analytics.proof.test'},
                               follow='data.id'), 'owner Route setup')
        primary = [{'domain': 'owner.analytics.proof.test'}]
    site = primary[0]['domain']
    if name := (args.get('save') or {}).get('site'):
        run.names[name] = site
    provider(run, helper, site)
    host = f'track-{secrets.token_hex(4)}.proof.test'
    enabled = require_operation(call(run, 'POST', f'instances/{target}/analytics',
                                     {'hosts': [host], 'timezone': 'UTC'}, follow='data.id', seconds=330),
                                'legacy enable product setup')
    rows = helper.db(f"""SELECT r.id FROM routes r JOIN route_analytics_trackings t ON t.route_id=r.id
        WHERE t.instance_id={target} AND r.domain='{host}'""")
    if len(rows) != 1:
        raise Infra('legacy enable created no uniquely owned tracking Route')
    route = int(rows[0]['id'])
    run.names.update(analytics_host=host, analytics_route=route, analytics_scope=f'route-{route}-router',
                     analytics_site=site, analytics_enable_operation=int(enabled['id']))
    if kind == 'failed_enable':
        # Labelled historical input: the real legacy write completed, but its following probe failed.
        helper.db(f"""BEGIN IMMEDIATE;
            UPDATE routes SET sites_published=0,status='pending' WHERE id={route};
            UPDATE operations SET status='failed',failed_step='Probe the tracking host-0',error_code='route.probe_failed'
                WHERE id={int(enabled['id'])};
            COMMIT""")
    elif kind == 'transition':
        # Labelled historical placement: the previous Node is confirmed by the operation even when its old site is absent.
        helper.db(f"UPDATE routes SET transition_node_id={int(run.fleet.nodes['app-prod']['node_id'])} WHERE id={route}")
    elif kind == 'public':
        public_placement(run, helper, cluster, route)
    elif kind == 'canonical_dns':
        servers = (call(run, 'GET', 'database-servers').get('body') or {}).get('data') or []
        postgres = next((server.get('process_id') for server in servers if server.get('slug') == 'proof-pgsql'), None)
        clickhouse = analytics_processes(run, 'app-dev').get('plausible-clickhouse', {}).get('id')
        if type(postgres) is not int or type(clickhouse) is not int:
            raise Infra('the product Analytics fixture did not report both storage Process IDs')
        require_operation(call(run, 'POST', f'nodes/{helper.node_id}/roles',
                               {'role': 'analytics', 'converge_existing': True,
                                'postgres_process_id': postgres, 'clickhouse_process_id': clickhouse},
                               follow='data.id', seconds=900), 'Analytics role DNS publication')
    elif kind == 'foreign':
        helper.guest('app-dev', 'sh', '-ec', 'printf "\\n# foreign proof revision\\n" >> "$1"', 'sh', CADDY)
    return []



def public_cluster(run, helper):
    """Activate the product Cluster before creating a private tracking Route."""
    ingress = int(run.fleet.nodes['app-prod']['node_id'])
    answer = call(run, 'POST', 'clusters', {'name': 'analytics-proof', 'tld': 'analytics-proof'})
    if answer.get('status') not in (200, 201):
        raise Infra('could not create the historical placement Cluster')
    cluster = int(answer['body']['data']['id'])
    for member in [helper.node_id, ingress]:
        if call(run, 'PUT', f'clusters/{cluster}/nodes/{member}').get('status') != 200:
            raise Infra('could not attach a publication participant to the Cluster')
    require_operation(call(run, 'PUT', f'clusters/{cluster}/router/{helper.node_id}', follow='data.id', seconds=330), 'Router assignment')
    require_operation(call(run, 'POST', f'nodes/{ingress}/roles', {'role': 'ingress'}, follow='data.id', seconds=330), 'Ingress assignment')
    # A bounded activation timeout can leave a Route checkpoint that the same request resumes.
    attempts = []
    for _ in range(2):
        answer = call(run, 'POST', f'clusters/{cluster}/activate')
        body = answer.get('body') or {}
        status = answer['status']
        code = (body.get('error') or {}).get('code')
        active = body.get('data') or {}
        attempts.append({'status': status, 'error_code': code, 'request_id': answer.get('request_id'),
                         'state': active.get('state')})
        if (status, code) != (504, 'cluster.activation_timeout'):
            break
    run.evidence_text('analytics-cluster-activation.json', json.dumps(attempts, indent=2))
    if status != 200 or active.get('id') != cluster or active.get('state') != 'active':
        raise Infra(f'Cluster activation: HTTP {status} {code}, state {active.get("state")}')
    return cluster


def public_placement(run, helper, cluster, route):
    """Recreate the historical public Route placement and publish it through converge."""
    ingress = int(run.fleet.nodes['app-prod']['node_id'])
    helper.db(f"""UPDATE routes SET node_id=NULL,cluster_id={cluster},publication='public',
        replacement_step='public-activated' WHERE id={route}""")
    for node in [helper.node_id, ingress, int(run.fleet.nodes['gateway']['node_id'])]:
        require_operation(call(run, 'POST', f'nodes/{node}/converge', {}, follow='data.id', seconds=420),
                          'converge the historical public placement')

def publications(run, helper):
    host = run.names['analytics_host']
    route = int(run.names['analytics_route'])
    scope = run.names['analytics_scope']
    private_nodes = ['app-dev', 'app-prod']
    caddy = {}
    for node in private_nodes:
        facts = helper.guest(node, 'python3', '-c', '''
import hashlib,json,pathlib,subprocess,sys
host,scope,file=sys.argv[1:]
path=pathlib.Path(file)
body=path.read_text() if path.exists() else ''
reply=subprocess.run(['curl','--noproxy','*','--max-time','3','-fsS','http://127.0.0.1:2019/config/'],
                     capture_output=True,text=True)
home=pathlib.Path('/home/orbit/.orbit/certificates')/scope
leaf=pathlib.Path('/etc/caddy/orbit-certificates')/scope
print(json.dumps({'body': host in body, 'scope': scope in body, 'loaded': f'"{host}"' in reply.stdout,
                  'sha256': hashlib.sha256(body.encode()).hexdigest(),
                  'leaf': leaf.exists() or leaf.is_symlink(), 'copy': home.exists() or home.is_symlink()}))
''', host, scope, CADDY)
        caddy[node] = json.loads(facts)
    target = int(run.names['analytics_instance'])
    rows = helper.db(f"""SELECT EXISTS (SELECT id FROM routes WHERE id={route}) AS route,
        EXISTS (SELECT route_id FROM route_analytics_trackings WHERE route_id={route} AND instance_id={target}) AS link,
        EXISTS (SELECT id FROM settings WHERE scope_type='gateway' AND scope_id=0 AND key='analytics.site.{target}') AS binding""")
    return {'caddy': caddy, 'dns': dns_publication(helper, host), 'stored': rows[0]}


def dns_publication(helper, host):
    observed = helper.guest('gateway', 'python3', '-c', '''
import json,pathlib,subprocess,sys
host,records,catalog=sys.argv[1:]
lines=pathlib.Path(records).read_text().splitlines()
catalog_text=pathlib.Path(catalog).read_text()
data=json.loads(catalog_text)
def has_empty_map(value):
    return isinstance(value, dict) and (not value or any(has_empty_map(item) for item in value.values()))
canonical=json.dumps(data,ensure_ascii=False,sort_keys=True,separators=(',',':'))+chr(10)
query=subprocess.run(['dig','@10.45.0.1','+short','+time=1','+tries=1',host,'A'],capture_output=True,text=True)
print(json.dumps({'explicit': any(line.startswith(f"host-record={host},") for line in lines),
                  'record': host in data.get('records',{}),
                  'override': any(host in bucket for bucket in (data.get('overrides') or {}).values()),
                  'canonical_empty_map': catalog_text == canonical and has_empty_map(data),
                  'answers': query.stdout.split()}))
''', host, RECORDS, CATALOG)
    return json.loads(observed)


def sibling_publication(helper, sibling):
    host = sibling['host']
    if not HOST.fullmatch(host):
        raise Infra('invalid sibling hostname')
    loaded = {}
    for node in sibling['nodes']:
        admin = helper.guest(node, 'curl', '--noproxy', '*', '-fsS', '--max-time', '5', 'http://127.0.0.1:2019/config/')
        loaded[node] = f'"{host}"' in admin
    result = {'loaded': loaded}
    if sibling.get('dns'):
        result['dns'] = dns_publication(helper, host)
    return result


@registry.step('analytics_disable_facts', ('setup', 'expect'), set(), {'expect', 'sibling'}, lock='read')
def analytics_disable_facts(run, args):
    helper = lane(run)
    if 'analytics_route' in run.names:
        facts = publications(run, helper)
        facts['provider'] = provider_facts(run, helper)
        if sibling := args.get('sibling'):
            facts['sibling'] = sibling_publication(helper, sibling)
    else:
        target = int(run.names['analytics_instance'])
        facts = helper.db(f"SELECT count(*) AS binding FROM settings WHERE scope_type='gateway' AND scope_id=0 AND key='analytics.site.{target}'")[0]
    run.evidence_text('analytics-disable-facts.json', json.dumps(facts, indent=2))
    return check_json(facts, args.get('expect') or [])


def provider_facts(run, helper):
    site = run.names['analytics_provider_site']
    command = ('alias Plausible.Repo; '
               f'IO.puts(Repo.query!("SELECT count(*) FROM sites WHERE domain = $1", ["{site}"]).rows |> List.flatten() |> hd())')
    return {'site': helper.guest('app-dev', 'docker', 'exec', run.names['analytics_provider_container'],
                                  '/app/bin/plausible', 'rpc', command) == '1'}



@registry.step('analytics_disable_access', ('act',), {'key'}, set(), lock='global')
def analytics_disable_access(run, args):
    helper = lane(run)
    target = int(run.names['analytics_instance'])
    peer = int(run.fleet.nodes['app-prod']['node_id'])
    access_path = f'nodes/{helper.node_id}/access/{peer}'
    # Use the same App Prod profile and pinned CA as firewall:list.
    run.fleet.prepare_node_cli('app-prod')
    if call(run, 'PUT', access_path).get('status') != 200:
        raise Infra('the product grant to the Instance’s Node failed')
    key = args['key']

    def peer_request():
        return api_from(run, 'app-prod', {
            'ca': fleet_module.NESTED_CA,
            'method': 'DELETE', 'path': f'/api/v1/instances/{target}/analytics',
            'headers': {'Idempotency-Key': key},
        })

    try:
        accepted = peer_request()
        if accepted['status'] != 202 or accepted['body']['data']['status'] != 'succeeded' or not accepted['request_id']:
            return ['The scoped Node could not detach its granted Instance']
    finally:
        if call(run, 'DELETE', access_path).get('status') != 200:
            raise Infra('the product revoke of the Instance’s Node failed')
    operation = int(accepted['body']['data']['id'])
    before = newest_operation(run)
    refused = peer_request()
    run.evidence_text('analytics-disable-access.json', json.dumps({'operation': operation, 'refusal': refused}, indent=2))
    if (refused['status'] != 403 or refused['body']['error']['code'] != 'node_access.required'
            or not refused['request_id'] or newest_operation(run) != before):
        return ['A peer without the owning Node grant could replay, or the refusal changed Operations']
    return []


def receipt_fault(helper, mode, operation):
    command = shlex.join(['runuser', '-u', 'orbit', '--', 'php',
                          helper.node_checkout + '/tools/swamp-proof-guest/analytics-disable-fault.php',
                          mode, str(helper.node_id), str(operation)])
    result = helper.run.fleet.sh('gateway', command)
    try:
        answer = json.loads(result.stdout)
    except ValueError:
        raise Infra(f'Analytics receipt fault {mode}: exit {result.returncode}, no JSON') from None
    if result.returncode or not answer.get('ok'):
        raise Infra(f'Analytics receipt fault {mode}: exit {result.returncode}, {answer.get("error")}')
    return answer['data']


@registry.step('analytics_disable_receipt', ('act',), {'fault', 'key'}, {'save'}, lock='global')
def analytics_disable_receipt(run, args):
    helper = lane(run)
    target = int(run.names['analytics_instance'])
    path = f'instances/{target}/analytics'
    step = f'caddy-{helper.node_id}-apply'
    key = args['key']
    with ExitStack() as cleanup:
        helper.hold_publication()
        cleanup.callback(helper.release_publication)
        answer = call(run, 'DELETE', path, key=key)
        if answer.get('status') != 202:
            raise Infra(f'withdrawal admission answered {answer.get("status")} {(answer.get("body") or {}).get("error")}')
        operation = int(answer['body']['data']['id'])
        run.names['analytics_disable'] = operation
        run.names['analytics_request'] = answer['request_id']
        for field, name in (args.get('save') or {}).items():
            run.names[name] = {'operation': operation, 'request': answer['request_id']}[field]
        def caddy_dispatched():
            for row in helper.steps(operation):
                if row['status'] == 'failed':
                    raise Infra(f'Analytics step {row["name"]} failed before dispatch: {row["error_code"]}')
                if row['name'] == step and row['first_sent_ms'] is not None:
                    return True
            return False

        wait_for(caddy_dispatched, 'Analytics withdrawal did not reach the locked Caddyfile', 70, interval=0.25)
        capture = getattr(run, 'event_capture', None)
        if capture:
            marker = f'{capture}.operation-{operation}.ready'
            wait_for(lambda: run.fleet.sh('gateway', shlex.join(['test', '-f', marker])).returncode == 0,
                     'The Operation-specific Reverb subscription did not hold', 15, interval=0.25)
        if args['fault'] == 'busy':
            before = newest_operation(run)
            refusal = call(run, 'DELETE', path)
            replay = call(run, 'DELETE', path, key=key)
            if (refusal['status'] != 409 or refusal['body']['error']['code'] != 'operation.target_busy'
                    or not refusal['request_id'] or replay['status'] != 202 or replay['body']['data']['id'] != operation
                    or newest_operation(run) != before):
                return ['Busy or keyed replay created another withdrawal or returned the wrong response']
        else:
            cleanup.callback(helper.systemctl, 'gateway', 'kill', '--kill-whom=main', '--signal=CONT', ENGINE)
            cleanup.callback(receipt_fault, helper, 'resume', operation)
            receipt_fault(helper, 'pause', operation)
            helper.systemctl('gateway', 'kill', '--kill-whom=main', '--signal=STOP', ENGINE)
            helper.release_publication()
            dropped = wait_for(lambda: receipt_fault(helper, 'drop', operation),
                               'Analytics withdrawal did not produce an after-apply receipt', 60)
            if dropped.get('kept'):
                return ['The Caddy apply failed before its receipt could be dropped']
            facts = publications(run, helper)
            state = helper.db(f"SELECT status,lock_key FROM operations WHERE id={operation}")[0]
            waiting = not facts['caddy']['app-dev']['loaded'] and facts['caddy']['app-dev']['leaf'] and facts['stored']['route'] == 1
            if not waiting or state['status'] != 'running' or not state['lock_key'] or not helper.held(operation)['route_publication_holds']:
                return ['The receipt loss did not retain the Route, leaf and publication hold after applying Caddy']
            run.evidence_text('analytics-withdraw-receipt.json', json.dumps({'dropped': dropped, 'while_fenced': facts}, indent=2))
            if args['fault'] == 'drift':
                helper.db(f"UPDATE routes SET transition_node_id={int(run.fleet.nodes['app-prod']['node_id'])} WHERE id={int(run.names['analytics_route'])}")
    expected = 'failed' if args['fault'] == 'drift' else 'succeeded'
    terminal = helper.terminal(operation, expect=expected, seconds=180)
    if expected == 'failed' and terminal.get('error_code') != 'analytics.tracking_changed':
        return ['A changed placement did not settle with analytics.tracking_changed']
    settled = next(row for row in helper.steps(operation) if row['name'] == step)
    if args['fault'] != 'busy' and settled['sends'] < 2:
        return ['The lost Caddy receipt did not cause a retry']
    return mcp_replay(run, target, key, operation, expected)

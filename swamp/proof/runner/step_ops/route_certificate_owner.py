"""Account certificate ownership of a Route published on the Rust executor."""

import json
from pathlib import PurePosixPath
import shlex

import registry
from steps import Infra

NODE = 'app-dev'
HOME = PurePosixPath('/home/orbit')
CERTIFICATES = HOME / '.orbit/certificates'
AGENT = '/usr/local/bin/orbit-agent'


def guest(run, node, *argv, stdin=None):
    done = run.fleet.sh(node, shlex.join(map(str, argv)), stdin_text=stdin)
    if done.returncode:
        raise Infra(f'{node}: {argv[0]} failed with status {done.returncode}')
    return done.stdout.strip()


def metadata(run, *paths):
    return guest(run, NODE, 'stat', '-Lc', '%U:%G %a', *paths).splitlines()


@registry.step('route_certificate_owner_fixture', ('setup',), set(), set(), lock='global')
def route_certificate_owner_fixture(run, _args):
    node_id = int(run.fleet.nodes[NODE]['node_id'])
    sql = f"""SELECT id FROM instances WHERE id IN (SELECT t.instance_id FROM route_targets t
        JOIN routes r ON r.id=t.route_id WHERE r.node_id={node_id} AND r.status='active'
        AND r.publication='private' AND r.kind='app') ORDER BY id LIMIT 1"""
    instance = guest(run, 'gateway', 'sqlite3', '-readonly', '/home/orbit/.orbit/gateway.sqlite', sql)
    if not instance.isdecimal() or guest(run, NODE, 'id', '-gn', 'orbit') != 'orbit':
        raise Infra('the product fixture has no managed app-dev Route')
    # Labelled historical layout. Only the two pre-existing parent directories change ownership.
    guest(run, NODE, 'chown', 'root:root', CERTIFICATES.parent, CERTIFICATES)
    before = metadata(run, CERTIFICATES.parent, CERTIFICATES)
    if any(not entry.startswith('root:root ') for entry in before):
        raise Infra('the legacy root ownership was not reproduced')
    run.names['route_certificate_owner_instance'] = int(instance)
    run.evidence_text('route-certificate-owner-before.json', json.dumps(before))
    return []


@registry.step('route_certificate_owner_publish', ('act',), {'name'}, set(), lock='global')
def route_certificate_owner_publish(run, args):
    name = args['name']
    domain = f'{name}.nested-dev'
    answer = run.fleet.api({'method': 'POST', 'path': '/api/v1/routes', 'headers': {'Idempotency-Key': name},
                           'body': {'instance_id': run.names['route_certificate_owner_instance'], 'domain': domain, 'web_root': 'public'},
                           'follow': 'data.id', 'seconds': 160}, timeout=180)
    operation = answer.get('operation') or {}
    if answer['status'] != 202 or operation.get('status') != 'succeeded':
        return [f'{domain} publication failed: HTTP {answer["status"]}, {operation.get("status")} {operation.get("error_code")}']
    operation_id = int(operation['id'])
    owner = guest(run, 'gateway', 'sqlite3', '-readonly', '/home/orbit/.orbit/gateway.sqlite',
                  f"SELECT json_extract(state,'$.engine.owner') FROM operations WHERE id={operation_id}")
    if owner != 'rust':
        return [f'{domain} published under {owner or "an unknown engine"}']
    scope = guest(run, 'gateway', 'sqlite3', '-readonly', '/home/orbit/.orbit/gateway.sqlite',
                  f"SELECT id FROM routes WHERE domain='{domain}' AND status='active'")
    if not scope.isdecimal():
        return [f'{domain} has no active Route']
    directory = CERTIFICATES / f'route-{scope}'
    found = metadata(run, CERTIFICATES.parent, CERTIFICATES, directory, directory / 'versions', directory / 'current',
                     directory / 'current/key.pem', directory / 'current/cert.pem')
    run.evidence_text(f'{name}.json', json.dumps({'operation': operation_id, 'engine': owner, 'metadata': found}))
    expected = ['orbit:orbit 755'] * 3 + ['orbit:orbit 700'] * 2 + ['orbit:orbit 600'] * 2
    return [] if found == expected else [f'{domain} account certificate metadata {found}, expected {expected}']


@registry.step('route_certificate_owner_agent_request', ('expect',), set(), set(), lock='global')
def route_certificate_owner_agent_request(run, _args):
    agent_hash = guest(run, NODE, 'sha256sum', AGENT).split()[0]
    root_hash = guest(run, NODE, 'sha256sum', '/usr/local/share/ca-certificates/orbit-managed-root-ca.crt').split()[0]
    scope = 'proof-cert-owner-fresh'
    version = '0123456789abcdef'
    payload = {'agent_sha256': agent_hash, 'deadline_ms': 15000, 'input': {
        'user': 'orbit', 'home': str(HOME), 'scope': scope, 'version': version,
        'root_hash': root_hash, 'domain': 'cert-owner-agent.nested-dev',
    }}
    result = json.loads(guest(run, NODE, AGENT, 'command', 'certificate.request-leaf', stdin=json.dumps(payload) + '\n'))
    state = (result.get('data') or {}).get('state')
    problem = (result.get('error') or {}).get('code')
    run.evidence_text('route-certificate-owner-agent.json', json.dumps({'state': state, 'error': problem}))
    if not result.get('ok') or state != 'request':
        return [f'the Agent did not produce a fresh leaf request: {problem or state}']
    key = CERTIFICATES / scope / 'versions' / f'{version}.candidate' / 'key.pem'
    return [] if metadata(run, key) == ['orbit:orbit 600'] else ['the fresh key is not private to orbit']

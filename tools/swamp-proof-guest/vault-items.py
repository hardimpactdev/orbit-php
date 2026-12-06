"""Test support only. Runs inside the nested Gateway as root, never installed in a release (swamp/proof/runner/steps.py `vault_items`,
`vault_plant`).

It reads and changes the Vault fixture's collection with the pinned Bitwarden CLI the Gateway already has, in its own private
workspace, logged in as the fixture account, which the proof job passes on stdin. It is the person on the other side of Orbit: it
plants case inputs (someone's own item, a copy in another collection, a manual edit, a trashed item, a second collection) and reads
what Vaultwarden holds after a sync. It prints one JSON line of facts: sources, item IDs, revisions, collections and whether a
password is the one the case expects. It never prints a field value or a credential.

stdin: {"account": {url, client_id, client_secret, master_password, organization, collection}, "read": {"passwords": [{source, password}]}}
   or: {"account": ..., "plant": {"collection": name}}
       {"account": ..., "plant": {"item": {"source", "password", "installation": "this"|"other"|null, "collections": [...], "trash"}}}
       {"account": ..., "plant": {"share": {"source", "collections": [...]}}}
       {"account": ..., "plant": {"edit": {"source", "password"}}}
       {"account": ..., "plant": {"trash": {"source"}}}
Collections are named "orbit" (the fixture collection) or by their own name.
"""
import base64
import json
import os
import sqlite3
import subprocess
import sys
import tempfile

CLI = '/usr/local/libexec/orbit-bw'
CA = '/home/orbit/.orbit/ca/root.pem'
GATEWAY_ENV = '/home/orbit/orbit/apps/gateway/.env'


class Fail(Exception):
    pass


def installation():
    """This Gateway's Vault installation ID, from its own store (vault.installation_id)."""
    database = next((line.split('=', 1)[1].strip() for line in open(GATEWAY_ENV) if line.startswith('DB_DATABASE=')), None)
    if not database:
        raise Fail('the nested Gateway names no database')
    row = sqlite3.connect(f'file:{database}?mode=ro', uri=True).execute(
        "SELECT value FROM settings WHERE scope_type='gateway' AND scope_id=0 AND key='vault.installation_id'").fetchone()
    if not row:
        raise Fail('the nested Gateway has no Vault installation ID yet')
    return row[0]


class Account:
    def __init__(self, account, home):
        self.account, self.home, self.session = account, home, None

    def run(self, *args, env=None, stdin=None):
        environment = {'PATH': '/usr/bin:/bin', 'HOME': self.home, 'BITWARDENCLI_APPDATA_DIR': self.home, 'BW_NOINTERACTION': 'true',
                       'NODE_EXTRA_CA_CERTS': CA, **(env or {})}
        if self.session:
            environment['BW_SESSION'] = self.session
        done = subprocess.run([CLI, *args], env=environment, input=stdin, capture_output=True, text=True, timeout=60)
        if done.returncode:
            raise Fail(f'bw {args[0]} {args[1] if len(args) > 1 else ""} failed'.strip())
        return done.stdout

    def json(self, *args, stdin=None):
        return json.loads(self.run(*args, stdin=stdin))

    def login(self):
        account = self.account
        self.run('config', 'server', account['url'])
        self.run('login', '--apikey', env={'BW_CLIENTID': account['client_id'], 'BW_CLIENTSECRET': account['client_secret']})
        self.session = self.run('unlock', '--passwordenv', 'BW_PASSWORD', '--raw', env={'BW_PASSWORD': account['master_password']}).strip()
        self.organization = next(row['id'] for row in self.json('list', 'organizations') if row['name'] == account['organization'])
        self.collections = {row['name']: row['id'] for row in self.json('list', 'org-collections', '--organizationid', self.organization)}
        self.collections['orbit'] = self.collections[account['collection']]

    def collection_id(self, name):
        if name not in self.collections:
            raise Fail(f'no collection {name}')
        return self.collections[name]

    def items(self):
        self.run('sync')
        live = self.json('list', 'items', '--organizationid', self.organization)
        trash = self.json('list', 'items', '--organizationid', self.organization, '--trash')
        return live, trash

    def by_source(self, source):
        live, _ = self.items()
        found = [item for item in live if field(item, 'orbit.source') == source]
        if len(found) != 1:
            raise Fail(f'{len(found)} live items for {source}')
        return found[0]

    def write(self, *args, value):
        return self.json(*args, stdin=base64.b64encode(json.dumps(value).encode()).decode())


def field(item, name):
    return next((row.get('value') for row in item.get('fields') or [] if row.get('name') == name), None)


def read(account, passwords):
    live, trash = account.items()
    names = {identifier: name for name, identifier in account.collections.items() if name != account.account['collection']}
    here = installation()
    rows = []
    for item, trashed in [(item, False) for item in live] + [(item, True) for item in trash]:
        source = field(item, 'orbit.source')
        expected = passwords.get(source) if source else None
        rows.append({'source': source, 'id': item['id'], 'revision': item.get('revisionDate'), 'trashed': trashed,
                     'collections': sorted(names.get(identifier, identifier) for identifier in item.get('collectionIds') or []),
                     'installation': 'this' if field(item, 'orbit.installation') == here else ('other' if field(item, 'orbit.installation') else None),
                     'password_matches': None if expected is None else field(item, 'password') == expected})
    rows.sort(key=lambda row: (row['source'] or '', row['trashed'], row['id']))
    sources = {}
    for row in rows:
        if not row['source']:
            continue
        entry = sources.setdefault(row['source'], {'live': 0, 'trashed': 0, 'ids': [], 'trashed_ids': [], 'password_matches': True,
                                                   'installations': [], 'collections': []})
        if row['trashed']:
            entry['trashed'] += 1
            entry['trashed_ids'].append(row['id'])
            continue
        entry['live'] += 1
        entry['ids'].append(row['id'])
        entry['password_matches'] = entry['password_matches'] and row['password_matches'] is not False
        entry['installations'] = sorted({*entry['installations'], row['installation'] or 'none'})
        entry['collections'] = sorted({*entry['collections'], *row['collections']})
    return {'items': rows, 'sources': sources, 'trashed': sum(row['trashed'] for row in rows), 'total': len(rows)}


def plant(account, request):
    if 'collection' in request:
        name = request['collection']
        if name not in account.collections:
            template = account.json('get', 'template', 'org-collection')
            account.write('create', 'org-collection', '--organizationid', account.organization,
                          value={**template, 'organizationId': account.organization, 'name': name, 'groups': []})
        return {'collection': name}
    if 'item' in request:
        spec = request['item']
        mark = {'this': installation(), 'other': '22222222-2222-4222-8222-222222222222'}.get(spec.get('installation'))
        fields = [{'name': 'password', 'value': spec.get('password', 'planted'), 'type': 1}]
        if spec.get('source'):
            fields.append({'name': 'orbit.source', 'value': spec['source'], 'type': 0})
        if mark:
            fields.append({'name': 'orbit.installation', 'value': mark, 'type': 0})
        item = account.write('create', 'item', value={
            'type': 2, 'organizationId': account.organization, 'folderId': None, 'name': spec.get('name', 'Planted by the proof'),
            'notes': None, 'secureNote': {'type': 0}, 'favorite': False, 'reprompt': 0, 'fields': fields,
            'collectionIds': [account.collection_id(name) for name in spec.get('collections', ['orbit'])]})
        if spec.get('trash'):
            account.run('delete', 'item', item['id'])
        return {'planted': True}
    if 'share' in request:
        spec = request['share']
        item = account.by_source(spec['source'])
        account.write('edit', 'item-collections', item['id'], '--organizationid', account.organization,
                      value=[account.collection_id(name) for name in spec['collections']])
        return {'shared': True}
    if 'edit' in request:
        spec = request['edit']
        item = account.by_source(spec['source'])
        for row in item['fields']:
            if row['name'] == 'password':
                row['value'] = spec['password']
        account.write('edit', 'item', item['id'], value=item)
        return {'edited': True}
    if 'trash' in request:
        account.run('delete', 'item', account.by_source(request['trash']['source'])['id'])
        return {'trashed': True}
    raise Fail('unknown plant')


def main():
    request = json.load(sys.stdin)
    with tempfile.TemporaryDirectory(prefix='vault-items-') as home:
        os.chmod(home, 0o700)
        account = Account(request['account'], home)
        try:
            account.login()
            expected = {row['source']: row['password'] for row in (request.get('read') or {}).get('passwords') or []}
            facts = plant(account, request['plant']) if 'plant' in request else read(account, expected)
        except (Fail, StopIteration, KeyError, ValueError, subprocess.TimeoutExpired) as error:
            print(json.dumps({'error': f'{type(error).__name__}: {error}'[:300]}))
            return 1
        finally:
            account.session = None
            subprocess.run([CLI, 'logout'], env={'PATH': '/usr/bin:/bin', 'HOME': home, 'BITWARDENCLI_APPDATA_DIR': home},
                           capture_output=True, timeout=30)
    print(json.dumps(facts))
    return 0


if __name__ == '__main__':
    sys.exit(main())

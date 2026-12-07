"""The production clone fixture (swamp/proof/instance/clone.cases.yaml): `instance:clone` from a host checkout on app-dev into a production
Instance on app-prod, through the Gateway's public API, on the signed Rust plan.

The fixture adopts the nested fleet's running bus (CloneLane.adopt), so it runs only in a copy whose converge installed NATS and the engine
(a migration clone). It turns `instance.clone` on in `ORBIT_RUST_RECEIPT_PLANS` and puts the Gateway's .env back at its cleanup.

Case inputs, labelled as such (Recall proof-planted-case-inputs-allowed):
- the candidate is a fixture row (`host-route-instance`) for a checkout the fixture unpacks on app-dev from a fresh clone of a public
  repository: Orbit makes no new host checkout;
- `foreign_account` creates `orbit-app-<project>` on app-prod by hand: an account Orbit did not make (outside data);
- `fault: probe` drops the Gateway's TLS connections to app-prod, so the clone fails after its preview site is written;
- `family` turns one executor family off on app-prod, as a Node with an older delivery would report it.
Every other piece of state comes from the product: the Project, the clone, the destroy and the converge-made executors."""

import json
import subprocess
import tempfile
from pathlib import Path

from clone_lifecycle import (
    APP_SERVICES,
    ENGINE_UNIT,
    EXECUTOR_UNIT,
    CloneLane,
    ProofFailure,
    ProofInfrastructure,
    anonymous_origin,
    require,
    wait_for,
)

PROD = 'app-prod'
PLAN = 'instance.clone'
FAMILY = 'instance'
RUST_UNITS = ('orbit-gateway-rust-worker.service', 'orbit-gateway-rust.service')
CADDYFILE = '/etc/caddy/Caddyfile'
PROBE_TABLE = 'orbit_proof_clone_probe'
# The fixed answer of a preview site until a release serves the clone (docs/reference/instance-cloning.md#preview-route).
UNAVAILABLE = 'Orbit Route unavailable'
# A clone reads its candidate, fetches, writes its files and publishes its preview within the run budget; this bound waits it out.
CLONE_SECONDS = 600
DESTROY_SECONDS = 600


class ProductionCloneLane(CloneLane):
    KINDS = ()

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.prod_id = int(run.fleet.nodes[PROD]['node_id'])
        self.candidates = {}
        self.targets = {}
        self.attempts = {}
        self.foreign = []
        self.foreign_before = None
        self.family_off = None
        self.enabled_before = None
        self.probe_blocked = False
        self.repository = None
        self.branch = None
        self.prod_address = None
        self.web = True
        self.profiled = False

    def setup(self, repository, branch, project_type='laravel-app', root='src'):
        """Adopt the fleet's bus, route `instance.clone` to the signed plan, and make a Project with one host candidate. A laravel-app
        is web-serving, so its clones get a preview Route; a laravel-package is not, so its clones get none."""
        self.install()
        require(self.adopted, 'the production clone proof needs a nested fleet that already runs the bus (a migration clone)')
        self.set_receipt_plan()
        self.prod_address = self.guest(PROD, 'sh', '-c', "ip -4 -o address show dev orbit | awk '{print $4}' | cut -d/ -f1")
        require(self.prod_address.count('.') == 3, f'{PROD}: no orbit address')
        self.repository = anonymous_origin(repository)
        self.branch = branch
        # laravel/prompts declares no laravel/framework and has no artisan, which both types' Composer rules take as a non-Laravel source.
        # The profile is read in the application directory: `src` (a laravel-app's web root) holds no composer.json, so its clones
        # have no profile, as on the Swamp path; the checkout root (`.`) holds it, so its clones take a PHP version.
        self.web = project_type in ('laravel-app', 'symfony-app')
        self.profiled = root == '.'
        code, project, error = self.api('POST', 'projects', {'slug': self.prefix, 'type': project_type, 'repository_url': self.repository,
                                                              'default_branch': branch, 'root': root})
        require(code == 201, f'disposable project admission: HTTP {code} {error}')
        self.project = int(project['id'])
        self.candidate('main')
        self.record('production-clone-setup', {'project': self.project, 'repository': self.repository, 'branch': branch,
                                               'candidate': self.candidates['main'], 'prod_node': self.prod_id})

    def set_receipt_plan(self):
        """The clone's admission on the Rust plan: the `instance` family routed to the Rust Gateway (whose middleware selects the Rust
        admission) and `instance.clone` among the receipt plans. Both lists keep what the fleet had; cleanup puts the .env back."""
        for key, value in (('ORBIT_RUST_FAMILIES', FAMILY), ('ORBIT_RUST_RECEIPT_PLANS', PLAN)):
            self.env_list_add(key, value)
        self.gateway_php('config:clear')
        self.systemctl('gateway', 'restart', ENGINE_UNIT, *RUST_UNITS, *APP_SERVICES)

    def env_list_add(self, key, value):
        env = self.gateway_app + '/.env'
        current = self.guest('gateway', 'sh', '-c', 'sed -n "s/^$2=//p" "$1" | tail -n 1', 'sh', env, key)
        items = [item for item in current.split(',') if item]
        if value in items:
            return
        self.guest('gateway', 'sh', '-eu', '-c', '''
            next=$(mktemp "$1.XXXXXX")
            grep -vE "^$2=" "$1" > "$next" || :
            printf '%s=%s\\n' "$2" "$3" >> "$next"
            cat "$next" > "$1"
            rm -f "$next"
        ''', 'sh', env, key, ','.join([*items, value]))

    def candidate(self, name, branch=None):
        """A host checkout of the Project on app-dev, unpacked from a fresh clone made in the copy, and its fixture row. `branch` names a
        local branch the checkout moves to, at the same commit."""
        require(name.isalpha() and name not in self.candidates, 'one candidate per name')
        label = f'{self.prefix}-{name}'
        path = '/home/orbit/' + label
        with tempfile.TemporaryDirectory(prefix='orbit-proof-candidate-') as directory:
            tree = Path(directory) / 'tree'
            done = subprocess.run(['git', 'clone', '--quiet', '--branch', self.branch, self.repository, str(tree)],
                                  capture_output=True, text=True, timeout=300, check=False)
            if done.returncode:
                raise ProofInfrastructure(f'candidate clone of {self.repository}: exit {done.returncode}')
            archive = Path(directory) / 'tree.tgz'
            subprocess.run(['tar', 'czf', str(archive), '-C', str(tree), '.'], check=True, timeout=120)
            self.push('app-dev', archive, f'/run/{label}.tgz')
        self.guest('app-dev', 'sh', '-c', 'test ! -e "$1"', 'sh', path)
        self.guest('app-dev', 'runuser', '-u', 'orbit', '--', 'sh', '-eu', '-c', 'mkdir "$1"; tar xzf "$2" -C "$1"', 'sh', path,
                   f'/run/{label}.tgz', timeout=120)
        self.guest('app-dev', 'rm', '-f', f'/run/{label}.tgz')
        if branch is not None:
            self.guest('app-dev', 'runuser', '-u', 'orbit', '--', 'git', '-C', path, 'checkout', '--quiet', '-b', branch)
        current, commit = (self.guest('app-dev', 'runuser', '-u', 'orbit', '--', 'git', '-C', path, 'rev-parse', *flag, 'HEAD')
                           for flag in (['--abbrev-ref'], []))
        instance = int(self.helper('host-route-instance', self.project, self.node_id, label, path, current, commit)['instance'])
        self.candidates[name] = {'instance': instance, 'path': path, 'branch': current, 'commit': commit}

    # Acts.

    def clone_run(self, name, candidate='main', branch=None, fault=None, expect='succeeded', code=None, local_branch=None,
                  *, expected_owner='rust', after_admit=None, replay=False):
        """POST instances/{candidate}/clone onto app-prod and follow its Operation: on the Rust plan, to `expect`."""
        if candidate not in self.candidates:
            self.candidate(candidate, local_branch)
        source = self.candidates[candidate]
        preview = f'{name}-{self.prefix.removeprefix("proof-clones-")}'
        body = {'node_id': self.prod_id, 'name': name, 'preview_name': preview, **({'branch': branch} if branch else {})}
        if fault == 'probe':
            self.block_probe(True)
        try:
            # A repeat of the identical request is a new admission (a retry), so each attempt has its own idempotency key.
            attempt = self.attempts.get(name, 0) + 1
            self.attempts[name] = attempt
            path = f"instances/{source['instance']}/clone"
            key = f'{name}-clone-{attempt}'
            row = self.admitted('POST', path, body, key)
            operation = int(row['id'])
            # The reserved target is the fixture's to remove from admission on, whatever the run or the assertions find.
            target = int(self.db(f'SELECT target_id FROM operations WHERE id={operation}')[0]['target_id'])
            self.targets.setdefault(name, {'operation': operation, 'instance': target, 'domain': f'{preview}.nested-prod'})
            if after_admit is not None:
                after_admit(operation)
            done = self.terminal(operation, expect=expect, seconds=CLONE_SECONDS)
            if replay:
                repeated = self.admitted('POST', path, body, key)
                require(int(repeated['id']) == operation, 'the same clone key returned a different Operation')
                status, _, error = self.api('POST', path, {**body, 'name': f'{name}-other'}, key)
                require((status, error) == (409, 'operation.idempotency_conflict'),
                        f'the same clone key accepted different input: HTTP {status} {error}')
        finally:
            if fault == 'probe':
                self.block_probe(False)
        facts = self.db(f"SELECT target_id, error_code, json_extract(state,'$.engine.owner') AS owner, result FROM operations WHERE id={operation}")[0]
        target = int(facts['target_id'])
        domain = f'{preview}.nested-prod'
        # The target is the fixture's to remove from here on, whatever the assertions below find.
        self.targets[name] = {'operation': operation, 'instance': target, 'domain': domain}
        state = {**self.targets[name], 'status': done['status'], 'error_code': facts['error_code'], 'owner': facts['owner'],
                 'result': json.loads(facts['result']) if facts['result'] else None, 'node': self.facts(target, domain)}
        self.targets[name] = state
        self.record(name + '-clone', state | {'steps': self.steps(operation)})
        require(facts['owner'] == expected_owner, f'{name}: the clone ran on {facts["owner"]}, expected {expected_owner}')
        if expect == 'succeeded':
            result = state['result'] or {}
            same = branch is None or branch == source['branch']
            require(result.get('commit') and result.get('branch') == (branch or source['branch']), f'{name}: result {result}')
            require(result.get('candidate_commit') == (source['commit'] if same else None),
                    f'{name}: candidate_commit {result.get("candidate_commit")} (same branch: {same})')
            require(not same or result['commit'] == source['commit'], f'{name}: the clone does not hold the candidate commit')
            require(isinstance(result.get('php_version'), str) is self.profiled and result.get('laravel') is False,
                    f'{name}: profile {result} (composer.json in the application directory: {self.profiled})')
            node = state['node']
            require(node['account'] and node['marker'] == 'root:root 600' and node['env'] == f'orbit-app-{self.project}:orbit-env 640'
                    and node['head'] == result['commit'], f'{name}: app-prod files {node}')
            route = self.route(domain)
            if self.web:
                require(route and route['status'] == 'active' and route['sites_published'] == 1, f'{name}: preview Route {route}')
                require(node['site'] and self.answer(domain) == ('503', UNAVAILABLE), f'{name}: the preview site does not answer as unavailable')
            else:
                require(route is None and not node['site'], f'{name}: a Project without a web root got a preview: {route}')
        elif code is not None:
            require(state['error_code'] == code, f'{name}: failed with {state["error_code"]}, expected {code}')
        return []

    def foreign_account(self):
        """Case input (outside data): an account of the Project's production name that Orbit did not make."""
        user = f'orbit-app-{self.project}'
        self.guest(PROD, 'useradd', '--system', '--create-home', '--home-dir', f'/home/{user}', '--shell', '/usr/sbin/nologin', user)
        self.foreign.append(user)
        self.foreign_before = self.guest(PROD, 'getent', 'passwd', user)
        return []

    def foreign_untouched(self, name):
        """The refused clone changed the foreign account in nothing and wrote no marker and no .env."""
        user = f'orbit-app-{self.project}'
        state = self.targets[name]
        require(self.guest(PROD, 'getent', 'passwd', user) == self.foreign_before, f'{name}: the foreign account changed')
        require(not state['node']['marker'], f'{name}: a marker was written for a foreign account')
        require(not state['node']['env'], f'{name}: the refused clone wrote a .env')
        return []

    def failed_site_recorded(self, name):
        """After a failure that followed the site write, the pending Route is recorded as published, and its site is on app-prod."""
        state = self.targets[name]
        route = self.route(state['domain'])
        require(route and route['status'] == 'pending' and route['sites_published'] == 1, f'{name}: pending Route after the failure {route}')
        require(state['node']['site'], f'{name}: no site was written before the failure')
        return []

    def preview_withdraw(self, name):
        """A production Instance is not removable: instance:destroy refuses (operation.kind_unavailable). Destroying the failed clone's
        pending preview Route through the public API must remove its site from app-prod and its Route record."""
        state = self.targets[name]
        code, _data, error = self.api('DELETE', f"instances/{state['instance']}", {'force': True}, name + '-destroy')
        require(code == 503 and error == 'operation.kind_unavailable', f'{name}: instance destroy answered HTTP {code} {error}')
        route = self.route(state['domain'])
        row = self.admitted('DELETE', f"routes/{route['id']}", None, name + '-route-destroy')
        self.terminal(int(row['id']), seconds=DESTROY_SECONDS)
        after = self.facts(state['instance'], state['domain'])
        left = self.route(state['domain'])
        self.record(name + '-withdraw', {'instance_destroy': [code, error], 'route_operation': int(row['id']), 'route': left, 'node': after})
        require(left is None, f'{name}: the preview Route outlived its destroy: {left}')
        require(not after['site'], f'{name}: the preview site outlived its Route on {PROD}')
        return []

    def clone_refused(self, name, family):
        """With `family` off on app-prod, the clone refuses with 409 instance.executor_unavailable and records nothing."""
        self.set_family(family, False)
        try:
            source = self.candidates['main']
            before = self.db("SELECT count(*) AS n FROM operations WHERE kind='instance.clone'")[0]['n']
            code, _data, error = self.api('POST', f"instances/{source['instance']}/clone",
                                          {'node_id': self.prod_id, 'name': name, 'preview_name': f'{name}-{self.prefix[-8:]}'}, name + '-refused')
            require(code == 409 and error == 'instance.executor_unavailable', f'{name}: HTTP {code} {error}, expected 409 instance.executor_unavailable')
            require(not self.db(f"SELECT id FROM instances WHERE project_id={self.project} AND name='{name}'"), f'{name}: a target was reserved')
            require(not self.db(f"SELECT id FROM routes WHERE domain LIKE '{name}-%'"), f'{name}: a preview Route was recorded')
            require(self.db("SELECT count(*) AS n FROM operations WHERE kind='instance.clone'")[0]['n'] == before, f'{name}: an Operation was recorded')
        finally:
            self.set_family(family, True)
        self.record(name + '-refused', {'family': family, 'code': code, 'error': error})
        return []

    # Facts and faults.

    def facts(self, instance, domain):
        user = f'orbit-app-{self.project}'
        script = '''
            user=$1; home=$2; marker=$3; domain=$4; caddy=$5
            if getent passwd "$user" >/dev/null; then echo "account=yes"; else echo "account="; fi
            if test -f "$marker"; then echo "marker=$(stat -c '%U:%G %a' "$marker")"; else echo "marker="; fi
            if test -f "$home/.env"; then echo "env=$(stat -c '%U:%G %a' "$home/.env")"; else echo "env="; fi
            echo "head=$(git -c safe.directory='*' -C "$home/releases/initial" rev-parse HEAD 2>/dev/null)"
            if grep -qF -- "$domain" "$caddy" 2>/dev/null; then echo "site=yes"; else echo "site="; fi
        '''
        lines = self.guest(PROD, 'sh', '-c', script, 'sh', user, f'/home/{user}',
                           f'/var/lib/orbit/app-instance-sources/{instance}/release-layout', domain, CADDYFILE).splitlines()
        found = dict(line.split('=', 1) for line in lines if '=' in line)
        return {key: (found.get(key) or None) for key in ('account', 'marker', 'env', 'head', 'site')}

    def route(self, domain):
        rows = self.db(f"SELECT id, status, sites_published FROM routes WHERE domain='{domain}'")
        return rows[0] if rows else None

    def answer(self, domain):
        done = subprocess.run(['curl', '--noproxy', '*', '--silent', '--max-time', '8', '--cacert', self.ca_path, '--resolve',
                               f'{domain}:443:{self.prod_address}', '--write-out', '\n%{http_code}', f'https://{domain}/'],
                              capture_output=True, text=True, timeout=12, check=False)
        body, _, status = done.stdout.rpartition('\n')
        return status or '000', body.strip()

    def block_probe(self, blocked):
        """Fault: app-prod drops the Gateway's TLS connections, so the preview probe fails after the site is written."""
        if blocked:
            self.guest(PROD, 'nft', '-f', '-', stdin=f'''table inet {PROBE_TABLE} {{
    chain input {{
        type filter hook input priority -10;
        ip saddr {self.gateway_address} tcp dport 443 drop
    }}
}}
''')
        else:
            self.guest(PROD, 'sh', '-c', 'nft delete table inet "$1" 2>/dev/null || :', 'sh', PROBE_TABLE)
        self.probe_blocked = blocked

    def set_family(self, family, enabled):
        path = '/etc/orbit/executor/enabled'
        if not enabled and self.family_off is None:
            self.enabled_before = self.guest(PROD, 'cat', path)
            families = [line for line in self.enabled_before.splitlines() if line and line != family]
            self.put(PROD, path, '\n'.join(families) + '\n')
            self.family_off = family
        elif enabled and self.family_off is not None:
            self.put(PROD, path, self.enabled_before + '\n')
            self.family_off = None
        else:
            return
        self.guest(PROD, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
        self.systemctl(PROD, 'restart', EXECUTOR_UNIT)
        probe = {'host': 'account.ensure', 'git': 'git.fetch'}.get(family, 'tls.ensure_csr')
        wait_for(lambda: ((probe in self.helper('capabilities', self.prod_id)['actions']) is enabled) or None,
                 f'{PROD} did not {"report" if enabled else "stop reporting"} {probe}', 30)

    # Cleanup.

    def cleanup(self):
        if not self.installed or self.closed:
            return
        # Each removal is tried on its own; the Gateway settings and executors go back whatever failed, and the first failure is raised.
        failures = []

        def attempt(label, work):
            try:
                work()
            except ProofFailure as error:
                failures.append(f'{label}: {error}')

        def destroy(instance, key):
            if self.db(f'SELECT id FROM instances WHERE id={instance}'):
                row = self.admitted('DELETE', f'instances/{instance}', {'force': True}, key)
                self.terminal(int(row['id']), seconds=DESTROY_SECONDS)

        def project():
            code, _data, error = self.api('DELETE', f'projects/{self.project}')
            require(code in (200, 204), f'disposable project cleanup: HTTP {code} {error}')

        if self.probe_blocked:
            attempt('probe fault', lambda: self.block_probe(False))
        if self.family_off is not None:
            attempt('executor family', lambda: self.set_family(self.family_off, True))
        # A production Instance is not removable, and its candidate and Project cannot go while it exists: each case has its own batch,
        # whose fleet reset removes them. Only a Project without a target is removed here.
        if not self.targets:
            for name, source in self.candidates.items():
                attempt(f'candidate {name}', lambda source=source, name=name: destroy(source['instance'], name + '-candidate-cleanup'))
            if self.project is not None:
                attempt('project', project)
        for user in self.foreign:
            attempt(f'account {user}', lambda user=user: self.guest(PROD, 'sh', '-c', 'userdel -r "$1" 2>/dev/null || :', 'sh', user))
        self.uninstall()
        self.systemctl('gateway', 'restart', *RUST_UNITS)
        self.closed = True
        self.record('cleanup', {'project_deleted': self.project, 'targets': sorted(self.targets), 'candidates': sorted(self.candidates),
                                'failures': failures})
        require(not failures, '; '.join(failures))

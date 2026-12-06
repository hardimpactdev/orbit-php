"""The fixture of conn:environment:renew's cases: a disposable clone whose create registered its container server with the Gateway,
and the facts a renewal changes (swamp/proof/conn/environment-renew.cases.yaml)."""
import json
import re
import shlex

from clone_lifecycle import CloneLane, ProofFailure, anonymous_origin, parsed, require

# The folder the Node's Incus keeps an instance's logs in; `record-output` would write an exec's output under its `exec-output`.
INCUS_LOGS = '/var/log/incus'
# The server programs a container runs, as the shared agent folder's `current` link places them, and the home of their store.
PROGRAMS = {'t3': '/opt/orbit-agent/current/agent/bin/t3', 'conn': '/opt/orbit-agent/current/agent/bin/conn-server'}
SERVER_HOME = '/home/agent/.t3'
GATEWAY_LABEL = 'Orbit Gateway'


class RenewLane(CloneLane):
    """One disposable Project with its seeded default and one clone, `renewed`, made through the public API on the fleet the proof
    setup prepared (its executors and machine bus as converge installs them), with Conn on, so the clone's create registered the
    clone's server and the Gateway's first session on it. It installs nothing of its own, unlike the clone lane's fixture, so its
    cleanup is the batch's restore of `base`."""

    def setup(self, repository, branch, project_type='laravel-package', root=None, sibling=False):
        self.enable_conn()
        code, project, error = self.api('POST', 'projects', {'slug': self.prefix, 'type': project_type,
                                                             'repository_url': anonymous_origin(repository), 'default_branch': branch,
                                                             'root': root or self.ROOT})
        require(code == 201, f'disposable project admission: HTTP {code} {error}')
        self.project = int(project['id'])
        self.default = self.instance('default', seed=True)
        self.renewed = self.instance('renewed')
        sibling_instance = self.instance('sibling') if sibling else None
        found = self.db(f'SELECT environment_id FROM conn_environments WHERE instance_id={int(self.renewed)}')
        require(len(found) == 1, f'the create of Instance {self.renewed} registered no Conn server')
        self.environment = found[0]['environment_id']
        runtime = self.db(f'''SELECT incus_project, container_name, container_server FROM instance_runtimes
            WHERE instance_id={int(self.renewed)}''')
        require(runtime and runtime[0]['container_server'] in PROGRAMS, f'Instance {self.renewed} records no container server')
        self.container = runtime[0]
        self.record('renew-fixture', {'project': self.project, 'default': self.default, 'instance': self.renewed,
                                      'environment': self.environment, 'container': self.container})
        return {'env': self.environment, 'instance': self.renewed, 'sibling_instance': sibling_instance}

    def instance(self, name, seed=False):
        """One Instance of the Project on app-dev through POST /api/v1/instances, followed to its end: the first is the seeded default."""
        admitted = self.admitted('POST', 'instances', {'project_id': self.project, 'node_id': self.node_id, 'name': name}, name + '-create')
        operation, instance = int(admitted['id']), int(admitted['target_id'])
        row = self.terminal(operation, seconds=1200 if seed else 600)
        completion = (row.get('result') or {}).get('completion_operation_id')
        if completion:
            self.terminal(int(completion), seconds=600)
        require(self.api('GET', f'instances/{instance}')[1]['status'] == 'active', f'Instance {instance} is not active')
        self.record(name + '-create', {'instance': instance, 'operation': operation, 'completion': completion, 'runtime': self.runtime(instance)})
        return instance

    def cleanup(self):
        """Nothing to undo: the fixture installed nothing, and the batch's next reset restores the fleet."""

    def facts(self, after=None, cleanup_seconds=0):
        """What a renewal changes, with no session in it: the Gateway's row and whether its stored session works at the server
        (conn-renew-facts.php), the sessions the server lists by label and subject, and the exec output files the Node's Incus keeps
        for the container."""
        request = {'environment': self.environment, 'cleanup_seconds': int(cleanup_seconds)}
        if after:
            request['after'] = after
        command = (f'cd {self.gateway_app} && exec runuser -u orbit -- '
                   + shlex.join(['php', self.node_checkout + '/tools/swamp-proof-guest/conn-renew-facts.php']))
        done = self.run.fleet.sh('gateway', command, timeout=90 + int(cleanup_seconds), stdin_text=json.dumps(request))
        lines = done.stdout.strip().splitlines()
        require(done.returncode == 0 and lines, f'conn-renew-facts failed ({done.returncode})')
        facts = parsed('conn-renew-facts', lines[-1])
        facts['server_sessions'] = self.server_sessions()
        facts['exec_output_files'] = self.exec_output_files()
        self.record('renew-facts', facts)
        return facts

    def plant_restart_history(self):
        """One completed historical Operation for the fixture Instance, with no pending step or lock."""
        rows = self.db(f"""INSERT INTO operations (kind, target_type, target_id, node_id, input, result, status, finished_at)
            VALUES ('conn.environment_restart', 'instance', {int(self.renewed)}, {self.node_id}, '{{}}',
                '{{"answer":"restarted","window_ms":250}}', 'succeeded', CURRENT_TIMESTAMP) RETURNING id""")
        return rows[0]['id']

    def restart_facts(self):
        """Read the actual service invocation and all restart work recorded for the fixture's Node."""
        containers = self.db(f"""SELECT r.incus_project, r.container_name FROM instance_runtimes r
            JOIN instances i ON i.id = r.instance_id JOIN conn_environments c ON c.instance_id = i.id
            WHERE i.project_id = {self.project} AND i.node_id = {self.node_id} ORDER BY i.id""")
        invocations = []
        for container in containers:
            invocation = self.guest(self.node, 'incus', '--project', container['incus_project'], 'exec', container['container_name'],
                                    '--', 'systemctl', 'show', '-p', 'InvocationID', '--value', 't3.service')
            require(re.fullmatch(r'[0-9a-f]{32}', invocation) and invocation != '0' * 32,
                    'a fixture server has no running InvocationID')
            invocations.append(invocation)
        facts = self.db(f"""SELECT count(*) AS restart_operations,
            count(*) FILTER (WHERE status NOT IN ('succeeded','failed','cancelled','interrupted')) AS pending,
            (SELECT count(*) FROM operation_engine_steps s JOIN operations o ON o.id = s.operation_id
                WHERE o.kind = 'conn.environment_restart' AND o.node_id = {self.node_id}) AS orders
            FROM operations WHERE kind = 'conn.environment_restart' AND node_id = {self.node_id}""")[0]
        facts['invocations'] = invocations
        self.record(f'restart-facts-{self.run.calls}', facts)
        return facts

    def server_sessions(self):
        """The sessions the clone's server lists, as the order's account reads its own store: the count of live `Orbit Gateway`
        sessions and their renewal subjects. The list holds no token."""
        program = PROGRAMS[self.container['container_server']]
        listed = parsed('auth session list', self.guest(self.node, 'incus', '--project', self.container['incus_project'], 'exec',
                                                        self.container['container_name'], '--', 'runuser', '-u', 'agent', '--', 'env',
                                                        'HOME=/home/agent', program, 'auth', 'session', 'list', '--json', '--base-dir', SERVER_HOME))
        sessions = listed if isinstance(listed, list) else listed.get('sessions', [])
        # A session names its client as {"client": {"label", "deviceType"}}; a revoked session leaves the list.
        gateway = [row for row in sessions if isinstance(row, dict) and isinstance(row.get('client'), dict)
                   and row['client'].get('label') == GATEWAY_LABEL]
        return {'gateway': len(gateway), 'renewal_subjects': sorted(str(row.get('subject')) for row in gateway
                                                                    if str(row.get('subject', '')).startswith('orbit-renew:'))}

    def exec_output_files(self):
        folder = f'{INCUS_LOGS}/{self.container["incus_project"]}_{self.container["container_name"]}/exec-output'
        listed = self.guest(self.node, 'sh', '-c', 'find "$1" -type f 2>/dev/null | wc -l', 'sh', folder)
        return int(listed or 0)


def setup(run, fleet_module, args):
    """The `renew_fixture` step: the lane, its clone, and the names the cases read (`env`, `instance`)."""
    lane = RenewLane(run, fleet_module)
    run.clone_lane = lane
    try:
        names = lane.setup(**args)
    except ProofFailure as error:
        return [str(error)]
    run.names.update(names)
    return []

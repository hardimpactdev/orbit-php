"""Disposable clone fixtures and the bounded receipts read by the shared runner."""
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import threading
import time
import tomllib
from datetime import datetime
from pathlib import Path

CHECKOUT = Path(__file__).resolve().parents[2]
STAGED = CHECKOUT / '.orbit-artifacts' / 'proof-clones'
GATEWAY_DB = '/home/orbit/.orbit/gateway.sqlite'
GUEST_STATE = '/run/orbit-proof-clones'
EXECUTOR = '/usr/local/libexec/orbit-executor'
EXECUTOR_UNIT = 'orbit-executor.service'
# On a Node, the executor settings of the batch setup while a fixture changes them; its cleanup puts them back.
EXECUTOR_BATCH = '/run/orbit-proof-executor-batch'
ENGINE_UNIT = 'orbit-gateway-engine.service'
NATS_UNIT = 'nats-server.service'
# What a fleet that already runs the bus holds on its nested Gateway (a migration clone: converge installed NATS, the engine and the
# keys). A fleet without any of it (a CI proof-pool fleet) gets the fixture's own bus; one with only part of it is refused.
BUS_PATHS = ('/etc/nats', '/usr/local/bin/nats-server', '/var/lib/nats', '/etc/systemd/system/' + NATS_UNIT,
             '/etc/systemd/system/' + ENGINE_UNIT)
BUS_KEYS = ('NATS_SEED', 'ENGINE_KINDS', 'EXECUTOR_PUBLIC_KEYS', 'EXECUTOR_SIGNING_KEY')
POOL = 'orbit-instances'
TERMINAL = {'succeeded', 'failed', 'cancelled', 'interrupted'}
CREATE_STEPS = {'clone', 'fetch', 'prepare', 'start', 'checkout', 't3'}
APP_SERVICES = ('php8.5-fpm', 'orbit-gateway-horizon', 'orbit-gateway-schedule')
WORK_SAMPLES = 12
# The least executor CPU a signed read spends (its Git and incus children); an SSH read spends none there.
WORK_CPU_MS = 5
# The bus watcher's whole life: longer than the work step, which stops it first.
WORK_WATCH_SECONDS = 900
# Time for a reply to reach the watcher after the Gateway's own answer.
WORK_REPLY_GRACE = 0.3
# The signed read's request budget, ContainerWorkspaceRead::RequestSeconds, and a margin for HTTP.
WORK_REQUEST_MS = 4000 + 600
# The workspace read's own budget inside the request, as the Gateway measures it (`duration_ms`).
WORK_READ_MS = 4000
# The reader's own time a clean sibling's composed read may take on the real Node: the margin inside WORK_READ_MS.
WORK_SIBLING_MS = 2000
# Lost commits the composed read's held step lists page by page: main hands the default at most 5,000.
WORK_PAGED = 4990
# Lost commits of the moved-default state: more than one reachable page (about 1,090 SHA-1 ids) holds.
WORK_MOVED = 1200
# The network old copies' legacy task-VM deny rule came from (`orbit:instance-<id>-t3-task-vms`).
LEGACY_TASK_VMS = '10.44.0.128/25'
# The owner of `.git` in an ordinary copy: `orbit`, uid 1000, under a workspace that `agent` owns.
ORBIT_UID = 1000
# Every hook Git may run. A hooked fixture installs one script under each name through `core.hooksPath`, as Vite+ does.
HOOKS = ('applypatch-msg', 'pre-applypatch', 'post-applypatch', 'pre-commit', 'pre-merge-commit', 'prepare-commit-msg', 'commit-msg',
         'post-commit', 'pre-rebase', 'post-checkout', 'post-merge', 'pre-push', 'pre-receive', 'update', 'proc-receive', 'post-receive',
         'post-update', 'reference-transaction', 'push-to-checkout', 'pre-auto-gc', 'post-rewrite', 'sendemail-validate',
         'fsmonitor-watchman', 'p4-changelist', 'p4-prepare-changelist', 'p4-post-changelist', 'p4-pre-submit', 'post-index-change')
# The marker a hook leaves, and the Node folder under which each hooked clone gets its own, bind-mounted into the clone at the same path.
HOOK_MARKER = 'orbit-proof-hook-ran'
HOOK_DIR = '/var/lib/orbit-proof-hooks'
# The workspace inside a clone, and the owned SQLite file of a database-owning clone, relative to it.
WORKSPACE = '/srv/workspace'
SQLITE_FILE = 'database/orbit-proof.sqlite'


class ProofFailure(Exception):
    pass


class ProofInfrastructure(ProofFailure):
    pass


def require(condition, message):
    if not condition:
        raise ProofFailure(message)


def anonymous_origin(repository):
    """The fixture's public repository with its HTTPS port written out: Git fetches the same repository anonymously, and the Gateway
    reads no GitHub repository in it (GitHubRepository::fromOrigin), so it makes no visibility read on api.github.com. Every nested
    fleet of a host shares one egress address and its 60 unauthenticated API reads an hour, which a few proof runs use up."""
    prefix = 'https://github.com/'
    require(repository.startswith(prefix), f'a fixture repository is a public https://github.com/ origin: {repository}')
    return 'https://github.com:443/' + repository[len(prefix):]


def git(*args):
    return subprocess.check_output(['git', *args], cwd=CHECKOUT, text=True).strip()


def digest(path):
    with open(path, 'rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def download(url, sha256, path):
    fetched = subprocess.run(['curl', '--silent', '--show-error', '--fail', '--location', '--max-time', '90', '--output', str(path), url],
                             capture_output=True, timeout=95)
    require(fetched.returncode == 0 and digest(path) == sha256, f'could not fetch the pinned {path.name} artifact')


def parsed(source, text):
    # A reply that is not JSON names its source and size only: the text itself may hold what a scan found, so it never reaches a receipt.
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        raise ProofInfrastructure(f'{source}: not JSON ({len(text)} bytes)') from None


def wait_for(read, message, seconds, interval=0.25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = read()
        if value:
            return value
        time.sleep(interval)
    raise ProofFailure(message)


def removal_skips(steps):
    """The container-removal steps its own reads make unneeded: the stop of a stopped, ephemeral or absent container, the delete of an
    absent one, and each disk, spare and rule slot past what the read and the lists hold."""
    rows = {step['name']: step for step in steps}
    answer = lambda name: json.loads(rows[name]['output']) if rows.get(name, {}).get('output') not in (None, 'not needed') else {}  # noqa: E731
    read, rules, volumes = answer('read'), answer('rules').get('rules', []), answer('volumes').get('volumes', [])
    present = read.get('state') == 'present'
    disks = [disk for disk in read.get('disks', []) if disk.get('origin') == 'instance' and disk.get('pool') and disk.get('source')]
    spares = [volume for volume in volumes if volume.get('type') == 'custom']
    skips = {name for name in rows if (name.startswith('detach-') and int(name[7:]) >= len(disks))
             or (name.startswith('rule-') and int(name[5:]) >= len(rules)) or (name.startswith('spare-') and int(name[6:]) >= len(spares))}
    if not present or read.get('status') == 'Stopped' or read.get('ephemeral'):
        skips.add('stop')
    if not present:
        skips |= {name for name in rows if name.startswith('detach-')} | {'delete'}
    return skips


class CloneLane:
    KINDS = ('instance.create', 'instance.destroy')
    FAMILIES = 'power\nproof\n'
    ROOT = '.'
    # The executor family the capability switch adds, an action it then reports, and one it must stop reporting without it.
    FAMILY, PRESENT, ABSENT = 'instance', 'instance.clone', 'incus.instance.ensure'
    # Other actions the family must report exactly when it is enabled.
    ALSO = ('instance.work_read',)
    # The families of the primitives the engine's removal composes, which the same switch adds beside FAMILY, and actions they report
    # exactly when enabled. A lane that removes no Instance on the engine keeps none (REMOVAL empty).
    REMOVAL = 'firewall\nhost\nincus'
    REMOVAL_ALSO = ('incus.instance.read', 'incus.volume.list', 'ufw.rule.list', 'ufw.ensure_rule')
    # The catalogue primitives a composed removal may journal: never the deleted `instance.destroy`.
    REMOVAL_ACTIONS = {'incus.instance.read', 'incus.instance.ensure', 'incus.device.ensure', 'incus.volume.list', 'incus.volume.ensure',
                       'incus.acl.ensure', 'ufw.rule.list', 'ufw.ensure_rule', 'discard', 'file.ensure'}

    def __init__(self, run, fleet_contract):
        self.run = run
        self.gateway_address = fleet_contract.NESTED_GATEWAY
        self.node_checkout = fleet_contract.NODE_CHECKOUT
        self.gateway_app = self.node_checkout + '/apps/gateway'
        self.guest_helper = self.node_checkout + '/tools/swamp-proof-guest/clone-lifecycle.php'
        self.ca_path = fleet_contract.outer_ca()
        self.node = 'app-dev'
        self.node_id = int(run.fleet.nodes[self.node]['node_id'])
        self.node_ip = '10.45.0.2'
        self.prefix = 'proof-clones-' + os.urandom(4).hex()
        self.project = None
        self.default = None
        self.clones = {}
        self.capability = None
        # Only the clone and route fixtures (steps.py) name their repository by anonymous_origin; a task sync needs a GitHub origin.
        self.anonymous_source = False
        self.installed = False
        # True when the fleet already ran the bus and the fixture took it as it was (adopt): cleanup then puts back only the .env
        # and the executor settings, never the fleet's NATS server, engine, user or bus guard.
        self.adopted = False
        self.closed = False
        self.taken = []   # the Nodes whose batch executor this fixture configures (take_executor)
        self.firewall_added = False
        self.conn_before = None
        self.watcher = None

    def record(self, name, data):
        self.run.evidence_text(name + '.json', json.dumps(data, indent=2) + '\n')

    def guest(self, node, *argv, stdin=None, timeout=45):
        result = self.run.fleet.sh(node, shlex.join(map(str, argv)), timeout=timeout, stdin_text=stdin)
        if result.returncode != 0:
            # Inside a container, the command run there and its first word; never an argument that could carry content.
            inner = [str(word) for word in argv[argv.index('--') + 1:] if str(word) not in ('runuser', '-u', 'agent', '--')][:2] if '--' in argv else []
            raise ProofInfrastructure(f'{node}: {argv[0]} {argv[1] if len(argv) > 1 else ""} {" ".join(inner)} failed ({result.returncode})'.replace('  ', ' '))
        return result.stdout.strip()

    def push(self, node, source, path):
        guest = self.run.fleet.nodes[node]['instance']
        result = subprocess.run(['incus', 'file', 'push', '--uid=0', '--gid=0', '--mode=0755', str(source), guest + path],
                                capture_output=True, timeout=45)
        require(result.returncode == 0, f'{node}: could not install {Path(path).name}')

    def db(self, sql):
        return parsed('sqlite3', self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd', '.timeout 3000', '-json', GATEWAY_DB, sql) or '[]')

    def helper(self, *args):
        return parsed('helper ' + args[0], self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'php', self.guest_helper, *args))

    def gateway_php(self, *args, timeout=45):
        self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'php', self.gateway_app + '/artisan', *args, timeout=timeout)

    def systemctl(self, node, *args):
        return self.guest(node, 'systemctl', *args, timeout=75)

    def append_env(self, content):
        self.guest('gateway', 'sh', '-eu', '-c', 'printf "\\n" >> "$1"; cat >> "$1"', 'sh', self.gateway_app + '/.env', stdin=content)

    def put(self, node, path, content):
        self.guest(node, 'sh', '-eu', '-c', 'umask 022; cat > "$1"', 'sh', path, stdin=content)

    def setup(self, repository, branch, project_type='laravel-package', root=None):
        self.identify()
        self.project_type = project_type
        code, project, error = self.api('POST', 'projects', {'slug': self.prefix, 'type': project_type,
                                                             'repository_url': anonymous_origin(repository) if self.anonymous_source else repository, 'default_branch': branch, 'root': root or self.ROOT})
        require(code == 201, f'disposable project admission: HTTP {code} {error}')
        self.project = int(project['id'])
        self.default = self.create('default', 'swamp', seed=True)['instance']
        runtime = self.runtime(self.default)
        require(runtime['seed_commit'], 'the disposable default did not take a seed')
        default_refusal = self.api('DELETE', f'instances/{self.default}', {'force': True}, 'protected-default')
        require(default_refusal[0] == 503 and default_refusal[2] == 'operation.kind_unavailable'
                and self.runtime(self.default) == runtime, 'the protected default did not refuse destroy unchanged')
        self.record('seed', {'project': self.project, 'instance': self.default, 'commit': runtime['seed_commit'],
                             'source': repository, 'branch': branch, 'pool': POOL,
                             'default_refusal': default_refusal[2],
                             'driver': json.loads(self.incus('query', '/1.0/storage-pools/' + POOL))['driver']})

    def identify(self):
        """Install the executor built from this checkout and record that the nested Gateway and Node run exactly it."""
        require(self.run.target == self.node and all(self.run.fleet.nodes[role]['instance'] == 'nested-' + role for role in ('gateway', self.node)),
                'the clone proof only runs on the disposable nested Gateway and app-dev')
        head = git('rev-parse', 'HEAD')
        require(not git('status', '--porcelain', '--', 'apps/agent', 'apps/gateway'), 'the proof needs a clean Gateway and agent tree')
        gateway_head = self.guest('gateway', 'git', '-c', f'safe.directory={self.node_checkout}', '-C', self.node_checkout, 'rev-parse', 'HEAD')
        require(gateway_head == head, 'the nested Gateway does not mount the tested checkout')
        for role, address in (('gateway', self.gateway_address), (self.node, self.node_ip)):
            require(f'inet {address}/' in self.guest(role, 'ip', '-4', 'address', 'show', 'dev', 'orbit'),
                    f'{role}: not the nested proof WireGuard address')
        # The batch setup installed the proof's one executor delivery on the Nodes (docs/cli/proof/proof.mdx#the-agent-under-test):
        # every fixture configures that one, and builds none of its own.
        agent = self.run.fleet.agent
        selected = self.run.fleet.executor
        require(isinstance(agent, dict) and isinstance(selected, dict) and selected.get('sha256') == agent.get('executor_sha256'),
                'the batch setup named no executor')
        version = tomllib.loads((CHECKOUT / 'apps/agent/crates/executor/Cargo.toml').read_text())['package']['version']
        artifact = {'agent_commit': agent['commit'], 'agent_source': agent['source'], 'executor_sha256': selected['sha256'],
                    'executor_version': version, 'agent_tree': git('rev-parse', 'HEAD:apps/agent')}
        self.install()
        live = self.set_capability(True)
        require(live['version'] == artifact['executor_version'], 'the advertised executor version does not match the build')
        gateway_cwd = self.systemctl('gateway', 'show', '-p', 'WorkingDirectory', '--value', ENGINE_UNIT)
        require(gateway_cwd == self.gateway_app, 'the engine service does not run the mounted Gateway source')
        executor_hashes = self.executor_digests(self.node)
        self.record('identity', {**artifact, 'head': head, 'gateway_head': gateway_head, 'gateway_working_directory': gateway_cwd,
                                # The commit under review's own agent tree, which the reused or new build's `agent_tree` must equal.
                                'head_agent_tree': git('rev-parse', 'HEAD:apps/agent'),
                                'gateway_tree': git('rev-parse', 'HEAD:apps/gateway'), 'base': git('merge-base', 'HEAD', 'origin/main'),
                                'node': self.node_id, 'installed_executor_sha256': executor_hashes[0], 'running_executor_sha256': executor_hashes[1],
                                'nats': self.nats_identity, 'routes': self.routes, 'advertisement': live})

    def executor_digests(self, node):
        """The installed and the running executor on `node`, which must be the batch setup's delivery."""
        running = self.systemctl(node, 'show', '-p', 'MainPID', '--value', EXECUTOR_UNIT)
        hashes = [line.split()[0] for line in self.guest(node, 'sha256sum', EXECUTOR, f'/proc/{int(running)}/exe').splitlines()]
        require(hashes == [self.run.fleet.executor['sha256']] * 2, f'{node}: the installed and running executor are not the batch setup\'s')
        return hashes

    def take_executor(self, node):
        """Take the executor the batch setup installed and configured on `node` for this fixture: it must run the delivery, and its
        settings are kept aside for `give_back_executor`."""
        self.executor_digests(node)
        # On a fleet without a bus the executor must not be on one yet; an adopted fleet's executor already is, with its own guard.
        fresh = '' if self.adopted else '''
            test ! -e /etc/orbit/executor/nats.json
            if nft list table inet orbit_bus_guard >/dev/null 2>&1; then exit 1; fi'''
        self.guest(node, 'sh', '-eu', '-c', '''
            test ! -e "$1"''' + fresh + '''
            install -d -m 0700 "$1"
            cp -a /etc/orbit/executor "$1/executor"
            cp -a /etc/systemd/system/orbit-executor.service "$1/unit"
        ''', 'sh', EXECUTOR_BATCH)
        self.taken.append(node)

    def give_back_executor(self, node):
        """Put back the batch setup's executor settings on `node` and run it again, as the next case of the batch expects."""
        # The bus guard is the fixture's own only on a fleet it gave a bus; an adopted fleet's guard stays.
        guard = '' if self.adopted else '''
            nft delete table inet orbit_bus_guard 2>/dev/null || :'''
        self.guest(node, 'sh', '-eu', '-c', '''
            systemctl stop orbit-executor.service 2>/dev/null || :''' + guard + '''
            rm -rf /etc/orbit/executor
            cp -a "$1/executor" /etc/orbit/executor
            cp -a "$1/unit" /etc/systemd/system/orbit-executor.service
            rm -rf "$1"
            systemctl daemon-reload
            systemctl reset-failed orbit-executor.service 2>/dev/null || :
            systemctl start orbit-executor.service
        ''', 'sh', EXECUTOR_BATCH)
        self.taken.remove(node)

    def bus_state(self):
        """`(found, missing)`: the parts of a running bus (BUS_PATHS, the `nats` user, the BUS_KEYS with a value in the Gateway's
        .env) that the nested Gateway holds, and those it lacks."""
        found = set(self.guest('gateway', 'sh', '-c', '''
            env=$1; shift
            if getent passwd nats >/dev/null; then echo user:nats; fi
            for key in NATS_SEED ENGINE_KINDS EXECUTOR_PUBLIC_KEYS EXECUTOR_SIGNING_KEY; do
                if grep -qE "^ORBIT_${key}=." "$env"; then echo "env:$key"; fi
            done
            for path; do if test -e "$path"; then echo "path:$path"; fi; done
        ''', 'sh', self.gateway_app + '/.env', *BUS_PATHS).split())
        wanted = {'user:nats', *(f'env:{key}' for key in BUS_KEYS), *(f'path:{path}' for path in BUS_PATHS)}
        return found & wanted, wanted - found

    def install(self):
        found, missing = self.bus_state()
        if found:
            require(not missing, 'the nested Gateway runs only part of a bus, so the fixture can neither adopt it nor install its own: '
                    f'it has {", ".join(sorted(found))} but lacks {", ".join(sorted(missing))}')
            self.adopt()
            return
        gateway_paths = (GUEST_STATE, *BUS_PATHS)
        self.guest('gateway', 'sh', '-eu', '-c', 'user=$1; shift; if getent passwd "$user" >/dev/null; then exit 1; fi; for path; do test ! -e "$path"; done',
                   'sh', 'nats', *gateway_paths)
        self.guest('gateway', 'sh', '-eu', '-c', '''
            if grep -qE '^ORBIT_(NATS_SEED|ENGINE_KINDS|EXECUTOR_(PUBLIC_KEYS|SIGNING_KEY)|INSTANCES_DEFAULT_DESTROY_PROJECTS)=' "$1"; then exit 1; fi
            install -d -m 0711 "$2"
            install -m 0600 "$1" "$2/gateway-env"
        ''', 'sh', self.gateway_app + '/.env', GUEST_STATE)
        self.installed = True
        self.take_executor(self.node)
        self.guest('gateway', 'sh', '-eu', '-c', '''
            cd "$1"
            printf '\n' >> .env
            runuser -u orbit -- php artisan orbit:engine-keys >> .env
            php -r '$pair = sodium_crypto_sign_keypair(); printf("ORBIT_EXECUTOR_PUBLIC_KEYS=%s\\nORBIT_EXECUTOR_SIGNING_KEY=%s\\n", base64_encode(sodium_crypto_sign_publickey($pair)), base64_encode(sodium_crypto_sign_secretkey($pair)));' >> .env
            printf 'ORBIT_ENGINE_KINDS=%s\n' "$2" >> .env
        ''', 'sh', self.gateway_app, ','.join(self.KINDS))
        self.gateway_php('config:clear')
        settings = self.helper('configuration')
        self.routes = settings['routes']
        require(set(self.routes) == set(self.KINDS), 'incorrect proof engine routes')
        self.guest('gateway', 'useradd', '--system', '--home-dir=/nonexistent', '--shell=/usr/sbin/nologin', 'nats')
        with tempfile.TemporaryDirectory(prefix='orbit-proof-nats-') as directory:
            archive = Path(directory) / 'nats.tar.gz'
            artifact = settings['nats_artifact']
            download(artifact['urls'][0], artifact['sha256'], archive)
            server = Path(directory) / 'nats-server'
            with tarfile.open(archive) as release:
                member = f'nats-server-v{artifact["version"]}-linux-amd64/nats-server'
                with release.extractfile(member) as source, server.open('wb') as target:
                    shutil.copyfileobj(source, target)
            self.push('gateway', server, '/usr/local/bin/nats-server')
            self.nats_identity = {'version': self.guest('gateway', '/usr/local/bin/nats-server', '--version'),
                                  'binary_sha256': digest(server), 'archive_sha256': artifact['sha256']}
        self.guest('gateway', 'install', '-d', '/etc/nats')
        for node, directory, files in (
            ('gateway', '/etc/nats', {'nats.conf': settings['nats']}),
            ('gateway', '/etc/systemd/system', {NATS_UNIT: settings['nats_unit'], ENGINE_UNIT: settings['engine_unit']}),
            (self.node, '/etc/systemd/system', {EXECUTOR_UNIT: settings['executor_unit']}),
            (self.node, '/etc/orbit/executor', {'gateway.pub': settings['executor_keys'], 'node': str(self.node_id) + '\n',
             'nats.json': settings['executor_bus'], 'bus-guard.nft': settings['executor_guard'], 'restore-threads': '32\n'}),
        ):
            for name, content in files.items():
                self.put(node, directory + '/' + name, content)
        firewall = self.guest('gateway', 'ufw', 'allow', 'in', 'on', 'orbit', 'from', self.node_ip, 'to', self.gateway_address,
                              'port', 4222, 'proto', 'tcp', 'comment', self.prefix)
        self.firewall_added = 'Rule added' in firewall
        require(self.firewall_added, 'the proof Gateway NATS rule was already present')
        self.systemctl('gateway', 'daemon-reload')
        self.systemctl(self.node, 'daemon-reload')
        self.systemctl('gateway', 'start', NATS_UNIT)
        self.gateway_php('orbit:engine-setup')
        self.systemctl('gateway', 'start', ENGINE_UNIT)
        self.systemctl('gateway', 'restart', *APP_SERVICES)

    def adopt(self):
        """Take the bus a fleet already runs (a migration clone): its NATS server, engine and keys stay as converge made them. They
        must be healthy and agree with what the Gateway renders; the fixture adds only the lane's engine kinds the fleet lacks, and keeps
        the .env aside so that cleanup puts it back exactly."""
        for unit in (NATS_UNIT, ENGINE_UNIT):
            state = self.guest('gateway', 'sh', '-c', 'systemctl is-active "$1" || :', 'sh', unit)
            require(state == 'active', f'the fleet runs a bus, but its {unit} is {state or "unknown"}')
        env = self.gateway_app + '/.env'
        facts = dict(line.split('=', 1) for line in self.guest('gateway', 'sh', '-c', '''
            printf 'state=%s\\n' "$(if test -e "$2"; then echo present; else echo absent; fi)"
            printf 'destroy=%s\\n' "$(grep -cE '^ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS=' "$1" || :)"
            printf 'lines=%s\\n' "$(grep -cE '^ORBIT_ENGINE_KINDS=' "$1" || :)"
            printf 'kinds=%s\\n' "$(sed -n 's/^ORBIT_ENGINE_KINDS=//p' "$1" | head -n 1)"
        ''', 'sh', env, GUEST_STATE).splitlines())
        require(facts.get('state') == 'absent', f'{GUEST_STATE} is left from an earlier fixture')
        require(facts.get('destroy') == '0', 'the Gateway .env already names ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS')
        require(facts.get('lines') == '1', 'the Gateway .env names ORBIT_ENGINE_KINDS more than once')
        current = [kind for kind in facts.get('kinds', '').split(',') if kind]
        self.guest('gateway', 'sh', '-eu', '-c', 'install -d -m 0711 "$2"; install -m 0600 "$1" "$2/gateway-env"', 'sh', env, GUEST_STATE)
        self.installed = True
        self.adopted = True
        self.take_executor(self.node)
        self.kinds_added = [kind for kind in self.KINDS if kind not in current]
        if self.kinds_added:
            # The file keeps its owner and mode: the new content is written into it, not moved over it.
            self.guest('gateway', 'sh', '-eu', '-c', '''
                next=$(mktemp "$1.XXXXXX")
                grep -vE '^ORBIT_ENGINE_KINDS=' "$1" > "$next" || :
                printf 'ORBIT_ENGINE_KINDS=%s\\n' "$2" >> "$next"
                cat "$next" > "$1"
                rm -f "$next"
            ''', 'sh', env, ','.join(current + self.kinds_added))
            self.gateway_php('config:clear')
            self.systemctl('gateway', 'restart', ENGINE_UNIT, *APP_SERVICES)
        settings = self.helper('configuration')
        self.routes = settings['routes']
        require(set(self.KINDS) <= set(self.routes), f'the engine does not route the lane\'s kinds {list(self.KINDS)}: {self.routes}')
        self.check_executor(self.node, self.node_id, settings)
        self.nats_identity = {'version': self.guest('gateway', '/usr/local/bin/nats-server', '--version'),
                              'binary_sha256': self.guest('gateway', 'sha256sum', '/usr/local/bin/nats-server').split()[0],
                              'adopted': True, 'kinds_added': self.kinds_added}

    def check_executor(self, node, node_id, settings):
        """An adopted fleet's executor on `node` must trust every key the Gateway signs with, name its own Node and reach the
        Gateway's bus. Its gateway.pub may hold more: the batch setup pins the proof key's public half beside the Gateway's keys."""
        held = set(self.guest(node, 'cat', '/etc/orbit/executor/gateway.pub').split())
        missing = [key for key in settings['executor_keys'].split() if key not in held]
        require(settings['executor_keys'].split() and not missing,
                f'{node}: the executor\'s gateway.pub lacks {len(missing)} of the Gateway\'s ORBIT_EXECUTOR_PUBLIC_KEYS (mismatched keys)')
        require(self.guest(node, 'cat', '/etc/orbit/executor/node') == str(node_id), f'{node}: the executor does not name Node {node_id}')
        bus = json.loads(self.guest(node, 'cat', '/etc/orbit/executor/nats.json'))
        require(bus.get('url') == json.loads(settings['executor_bus'])['url'],
                f'{node}: the executor\'s bus {bus.get("url")} is not the Gateway\'s')

    def set_capability(self, enabled):
        if self.capability is not enabled:
            removal = self.REMOVAL + '\n' if self.REMOVAL else ''
            self.put(self.node, '/etc/orbit/executor/enabled', (self.FAMILY + '\n' + removal if enabled else '') + self.FAMILIES)
            # The work read switches the capability for every read it compares: no restart may meet systemd's start limit.
            self.guest(self.node, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
            self.systemctl(self.node, 'restart', EXECUTOR_UNIT)
            self.capability = enabled

        def advertised():
            found = self.helper('capabilities', self.node_id)
            actions = found['actions']
            also = (*self.ALSO, *(self.REMOVAL_ALSO if self.REMOVAL else ()))
            return found if ('proof.noop' in actions and all((action in actions) is enabled for action in (self.PRESENT, *also))
                             and (enabled or self.ABSENT not in actions)) else None

        return wait_for(advertised, f'executor did not advertise the expected capability ({enabled})', 15)

    def api(self, method, path, body=None, key=None):
        argv = ['curl', '--noproxy', '*', '--silent', '--show-error', '--max-time', '45', '--cacert', self.ca_path,
                '--request', method, '--write-out', '\n%{http_code}', 'https://' + self.gateway_address + '/api/v1/' + path]
        if body is not None:
            argv += ['--header', 'Content-Type: application/json', '--data', json.dumps(body)]
        if key is not None:
            argv += ['--header', 'Idempotency-Key: ' + self.prefix + '-' + key]
        result = subprocess.run(argv, capture_output=True, text=True, timeout=50)
        require(result.returncode == 0, f'{method} {path}: curl failed ({result.returncode})')
        payload, code = result.stdout.rsplit('\n', 1)
        answer = parsed(f'{method} {path} HTTP {code}', payload)
        error = answer.get('error') or {}
        fields = sorted((error.get('details') or {}).items()) if error.get('code') == 'validation.failed' else None
        return int(code), answer.get('data'), f'{error["code"]} {fields}' if fields else error.get('code')

    def admitted(self, method, path, body, key):
        code, row, error = self.api(method, path, body, key)
        require(code == 202, f'{method} {path}: expected admission, got HTTP {code} {error}')
        return row

    def terminal(self, operation, expect='succeeded', seconds=140):
        def terminal_row():
            code, row, error = self.api('GET', f'operations/{operation}')
            require(code == 200, f'Operation {operation}: HTTP {code} {error}')
            return row if row['status'] in TERMINAL else None

        try:
            row = wait_for(terminal_row, f'Operation {operation} did not reach {expect}', seconds)
        except ProofFailure:
            self.evidence(operation)
            raise
        if row['status'] != expect:
            self.evidence(operation)
        require(row['status'] == expect, f'Operation {operation}: {row["status"]} ({row.get("error_code")}), expected {expect}')
        return row

    def evidence(self, operation):
        """Records what an Operation that ended otherwise than expected did, for the case's artifacts: its row, its engine steps with
        their codes and details, and its Swamp steps. Evidence only: it never decides the case."""
        try:
            found = {'operation': self.api('GET', f'operations/{operation}')[1], 'engine_steps': self.db(f'''SELECT name,action,target,status,sends,
                first_sent_ms,done_ms,error_code,error_detail FROM operation_engine_steps WHERE operation_id={operation} ORDER BY id''')}
        except Exception as error:  # noqa: BLE001 - the evidence must not hide the case's own failure
            found = {'unreadable': str(error)}
        self.record(f'operation-{operation}-unexpected', found)

    def run_budget(self, operation):
        found = self.db(f"SELECT json_extract(input, '$.run_budget_seconds') AS budget FROM operations WHERE id={int(operation)}")
        require(found and isinstance(found[0]['budget'], int) and found[0]['budget'] > 0, f'Operation {operation} has no run budget')
        return found[0]['budget']

    def runtime(self, instance):
        found = self.db(f'''SELECT i.status, r.container_name, r.t3_port, r.seed_commit, r.inner_volume,
            r.incus_project, r.clone_source_instance_id FROM instances i JOIN instance_runtimes r ON i.id=r.instance_id
            WHERE i.id={instance}''')
        return found[0] if found else None

    def steps(self, operation):
        return self.db(f'''SELECT name,action,target,status,sends,first_sent_ms,first_order_expires_ms,done_ms,error_code,output,on_failure
            FROM operation_engine_steps WHERE operation_id={operation} ORDER BY id''')

    def journal(self, operation):
        code = '''import json, sys
found = []
for line in open('/var/lib/orbit/executor/journal'):
    try:
        row = json.loads(line)
    except ValueError:
        continue
    if str(row.get('operation', '')).startswith(sys.argv[1] + ':'):
        found.append({key: row.get(key) for key in ('record', 'operation', 'action', 'target', 'at_ms')}
                     | {'outcome': {key: row.get('outcome', {}).get(key) for key in ('status', 'code')}})
print(json.dumps(found))'''
        return parsed('executor journal', self.guest(self.node, 'python3', '-c', code, operation))

    def operation(self, operation, via):
        summary = self.db(f'''SELECT id,kind,target_id,status,request_id,lock_key,created_at,started_at,finished_at,error_code,
            json_extract(state,'$.swamp_run_id') AS run,
            json_extract(state,'$.engine.started_ms') AS engine_started_ms,
            json_extract(state,'$.engine.finished_ms') AS engine_finished_ms
            FROM operations WHERE id={operation}''')[0]
        engine = summary['run'] == f'engine-{operation}'
        require(summary['run'] and engine == (via == 'engine'), f'Operation {operation} did not run through {via}')
        summary['steps'] = self.steps(operation)
        require(engine or not summary['steps'], f'Swamp Operation {operation} recorded engine steps')
        if engine:
            summary['journal'] = self.journal(operation)
        else:
            summary['dispatch_timing'] = self.swamp_timing(operation)
            summary['native_steps'] = self.db(f'''SELECT json_extract(value,'$.name') AS name, json_extract(value,'$.status') AS status,
                json_extract(value,'$.started_at') AS started_at, json_extract(value,'$.finished_at') AS finished_at
                FROM json_each((SELECT json_extract(state,'$.native_progress.steps') FROM operations WHERE id={operation}))''')
        return summary

    def swamp_timing(self, operation):
        code = '''import json, pathlib, sys
for path in sorted(pathlib.Path(sys.argv[1]).glob('laravel*.log'), reverse=True)[:2]:
    with path.open() as logfile:
        logfile.seek(max(0, path.stat().st_size - 1024 * 1024))
        entries = [line.partition('Swamp direct start ')[2].strip() for line in logfile
                   if 'Swamp direct start {"operation_id":' + sys.argv[2] + ',' in line]
    if entries:
        row = json.loads(entries[-1])
        print(json.dumps({key: value for key, value in row.items() if key.endswith('_ms')}))
        break'''
        answer = self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'python3', '-c', code,
                            self.gateway_app + '/storage/logs', operation)
        return json.loads(answer or '{}')

    def create(self, name, via, seed=False, attempt=''):
        require(re.fullmatch('[a-z][a-z0-9-]{0,20}', name) and via in ('engine', 'swamp'), 'invalid clone case')
        advertised = self.set_capability(via == 'engine' or seed)
        started = time.monotonic()
        admitted = self.admitted('POST', 'instances', {'project_id': self.project, 'node_id': self.node_id, 'name': name}, name + '-create' + attempt)
        operation, instance = int(admitted['id']), int(admitted['target_id'])
        if seed:
            self.default = instance
        else:
            self.clones[name] = {'instance': instance, 'create': operation}
        # A default's seed step runs the PHP symbol index of a Laravel source within 630 s of its own (PhpSymbolIndex), so a seed waits
        # as long as the Gateway's run budget of that create, not the 140 s of a clone.
        row = self.terminal(operation, seconds=self.run_budget(operation)) if seed else self.terminal(operation)
        create_ms = round((time.monotonic() - started) * 1000)
        completion = (row.get('result') or {}).get('completion_operation_id')
        completion_status = None
        if completion:
            completion_status = self.terminal(int(completion))['status']
        require(self.api('GET', f'instances/{instance}')[1]['status'] == 'active', f'Instance {instance} is not active')
        if not seed:
            require(self.reachable(instance), f'Instance {instance} T3 is not reachable')
        ready_ms = round((time.monotonic() - started) * 1000)
        summary = self.operation(operation, via)
        if via == 'engine':
            relevant = [step for step in summary['steps'] if step['name'] != 'stop']
            require({step['name'] for step in relevant} == CREATE_STEPS and all(step['status'] == 'done' for step in relevant),
                    f'Create {operation} did not finish the expected engine steps')
            done = {(entry['operation'], entry['action'], entry['target']) for entry in summary['journal'] if entry['record'] == 'done'
                    and entry['outcome']['status'] in ('done', 'applied', 'output')}
            require(all((f'{operation}:{step["name"]}', step['action'], step['target']) in done for step in relevant),
                    f'Create {operation} lacks successful signed journal records')
        result = {'instance': instance, 'create': summary, 'completion': completion, 'completion_status': completion_status, 'advertisement': advertised,
                  'request_through_create_ms': create_ms, 'request_through_ready_ms': ready_ms, 'runtime': self.runtime(instance)}
        self.record(name + '-create', result)
        if not seed:
            self.clones[name]['create_result'] = result
        return result

    def incus(self, *args):
        return self.guest(self.node, 'incus', *args)

    def reachable(self, instance):
        runtime = self.runtime(instance)
        if not runtime or runtime['status'] != 'active' or not runtime['t3_port']:
            return False
        response = subprocess.run(['curl', '--noproxy', '*', '--silent', '--output', '/dev/null', '--write-out', '%{http_code}',
                                   '--max-time', '5', f'http://{self.node_ip}:{int(runtime["t3_port"])}/'], capture_output=True, text=True, timeout=6)
        return response.returncode == 0 and response.stdout == '200'

    def artifacts(self, instance):
        return (f'/var/lib/orbit/hibernation/instances/{instance}', f'/var/lib/orbit/executor/power/{instance}',
                f'/data/caddy/orbit/hibernation/app-instance-{instance}.asleep', f'/var/lib/orbit/instance-repositories/{instance}.git')

    def add_artifacts(self, instance):
        runtime = self.runtime(instance)
        require(runtime and runtime['status'] == 'active' and runtime['clone_source_instance_id'] == self.default and runtime['incus_project'] == POOL,
                'only a disposable active clone of the fixture default may receive artifacts')
        inner, container = f'inner-{instance}', f'instance-{instance}'
        self.incus('storage', 'volume', 'create', POOL, inner, '--project', POOL)
        self.incus('storage', 'volume', 'snapshot', 'create', POOL, inner, 'proof', '--project', POOL)
        self.incus('config', 'device', 'add', container, 'proof-inner', 'disk', 'pool=' + POOL, 'source=' + inner,
                   'path=/mnt/orbit-proof', '--project', POOL)
        self.db(f"UPDATE instance_runtimes SET inner_volume='{inner}' WHERE instance_id={instance} AND clone_source_instance_id={self.default}")
        legacy, signed, marker, mirror = self.artifacts(instance)
        # mkdir, not install: install -d re-modes an existing folder, and the marker's is Caddy's 2775 hibernation folder.
        self.guest(self.node, 'mkdir', '-p', legacy, signed, str(Path(marker).parent))
        self.guest(self.node, 'touch', legacy + '/plan', signed + '/plan.json', marker)
        self.guest(self.node, 'sh', '-eu', '-c', 'if test ! -e "$1"; then git init --bare --quiet "$1"; fi', 'sh', mirror)

    def resources(self, instance):
        container, inner = f'instance-{instance}', f'inner-{instance}'
        running = [row['status'] for row in json.loads(self.incus('list', '--project', POOL, '--format=json')) if row['name'] == container]
        volumes = json.loads(self.incus('storage', 'volume', 'list', POOL, '--project', POOL, '--format=json'))
        owned = [f'{row["type"]}:{row["name"]}' for row in volumes if row['name'] in (container, inner)]
        snapshots = json.loads(self.incus('storage', 'volume', 'snapshot', 'list', POOL, inner, '--project', POOL, '--format=json')) if f'custom:{inner}' in owned else []
        acl = json.loads(self.incus('network', 'acl', 'list', '--project=default', '--format=json'))
        rules = self.guest(self.node, 'ufw', 'show', 'added').splitlines()
        paths = self.guest(self.node, 'sh', '-c', 'for path; do if test -e "$path"; then printf "%s\\n" "$path"; fi; done', 'sh', *self.artifacts(instance)).splitlines()
        return {'incus': running, 'volumes': sorted(owned), 'snapshots': [row['name'].removeprefix(inner + '/') for row in snapshots],
                'acl': [row['name'] for row in acl if row['name'] == container],
                'firewall': [f'{container}-t3' for rule in rules if f'comment \'orbit:{container}-' in rule], 'artifact_paths': paths}

    def removal(self, operation):
        return self.db(f'''SELECT r.id AS removal_id,r.status AS removal_status,o.lock_key,
            json_extract(o.input,'$.container_destroy.instance_id') AS instance,
            json_extract(o.input,'$.container_destroy.project') AS project,
            json_extract(o.input,'$.container_destroy.name') AS name,
            json_extract(o.input,'$.container_destroy.pool') AS pool,
            json_extract(o.input,'$.container_destroy.acl') AS acl,
            json_extract(o.input,'$.container_destroy.inner_volume') AS inner_volume,
            json_array_length(o.input,'$.direct_destroy.routes') AS routes,
            json_array_length(o.input,'$.direct_destroy.runtime.processes') AS processes,
            json_array_length(o.input,'$.direct_destroy.runtime.schedules') AS schedules,
            json_array_length(o.input,'$.direct_destroy.teardown[0].steps') AS teardown,
            json_array_length(o.input,'$.direct_destroy.database.connection_ids') AS connections,
            json_array_length(o.input,'$.direct_destroy.database.servers') AS servers,
            json_array_length(o.input,'$.direct_destroy.database.sqlite') AS sqlite
            FROM operations o JOIN instance_removals r ON r.id=json_extract(o.input,'$.removal_id') WHERE o.id={operation}''')[0]

    def discard_receipt(self, instance, key):
        """Drops the receipt of the removal's `discard`, a fenced write, at a fixed boundary: a unit of the legacy helper's name holds
        the write (the helper's own unit serializes it, retried every 250 ms for 10 s), the engine's consumer stops while the write is
        held, and only then the unit goes, so the receipt exists only once the consumer is down. The removal must keep its fence, then
        answer the resent `discard` from the Node journal."""
        path, holder = f'instances/{instance}', f'orbit-instance-power-{instance}'
        self.guest(self.node, 'systemd-run', f'--unit={holder}', '--collect', '--quiet', '/usr/bin/sleep', '60')
        try:
            started = time.monotonic()
            admitted = self.admitted('DELETE', path, {'force': True}, key)
            accepted_ms = round((time.monotonic() - started) * 1000)
            operation = int(admitted['id'])

            def published():
                rows = {row['name']: row for row in self.steps(operation)}
                return rows['discard'] if rows.get('discard', {}).get('first_order_expires_ms') else None

            dispatch = wait_for(published, f'Destroy {operation} did not publish its discard', 60, interval=0.05)
            self.systemctl('gateway', 'stop', ENGINE_UNIT)
            self.systemctl(self.node, 'stop', holder)
            queued = wait_for(lambda: self.helper('pending-order', self.node_id, operation, instance, 'discard', 'discard'),
                              f'Destroy {operation} had no signed discard on JetStream', 5)
            dropped = wait_for(lambda: self.helper('drop-receipt', self.node_id, operation, instance, 'discard', 'discard'),
                               f'Destroy {operation} did not leave the expected queued discard receipt', 20)
            held = self.removal(operation)
            runtime = self.runtime(instance)
            resources = self.resources(instance)
            denied = self.api('POST', path + '/wake', {})
            pending_replay = self.admitted('DELETE', path, {'force': True}, key)
            discard = next(row for row in self.steps(operation) if row['name'] == 'discard')
            require(not resources['incus'] and not resources['acl'] and not resources['firewall'] and runtime and runtime['status'] == 'removing'
                    and held['lock_key'] == f'instance:{instance}' and held['removal_status'] == 'removing'
                    and denied[2] == 'instance.lifecycle_busy' and pending_replay['id'] == operation
                    and pending_replay['status'] not in TERMINAL and discard['status'] != 'done',
                    f'Destroy {operation} did not keep its Gateway fence after the discard ran without a receipt')
            self.record('discarded-receipt', {'dispatch': dispatch, 'queued_signed_order': queued, 'dropped': dropped, 'removal': held, 'runtime': runtime,
                                             'resources': resources, 'wake_refusal': denied[2], 'request_to_202_ms': accepted_ms,
                                             'http_replay': {'id': pending_replay['id'], 'status': pending_replay['status']}})
            return admitted, accepted_ms
        finally:
            self.guest(self.node, 'sh', '-c', 'systemctl stop "$1" 2>/dev/null || :', 'sh', holder)
            self.systemctl('gateway', 'start', ENGINE_UNIT)

    def create_failed(self, name):
        """A clone whose create really fails: its default's seed snapshot is renamed away while the engine copies it, so the copy finds no
        source and the create fails with its Instance kept for a destroy. The snapshot gets its name back at once."""
        require(re.fullmatch('[a-z][a-z0-9-]{0,20}', name), 'invalid clone case')
        self.set_capability(True)
        seed = 'seed-' + self.runtime(self.default)['seed_commit']
        source, hidden = f'instance-{self.default}', 'proof-hidden-seed'
        self.incus('snapshot', 'rename', source, seed, hidden, '--project', POOL)
        try:
            admitted = self.admitted('POST', 'instances', {'project_id': self.project, 'node_id': self.node_id, 'name': name}, name + '-create')
            operation, instance = int(admitted['id']), int(admitted['target_id'])
            row = self.terminal(operation, expect='failed')
        finally:
            self.incus('snapshot', 'rename', source, hidden, seed, '--project', POOL)
        self.clones[name] = {'instance': instance, 'create': operation, 'failed_create': True}
        self.record(name + '-failed-create', {'operation': row, 'instance': instance, 'runtime': self.runtime(instance), 'resources': self.resources(instance)})

    def held_volume(self, name, instance, key):
        profile, inner = self.prefix + '-hold', f'inner-{instance}'
        self.incus('profile', 'create', profile, '--project', POOL)
        try:
            self.incus('profile', 'device', 'add', profile, 'hold', 'disk', 'pool=' + POOL, 'source=' + inner,
                       'path=/mnt/orbit-proof-hold', '--project', POOL)
            row = self.admitted('DELETE', f'instances/{instance}', {'force': True}, key + '-held')
            operation = int(row['id'])
            self.terminal(operation, expect='failed')
            summary, removal = self.operation(operation, 'engine'), self.removal(operation)
            resources, runtime = self.resources(instance), self.runtime(instance)
            failed = [row for row in summary['steps'] if row['status'] == 'failed']
            require(summary['error_code'] == 'instance.removal_incomplete' and [row['name'] for row in failed] == ['inner']
                    and any(item['record'] == 'done' and item['outcome']['status'] == 'failed' for item in summary['journal'])
                    and removal['removal_status'] == 'failed' and runtime['status'] == 'removing' and not resources['incus']
                    and resources['volumes'] == [f'custom:{inner}'] and resources['snapshots'] == ['proof']
                    # What main left after its inner volume refused: the ACL, the ufw rules and the Node files stay.
                    and resources['acl'] and resources['firewall'] and set(resources['artifact_paths']) == set(self.artifacts(instance)),
                    f'Destroy {operation} did not stop after deleting the container with an owned volume still held')
            self.record(name + '-after-delete', {'operation': summary, 'removal': removal, 'resources': resources, 'runtime': runtime})
            return removal
        finally:
            self.incus('profile', 'delete', profile, '--project', POOL)

    def legacy_rule(self, instance):
        """The rule old copies carry beside T3's own: T3's route rule turned into a deny from the task-VM network, commented
        `orbit:instance-<id>-t3-task-vms`, the shape every old copy kept. Its interfaces, address and port are the clone's own T3 rule's."""
        prefix = f'orbit:instance-{instance}-'
        lines = [shlex.split(line) for line in self.guest(self.node, 'ufw', 'show', 'added').splitlines() if line.startswith('ufw ')]
        own = [words[1:-2] for words in lines if words[-2:] == ['comment', prefix + 't3']]
        require(len(own) == 1 and own[0][:2] == ['route', 'allow'] and 'to' in own[0], f'Instance {instance} has no single T3 route rule to copy')
        words = own[0]
        interfaces = words[2:words.index('from') if 'from' in words else words.index('to')]
        return ['route', 'deny', *interfaces, 'from', LEGACY_TASK_VMS, *words[words.index('to'):]], prefix + 't3-task-vms'

    def unaddressable_rule(self, name, instance, key, sibling, legacy=False):
        """An extra owned rule that `ufw.rule.list` answers as unaddressable, a deny route rule from a network under the clone's prefix,
        as Instance 2243's legacy task-VM rule was (Op 38634), or with `legacy` that rule's own shape (legacy_rule). The destroy must
        refuse at `ruleplan` before its first change: only the read and the lists reach the Node, and the container stays present and
        running with all it owns. The rule then goes."""
        spec, comment = self.legacy_rule(instance) if legacy else (['route', 'deny', 'from', '192.0.2.0/24', 'to', 'any'], f'orbit:instance-{instance}-x')
        self.guest(self.node, 'ufw', *spec, 'comment', comment)
        try:
            before, sibling_before = self.resources(instance), self.resources(sibling)
            require(before['incus'] == ['Running'] and any(f"comment '{comment}'" in line for line in self.guest(self.node, 'ufw', 'show', 'added').splitlines()),
                    f'Instance {instance} did not run with its extra owned deny rule')
            row = self.admitted('DELETE', f'instances/{instance}', {'force': True}, key + '-unaddressable')
            operation = int(row['id'])
            terminal = self.terminal(operation, expect='failed')
            summary, removal = self.operation(operation, 'engine'), self.removal(operation)
            failed_step = self.db(f'SELECT failed_step FROM operations WHERE id={operation}')[0]['failed_step']
            resources, runtime = self.resources(instance), self.runtime(instance)
            sent = [row['name'] for row in summary['steps'] if row['target'] != 'gateway' and row['first_sent_ms'] is not None]
            failed = [row['name'] for row in summary['steps'] if row['status'] == 'failed']
            require(summary['error_code'] == 'instance.removal_incomplete' and failed == ['ruleplan'] and failed_step == 'Delete the container'
                    and set(sent) == {'read', 'volumes', 'rules'} and not summary['journal']
                    and removal['removal_status'] == 'failed' and removal['lock_key'] is None and runtime['status'] == 'removing'
                    # Nothing changed: the container still runs with its volume, snapshot, ACL, rules and files.
                    and resources == before and self.reachable(sibling) and self.resources(sibling) == sibling_before,
                    f'Destroy {operation} did not refuse the unaddressable rule at ruleplan before any change: sent {sent}, failed {failed}')
            self.record(name + ('-legacy-rule' if legacy else '-unaddressable-rule'),
                        {'rule': shlex.join([*spec, 'comment', comment]), 'operation': summary, 'terminal': terminal, 'failed_step': failed_step,
                         'removal': removal, 'before': before, 'after': resources, 'runtime': runtime, 'sent': sent})
            return removal
        finally:
            self.guest(self.node, 'sh', '-c', 'ufw "$@" >/dev/null 2>&1 || :', 'sh', 'route', 'delete', *spec[1:])

    def destroy(self, name, via, sibling, fault=None):
        require(via in ('engine', 'swamp') and (fault is None or (via == 'engine' and fault in ('receipt', 'held-volume', 'failed-create', 'unaddressable-rule',
                                                                                              'legacy-rule'))), 'invalid destroy case')
        failed_create = fault == 'failed-create'
        # A clone that owns a database: the Gateway, not the switch, sends its removal to Swamp, so the engine stays advertised.
        database = self.clones[name].get('database')
        require(not database or (via == 'swamp' and fault is None), 'a database-owning clone is destroyed on Swamp with no fault')
        require(failed_create == bool(self.clones[name].get('failed_create')), 'a failed-create destroy needs a clone whose create failed')
        instance, live_sibling = self.clones[name]['instance'], self.clones[sibling]['instance']
        require(self.reachable(live_sibling) and instance != live_sibling, 'the live sibling is not reachable before removal')
        sibling_resources = self.resources(live_sibling)
        advertised = self.set_capability(via == 'engine' or bool(database))
        if not failed_create:
            self.add_artifacts(instance)
        before = self.resources(instance)
        self.record(name + '-before-destroy', before)
        # The fixture: a running clone with its inner volume and snapshot, its ACL, its ufw rules (T3's route rule) and its files.
        require(failed_create or (before['incus'] == ['Running'] and f'container:instance-{instance}' in before['volumes']
                and f'custom:inner-{instance}' in before['volumes'] and before['snapshots'] == ['proof'] and before['acl'] and before['firewall']
                and set(before['artifact_paths']) == set(self.artifacts(instance))), f'Instance {instance} resource fixture is incomplete')
        path, key = f'instances/{instance}', name + '-destroy'
        count = self.db(f"SELECT count(*) AS total FROM operations WHERE kind='instance.destroy' AND target_id={instance}")
        refusal = self.api('DELETE', path, {}, name + '-no-force') if not failed_create else (409, None, 'instance.container_destroy_force_required')
        require(refusal[0] == 409 and refusal[2] == 'instance.container_destroy_force_required'
                and count == self.db(f"SELECT count(*) AS total FROM operations WHERE kind='instance.destroy' AND target_id={instance}")
                and self.resources(instance) == before, 'destroy without force did not refuse without effects')
        blocked = (self.held_volume(name, instance, key) if fault == 'held-volume'
                   else self.unaddressable_rule(name, instance, key, live_sibling, legacy=fault == 'legacy-rule') if fault in ('unaddressable-rule', 'legacy-rule')
                   else None)
        started = time.monotonic()
        if fault == 'receipt':
            admitted, accepted_ms = self.discard_receipt(instance, key)
        else:
            admitted = self.admitted('DELETE', path, {'force': True}, key)
            accepted_ms = round((time.monotonic() - started) * 1000)
        operation = int(admitted['id'])
        terminal = self.terminal(operation)
        elapsed = round((time.monotonic() - started) * 1000)
        summary = self.operation(operation, via)
        removal, after = self.removal(operation), self.resources(instance)
        owned = {'connections': 1, 'sqlite': 1} if database else {}
        require(all(removal[key] == owned.get(key, 0) for key in ('routes', 'processes', 'schedules', 'teardown', 'connections', 'servers', 'sqlite'))
                and (removal['instance'], removal['project'], removal['name'], removal['pool'], removal['acl'], removal['inner_volume'])
                == (instance, POOL, f'instance-{instance}', POOL, f'instance-{instance}', None if failed_create else f'inner-{instance}'),
                'admitted removal identity or scope changed')
        if blocked:
            require({field: value for field, value in removal.items() if field not in ('lock_key', 'removal_status')}
                    == {field: value for field, value in blocked.items() if field not in ('lock_key', 'removal_status')},
                    f'Destroy {operation} did not reuse the saved removal identity')
        require(terminal['result']['removed'] and removal['removal_status'] == 'completed' and removal['lock_key'] is None
                and not self.runtime(instance) and not any(after.values()) and self.reachable(live_sibling)
                and self.resources(live_sibling) == sibling_resources,
                f'Destroy {operation} did not remove only the target and release its fence')
        replay = self.admitted('DELETE', path, {'force': True}, key)
        require(replay['id'] == operation and replay['status'] == 'succeeded', 'same admission key did not return the terminal destroy after deletion')
        fresh = self.api('DELETE', path, {'force': True}, key + '-new-after-removal')
        require(fresh[0] == 404, 'a fresh admission of the deleted Instance did not refuse')
        if via == 'engine':
            steps = {row['name']: row for row in summary['steps']}
            # The bound steps follow the removal's plan: an inner volume's steps only with one, and exactly the steps its own reads made
            # unneeded done without an order (a stopped or absent container's stop, an absent one's delete, the unused slots).
            expected = {'read', 'check', 'guard', 'delete', 'acl', 'relist', 'verify', 'rules', 'ruleplan', 'discard', 'file-power'} | (
                {'volumes', 'plan', 'inner', 'build'} if removal['inner_volume'] else set())
            unsent = {name for name, row in steps.items() if row['target'] != 'gateway' and row['first_sent_ms'] is None and not row['on_failure']}
            skips = removal_skips(summary['steps'])
            require(all(row['status'] == 'done' for row in steps.values()) and expected <= set(steps)
                    and bool(removal['inner_volume']) == ('inner' in steps) and unsent == skips & set(steps)
                    and 'remove' not in steps and {row['action'] for row in steps.values()} <= self.REMOVAL_ACTIONS | {'instance.destroy_check'},
                    f'Destroy {operation} did not record each composed step done as its plan bound and skipped them: unsent {sorted(unsent)}, '
                    f'planned skips {sorted(skips & set(steps))}, steps {sorted(f"{name}:{row["status"]}" for name, row in steps.items())}')
            journal = summary['journal']
            opened = [item['operation'] for item in journal if item['record'] == 'open']
            require({item['action'] for item in journal} <= self.REMOVAL_ACTIONS and len(opened) == len(set(opened))
                    and all(item['outcome']['status'] in ('done', 'applied', 'output') for item in journal if item['record'] == 'done'),
                    f'Destroy {operation} journaled an action outside the catalogue, or ran a write twice')
            if fault == 'receipt':
                require(steps['discard']['sends'] >= 2 and sum(item['record'] == 'seen' and item['operation'] == f'{operation}:discard' for item in journal) >= 2
                        and opened.count(f'{operation}:discard') == 1,
                        f'Destroy {operation} did not redeliver the discard as a new signed order answered from the journal')
        else:
            native_done = {step['name'] for step in summary['native_steps'] if step['status'] == 'succeeded'}
            require({'Stop the container', 'Delete the container', 'Clean container files'} <= native_done,
                    f'Destroy {operation} did not complete the Swamp container removal phases')
        if database:
            # Nothing of the database is left: its connection row, nor its file at the Node-visible path the row recorded.
            left = self.db(f"SELECT count(*) AS total FROM database_connections WHERE id={database['connection']} OR owner_instance_id={instance}")[0]['total']
            on_node = self.node_has(database['path'])
            require(left == 0 and not on_node, f'Destroy {operation} left its owned database behind (rows {left}, Node file {bool(on_node)})')
        result = {'instance': instance, 'sibling': live_sibling, 'sibling_http_before_after': [200, 200],
                  'force_refusal': refusal[2], 'advertisement': advertised, 'before': before, 'after': after,
                  'operation': summary, 'removal': removal, 'http_replay': {'id': replay['id'], 'status': replay['status']},
                  'fresh_http_after_removal': {'status': fresh[0], 'code': fresh[2]},
                  'request_to_202_ms': accepted_ms, 'request_through_terminal_ms': elapsed}
        self.clones[name]['destroy_result'] = result
        self.record(name + '-destroy', result)

    def own_database(self, name):
        """Gives a clone an owned SQLite database in its checkout, as `database:create` leaves one: the file made inside the clone, and
        its connection row, owned by the clone, with the file's Node-visible path beneath the clone's `checkout_path`, as admission
        requires (DropOwnedDatabasesAction). The Node must see the file there. A removal that owns a database runs on Swamp."""
        instance = self.clones[name]['instance']
        checkout = self.db(f'SELECT checkout_path FROM instances WHERE id={instance}')[0]['checkout_path']
        require(isinstance(checkout, str) and checkout.startswith('/') and checkout != WORKSPACE, f'Instance {instance} has no Node-visible checkout path')
        path = checkout.rstrip('/') + '/' + SQLITE_FILE
        self.workspace(instance, f'mkdir -p "$(dirname {SQLITE_FILE})"; : > {SQLITE_FILE}')
        require(self.node_has(path), f'Instance {instance}: the Node does not see the SQLite file at {path}')
        self.db(f"""INSERT INTO database_connections (slug, driver, node_id, path, owner_instance_id, created_at, updated_at)
            VALUES ('{self.prefix}-{name}', 'sqlite', {self.node_id}, '{path}', {instance}, datetime('now'), datetime('now'))""")
        row = self.db(f"SELECT id FROM database_connections WHERE slug='{self.prefix}-{name}' AND owner_instance_id={instance}")
        require(len(row) == 1, f'Instance {instance} did not get its owned database')
        self.clones[name]['database'] = {'connection': row[0]['id'], 'path': path}
        self.record(name + '-database', {'instance': instance, 'connection': row[0]['id'], 'checkout_path': checkout, 'path': path,
                                         'in_clone': f'{WORKSPACE}/{SQLITE_FILE}'})

    def node_has(self, path):
        return bool(self.guest(self.node, 'sh', '-c', 'if test -e "$1"; then echo present; fi', 'sh', path))

    def in_clone(self, instance, *argv, user=None):
        prefix = ['runuser', '-u', user, '--'] if user else []
        return self.incus('exec', f'instance-{instance}', '--project', POOL, '--', *prefix, *argv)

    def hook_dir(self, instance):
        """The folder a hooked clone's hooks write to: on the Node, and bind-mounted at the same path inside the clone, so a hook
        that runs in either leaves its marker where the proof still reads it after the clone is gone."""
        return f'{HOOK_DIR}/{self.prefix}/{instance}'

    def hook_markers(self, instance):
        return self.guest(self.node, 'sh', '-c', 'if test -d "$1"; then find "$1" -type f -printf "%P\\n"; fi', 'sh', self.hook_dir(instance)).splitlines()

    def shape_state(self, instance):
        """What a reader must leave as it found it: the owners of the workspace and of `.git`, every file in `.git` not owned by
        `.git`'s owner, and any hook marker on the Node."""
        owners = self.in_clone(instance, 'stat', '-c', '%U %u', WORKSPACE, WORKSPACE + '/.git').splitlines()
        git_uid = owners[1].split()[1]
        strays = self.in_clone(instance, 'find', WORKSPACE + '/.git', '!', '-uid', git_uid, '-printf', '%u %P\\n').splitlines()
        return {'workspace_owner': owners[0], 'git_owner': owners[1], 'foreign_in_git': strays[:20], 'hook_markers': self.hook_markers(instance)}

    def shape(self, name, shape):
        """Gives a clone the shape of a real copy. `foreign-git`: `.git` owned by `orbit` (uid 1000) under the workspace `agent` owns,
        its group kept. `hooks`: the repository's local config sets `core.hooksPath` to a Vite+ hooks folder in the work tree, ignored by
        its own `.gitignore`, and `vp.hooks.*`; a script under every hook name writes a marker to the Node's hook folder (hook_dir),
        bind-mounted into the clone. The fixture proves the hooks armed and the marker seen on the Node: Git as `agent` runs one hook,
        the Node then holds its marker, which is removed."""
        require(shape in ('foreign-git', 'hooks'), 'invalid clone shape')
        instance = self.clones[name]['instance']
        state = self.shape_state(instance)
        require(state['workspace_owner'].split()[0] == 'agent' and not state['hook_markers'], f'Instance {instance} is not an agent-owned clean fixture')
        config = []
        if shape == 'foreign-git':
            require(state['workspace_owner'].split()[1] != str(ORBIT_UID), f'Instance {instance}: agent is uid {ORBIT_UID}, so `.git` cannot be foreign-owned')
            self.in_clone(instance, 'chown', '-R', str(ORBIT_UID), WORKSPACE + '/.git')
        else:
            folder = self.hook_dir(instance)
            self.guest(self.node, 'install', '-d', '-m', '1777', folder)
            self.incus('config', 'device', 'add', f'instance-{instance}', 'proof-hooks', 'disk', 'source=' + folder, 'path=' + folder, '--project', POOL)
            hook = f'#!/bin/sh\necho "$0 $(id -u)" >> {folder}/{HOOK_MARKER}\nexit 1\n'
            self.workspace(instance, 'mkdir -p .vite-hooks/_; printf "*\\n" > .vite-hooks/_/.gitignore; '
                           f'for hook in {" ".join(HOOKS)}; do printf %s {shlex.quote(hook)} > ".vite-hooks/_/$hook"; chmod 0755 ".vite-hooks/_/$hook"; done; '
                           'git config core.hooksPath .vite-hooks/_; git config vp.hooks.enabled true; git config vp.hooks.dir .vite-hooks')
            self.workspace(instance, 'git hook run --ignore-missing pre-commit || :')
            require(self.hook_markers(instance) == [HOOK_MARKER], f'Instance {instance}: Git as agent did not run the fixture hook, or the Node did not see its marker')
            self.guest(self.node, 'rm', '-f', f'{folder}/{HOOK_MARKER}')
            config = self.in_clone(instance, 'git', '-C', WORKSPACE, 'config', '--local', '--get-regexp', r'^(core\.hookspath|vp\.hooks\.)', user='agent').splitlines()
        shaped = self.shape_state(instance)
        require(not shaped['hook_markers'] and (shape != 'foreign-git' or (shaped['git_owner'].split()[1] == str(ORBIT_UID) and not shaped['foreign_in_git'])),
                f'Instance {instance} did not take the {shape} shape: {shaped}')
        self.clones[name]['shape'] = {'shape': shape, 'state': shaped, 'config': config}
        self.record(name + '-shape', {'instance': instance, **self.clones[name]['shape']})

    def hooks_unrun(self, name):
        """After a hooked clone's removal: its armed hook folder on the Node, which outlives the clone, still exists, can be read and
        holds no marker. A folder that is gone or cannot be read proves nothing, so it fails the case."""
        instance = self.clones[name]['instance']
        require(self.clones[name].get('shape', {}).get('shape') == 'hooks', f'{name} is not a hooked clone')
        require(self.runtime(instance) is None, f'{name} is not removed yet')
        folder = self.hook_dir(instance)
        status, *markers = (self.guest(self.node, 'sh', '-c', 'if ! test -d "$1"; then echo missing; '
                                       'elif ! found=$(find "$1" -type f -printf "%P\\n"); then echo unreadable; '
                                       'else echo readable; printf "%s" "$found"; fi', 'sh', folder) or 'missing').splitlines()
        content = self.guest(self.node, 'cat', f'{folder}/{HOOK_MARKER}') if status == 'readable' and markers else ''
        self.record(name + '-hooks-after-removal', {'instance': instance, 'folder': folder, 'folder_status': status, 'markers': markers,
                                                    'content': content})
        require(status == 'readable', f'the hook folder {folder} of {name} is {status} after its removal, so it proves no hook unrun')
        require(not markers, f'a hook ran for {name} through its removal: {content}')
        return markers

    def switch_reader(self, via):
        """The Node reports the composed read (`composed`), only `instance.work_read` (`work_read`), or neither, so the Gateway reads
        over SSH (`ssh`); the switch always writes and waits for the report."""
        self.capability = self.composed_state = None
        return self.set_capability(False) if via == 'ssh' else self.set_composed(via == 'composed')

    def set_composed_removal(self):
        """The Node reports the composed read and the removal's primitives, and not `instance.work_read`: the Gateway's read is the
        composed one, while a destroy can still run on the engine."""
        self.capability = self.composed_state = None
        self.put(self.node, '/etc/orbit/executor/enabled', self.COMPOSED_FAMILIES + 'firewall\n' + self.FAMILIES)
        self.guest(self.node, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
        self.systemctl(self.node, 'restart', EXECUTOR_UNIT)

        def advertised():
            found = self.helper('capabilities', self.node_id)
            actions, features = found['actions'], found.get('features', [])
            return found if ('instance.work_read' not in actions and all(action in actions for action in (*self.COMPOSED, *self.REMOVAL_ALSO))
                             and all(feature in features for feature in self.GIT_FEATURES)) else None

        return wait_for(advertised, 'executor did not advertise the composed read with the removal primitives', 15)

    def enable_conn(self):
        code, extensions, error = self.api('GET', 'extensions')
        require(code == 200 and isinstance(extensions.get('conn'), bool), f'could not read the extension switches: HTTP {code} {error}')
        if not extensions['conn']:
            self.conn_before = False
            code, row, error = self.api('POST', 'extensions/conn/enable', {})
            require(code == 200 and row['enabled'], f'could not enable the Conn extension: HTTP {code} {error}')

    def work_shapes(self, names):
        """Each shaped clone read through Conn's GET .../work by the composed read, by `instance.work_read` and over SSH, clean, dirty
        (a tracked edit and an untracked file, made without writing `.git`) and clean again: the three answer alike, never `unknown`
        or `not_a_repository`, each read takes the path it names on the bus, and every shape is as it was, no hook marker included."""
        clones = {name: self.clones[name]['instance'] for name in names}
        require(all(self.clones[name].get('shape') for name in names), 'work_shapes reads shaped clones only')
        self.enable_conn()
        before = {name: self.shape_state(instance) for name, instance in clones.items()}
        self.watch_reads()
        # No Git as agent: a `.git` that orbit owns is not agent's to read. In the clean checkout every top-level file is tracked.
        tracked = 'f=$(find . -maxdepth 1 -type f ! -name ".*" | sort | head -n 1); test -n "$f"; '
        states = (('clean', None, 'clean'),
                  ('dirty', tracked + 'cp "$f" /tmp/orbit-proof-tracked; printf "proof\\n" >> "$f"; printf "proof\\n" > orbit-proof-untracked.txt', 'dirty'),
                  ('clean again', tracked + 'cp /tmp/orbit-proof-tracked "$f"; rm orbit-proof-untracked.txt /tmp/orbit-proof-tracked', 'clean'))
        rows = []
        try:
            for label, change, expect in states:
                if change:
                    for instance in clones.values():
                        self.workspace(instance, change)
                reads = {name: {} for name in clones}
                for via in ('composed', 'work_read', 'ssh'):
                    self.switch_reader(via)
                    for name, instance in clones.items():
                        started = int(time.time() * 1000)
                        code, answer, error, wall = self.conn('GET', f'instances/{instance}/work')
                        ended = int(time.time() * 1000)
                        require(code == 200 and answer['instance_id'] == instance, f'{name} {label} via {via}: HTTP {code} {error.get("code")}')
                        orders, replies = self.reads_between(instance, started, ended)
                        actions = sorted({order['action'] for order in orders})
                        fresh = self.fresh_read(instance, orders, replies)
                        held = (actions == [] if via == 'ssh' else actions == ['instance.work_read'] if via == 'work_read'
                                else set(actions) <= set(self.COMPOSED))
                        held = held and (via == 'ssh' or (fresh or {}).get('reader') == via)
                        require(held, f'{name} {label}: the {via} read sent {actions}')
                        reads[name][via] = {'answer': {key: value for key, value in answer.items() if key not in ('read_at', 'duration_ms')},
                                            'actions': actions, 'wall_ms': wall, 'duration_ms': answer['duration_ms']}
                for name, row in reads.items():
                    answers = [row[via]['answer'] for via in ('composed', 'work_read', 'ssh')]
                    if not all(answer == answers[0] for answer in answers):
                        self.record(f'{name}-shape-disagreement', {'state': label, 'reads': row})
                    require(all(answer == answers[0] for answer in answers), f'{name} {label}: the readers disagree')
                    require(answers[0]['state'] == expect and answers[0]['reason'] is None,
                            f'{name} {label}: read {answers[0]["state"]}/{answers[0]["reason"]}, expected {expect}')
                rows.append({'state': label, 'reads': reads})
        finally:
            self.stop_watch()
        after = {name: self.shape_state(instance) for name, instance in clones.items()}
        require(after == before, f'a read changed a shaped clone: {before} -> {after}')
        self.record('work-read-shapes', {'clones': clones, 'shapes': {name: self.clones[name]['shape'] for name in names},
                                         'before': before, 'after': after, 'states': rows})

    def reads_between(self, instance, started, ended):
        """The signed orders for the clone or its Node sent inside [started, ended] (epoch ms), and the replies to them."""
        time.sleep(WORK_REPLY_GRACE)
        with self.bus_lock:
            orders = [event for event in self.bus if event['event'] == 'order' and started <= event['at_ms'] <= ended
                      and event['target'] in (str(instance), str(self.node_id))]
            sends = {order['send'] for order in orders}
            replies = [event for event in self.bus if event['event'] == 'reply' and event['send'] in sends]
        return orders, replies

    def fresh_read(self, instance, orders, replies):
        """Which signed reader read the clone afresh, from the bus: an answered `git.worktree.read` that names the clone's container
        (the composed read) or an answered `instance.work_read` for the clone (the predating read). A `file.read` alone, or a read of
        another clone, is no fresh read of this one. None when neither was sent and answered."""
        answered = {reply['send'] for reply in replies if reply.get('status') == 'output'}
        for reader, action, own in (('composed', 'git.worktree.read', lambda order: order.get('at') == f'instance-{instance}'),
                                    ('work_read', 'instance.work_read', lambda order: order['target'] == str(instance))):
            mine = [order for order in orders if order['action'] == action and own(order) and order['send'] in answered]
            if mine:
                sends = {order['send'] for order in mine}
                return {'reader': reader, 'orders': [order['action'] for order in mine], 'answered': True,
                        'reply_states': [reply['state'] for reply in replies if reply['send'] in sends and reply.get('state')]}
        return None

    def conn_destroy(self, name, sibling, reader='default'):
        """Conn's Remove of a clean shaped clone. The unacknowledged POST must send its own work read, which the bus shows, by the
        reader the Gateway picks (`default`: the Node reports `instance.work_read`, which main prefers) or, with `composed`, by the
        composed read on a Node that does not report `instance.work_read`. That read must answer clean, so the POST admits the forced
        destroy, which must remove the clone, on the engine or on Swamp, as the Gateway decides, beside an unaffected sibling. A
        hooked clone's hook folder on the Node must then hold no marker."""
        require(reader in ('default', 'composed'), 'invalid Conn destroy reader')
        instance, live = self.clones[name]['instance'], self.clones[sibling]['instance']
        require(self.clones[name].get('shape') and self.reachable(live), f'{name} is no shaped clone beside a live sibling')
        self.enable_conn()
        sibling_resources = self.resources(live)
        if reader == 'composed':
            advertised = self.set_composed_removal()
        else:
            self.capability = self.composed_state = None
            advertised = self.set_capability(True)
        state, before = self.shape_state(instance), self.resources(instance)
        require(state == self.clones[name]['shape']['state'] and before['incus'] == ['Running'], f'{name} is not the running shaped clone it was')
        self.watch_reads()
        try:
            started_ms, started = int(time.time() * 1000), time.monotonic()
            code, row, error, wall = self.conn('POST', f'instances/{instance}/destroy', {'acknowledge_unsaved': False}, name + '-conn-destroy')
            orders, replies = self.reads_between(instance, started_ms, int(time.time() * 1000))
        finally:
            self.stop_watch()
        read = self.fresh_read(instance, orders, replies)
        self.record(name + '-conn-destroy-read', {'instance': instance, 'reader_asked': reader, 'http': code, 'error': error, 'read': read,
                                                  'orders': [{'action': order['action'], 'target': order['target']} for order in orders]})
        require(read and read['answered'] and (reader != 'composed' or read['reader'] == 'composed')
                and (read['reader'] != 'work_read' or (read['reply_states'] and set(read['reply_states']) == {'clean'})),
                f'Conn destroy POST of {name} did not send its own answered work read by the {reader} reader: {read}')
        require(code == 202, f'Conn destroy of the shaped {name}: HTTP {code} {error.get("code")} {error.get("details")}')
        # A 202 to the unacknowledged POST is the read's clean answer: any other answer refuses with instance.unsaved_work.
        read['answer'] = 'clean'
        operation = int(row['id'])
        terminal = self.terminal(operation)
        via = 'engine' if self.db(f"SELECT json_extract(state,'$.swamp_run_id') AS run FROM operations WHERE id={operation}")[0]['run'] == f'engine-{operation}' else 'swamp'
        summary, removal, after = self.operation(operation, via), self.removal(operation), self.resources(instance)
        require(terminal['result']['removed'] and removal['removal_status'] == 'completed' and not self.runtime(instance) and not any(after.values())
                and self.reachable(live) and self.resources(live) == sibling_resources,
                f'Conn destroy {operation} of the shaped {name} did not remove only the target')
        markers = self.hooks_unrun(name) if self.clones[name]['shape']['shape'] == 'hooks' else None
        self.record(name + '-conn-destroy', {'instance': instance, 'shape': self.clones[name]['shape'], 'advertisement': advertised, 'read': read,
                                             'via': via, 'request_to_202_ms': wall, 'request_through_terminal_ms': round((time.monotonic() - started) * 1000),
                                             'before': before, 'after': after, 'operation': summary, 'removal': removal, 'hook_markers': markers})

    def compare(self, engine, swamp):
        comparison = {key: {'create': self.clones[name]['create_result']['request_through_create_ms'],
                            'ready': self.clones[name]['create_result']['request_through_ready_ms'],
                            'destroy': self.clones[name]['destroy_result']['request_through_terminal_ms']}
                      for key, name in (('engine', engine), ('swamp', swamp))}
        comparison['swamp_minus_engine_ms'] = {phase: comparison['swamp'][phase] - comparison['engine'][phase] for phase in comparison['engine']}
        signed = self.clones[engine]['destroy_result']['operation']
        legacy = self.clones[swamp]['destroy_result']['operation']
        first, last = signed['steps'][0], max(signed['steps'], key=lambda row: row['done_ms'] or 0)
        node_start_ms = min(entry['at_ms'] for entry in signed['journal'] if entry['record'] == 'done')
        comparison['signed_destroy_ms'] = {'send_to_node_start': node_start_ms - first['first_sent_ms'],
                                           'send_to_gateway_done': last['done_ms'] - first['first_sent_ms']}
        comparison['swamp_gateway_start_ms'] = legacy['dispatch_timing']
        named = {'Prepare container removal', 'Stop the container', 'Delete the container', 'Read container removal', 'Clean container files'}
        comparison['swamp_destroy_steps_ms'] = {
            row['name']: round((datetime.fromisoformat(row['finished_at']) - datetime.fromisoformat(row['started_at'])).total_seconds() * 1000)
            for row in legacy['native_steps'] if row['name'] in named and row['started_at'] and row['finished_at']}
        self.record('comparison', comparison)

    def conn(self, method, path, body=None, key=None):
        """A Conn call as Conn's Remove makes it, from the outer operator Node that has access to app-dev; the answer, its HTTP code
        and its wall time."""
        argv = ['curl', '--noproxy', '*', '--silent', '--show-error', '--max-time', '20', '--cacert', self.ca_path, '--request', method,
                '--write-out', '\n%{http_code} %{time_total}', f'https://{self.gateway_address}/api/v1/conn/{path}']
        if body is not None:
            argv += ['--header', 'Content-Type: application/json', '--data', json.dumps(body)]
        if key is not None:
            argv += ['--header', 'Idempotency-Key: ' + self.prefix + '-' + key]
        result = subprocess.run(argv, capture_output=True, text=True, timeout=25)
        require(result.returncode == 0, f'{method} conn/{path}: curl failed ({result.returncode})')
        payload, status = result.stdout.rsplit('\n', 1)
        code, seconds = status.split()
        answer = json.loads(payload)
        return int(code), answer.get('data'), answer.get('error') or {}, round(float(seconds) * 1000)

    def workspace(self, instance, script):
        """Changes the clone's workspace as its user would: Git as `agent` inside the container."""
        self.incus('exec', f'instance-{instance}', '--project', POOL, '--', 'runuser', '-u', 'agent', '--', 'sh', '-eu', '-c',
                   'cd /srv/workspace; ' + script)

    def executor_cpu(self):
        """CPU time of the executor's unit, its children included: the signed read's Git runs there, the SSH reader's in an SSH session."""
        return int(self.systemctl(self.node, 'show', '-p', 'CPUUsageNSec', '--value', EXECUTOR_UNIT)) // 1_000_000

    def watch_reads(self):
        """Starts the bus watcher on the Gateway: every signed read order to app-dev and every reply, one JSON line each, kept in
        `self.bus` with the Gateway's clock (the guests share the host's clock)."""
        self.bus, self.bus_lock = [], threading.Lock()
        guest = self.run.fleet.nodes['gateway']['instance']
        self.watcher = subprocess.Popen(['incus', 'exec', guest, '--', 'runuser', '-u', 'orbit', '--', 'php', self.guest_helper, 'watch-reads',
                                         str(self.node_id), str(WORK_WATCH_SECONDS)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        require(self.watcher.stdout.readline().strip() == 'ready', 'the bus watcher did not start')

        def follow():
            for line in self.watcher.stdout:
                if line.startswith('{'):
                    with self.bus_lock:
                        self.bus.append(json.loads(line))

        threading.Thread(target=follow, daemon=True).start()

    def stop_watch(self):
        if getattr(self, 'watcher', None) is not None:
            self.watcher.terminate()
            self.watcher.wait(10)
            self.guest('gateway', 'sh', '-c', 'pkill -f "clone-lifecycle[.]php watch-reads" || :')
            self.watcher = None

    def bus_between(self, instance, started, ended):
        """The orders for `instance` sent inside [started, ended] (epoch ms) and the replies to them, the last replies included."""
        time.sleep(WORK_REPLY_GRACE)
        with self.bus_lock:
            orders = [event for event in self.bus if event['event'] == 'order' and event['target'] == str(instance) and started <= event['at_ms'] <= ended]
            inboxes = {event['send'] for event in orders}
            replies = [event for event in self.bus if event['event'] == 'reply' and event['send'] in inboxes]
        return orders, replies

    def timed(self, method, instance, path, body=None, key=None):
        """A Conn call with the signed reads it caused: (code, data, error, wall_ms, orders, replies)."""
        started = int(time.time() * 1000)
        answer = self.conn(method, path, body, key)
        return (*answer, *self.bus_between(instance, started, int(time.time() * 1000)))

    def attributed(self, via, answer, orders, replies):
        """Which reader served a read, from the bus alone: a signed read has its executor order and a reply with this state; the
        SSH reader sends none. Raises when the read did not take the path `via` names."""
        if via == 'ssh':
            require(not orders, f'an SSH read sent {len(orders)} signed orders')
            return {'reader': 'ssh', 'orders': 0}
        answered = [reply for reply in replies if reply['status'] == 'output' and reply['state'] == answer['state']]
        require(orders and all(order['action'] == 'instance.work_read' for order in orders) and answered,
                f'a signed read has no executor order and reply ({len(orders)} orders, {len(replies)} replies)')
        return {'reader': 'executor', 'orders': len(orders), 'nonces': [order['nonce'] for order in orders],
                'reply_state': answered[-1]['state']}

    def work_read(self, instance, via):
        """One GET .../work on the path `via` names; the answer, its wall time, its bus attribution and the executor's CPU ms."""
        self.set_capability(via == 'engine')
        before = self.executor_cpu()
        code, answer, error, wall, orders, replies = self.timed('GET', instance, f'instances/{instance}/work')
        require(code == 200 and answer['instance_id'] == instance, f'work read of {instance} via {via}: HTTP {code} {error.get("code")}')
        return answer, wall, self.attributed(via, answer, orders, replies), self.executor_cpu() - before

    def operations_of(self, instance):
        return self.db(f"SELECT count(*) AS total FROM operations WHERE kind='instance.destroy' AND target_id={instance}")

    def refused_post(self, instance, key, expect, reason=None, details=None):
        """An unacknowledged destroy POST that no GET just before it answered: its own fresh signed read must refuse it."""
        held = self.operations_of(instance)
        code, _data, error, wall, orders, replies = self.timed('POST', instance, f'instances/{instance}/destroy', {'acknowledge_unsaved': False}, key)
        found = error.get('details') or {}
        require(code == 409 and error.get('code') == 'instance.unsaved_work' and found.get('state') == expect and found.get('reason') == reason
                and all(found.get(field) == value for field, value in (details or {}).items())
                and held == self.operations_of(instance) and self.runtime(instance)['status'] == 'active',
                f'the unacknowledged destroy ({expect}/{reason}) did not refuse with a fresh read and no Operation (HTTP {code} {error.get("code")})')
        return {'code': code, 'error': error.get('code'), 'details': found, 'wall_ms': wall,
                'read': self.attributed('engine', found, orders, replies)}

    def work(self, name, quiet):
        """The workspace work read (docs/cli/instance/container/work-read-engine.mmd) on running, dirty, stopped and asleep clones
        through Conn's own calls: each state read by the signed executor read and by today's SSH reader, which must agree. The bus
        watcher attributes every read to its reader."""
        instance, clean = self.clones[name]['instance'], self.clones[quiet]['instance']
        states, reads, posts = [], {'engine': [], 'ssh': []}, {}
        code, extensions, error = self.api('GET', 'extensions')
        require(code == 200 and isinstance(extensions.get('conn'), bool), f'could not read the extension switches: HTTP {code} {error}')
        if not extensions['conn']:
            # Owned before the call: a lost answer still leaves cleanup to put the switch back to what it found.
            self.conn_before = False
            code, row, error = self.api('POST', 'extensions/conn/enable', {})
            require(code == 200 and row['enabled'], f'could not enable the Conn extension: HTTP {code} {error}')
        self.watch_reads()

        def both(label, expect, reason=None):
            row = {'state': label}
            for via in ('engine', 'ssh'):
                answer, wall, path, cpu = self.work_read(instance, via)
                row[via] = {'answer': answer, 'wall_ms': wall, 'path': path, 'executor_cpu_ms': cpu}
            engine, ssh = ({key: value for key, value in row[via]['answer'].items() if key not in ('read_at', 'duration_ms')} for via in ('engine', 'ssh'))
            if engine != ssh:
                self.record('work-read-disagreement', {'state': label, 'engine': engine, 'ssh': ssh})
            require(engine == ssh, f'{label}: the executor and SSH readers disagree on {sorted(key for key in engine if engine[key] != ssh.get(key))}')
            require(engine['state'] == expect and engine['reason'] == reason, f'{label}: read {engine["state"]}/{engine["reason"]}, expected {expect}/{reason}')
            require(row['engine']['executor_cpu_ms'] >= WORK_CPU_MS > row['ssh']['executor_cpu_ms'],
                    f'{label}: the read did not take the path it names (executor CPU ms: signed {row["engine"]["executor_cpu_ms"]}, SSH {row["ssh"]["executor_cpu_ms"]})')
            states.append(row)
            return engine

        both('clean', 'clean')
        for via in ('engine', 'ssh'):
            self.set_capability(via == 'engine')
            for _ in range(WORK_SAMPLES):
                code, answer, _error, wall, orders, replies = self.timed('GET', instance, f'instances/{instance}/work')
                require(code == 200 and answer['state'] == 'clean', f'latency sample via {via} was not clean')
                reads[via].append({'wall_ms': wall, 'duration_ms': answer['duration_ms'], 'path': self.attributed(via, answer, orders, replies)})
        edits = {
            'tracked edit': ('f=$(git ls-files | head -n 1); printf "proof\\n" >> "$f"', 'git checkout -- "$(git ls-files | head -n 1)"'),
            'untracked file': ('printf "proof\\n" > orbit-proof-untracked.txt', 'rm orbit-proof-untracked.txt'),
            'stash': ('f=$(git ls-files | head -n 1); printf "proof\\n" >> "$f"; git stash push --quiet', 'git stash drop --quiet'),
            'new branch': ('git branch orbit-proof; git -c user.name=proof -c user.email=proof@invalid commit-tree -m proof "$(git rev-parse HEAD^{tree})" -p HEAD'
                           ' | xargs git update-ref refs/heads/orbit-proof', 'git branch -D --quiet orbit-proof'),
        }
        for label, (change, undo) in edits.items():
            self.workspace(instance, change)
            both(label, 'dirty')
            self.workspace(instance, undo)
            both(label + ' undone', 'clean')

        # The POST reads afresh: the last GET read clean, the workspace turns dirty, and the POST alone sees it.
        self.set_capability(True)
        self.workspace(instance, edits['untracked file'][0])
        posts['dirty after a clean read'] = self.refused_post(instance, name + '-unacknowledged-dirty', 'dirty',
                                                              details={'untracked': {'count': 1, 'names': ['orbit-proof-untracked.txt']}})
        dirty = both('dirty, running', 'dirty')

        # A lost reply: the executor sleeps through the first send's wait, the Gateway sends again with a fresh nonce, and the
        # second reply answers within the request's one budget. No SSH: the bus carries both orders.
        self.set_capability(True)
        self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
        outcome, started = {}, int(time.time() * 1000)

        def request():
            outcome['answer'] = self.conn('GET', f'instances/{instance}/work')

        caller = threading.Thread(target=request)
        caller.start()
        try:
            def second_send():
                with self.bus_lock:
                    sent = [event for event in self.bus if event['event'] == 'order' and event['target'] == str(instance) and event['at_ms'] >= started]
                return sent if len(sent) >= 2 else None

            wait_for(second_send, 'the Gateway did not send the read again after a lost reply', 6, 0.02)
        finally:
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
            caller.join(25)
        code, retried, error, wall = outcome['answer']
        orders, replies = self.bus_between(instance, started, int(time.time() * 1000))
        first, second = (orders + [{}, {}])[:2]
        late = [reply for reply in replies if first and reply['send'] == first['send']]
        second_replies = [reply for reply in replies if second and reply['send'] == second['send']]
        answered = [reply for reply in second_replies if reply['status'] == 'output']
        # Each predicate by name, so a failure says which one held and keeps the second send's reply, budget and timing.
        checks = {
            'http 200': code == 200,
            'answer dirty': isinstance(retried, dict) and (retried.get('state'), retried.get('reason')) == ('dirty', None),
            'two orders': len(orders) == 2,
            'fresh nonce': bool(first and second) and first.get('nonce') != second.get('nonce'),
            'second after the first wait': bool(first and second) and second['at_ms'] - first['at_ms'] >= 2000,
            'second answered dirty': bool(answered) and answered[0]['state'] == 'dirty',
            'inside the request': wall < WORK_REQUEST_MS,
            'second budget smaller': bool(first and second) and (second.get('budget_ms') or 0) < (first.get('budget_ms') or 0),
        }
        failed = [name for name, held in checks.items() if not held]
        if failed:
            self.record('work-read-lost-reply-failure', {'failed': failed, 'http': code, 'error': error, 'answer': retried, 'wall_ms': wall,
                                                         'orders': orders, 'replies': replies,
                                                         'second': {'state': second_replies[0]['state'] if second_replies else None,
                                                                    'status': second_replies[0]['status'] if second_replies else None,
                                                                    'budget_ms': second.get('budget_ms'),
                                                                    'sent_after_first_ms': second['at_ms'] - first['at_ms'] if first and second else None,
                                                                    'reply_after_send_ms': second_replies[0]['at_ms'] - second['at_ms'] if second_replies else None}})
        require(not failed, f'a lost first reply was not read again with a fresh nonce inside the budget: {", ".join(failed)} '
                f'(HTTP {code}, {len(orders)} orders, {wall} ms)')
        lost_reply = {'answer': retried, 'wall_ms': wall, 'orders': orders, 'replies': replies,
                      'first_reply_after_its_wait_ms': (late[0]['at_ms'] - first['at_ms']) if late else None}

        # A read that the executor cannot answer at all is `unknown` `timeout`, never a guess and never SSH.
        self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
        try:
            code, stalled, error, stalled_wall, stalled_orders, _replies = self.timed('GET', instance, f'instances/{instance}/work')
        finally:
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
        require(code == 200 and (stalled['state'], stalled['reason']) == ('unknown', 'timeout') and stalled_wall < WORK_REQUEST_MS + 2000 and len(stalled_orders) == 2,
                'a stalled executor did not give unknown/timeout after two sends within the read budget')

        self.incus('stop', f'instance-{instance}', '--project', POOL)
        both('stopped', 'unknown', 'stopped')
        self.set_capability(True)
        posts['stopped'] = self.refused_post(instance, name + '-unacknowledged-stopped', 'unknown', 'stopped')
        self.incus('start', f'instance-{instance}', '--project', POOL)
        wait_for(lambda: self.reachable(instance), f'Instance {instance} did not come back after its start', 90, 1)
        both('started again', 'dirty')
        self.set_capability(True)
        slept = self.admitted('POST', f'instances/{instance}/sleep', {}, name + '-sleep')
        sleep_row = self.terminal(int(slept['id']))

        def container():
            return [row['status'] for row in json.loads(self.incus('list', '--project', POOL, '--format=json')) if row['name'] == f'instance-{instance}']

        slept_container = container()
        asleep = both('asleep', 'unknown', 'asleep')
        self.set_capability(True)
        posts['asleep'] = self.refused_post(instance, name + '-unacknowledged-asleep', 'unknown', 'asleep')
        require(container() == slept_container and 'Running' not in slept_container, f'reading an asleep clone woke it ({slept_container} -> {container()})')

        removals = {}
        for label, target, body in (('clean, unacknowledged', clean, {'acknowledge_unsaved': False}),
                                    ('asleep dirty, acknowledged', instance, {'acknowledge_unsaved': True})):
            code, row, error, _wall, orders, replies = self.timed('POST', target, f'instances/{target}/destroy', body, f'{target}-destroy')
            require(code == 202, f'{label} destroy: HTTP {code} {error.get("code")}')
            read = self.attributed('engine', {'state': 'clean'}, orders, replies) if body['acknowledge_unsaved'] is False else None
            require(body['acknowledge_unsaved'] or read, f'{label} destroy was admitted without a fresh read')
            require(not body['acknowledge_unsaved'] or not orders, f'{label} destroy read the workspace')
            removals[label] = {'operation': int(row['id']), 'status': self.terminal(int(row['id']))['status'], 'read': read}
            require(self.runtime(target) is None, f'{label} destroy left the Instance')
        self.stop_watch()

        def p50(values):
            ordered = sorted(values)
            return ordered[len(ordered) // 2] if len(ordered) % 2 else (ordered[len(ordered) // 2 - 1] + ordered[len(ordered) // 2]) / 2

        latency = {via: {'samples': len(rows), 'attributed': sorted({row['path']['reader'] for row in rows}),
                         'p50_wall_ms': p50([row['wall_ms'] for row in rows]), 'p50_read_ms': p50([row['duration_ms'] for row in rows]),
                         'reads': rows} for via, rows in reads.items()}
        self.record('work-read', {'instance': instance, 'quiet': clean, 'states': states, 'latency': latency, 'posts': posts,
                                  'dirty_details': dirty, 'lost_reply': lost_reply,
                                  'stalled_executor': {'answer': stalled, 'wall_ms': stalled_wall, 'orders': stalled_orders},
                                  'sleep': {'operation': sleep_row['id'], 'status': sleep_row['status'], 'answer': asleep, 'container': slept_container},
                                  'removals': removals})

    # The catalogue reads of the composed workspace read and the families that hold them (docs/reference/gateway-engine.md#the-workspace-read).
    COMPOSED = ('file.read', 'git.history.read', 'git.worktree.read', 'incus.instance.read')
    COMPOSED_FAMILIES = 'git\nhost\nincus\n'
    # The git features the Gateway's composed read requires: Git inside a copy trusts the order's own path (`safe.directory`), and
    # reads a copy whose configuration sets a key every call overrides, such as Vite+'s `core.hooksPath`.
    GIT_FEATURES = ('git.at_safe_directory', 'git.at_overridden_keys')

    def set_composed(self, enabled):
        """The Node reports the composition without `instance.work_read` (its families on, the instance family off), or only the
        predating `instance.work_read`; waits for the report. The Gateway prefers `instance.work_read` wherever a Node reports it, so
        only a Node without it takes the composed path. The executor restarts only when the switch changes, and the next read is
        marked as the first after that start (`cold`)."""
        if getattr(self, 'composed_state', None) is enabled:
            return None
        self.composed_state, self.cold, self.restarted_at = enabled, True, int(time.time() * 1000)
        self.put(self.node, '/etc/orbit/executor/enabled', (self.COMPOSED_FAMILIES if enabled else self.FAMILY + '\n') + self.FAMILIES)
        self.guest(self.node, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
        self.systemctl(self.node, 'restart', EXECUTOR_UNIT)
        self.capability = None

        def advertised():
            # Composed: every catalogue read and both git features, which the Gateway requires to compose, and no
            # `instance.work_read`, which it would prefer. Old: `instance.work_read` and none of the catalogue reads.
            found = self.helper('capabilities', self.node_id)
            actions, features = found['actions'], found.get('features', [])
            held = (('instance.work_read' in actions) is not enabled and all((action in actions) is enabled for action in self.COMPOSED)
                    and (not enabled or all(feature in features for feature in self.GIT_FEATURES)))
            return found if held else None

        return wait_for(advertised, f'executor did not advertise the composed read ({enabled})', 15)

    def work_compose(self, name, sibling):
        """The composed workspace read against the predating `instance.work_read` on the same copy, through Conn's GET .../work: clean,
        behind main, with local work and with names that are not UTF-8. Both answers must be equal, the composed read must send only
        catalogue reads and the old one only `instance.work_read` (the bus watcher sees every order), and a sibling reads as before."""
        instance, other = self.clones[name]['instance'], self.clones[sibling]['instance']
        code, extensions, error = self.api('GET', 'extensions')
        require(code == 200 and isinstance(extensions.get('conn'), bool), f'could not read the extension switches: HTTP {code} {error}')
        if not extensions['conn']:
            self.conn_before = False
            code, row, error = self.api('POST', 'extensions/conn/enable', {})
            require(code == 200 and row['enabled'], f'could not enable the Conn extension: HTTP {code} {error}')
        self.watch_reads()
        targets = {str(instance), str(other), str(self.node_id)}
        self.timings, self.cold = [], getattr(self, 'cold', False)

        def read(target):
            started = int(time.time() * 1000)
            code, answer, error, wall = self.conn('GET', f'instances/{target}/work')
            ended = int(time.time() * 1000)
            require(code == 200 and answer['instance_id'] == target, f'work read of {target}: HTTP {code} {error.get("code")}')
            time.sleep(WORK_REPLY_GRACE)
            with self.bus_lock:
                orders = [event for event in self.bus if event['event'] == 'order' and event['target'] in targets and started <= event['at_ms'] <= ended]
                sends = {order['send'] for order in orders}
                replies = [event for event in self.bus if event['event'] == 'reply' and event['send'] in sends]
            # The copy's pages of lost commits, apart from the default's list of its commits past the copy.
            own = f'instance-{target}'
            skips = [skip for order in orders if order.get('at') in (None, own) for skip in order.get('reachable_skips') or []]
            elsewhere = [skip for order in orders if order.get('at') not in (None, own) for skip in order.get('reachable_skips') or []]
            # Where the reader's time went: before the first order (the capability lookup and HTTP in), each order on the Node and
            # back, after the last reply (shaping and HTTP out), HTTP's own share, and how long the executor had run.
            answered = {reply['send']: reply['at_ms'] for reply in replies}
            breakdown = {'before_first_order_ms': orders[0]['at_ms'] - started if orders else None,
                         'orders_ms': [{'action': order['action'], 'ms': answered[order['send']] - order['at_ms'] if order['send'] in answered else None}
                                       for order in orders],
                         'after_last_reply_ms': ended - max(answered.values()) if answered else None,
                         'http_ms': wall - answer['duration_ms'],
                         'executor_age_ms': started - getattr(self, 'restarted_at', started)}
            self.timings.append({'instance': target, 'composed': self.composed_state, 'cold': self.cold, 'duration_ms': answer['duration_ms'],
                                 'wall_ms': wall, 'orders': [order['action'] for order in orders], 'breakdown': breakdown, 'default_skips': elsewhere})
            self.cold = False
            return ({key: value for key, value in answer.items() if key not in ('read_at', 'duration_ms')}, sorted({order['action'] for order in orders}),
                    len(orders), wall, answer['duration_ms'], skips)

        def healthy(label):
            # The sibling is an untouched clone: its composed read must answer clean, the same before and after each state, within
            # WORK_SIBLING_MS of the reader's own time, the margin inside the request's 4 s.
            self.set_composed(True)
            answer, _actions, count, _wall, duration, _skips = read(other)
            failed = [name for name, held in (('clean', answer['state'] == 'clean' and answer['reason'] is None), ('one order', count == 1),
                                              (f'within {WORK_SIBLING_MS} ms', duration <= WORK_SIBLING_MS)) if not held]
            if failed:
                self.record('work-read-sibling-failure', {'label': label, 'failed': failed, 'answer': answer, 'timing': self.timings[-1]})
            require(not failed, f'{label}: the sibling read {answer["state"]}/{answer["reason"]} in {count} orders and {duration} ms: '
                    f'{", ".join(failed)} failed ({self.timings[-1]["breakdown"]})')
            return answer

        neighbour = healthy('before')
        rows = []

        def compare(label, expect):
            row = {'state': label}
            for via in ('composed', 'work_read'):
                self.set_composed(via == 'composed')
                answer, actions, count, wall, duration, skips = read(instance)
                row[via] = {'answer': answer, 'actions': actions, 'orders': count, 'wall_ms': wall, 'duration_ms': duration, 'reachable_skips': skips,
                            'default_skips': self.timings[-1]['default_skips']}
            composed, old = row['composed'], row['work_read']
            if composed['answer'] != old['answer']:
                self.record('work-read-composed-disagreement', row)
            require(composed['answer'] == old['answer'], f'{label}: the composed and old reads disagree on '
                    f'{sorted(key for key in old["answer"] if old["answer"][key] != composed["answer"].get(key))}')
            require(composed['actions'] and set(composed['actions']) <= set(self.COMPOSED),
                    f'{label}: the composed read sent {composed["actions"]}, not only catalogue reads')
            require(old['actions'] == ['instance.work_read'], f'{label}: the old read sent {old["actions"]}')
            require(old['answer']['state'] == expect and old['answer']['reason'] is None,
                    f'{label}: read {old["answer"]["state"]}/{old["answer"]["reason"]}, expected {expect}')
            # The reader's own duration holds the request's budget; HTTP adds its overhead on top, which the wall time bounds apart.
            require(composed['duration_ms'] <= WORK_READ_MS, f'{label}: the composed read took {composed["duration_ms"]} ms in the Gateway')
            require(composed['wall_ms'] < WORK_REQUEST_MS, f'{label}: the composed request took {composed["wall_ms"]} ms')
            again = healthy(label)
            require(again == neighbour, f'{label}: the sibling read changed ({neighbour} -> {again})')
            rows.append(row)
            return old['answer']

        compare('clean', 'clean')
        self.workspace(instance, 'git checkout --quiet -b orbit-proof-behind "$(git rev-list --max-count=1 --skip=3 HEAD)"')
        behind = compare('behind main', 'clean')
        require(behind['head'] == 'orbit-proof-behind', f'the copy behind main read head {behind["head"]}')
        self.workspace(instance, 'git checkout --quiet -; git branch -D --quiet orbit-proof-behind')
        self.workspace(instance, 'f=$(git ls-files | head -n 1); printf "proof\\n" >> "$f"; git stash push --quiet; printf "proof\\n" >> "$f";'
                                 ' printf "proof\\n" > orbit-proof-untracked.txt; git checkout --quiet -b orbit-proof-work;'
                                 ' git -c user.name=proof -c user.email=proof@invalid commit --quiet --allow-empty -m proof')
        work = compare('local work', 'dirty')
        require(work['unpushed'] == 1 and work['stashes']['count'] == 1 and work['untracked']['count'] == 1 and work['modified']['count'] == 1,
                f'local work read as {work}')
        self.workspace(instance, "printf 'proof\\n' > \"$(printf 'orbit-proof-\\377.txt')\"; git checkout --quiet -b \"$(printf 'orbit-proof-\\377')\"")
        lossy = compare('names that are not UTF-8', 'dirty')
        require(lossy['head'] == 'orbit-proof-\ufffd' and 'orbit-proof-\ufffd.txt' in lossy['untracked']['names'],
                f'names that are not UTF-8 read as head {lossy["head"]}, untracked {lossy["untracked"]["names"]}')

        # With no recorded baseline the copy reads against the default now. The default moves on past the commit the copy holds,
        # so the held step lists the lost commits page by page, WORK_MOVED of them, and asks the default which it holds.
        self.db(f'UPDATE instance_runtimes SET workspace_baseline = NULL, workspace_baseline_at = NULL WHERE instance_id = {instance}')
        bulk = ('head=$(git rev-parse HEAD); i=1; while [ $i -le {count} ]; do printf "commit refs/heads/{branch}\\ncommitter proof <proof@invalid> %d +0000\\ndata 5\\nbulk\\n" '
                '$((1700000000 + i)); [ $i -eq 1 ] && printf "from %s\\n" "$head"; printf "\\n"; i=$((i + 1)); done | git fast-import --quiet')
        self.workspace(instance, bulk.format(count=WORK_MOVED, branch='orbit-proof-moved'))
        self.workspace(self.default, 'git -c user.name=proof -c user.email=proof@invalid commit --quiet --allow-empty -m orbit-proof-moved')
        try:
            moved = compare('default moved, held step', 'dirty')
        finally:
            self.workspace(self.default, 'git reset --quiet --hard HEAD~1')
            self.workspace(instance, 'git branch -D --quiet orbit-proof-moved')
        # The held step lists the default's commits past the copy's branches in one page, in the default, beside the copy's first
        # order, and one more copy order subtracts them: five orders in three round trips, and no page of the copy's lost commits.
        composed = rows[-1]['composed']
        past = composed['default_skips']
        require(moved['baseline'] == 'default_now' and moved['unpushed'] >= WORK_MOVED and not composed['reachable_skips'] and past == [0]
                and composed['orders'] == 5,
                f'the moved default read {moved["baseline"]} with {moved["unpushed"]} commits in {composed["orders"]} orders, copy pages '
                f'{composed["reachable_skips"]}, default pages {past}')

        # The 5,000-lost shape with the default where the copy found it: nothing is inherited, so no page is read. The two work
        # trees go together and one history order counts, WORK_PAGED commits on a branch over the local one.
        self.workspace(instance, 'git checkout --quiet -b orbit-proof-bulk; ' + bulk.format(count=WORK_PAGED, branch='orbit-proof-bulk') + '; git reset --quiet --hard')
        paged = compare('5,000 lost commits, nothing inherited', 'dirty')
        composed = rows[-1]['composed']
        require(paged['baseline'] == 'default_now' and paged['unpushed'] >= WORK_PAGED and not composed['reachable_skips'] and composed['orders'] <= 4,
                f'the 5,000-lost shape read {paged["baseline"]} with {paged["unpushed"]} commits in {composed["orders"]} orders, pages {composed["reachable_skips"]}')
        self.stop_watch()
        self.record('work-read-composed', {'instance': instance, 'sibling': other, 'sibling_answer': neighbour, 'states': rows, 'timings': self.timings})

    def cleanup(self):
        if not self.installed or self.closed:
            return
        self.stop_watch()
        if self.conn_before is not None:
            code, extensions, error = self.api('GET', 'extensions')
            require(code == 200, f'could not read the extension switches: HTTP {code} {error}')
            if extensions['conn'] != self.conn_before:
                code, _data, error = self.api('POST', 'extensions/conn/' + ('enable' if self.conn_before else 'disable'), {})
                require(code == 200, f'could not put the Conn extension back: HTTP {code} {error}')
        if self.project is not None:
            self.set_capability(True)
            for name, clone in self.clones.items():
                instance = clone['instance']
                if self.runtime(instance) is not None:
                    admitted = self.admitted('DELETE', f'instances/{instance}', {'force': True}, name + '-cleanup')
                    self.terminal(int(admitted['id']))
                require(not any(self.resources(instance).values()), f'fixture clone {instance} still owns Node resources')
            if self.default is not None and self.runtime(self.default) is not None:
                self.append_env(f'ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS=[{self.project}]\n')
                self.systemctl('gateway', 'restart', *APP_SERVICES)
                admitted = self.admitted('DELETE', f'instances/{self.default}', {'force': True}, 'seed-cleanup')
                self.terminal(int(admitted['id']))
            code, _data, error = self.api('DELETE', f'projects/{self.project}')
            require(code in (200, 204), f'disposable project cleanup: HTTP {code} {error}')
        self.guest(self.node, 'rm', '-rf', f'{HOOK_DIR}/{self.prefix}')
        self.uninstall()
        self.closed = True
        self.record('cleanup', {'project_deleted': self.project, 'seed_deleted': self.default,
                                'clones_absent': [clone['instance'] for clone in self.clones.values()], 'temporary_services_removed': True})

    def uninstall(self):
        for node in list(self.taken):
            self.give_back_executor(node)
        if self.adopted:
            # Only what the fixture changed goes back: the .env (the lane's engine kinds, a cleanup's destroy projects). The fleet's
            # NATS server, engine, user and firewall rule stay.
            self.guest('gateway', 'sh', '-eu', '-c', 'cat "$1/gateway-env" > "$2/.env"; rm -rf "$1"', 'sh', GUEST_STATE, self.gateway_app)
            self.gateway_php('config:clear')
            self.systemctl('gateway', 'restart', ENGINE_UNIT, *APP_SERVICES)
            return
        if self.firewall_added:
            self.guest('gateway', 'ufw', '--force', 'delete', 'allow', 'in', 'on', 'orbit', 'from', self.node_ip,
                       'to', self.gateway_address, 'port', 4222, 'proto', 'tcp')
        self.guest('gateway', 'sh', '-eu', '-c', '''
            systemctl stop orbit-gateway-engine.service nats-server.service 2>/dev/null || :
            cat "$1/gateway-env" > "$2/.env"
            rm -rf "$1" /etc/nats /var/lib/nats /usr/local/bin/nats-server /etc/systemd/system/nats-server.service /etc/systemd/system/orbit-gateway-engine.service
            userdel nats 2>/dev/null || :
            systemctl daemon-reload
        ''', 'sh', GUEST_STATE, self.gateway_app)
        self.systemctl('gateway', 'restart', *APP_SERVICES)


# The fenced Node steps every engine sync of these cases runs, once each in the journal; the reads run outside it and the Gateway
# steps (`head`, `plan`, `imported`, `base`, `sync`) on the Gateway.
SYNC_STEPS = ('fetch', 'move', 'clear-scratch', 'clear-staging', 'clear-guest')
# The actions an engine sync may send: `instance.fetch_branch` and catalogue primitives, never the deleted import or cleanup actions.
SYNC_ACTIONS = {'instance.fetch_branch', 'git.history.read', 'git.worktree.read', 'git.ref.ensure', 'git.bundle.ensure', 'git.fetch', 'file.ensure',
                'account.read'}
SYNC_FIELDS = {'default_branch', 'default_commit', 'branch', 'branch_commit', 'behind_by', 'start', 'work'}
CREDENTIAL = ('x-access-token', 'ghs_', 'github_pat_')
# The scan builds its patterns from pieces, so neither its own argv nor its script text holds one and matches itself. It prints only
# where a credential form is and how often, never a value: a process (environment or argv), a file anywhere in the copy's checkout and
# its home and temporary folders, or Git configuration.
CREDENTIAL_SCAN = '''
a="x-access-"'token'; b="ghs"'_'; c="github_"'pat_'
for path in /proc/[0-9]*/environ /proc/[0-9]*/cmdline; do
  n=$(tr '\\0' '\\n' < "$path" 2>/dev/null | grep -a -c -e "$a" -e "$b" -e "$c" || :)
  if [ "${n:-0}" -gt 0 ]; then echo "$path $n"; fi
done
grep -r -I -c -s -e "$a" -e "$b" -e "$c" /srv/workspace /home /root /etc /tmp /var/tmp /run 2>/dev/null | grep -v ':0$' || :
n=$(git -C /srv/workspace config --list 2>/dev/null | grep -c -e "$a" -e "$b" -e "$c" -e extraheader -e 'credential\\.' || :)
if [ "${n:-0}" -gt 0 ]; then echo "git-config $n"; fi
'''
# A credential form the scan must find in a worktree file: built from pieces, written for the self-check and removed at once.
SENTINEL = 'x-access-' + 'token:proof-sentinel@example.invalid'


def step_timings(steps):
    """How long each engine step took from its first send to its end. A step the engine settled without sending, such as one the
    sync did not need, has no first send and no timing."""
    return {step['name']: step['done_ms'] - step['first_sent_ms'] for step in steps if step['done_ms'] is not None and step['first_sent_ms'] is not None}


class SyncLane(CloneLane):
    """Task-copy syncs of one ready clone through the signed executor and through Swamp, read back inside the copy."""
    KINDS = ('instance.create', 'instance.destroy', 'tasks.sync')
    # The sync composes the git family and the host family's file and account primitives beside the instance family's fetch.
    FAMILY = 'instance\ngit\nhost'
    ALSO = ('instance.work_read', 'git.history.read', 'git.ref.ensure', 'file.ensure', 'account.read')

    def counts(self):
        containers = [row['name'] for row in parsed('incus list', self.incus('list', '--project', POOL, '--format=json'))]
        volumes = [row['name'] for row in parsed('incus volumes', self.incus('storage', 'volume', 'list', POOL, '--project', POOL, '--format=json'))]
        return {'containers': sorted(containers), 'volumes': sorted(volumes), 'instances': self.db('SELECT count(*) AS total FROM instances')[0]['total']}

    def setup(self, repository, branch):
        self.start_counts = None
        self.branch = branch
        self.groups = {}
        self.syncs = {}
        self.extensions = None
        self.new_images = []
        self.start_counts = self.counts()
        self.record('start-counts', self.start_counts)
        try:
            super().setup(repository, branch)
        finally:
            # The seed's launch may unpack its image into the pool: that cache is this run's, and goes after the seed (uninstall).
            images = self.image_volumes()
            self.new_images = [name for name in self.counts()['volumes'] if name not in self.start_counts['volumes'] and f'image:{name}' in images]
            self.record('new-images', self.new_images)
        # task:start and task:sync need the tasks extension. Fixture only: the nested fleet has no AI router, so the helper sets the stored
        # state directly and cleanup restores exactly what it read; Conn is read and left alone.
        self.extensions = {name: self.helper('extension', name, 'read')['enabled'] for name in ('tasks', 'conn')}
        if not self.extensions['tasks']:
            require(self.helper('extension', 'tasks', 'on')['enabled'], 'the tasks extension did not turn on')
        self.record('extensions-before', self.extensions)

    def image_volumes(self):
        return {f'{row["type"]}:{row["name"]}' for row in parsed('incus volumes', self.incus('storage', 'volume', 'list', POOL, '--project', POOL, '--format=json'))
                if row['type'] == 'image'}

    def uninstall(self):
        super().uninstall()
        for name in getattr(self, 'new_images', []):
            self.incus('storage', 'volume', 'delete', POOL, 'image/' + name, '--project', POOL)

    def cleanup(self):
        # Groups first: a discarding cancel ends each group and removes its copy, so the Project can go. The extension state goes back
        # while the guest helper still runs, then the base cleanup, then the fleet must be back at the counts the run started from.
        try:
            if self.installed and not self.closed:
                self.set_capability(True)
                for name, group in list(self.groups.items()):
                    # The copy is read from the group, not from what start returned: a lost start answer still leaves a copy to remove.
                    def owned(group=group):
                        return [row['id'] for row in self.db(f'SELECT id FROM instances WHERE task_workspace_owner_id={group}')]
                    copies = owned()
                    group_row = self.db(f'SELECT status FROM tasks WHERE id={group}')
                    if group_row and group_row[0]['status'] not in ('cancelled', 'completed'):
                        admitted = self.admitted('POST', f'tasks/{group}/cancel', {'discard': True}, name + '-cancel')
                        self.terminal(int(admitted['id']), seconds=400)
                    wait_for(lambda: not owned(), f'the copy of group {group} outlived its cancelled group', 300, 2)
                    for instance in copies:
                        wait_for(lambda: self.runtime(instance) is None, f'copy {instance} outlived its cancelled group', 300, 2)
                        require(not any(self.resources(instance).values()), f'copy {instance} left Node resources after its cancelled group')
                    self.clones.pop(name, None)
                    del self.groups[name]
        finally:
            try:
                if self.extensions is not None:
                    after = {name: self.helper('extension', name, 'off' if name == 'tasks' and not self.extensions[name] else 'read')['enabled']
                             for name in self.extensions}
                    require(after == self.extensions, 'the extension state was not restored')
                    self.record('extensions-after', after)
                    self.extensions = None
            finally:
                super().cleanup()
        if self.start_counts is not None:
            # Every destroy ends before the next run: the Node and Gateway are back at the counts this run started from.
            back = wait_for(lambda: (lambda now: now if now == self.start_counts else None)(self.counts()),
                            'the fleet did not return to its start counts', 300, 3)
            self.record('end-counts', back)
            self.start_counts = None

    def copy(self, name, sibling):
        self.create(sibling, 'engine')
        self.set_capability(True)
        code, group, error = self.api('POST', 'tasks', {'project_id': self.project, 'title': 'Sync proof ' + name, 'brief': '**Problem:**\n- The sync proof needs a started task copy.\n\n**Expected outcome:**\n- The copy starts, so the proof can run task:sync on it.\n\n**Guardrails:**\n- Decided: proof only; no change lands.',
                                                        'status': 'todo', 'orchestration': 'external',
                                                        'deliverables': [{'id': 'sync', 'type': 'file', 'description': 'Sync proof.', 'path': 'proof-sync.txt', 'change': 'created'},
                                                                         {'id': 'sync-check', 'type': 'command', 'description': 'Proof command.', 'command': 'true'}]})
        require(code == 201, f'task group admission: HTTP {code} {error}')
        group = int(group['id'])
        self.groups[name] = group
        started = time.monotonic()
        operation = int(self.admitted('POST', f'tasks/{group}/start', {}, name + '-start')['id'])
        self.terminal(operation, seconds=600)
        found = self.db(f"""SELECT i.id, i.branch, i.starting_commit, i.task_workspace_owner_id, r.clone_source_instance_id FROM tasks t
            JOIN instances i ON i.id=t.taskable_id JOIN instance_runtimes r ON r.instance_id=i.id WHERE t.id={group}""")
        require(found and found[0]['task_workspace_owner_id'] == group and found[0]['branch'] == f'task-{group}'
                and found[0]['clone_source_instance_id'] == self.default, f'task:start {operation} did not leave the group its own copy')
        instance = int(found[0]['id'])
        self.clones[name] = {'instance': instance, 'create': operation}
        wait_for(lambda: self.api('GET', f'instances/{instance}')[1]['status'] == 'active', f'copy {instance} is not active', 120, 2)
        start_ms = round((time.monotonic() - started) * 1000)
        local = f'task-{group}'
        require(self.work(instance, 'symbolic-ref', 'HEAD') == 'refs/heads/' + local, f'copy {instance} is not on {local}')
        self.tip = self.work(instance, 'rev-parse', 'HEAD')
        # The copy goes back three commits and loses every ref and reflog entry that still reaches its old head, so the head the mirror
        # holds is missing here and each sync imports it (`bundled`). The work below is made on the older commit.
        self.work(instance, 'reset', '--quiet', '--hard', 'HEAD~3')
        self.work(instance, 'update-ref', f'refs/remotes/origin/{self.branch}', 'HEAD')
        for line in self.work(instance, 'for-each-ref', '--contains', self.tip, '--format=%(refname)', 'refs/heads').splitlines():
            self.work(instance, 'update-ref', line, 'HEAD')
        self.work(instance, 'branch', 'proof-local', 'HEAD~1')
        tracked = self.work(instance, 'ls-files').splitlines()[0]
        self.workfile(instance, 'proof-stashed.txt', 'stashed\n')
        self.work(instance, '-c', 'user.name=proof', '-c', 'user.email=proof@orbit.invalid', 'stash', 'push', '--quiet', '--include-untracked', '-m', 'proof')
        self.workfile(instance, 'proof-staged.txt', 'staged\n')
        self.work(instance, 'add', 'proof-staged.txt')
        self.workfile(instance, tracked, 'unstaged\n', append=True)
        self.workfile(instance, 'proof-untracked.txt', 'untracked\n')
        self.strip(instance)
        state = self.state(instance)
        require(state['stash'] and state['untracked'] and state['staged'] != state['unstaged'], 'the copy work fixture is incomplete')
        self.record(name + '-copy', {'instance': instance, 'group': group, 'start_operation': self.operation_row(operation),
                                     'request_through_start_ms': start_ms, 'copy': found[0], 'state': state,
                                     'sibling': self.clones[sibling]['instance']})

    def operation_row(self, operation):
        return self.db(f"SELECT id,kind,status,error_code,json_extract(state,'$.swamp_run_id') AS run FROM operations WHERE id={operation}")[0]

    def container(self, instance, *argv, user='agent', stdin=None):
        prefix = ['runuser', '-u', user, '--'] if user else []
        return self.guest(self.node, 'incus', 'exec', f'instance-{instance}', '--project', POOL, '--cwd', '/srv/workspace', '--',
                          *prefix, *argv, stdin=stdin, timeout=60)

    def work(self, instance, *args):
        return self.container(instance, 'git', *args)

    def workfile(self, instance, path, content, append=False):
        self.container(instance, 'sh', '-eu', '-c', 'cat >> "$1"' if append else 'cat > "$1"', 'sh', path, stdin=content)

    def strip(self, instance):
        # Puts origin/<default> back on HEAD and prunes every object only the mirror head reached; the stash reflog is kept.
        ref = f'refs/remotes/origin/{self.branch}'
        self.work(instance, 'update-ref', ref, self.work(instance, 'rev-parse', 'HEAD'))
        # A pruned head has no ref left that reaches it, and `--contains` refuses a missing object.
        reaching = self.work(instance, 'for-each-ref', '--contains', self.tip, '--format=%(refname)') if self.holds(instance, self.tip) else ''
        for line in reaching.splitlines():
            require(not line.startswith(('refs/heads/', 'refs/stash')), f'copy {instance}: {line} still reaches the mirror head')
            self.work(instance, 'update-ref', '-d', line)
        logs = [line for line in self.work(instance, 'for-each-ref', '--format=%(refname)').splitlines() if line != 'refs/stash']
        self.work(instance, 'reflog', 'expire', '--expire=now', '--expire-unreachable=now', 'HEAD', *logs)
        self.work(instance, 'gc', '--quiet', '--prune=now')
        require(not self.holds(instance, self.tip), f'copy {instance} still holds the mirror head after the strip')

    def holds(self, instance, commit):
        return self.container(instance, 'sh', '-c', 'git cat-file -e "$1^{commit}" 2>/dev/null && echo yes || echo no', 'sh', commit) == 'yes'

    def imported_owners(self, instance, since):
        # Owners of the object files written since the sync started: the import must leave them agent's.
        return sorted(set(self.container(instance, 'find', '/srv/workspace/.git/objects', '-type', 'f', '-newermt', f'@{since}',
                                         '-printf', '%u\\n', user=None).split()))

    def state(self, instance):
        def hashed(*args):
            return hashlib.sha256(self.work(instance, *args).encode()).hexdigest()

        return {'head': self.work(instance, 'symbolic-ref', 'HEAD'), 'head_commit': self.work(instance, 'rev-parse', 'HEAD'),
                'refs': self.work(instance, 'for-each-ref', '--format=%(refname) %(objectname)', 'refs/heads', 'refs/stash').splitlines(),
                'stash': self.work(instance, 'stash', 'list', '--format=%H %gs').splitlines(),
                'staged': hashed('diff', '--cached', '--binary'), 'unstaged': hashed('diff', '--binary'),
                'untracked': self.container(instance, 'sh', '-c', 'git ls-files -z -o --exclude-standard | xargs -0 -r sha256sum').splitlines(),
                'origin': self.work(instance, 'rev-parse', f'refs/remotes/origin/{self.branch}'), 'holds_tip': self.holds(instance, self.tip),
                'root_owned': self.container(instance, 'find', '/srv/workspace', '-xdev', '-user', 'root', '-print', '-quit', user=None),
                'owners': self.container(instance, 'stat', '-c', '%U:%G', '/srv/workspace/.git', '/srv/workspace/.git/objects', user=None).splitlines()}

    def credential_hits(self, instance, operation=None):
        # Locations and counts only. The Operation record is searched here, in Python, and reports its row and count.
        found = self.container(instance, 'sh', '-c', CREDENTIAL_SCAN, user=None).splitlines()
        if operation is not None:
            row = json.dumps(self.db(f'SELECT input,state,result FROM operations WHERE id={operation}'))
            count = sum(row.count(token) for token in CREDENTIAL)
            found += [f'operation {operation} {count}'] if count else []
        return found

    def scan_check(self, instance):
        # The scan must see a credential form in an ordinary worktree file before its silence counts.
        self.workfile(instance, 'proof-sentinel.txt', SENTINEL + '\\n')
        try:
            seen = self.credential_hits(instance)
        finally:
            self.container(instance, 'rm', '-f', 'proof-sentinel.txt')
        require(seen == ['/srv/workspace/proof-sentinel.txt:1'], f'the credential scan did not find exactly its worktree sentinel ({len(seen)} places)')
        require(not self.credential_hits(instance), 'the credential scan found a credential form before any sync')
        return seen

    def watched(self, instance, act):
        # Scans the copy again and again while `act` runs, then once more after it.
        hits, failures, stop = [], [], threading.Event()

        def watch():
            try:
                while not stop.is_set():
                    hits.extend(self.credential_hits(instance))
            except Exception as error:
                # A scan that could not run found nothing: it must fail the check, not read as no hits.
                failures.append(type(error).__name__)

        watcher = threading.Thread(target=watch, daemon=True)
        watcher.start()
        try:
            value = act()
        finally:
            stop.set()
            watcher.join(60)
        if failures or watcher.is_alive():
            raise ProofInfrastructure(f'the credential scan during the sync did not run through ({failures or "still running"})')
        return value, sorted(set(hits))

    def bundled(self, operation):
        output = self.db(f"SELECT output FROM operation_engine_steps WHERE operation_id={operation} AND name='sync'")[0]['output']
        receipt = parsed('sync receipt', output) if isinstance(output, str) else output
        receipt = parsed('sync receipt stdout', receipt['stdout']) if isinstance(receipt, dict) and 'stdout' in receipt else receipt
        return receipt.get('bundled')

    def credential_digest(self, operation):
        # What the run minted, as its digest: an anonymous read mints the empty line, so no credential exists to leak.
        found = self.db(f"SELECT json_extract(state,'$.engine_credential.sha256') AS sha, json_extract(state,'$.engine_credential.source_access') AS access "
                        f"FROM operations WHERE id={operation}")[0]
        return {**found, 'empty': found['sha'] == hashlib.sha256(b'').hexdigest()}

    def mirror_head(self, instance):
        return self.guest(self.node, 'git', '--git-dir', f'/var/lib/orbit/instance-repositories/{instance}.git', 'rev-parse', f'refs/heads/{self.branch}')

    def scratch(self, instance):
        # The exact per-copy paths: the Node's base folder and the mirror's seeding repository, the mirror pin, and the copy's bundle folder.
        mirror = f'/var/lib/orbit/instance-repositories/{instance}.git'
        node = self.guest(self.node, 'sh', '-c', 'for path in "$1" "$2"; do test ! -e "$path" || echo "$path"; done; '
                          'git --git-dir "$3" for-each-ref --format="%(refname)" "$4"', 'sh',
                          f'/var/tmp/orbit-task-base-{instance}', mirror + '.seeding', mirror, f'refs/orbit/task-base-{instance}').splitlines()
        guest = self.container(instance, 'sh', '-c', 'test ! -e "$1" || echo "$1"', 'sh', f'/tmp/orbit-task-base-{instance}', user=None).splitlines()
        return node + guest

    def drop_receipt(self, group, instance, key):
        target, path = f'{self.node_id}:fetch-{instance}', f'tasks/{group}/sync'
        self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
        try:
            operation = int(self.admitted('POST', path, {}, key)['id'])

            def published():
                rows = [row for row in self.steps(operation) if row['name'] == 'fetch']
                return rows if rows and rows[0]['first_order_expires_ms'] else None

            dispatch = wait_for(published, f'Sync {operation} did not publish its fetch', 15)
            queued = wait_for(lambda: self.helper('pending-order', self.node_id, operation, target, 'fetch', 'instance.fetch_branch'),
                              f'Sync {operation} had no signed fetch order on JetStream', 5)
            self.systemctl('gateway', 'stop', ENGINE_UNIT)
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
            dropped = wait_for(lambda: self.helper('drop-receipt', self.node_id, operation, target, 'fetch', 'instance.fetch_branch'),
                               f'Sync {operation} did not leave the expected fetch receipt', 90)
            held = self.db(f'SELECT status,lock_key FROM operations WHERE id={operation}')[0]
            replay = self.admitted('POST', path, {}, key)
            beside = self.api('POST', path, {}, key + '-beside')
            require(held['status'] not in TERMINAL and held['lock_key'] == f'instance:{instance}' and replay['id'] == operation
                    and beside[:3:2] == (409, 'operation.target_busy')
                    and [row['status'] for row in self.steps(operation) if row['name'] == 'fetch'] != ['done'],
                    f'Sync {operation} did not stay fenced without its fetch receipt')
            self.record('dropped-receipt', {'dispatch': dispatch, 'queued_signed_order': queued, 'dropped': dropped, 'held': held,
                                            'http_replay': {'id': replay['id'], 'status': replay['status']},
                                            'beside': {'status': beside[0], 'code': beside[2]}})
            return operation
        finally:
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
            self.systemctl('gateway', 'start', ENGINE_UNIT)

    def held_ref(self, name, instance, group, key, before):
        lock = f'/srv/workspace/.git/refs/remotes/origin/{self.branch}.lock'
        self.workfile(instance, lock, '')
        try:
            failed, hits = self.watched(instance, lambda: self.held_sync(group, key))
        finally:
            self.container(instance, 'rm', '-f', lock)
        summary, after = self.operation(failed, 'engine'), self.state(instance)
        statuses = {step['name']: step['status'] for step in summary['steps']}
        hits += self.credential_hits(instance, failed)
        left = self.scratch(instance)
        rescue = [status for step, status in statuses.items() if step.startswith('clear_after_failure-')]
        require(statuses.get('fetch') == 'done' and statuses.get('move') == 'failed' and rescue and set(rescue) <= {'done'}
                and {field: value for field, value in after.items() if field != 'holds_tip'} == {field: value for field, value in before.items() if field != 'holds_tip'}
                and not left and not hits, f'Sync {failed} did not fail at the import and leave the copy unchanged '
                f'({len(left)} scratch paths, {len(hits)} credential places)')
        self.record(name + '-failed-import', {'operation': summary, 'state': after, 'scratch': left, 'credential_hits': hits})

    def arrange(self, instance, work):
        """Adds one work state to the copy, once, as agent and outside any sync: a staged rename of a tracked file that has no other
        change (`rename`), or an unmerged entry written into the index at stages 1 to 3 (`unmerged`). HEAD and every branch stay."""
        status = self.work(instance, 'status', '--porcelain=v1')
        if work == 'rename' and not any(line.startswith('R') for line in status.splitlines()):
            # A file HEAD holds that neither the index nor the work tree changed, so the rename is the only change to it.
            changed = set(self.work(instance, 'diff', '--name-only', 'HEAD').splitlines())
            tracked = next(path for path in self.work(instance, 'ls-files').splitlines() if path not in changed and '/' not in path and ' ' not in path)
            self.work(instance, 'mv', '--', tracked, tracked + '.proof-renamed')
        if work == 'unmerged' and not self.work(instance, 'ls-files', '-u'):
            blobs = [self.container(instance, 'sh', '-c', 'printf "%s\\n" "$1" | git hash-object -w --stdin', 'sh', side) for side in ('base', 'ours', 'theirs')]
            self.container(instance, 'git', 'update-index', '--index-info',
                           stdin=''.join(f'100644 {blob} {stage}\tproof-conflict.txt\n' for stage, blob in enumerate(blobs, 1)))
        self.record(f'arranged-{work}', {'instance': instance, 'status': self.work(instance, 'status', '--porcelain=v1').splitlines(),
                                         'unmerged': self.work(instance, 'ls-files', '-u').splitlines()})

    def mismatch(self, name, instance, group, other, key):
        """Another writer moves origin/<default> after the sync read it and before its move: the executor is stopped once `read-ref`
        is done, the ref is set to another commit, and the executor goes on. The sync fails as tasks.base_ref_mismatch, keeps the
        other writer's value and clears its scratch; the copy's work and the sibling stay as they were."""
        ref = f'refs/remotes/origin/{self.branch}'
        self.set_capability(True)
        self.strip(instance)
        before, other_before = self.state(instance), (self.state(other), self.resources(other))
        moved = self.work(instance, 'rev-parse', 'HEAD~1')
        operation = int(self.admitted('POST', f'tasks/{group}/sync', {}, key)['id'])
        try:
            wait_for(lambda: any(step['name'] == 'read-ref' and step['status'] == 'done' for step in self.steps(operation)),
                     f'Sync {operation} did not read the remote ref', 60, 0.05)
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
            statuses = {step['name']: step['status'] for step in self.steps(operation)}
            require(statuses.get('move') != 'done', f'Sync {operation} moved the ref before the other writer could')
            self.work(instance, 'update-ref', ref, moved)
        finally:
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
        row = self.terminal(operation, expect='failed', seconds=400)
        summary, after = self.operation(operation, 'engine'), self.state(instance)
        steps = {step['name']: step for step in summary['steps']}
        rescue = [step['status'] for step_name, step in steps.items() if step_name.startswith('clear_after_failure-')]
        sent = {item['action'] for item in summary['journal']}
        require(row.get('error_code') == 'tasks.base_ref_mismatch' and (row.get('result') or {}).get('failed_step') == 'Bring in the base'
                and steps['move']['status'] == 'failed' and steps['move']['error_code'] == 'git.ref_conflict'
                and after['origin'] == moved and rescue and set(rescue) <= {'done'} and not self.scratch(instance) and sent <= SYNC_ACTIONS
                and {field: value for field, value in after.items() if field not in ('origin', 'holds_tip')}
                == {field: value for field, value in before.items() if field not in ('origin', 'holds_tip')},
                f'Sync {operation} did not fail as the base ref mismatch and leave the other writer\'s ref')
        require(self.reachable(other) and (self.state(other), self.resources(other)) == other_before, f'Sync {operation} changed the sibling')
        self.record(key + '-mismatch', {'operation': summary, 'result': row.get('result'), 'error_code': row.get('error_code'), 'moved_to': moved,
                                        'before': before, 'after': after})

    def mismatch_swamp(self, name, instance, group, other, key):
        """The same other writer beside a Swamp sync of the same restored copy. Swamp's phase reads the ref, then the Node pushes the
        bundle into a fresh `/tmp/orbit-task-base-<id>`. A watcher in the copy moves origin/<default> to another commit once that
        folder exists, before the bundle's fetch. Swamp's fetch then forces the ref (`+refs/heads/<default>:<ref>`): it overwrites the
        other writer's value and succeeds, as main's Swamp path does (docs/cli/task/sync.mdx: only the engine refuses). The scratch is
        cleared, and the copy's work and the sibling stay as they were."""
        ref = f'refs/remotes/origin/{self.branch}'
        guest, marker = f'/tmp/orbit-task-base-{instance}', f'/tmp/orbit-proof-moved-{instance}'
        self.set_capability(False)
        self.strip(instance)
        require(not self.scratch(instance), f'copy {instance} holds a sync scratch before the Swamp mismatch')
        self.container(instance, 'rm', '-f', marker)
        before, other_before = self.state(instance), (self.state(other), self.resources(other))
        moved = self.work(instance, 'rev-parse', 'HEAD~1')
        watcher = ('while [ ! -d "$1" ]; do sleep 0.02; done; git update-ref "$2" "$3" && git rev-parse "$2" > "$4"')
        self.container(instance, 'sh', '-c', 'setsid -f timeout 300 sh -c "$1" sh "$2" "$3" "$4" "$5" >/dev/null 2>&1 </dev/null',
                       'sh', watcher, guest, ref, moved, marker)
        operation = int(self.admitted('POST', f'tasks/{group}/sync', {}, key)['id'])
        row = self.terminal(operation, seconds=400)
        summary, after = self.operation(operation, 'swamp'), self.state(instance)
        wrote = self.container(instance, 'sh', '-c', 'cat "$1" 2>/dev/null || :', 'sh', marker)
        self.container(instance, 'rm', '-f', marker)
        require(wrote == moved, f'Sync {operation}: the other writer did not move the ref before Swamp\'s import')
        require(after['origin'] == self.tip == (row.get('result') or {}).get('default_commit') and not self.scratch(instance)
                and {field: value for field, value in after.items() if field not in ('origin', 'holds_tip')}
                == {field: value for field, value in before.items() if field not in ('origin', 'holds_tip')},
                f'Sync {operation} did not overwrite the other writer\'s ref with the head and clear its scratch, as main\'s Swamp path does')
        require(self.reachable(other) and (self.state(other), self.resources(other)) == other_before, f'Sync {operation} changed the sibling')
        self.record(key + '-mismatch', {'operation': summary, 'status': row.get('status'), 'result': row.get('result'), 'error_code': row.get('error_code'),
                                        'moved_to': moved, 'other_writer_wrote': wrote, 'before': before, 'after': after})

    def held_sync(self, group, key):
        failed = int(self.admitted('POST', f'tasks/{group}/sync', {}, key + '-held')['id'])
        self.terminal(failed, expect='failed', seconds=400)
        return failed

    def sync(self, name, via, sibling, fault=None, key=None, work=None):
        require(via in ('engine', 'swamp') and (fault is None or (via == 'engine' and fault in ('receipt', 'held-ref', 'mismatch')) or (via, fault) == ('swamp', 'mismatch'))
                and work in (None, 'rename', 'unmerged'), 'invalid sync case')
        key = key or name
        instance, group, other = self.clones[name]['instance'], self.groups[name], self.clones[sibling]['instance']
        if fault == 'mismatch':
            return (self.mismatch if via == 'engine' else self.mismatch_swamp)(name, instance, group, other, key)
        if work is not None:
            self.arrange(instance, work)
        advertised = self.set_capability(via == 'engine')
        self.strip(instance)
        if not self.syncs and fault is None:
            self.record('credential-scan-check', {'found_sentinel': self.scan_check(instance)})
        before, other_before = self.state(instance), (self.state(other), self.resources(other))
        if fault == 'held-ref':
            # Only the injected lock goes; the retry recovers from what the failure left. The failed import already brought the head in,
            # so the retry moves origin/<default> without another bundle.
            self.held_ref(name, instance, group, key, before)
            before = self.state(instance)
            require(before['holds_tip'] and before['origin'] != self.tip, 'the failed import did not leave the head in the copy with origin/<default> unmoved')
        since = int(time.time()) - 1
        started = time.monotonic()

        def act():
            operation = self.drop_receipt(group, instance, key) if fault == 'receipt' else int(self.admitted('POST', f'tasks/{group}/sync', {}, key)['id'])
            return operation, self.terminal(operation, seconds=400), round((time.monotonic() - started) * 1000)

        (operation, row, elapsed), during = self.watched(instance, act)
        summary, after = self.operation(operation, via), self.state(instance)
        result = row.get('result') or {}
        behind = int(self.work(instance, 'rev-list', '--count', f'{after["head"]}..refs/remotes/origin/{self.branch}'))
        owners = self.imported_owners(instance, since)
        bundled = self.bundled(operation) if via == 'engine' else None
        if fault == 'held-ref':
            require(after['holds_tip'] and bundled is False and owners in ([], ['agent']),
                    f'Sync {operation} did not recover from the failed import without a new bundle (bundled {bundled}, {owners})')
        else:
            require(not before['holds_tip'] and after['holds_tip'] and owners == ['agent'] and bundled in (True, None),
                    f'Sync {operation} did not import the missing head as agent ({owners}, bundled {bundled})')
        require(before['origin'] != after['origin'] == self.mirror_head(instance) == self.tip == result.get('default_commit')
                and result.get('behind_by') == behind and result.get('branch_commit') == after['head_commit'] and SYNC_FIELDS <= set(result),
                f'Sync {operation} did not advance origin/{self.branch} to the mirror head with its result')
        require({field: value for field, value in after.items() if field not in ('origin', 'holds_tip')}
                == {field: value for field, value in before.items() if field not in ('origin', 'holds_tip')}
                and not after['root_owned'], f'Sync {operation} changed HEAD, a branch, the index, work, a stash or ownership')
        require(self.reachable(other) and (self.state(other), self.resources(other)) == other_before, f'Sync {operation} changed the sibling')
        hits = sorted(set(during + self.credential_hits(instance, operation)))
        left = self.scratch(instance)
        require(not hits and not left, f'Sync {operation} left {len(hits)} credential places and {len(left)} scratch paths')
        replay = self.admitted('POST', f'tasks/{group}/sync', {}, key)
        require(replay['id'] == operation and replay['status'] == 'succeeded' and self.state(instance) == after,
                'the same admission key did not return the terminal sync unchanged')
        if via == 'engine':
            done = {step['name']: step for step in summary['steps'] if step['status'] == 'done'}
            journal = summary['journal']
            require(set(SYNC_STEPS) | {'sync'} <= set(done) and all(sum(item['record'] == 'open' and item['operation'] == f'{operation}:{step}' for item in journal) == 1
                                                         for step in SYNC_STEPS), f'Sync {operation} did not execute each step once on the Node')
            cleared = {step: summary_step['status'] for summary_step in summary['steps'] for step in [summary_step['name']] if step.startswith('clear-')}
            require(set(cleared.values()) == {'done'}, f'Sync {operation} did not clear its scratch: {cleared}')
            sent = {item['action'] for item in journal}
            require(sent <= SYNC_ACTIONS, f'Sync {operation} journaled actions outside the catalogue: {sorted(sent - SYNC_ACTIONS)}')
            if fault == 'receipt':
                require(done['fetch']['sends'] == 2 and sum(item['record'] == 'seen' and item['operation'] == f'{operation}:fetch' for item in journal) >= 2,
                        f'Sync {operation} did not resend its fetch')
        outcome = {'instance': instance, 'group': group, 'sibling': other, 'advertisement': advertised, 'before': before, 'after': after,
                   'operation': summary, 'result': result, 'credential_hits': hits, 'bundled': bundled, 'imported_owners': owners,
                   'credential': self.credential_digest(operation), 'http_replay': {'id': replay['id'], 'status': replay['status']},
                   'request_through_terminal_ms': elapsed}
        self.syncs[key] = outcome
        self.record(key + '-sync', outcome)

    def sync_compare(self, engine, swamp):
        signed, legacy = self.syncs[engine], self.syncs[swamp]
        comparison = {'engine_ms': signed['request_through_terminal_ms'], 'swamp_ms': legacy['request_through_terminal_ms'],
                      'swamp_production_median_ms': 24500, 'same_copy': signed['instance'] == legacy['instance'],
                      'engine_steps_ms': step_timings(signed['operation']['steps']),
                      'swamp_gateway_start_ms': legacy['operation'].get('dispatch_timing'),
                      'same_result': signed['result'] == legacy['result'],
                      'bundled_engine': signed['bundled'], 'both_imported': not signed['before']['holds_tip'] and not legacy['before']['holds_tip']}
        differs = sorted(field for field in set(signed['result']) | set(legacy['result']) if signed['result'].get(field) != legacy['result'].get(field))
        require(comparison['same_copy'] and comparison['same_result'] and comparison['both_imported'],
                f'the engine and Swamp syncs of the same copy state differ in {differs}')
        self.record('sync-comparison', comparison)


class CancelWatch:
    """Judges one waiting task cancel from samples. Each sample is the CLI's exit, read first, then one atomic Gateway snapshot of the
    cancel, its destroy and the copy's runtime row, which commit in one transaction. A sample never mixes reads from other times: the
    Node's container is read only after a snapshot showed the cancel ended (CancelLane.held_receipt)."""

    def __init__(self, cancel):
        self.cancel = cancel
        self.seen = {}
        self.cli_order = None
        # The CLI was seen running in a poll taken after a snapshot that already showed the cancel ended.
        self.running_after_end = False

    @property
    def ended(self):
        return 'cancel' in self.seen

    @property
    def done(self):
        return self.ended and 'cli' in self.seen

    def sample(self, exited, destroy, cancel, runtime, now):
        events = []
        # This sample's poll came after every earlier sample's snapshot, but before its own.
        if not exited and self.ended:
            self.running_after_end = True
        if runtime == 0 and 'record_gone' not in self.seen:
            self.seen['record_gone'] = now
            events.append(('copy record gone', {'cancel': cancel, 'destroy': destroy}))
        if destroy['status'] in TERMINAL and 'destroy' not in self.seen:
            self.seen['destroy'] = now
            events.append(('destroy ended', {'destroy': destroy, 'cancel': cancel}))
        if cancel['status'] in TERMINAL and not self.ended:
            require(destroy['status'] == 'succeeded' and runtime == 0,
                    f'cancel {self.cancel} ended ({cancel["status"]}) while its destroy was {destroy["status"]} and the copy record was {"gone" if runtime == 0 else "present"}')
            self.seen['cancel'] = now
            events.append(('cancel ended', {'cancel': cancel, 'destroy': destroy}))
        if exited and 'cli' not in self.seen:
            # The exit was read before this snapshot: a snapshot that still shows the cancel unended means the CLI left early. Otherwise the
            # exit may have come between the poll before the terminal snapshot and the end's commit: a strict order holds only when a poll
            # after that snapshot still saw the CLI running. The CLI's own answer is the evidence either way.
            require(self.ended, f'the CLI exited while cancel {self.cancel} was still {cancel["status"]}')
            self.cli_order = 'after the cancel ended' if self.running_after_end else 'not distinguished from the cancel end'
            self.seen['cli'] = now
            events.append(('cli task:cancel exited', {'order': self.cli_order}))
        return events


class CancelLane(SyncLane):
    """task:cancel of a group that owns a copy, through the CLI: the cancel runs while the copy's destroy runs and takes its end."""
    KINDS = CloneLane.KINDS

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.fleet_contract = fleet_contract
        self.started_at = time.monotonic()

    def at(self):
        return round((time.monotonic() - self.started_at) * 1000)

    def cli(self, *args, form='json'):
        result = self.run.fleet.cli(list(args), timeout=600, form=form)
        return {'rc': result['rc'], 'json': result['json'], 'stdout': result['stdout'][-2000:], 'stderr': result['stderr'][-500:], 'secs': result['secs']}

    def group_row(self, group):
        return self.db(f'SELECT id, status, taskable_id FROM tasks WHERE id={group}')[0]

    def operation_times(self, operation):
        return self.db(f"""SELECT id, kind, status, error_code, lock_key, created_at, started_at, finished_at,
            json_extract(result,'$.destroy_operation_id') AS destroy FROM operations WHERE id={operation}""")[0]

    def snapshot(self, destroy, cancel, instance):
        rows = self.db(f"""SELECT o.id, o.kind, o.status, o.error_code, o.lock_key, o.created_at, o.started_at, o.finished_at,
            json_extract(o.result,'$.destroy_operation_id') AS destroy,
            (SELECT count(*) FROM instance_runtimes WHERE instance_id={instance}) AS runtime FROM operations o WHERE o.id IN ({destroy},{cancel})""")
        found = {row['id']: row for row in rows}
        runtime = found[destroy].pop('runtime')
        found[cancel].pop('runtime')
        return found[destroy], found[cancel], runtime

    def cancels(self, group):
        return [row['id'] for row in self.db(f"SELECT id FROM operations WHERE kind='tasks.cancel' AND target_type='task_group' AND target_id={group} ORDER BY id")]

    def start_copy(self, name):
        self.set_capability(True)
        code, group, error = self.api('POST', 'tasks', {'project_id': self.project, 'title': 'Cancel proof ' + name, 'brief': '**Problem:**\n- The cancel proof needs a started task copy.\n\n**Expected outcome:**\n- The copy starts, so the proof can run task:cancel on it.\n\n**Guardrails:**\n- Decided: proof only; no change lands.',
                                                        'status': 'todo', 'orchestration': 'external',
                                                        'deliverables': [{'id': 'cancel', 'type': 'file', 'description': 'Cancel proof.', 'path': 'proof-cancel.txt', 'change': 'created'},
                                                                         {'id': 'cancel-check', 'type': 'command', 'description': 'Proof command.', 'command': 'true'}]})
        require(code == 201, f'task group admission: HTTP {code} {error}')
        group = int(group['id'])
        self.groups[name] = group
        operation = int(self.admitted('POST', f'tasks/{group}/start', {}, name + '-start')['id'])
        self.terminal(operation, seconds=600)
        found = self.db(f"""SELECT i.id, i.task_workspace_owner_id, r.clone_source_instance_id FROM tasks t
            JOIN instances i ON i.id=t.taskable_id JOIN instance_runtimes r ON r.instance_id=i.id WHERE t.id={group}""")
        require(found and found[0]['task_workspace_owner_id'] == group and found[0]['clone_source_instance_id'] == self.default,
                f'task:start {operation} did not leave the group its own copy')
        instance = int(found[0]['id'])
        self.clones[name] = {'instance': instance, 'create': operation}
        wait_for(lambda: self.api('GET', f'instances/{instance}')[1]['status'] == 'active', f'copy {instance} is not active', 120, 2)
        before = self.resources(instance)
        require(before['incus'] == ['Running'], f'copy {instance} is not running')
        self.record(name + '-copy', {'group': group, 'instance': instance, 'start_operation': self.operation_row(operation),
                                     'group_row': self.group_row(group), 'resources': before})

    def refusal(self, label, result, code, operation):
        document = result['json'] if isinstance(result['json'], dict) else {}
        error = document.get('error') or {}
        details = error.get('details') or {}
        require(result['rc'] != 0 and error.get('code') == code and details.get('operation_id') == operation,
                f'{label} --json: expected {code} naming Operation {operation}, got rc {result["rc"]} {error.get("code")} {details}')
        return {'rc': result['rc'], 'code': error.get('code'), 'operation_id': details.get('operation_id')}

    def human_refusal(self, label, result, message, operation):
        # Human output prints the error's message and its details, not its code (the --json form names the code).
        text = result['stdout'] + result['stderr']
        require(result['rc'] != 0 and message in text and re.search(rf'\b{operation}\b', text),
                f'{label}: the human output does not say "{message}" and name Operation {operation}')
        return {'rc': result['rc'], 'text': text.strip()[-600:]}

    def cancel(self, name, fault=None):
        require(fault in ('held-receipt', 'removal'), 'invalid cancel case')
        group, instance = self.groups[name], self.clones[name]['instance']
        before = self.group_row(group)
        require(before['taskable_id'] == instance and before['status'] not in ('cancelled', 'completed'), f'group {group} is not bound to its copy')
        evidence = {'group': group, 'instance': instance, 'group_before': before, 'fault': fault, 'events': []}

        def event(what, **data):
            evidence['events'].append({'at_ms': self.at(), 'event': what, **data})

        try:
            if fault == 'removal':
                self.removal_fault(group, instance, before, evidence, event)
            else:
                self.held_receipt(group, instance, evidence, event)
        finally:
            self.record(name + '-cancel', evidence)

    def held_receipt(self, group, instance, evidence, event):
        # The engine's receipt consumer stops, so the destroy cannot end while the checks run; the destroy itself still goes out.
        self.systemctl('gateway', 'stop', ENGINE_UNIT)
        process = None
        try:
            argv = [*self.fleet_contract.ORBIT, 'task:cancel', str(group), '--yes', '--json']
            process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                       env=self.fleet_contract.cli_env(), cwd='/', start_new_session=True)
            event('cli task:cancel started')
            cancel = wait_for(lambda: self.cancels(group), f'no tasks.cancel of group {group} was recorded', 60)[0]
            row = wait_for(lambda: (lambda r: r if r['destroy'] else None)(self.operation_times(cancel)), f'cancel {cancel} names no destroy', 30)
            destroy = int(row['destroy'])
            evidence.update(cancel=cancel, destroy=destroy)
            waiting, destroy_row = self.operation_times(cancel), self.operation_times(destroy)
            event('cancel recorded', cancel=waiting, destroy=destroy_row, copy_runtime=self.runtime(instance))
            require(waiting['status'] == 'running' and waiting['lock_key'] is None and destroy_row['status'] not in TERMINAL
                    and process.poll() is None and self.runtime(instance) is not None,
                    f'cancel {cancel} is not running beside its unended destroy {destroy} with the copy recorded')
            refused_json = self.cli('operation:cancel', str(cancel))
            refused_human = self.cli('operation:cancel', str(cancel), form='human')
            repeat_json = self.cli('task:cancel', str(group), '--yes')
            repeat_human = self.cli('task:cancel', str(group), '--yes', form='human')
            evidence['operation_cancel'] = {'json': self.refusal('operation:cancel', refused_json, 'tasks.cancel_waits_for_destroy', destroy),
                                            'human': self.human_refusal('operation:cancel', refused_human, 'cannot be stopped', destroy)}
            evidence['repeat_cancel'] = {'json': self.refusal('repeat task:cancel', repeat_json, 'operation.target_busy', destroy),
                                         'human': self.human_refusal('repeat task:cancel', repeat_human, 'Task cancellation already owns this group', destroy)}
            still = self.operation_times(cancel)
            require(still['status'] == 'running' and self.cancels(group) == [cancel] and process.poll() is None,
                    f'the refusals changed cancel {cancel} or admitted another cancel')
            event('refusals checked', cancel=still, destroy=self.operation_times(destroy), copy_resources=self.resources(instance),
                  copy_runtime=self.runtime(instance))
        except BaseException:
            if process is not None:
                process.kill()
                process.communicate()
            self.systemctl('gateway', 'start', ENGINE_UNIT)
            # The destroy goes on: cleanup meets the group only after its cancel ended.
            if cancel := evidence.get('cancel'):
                wait_for(lambda: self.operation_times(cancel)['status'] in TERMINAL, f'cancel {cancel} did not end', 300, 1)
            raise
        finally:
            self.systemctl('gateway', 'start', ENGINE_UNIT)
        event('receipt consumer started')
        watch = CancelWatch(cancel)
        deadline = time.monotonic() + 300
        while time.monotonic() < deadline and not watch.done:
            exited = process.poll() is not None
            destroy_row, cancel_row, runtime = self.snapshot(destroy, cancel, instance)
            for what, data in watch.sample(exited, destroy_row, cancel_row, runtime, self.at()):
                event(what, **data)
            if watch.ended and 'container_absent' not in watch.seen:
                # Only after the snapshot showed the cancel ended: the Node no longer has the copy's container.
                require(not self.resources(instance)['incus'], f'cancel {cancel} ended while the Node still had the copy container')
                watch.seen['container_absent'] = self.at()
                event('copy container absent on the Node', after='cancel ended')
            time.sleep(0.2)
        if 'cli' not in watch.seen:
            process.kill()
        stdout, _stderr = process.communicate(timeout=30)
        require(watch.done, f'cancel {cancel} or its CLI did not end')
        ran = self.db(f"SELECT json_extract(state,'$.swamp_run_id') AS run FROM operations WHERE id={destroy}")[0]['run']
        require(ran == f'engine-{destroy}', f'the copy destroy {destroy} did not run on the engine ({ran})')
        answer = parsed('task:cancel --json', stdout)
        ended = self.operation_times(cancel)
        # The CLI's own answer shows it waited: it printed the cancel as ended, as the Gateway recorded it.
        require(process.returncode == 0 and answer.get('id') == cancel and answer.get('status') == 'succeeded' and answer.get('finished_at')
                and ended['status'] == 'succeeded' and ended['finished_at'] >= self.operation_times(destroy)['finished_at'],
                f'cancel {cancel} did not end succeeded after its destroy and the copy removal')
        after = self.group_row(group)
        require(after['status'] == 'cancelled' and after['taskable_id'] is None, f'group {group} did not end cancelled without its copy')
        evidence.update(group_after=after, cli_answer={key: answer.get(key) for key in ('id', 'kind', 'status', 'error_code', 'finished_at')},
                        order_ms=watch.seen, cli_order=watch.cli_order, cancel_end=ended, destroy_end=self.operation_times(destroy))

    def removal_fault(self, group, instance, before, evidence, event):
        # The copy's destroy deletes the container, then fails on an owned volume a profile still holds (as clone_destroy's held-volume).
        self.add_artifacts(instance)
        profile, inner = self.prefix + '-hold', f'inner-{instance}'
        self.incus('profile', 'create', profile, '--project', POOL)
        try:
            self.incus('profile', 'device', 'add', profile, 'hold', 'disk', 'pool=' + POOL, 'source=' + inner, 'path=/mnt/orbit-proof-hold', '--project', POOL)
            event('volume held')
            failed = self.cli('task:cancel', str(group), '--yes')
            event('cli task:cancel exited', rc=failed['rc'])
            cancel = self.cancels(group)[-1]
            row = self.operation_times(cancel)
            destroy = int(row['destroy'])
            destroy_row = self.operation_times(destroy)
            group_row, runtime, resources = self.group_row(group), self.runtime(instance), self.resources(instance)
            answer = failed['json'] if isinstance(failed['json'], dict) else {}
            evidence['failed'] = {'cancel': row, 'destroy': destroy_row, 'cli': {key: answer.get(key) for key in ('id', 'status', 'error_code')},
                                  'cli_rc': failed['rc'], 'cli_stdout': failed['stdout'][-800:], 'group': group_row, 'runtime': runtime, 'resources': resources}
            require(failed['rc'] != 0 and answer.get('id') == cancel and answer.get('status') == 'failed'
                    and destroy_row['status'] == 'failed' and destroy_row['error_code'] == 'instance.removal_incomplete'
                    and row['status'] == 'failed' and row['error_code'] == destroy_row['error_code'] and row['finished_at'] >= destroy_row['finished_at']
                    and group_row == before and runtime and runtime['status'] == 'removing' and not resources['incus'],
                    f'cancel {cancel} did not fail with its destroy {destroy} and leave the group running and bound')
        finally:
            self.incus('profile', 'delete', profile, '--project', POOL)
        event('volume released')
        second = self.cli('task:cancel', str(group), '--yes', '--discard')
        event('second cli task:cancel exited', rc=second['rc'])
        again = self.cancels(group)[-1]
        row = self.operation_times(again)
        destroy_row = self.operation_times(int(row['destroy']))
        answer = second['json'] if isinstance(second['json'], dict) else {}
        after = self.group_row(group)
        evidence['second'] = {'cancel': row, 'destroy': destroy_row, 'cli': {key: answer.get(key) for key in ('id', 'status', 'error_code')},
                              'cli_rc': second['rc'], 'group': after}
        require(again != cancel and second['rc'] == 0 and answer.get('id') == again and answer.get('status') == 'succeeded'
                and destroy_row['status'] == 'succeeded' and destroy_row['id'] != destroy and row['status'] == 'succeeded'
                and row['finished_at'] >= destroy_row['finished_at'] and self.runtime(instance) is None and not any(self.resources(instance).values())
                and after['status'] == 'cancelled' and after['taskable_id'] is None,
                f'the second cancel {again} did not succeed with its destroy and remove the copy')


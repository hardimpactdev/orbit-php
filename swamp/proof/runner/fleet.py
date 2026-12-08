"""The nested fleet as the runner sees it: shell on a Node and the real `orbit` CLI. Tests replace this class."""
import concurrent.futures
import hashlib
import json
import os
import pwd
import runpy
import select
import shutil
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parent))
# The prompt driver and the ufw shim loop by nature, so they live with the guest programs, outside the Swamp-shape
# rules for step code.
sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'tools/swamp-proof-guest'))
import fleet_diagnostics  # noqa: E402
import terminal  # noqa: E402

# The candidate CLI of the checkout this runner runs from, with the profile `nested` that the fleet start adds on the outer machine.
ORBIT = ['php', str(Path(__file__).resolve().parents[3] / 'apps/cli/orbit')]
# Fixed columns keep human text assertions independent of the runner's terminal (including wide Node tables).
COLUMNS = '240'
# The nested Nodes: the managed user is `orbit` with this home on every Node, whatever the outer machine is.
NODE_HOME = '/home/orbit'
NODE_USER = '1000'   # the managed user `orbit` of a Node
# The tested checkout, where the nested Nodes see it (the fleet start mounts it on the Gateway and the app-dev Node; a case that runs the CLI
# on another Node needs the runner to mount it there before scheduling). Nothing installs an `orbit` binary on a nested Node: the Gateway's CLI converge does that for the real fleet only.
CHECKOUT = Path(__file__).resolve().parents[3]
NODE_CHECKOUT = NODE_HOME + '/orbit'
NODE_ORBIT = ['php', NODE_CHECKOUT + '/apps/cli/orbit']
NESTED_GATEWAY = '10.45.0.1'   # the hub address of the nested Gateway on the nested network
NESTED_CA = NODE_HOME + '/.orbit/nested-ca.pem'   # where a Node keeps its copy of the nested CA
PROFILE = 'nested'
ROLES = ('gateway', 'app-dev', 'app-prod')
SKIPPED_INTERFACES = ('lo', 'orbit', 'docker0')
GUEST_PREFIX = 'nested-'
GATEWAY_GUEST = GUEST_PREFIX + 'gateway'
RECORD_PREPARATION = __name__ == '__main__' and '--record-output' in sys.argv[1:]
CLI_SECONDS = 240
COPY_OPERATION_SECONDS = 600
# The commands whose CLI waits for an Operation that installs software on a Node. In a copy the fleet's host shares its disk and its package
# downloads with other copies, so they get COPY_OPERATION_SECONDS. A timeout stops the batch: the Operation may still hold the Node.
NODE_OPERATIONS = ('node:converge', 'node:role:add')


def node_operation(args):
    return bool(args) and args[0] in NODE_OPERATIONS


# The commands whose CLI follows an Operation that builds and probes a production release: a clone installs the Vite+ runtime and
# publishes a Route, a deploy runs its deploy steps (a composer install) and Route checks. Their runs pass 240 s in a copy, so they
# always get COPY_OPERATION_SECONDS, and a timeout stops the batch as a Node Operation's does: the Operation may still hold the Instance.
RELEASE_OPERATIONS = ('instance:clone', 'instance:deploy')


def release_operation(args):
    return bool(args) and args[0] in RELEASE_OPERATIONS


def long_operation(args):
    """A CLI call whose timeout leaves an Operation running that the next case must not meet: the batch stops."""
    return node_operation(args) or release_operation(args)


class FleetError(Exception):
    def __init__(self, message, *, returncode=None):
        super().__init__(message)
        self.returncode = returncode


def preparation_event(**event):
    if __name__ == '__main__':
        print('orbit-proof: ' + json.dumps(event), file=sys.stderr, flush=True)


# The agent the nested Nodes run, executor included (docs/cli/proof/proof.mdx#the-agent-under-test). The nested Gateway gives its Nodes
# the delivery that `apps/agent/delivery/manifest.json` of the checkout names (config `orbit.agent.delivery`). While the agent source is
# the pinned commit that delivery is the pin; otherwise the run builds the agent source of the checkout once. Either way its Linux
# artifacts sit in one cache folder for each delivery and commit (`pin/<commit>` or `build/<commit>`), and every batch's setup installs
# that one executor and verifies it runs.
AGENT_SOURCE = CHECKOUT / 'apps/agent'
AGENT_PIN = CHECKOUT / 'apps/gateway/resources/agent/frozen-manifest.json'
AGENT_DELIVERY = AGENT_SOURCE / 'delivery/manifest.json'
GUEST_DELIVERY = '/var/cache/orbit-proof/agent'   # where each nested Node keeps the artifacts that its converge installs
EXECUTOR_KEY = 'executor-linux-x86_64'
EXECUTOR_PATH = '/usr/local/libexec/orbit-executor'
EXECUTOR_UNIT = 'orbit-executor.service'
BUILD_SECONDS = 1500


def delivery_cache():
    """The deliveries, one folder for each delivery and commit, in the home of the user that runs the runner: they outlive the checkout's resets."""
    return Path(outer_home()) / '.cache/orbit-proof/agent'


def agent_source_commit():
    """The last commit that changed the agent source, by the delivery's own pathspecs (`apps/agent/source-paths.json`, as
    `scripts/source-commit` reads them). Agent source that is not committed, a tracked change or an untracked file alike, is refused:
    the report names the commit whose executor ran."""
    paths = json.loads((AGENT_SOURCE / 'source-paths.json').read_text())
    dirty = Fleet.must(['git', '-C', str(CHECKOUT), 'status', '--porcelain', '--untracked-files=all', '--', *paths],
                       'cannot read the agent source state').stdout.strip()
    if dirty:
        raise FleetError('the agent source has uncommitted or untracked changes: commit them, so the proof builds and names the executor of a commit')
    return Fleet.must([str(AGENT_SOURCE / 'scripts/source-commit')], 'cannot read the agent source commit').stdout.strip()


def build_env():
    home = outer_home()
    return {'PATH': f'{home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin', 'HOME': home,
            **{key: os.environ[key] for key in ('HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy', 'NO_PROXY', 'no_proxy') if key in os.environ}}


def rust_toolchain():
    """The Rust toolchain of the user that runs the runner, with the static Linux target that `build-delivery` builds by default. A copy whose
    image lacks it gets it once, as the runner builds the pinned Ansible controller: the C linkers from the distribution, Rust from rustup."""
    env = build_env()
    cargo = Path(outer_home()) / '.cargo/bin/cargo'
    if not (os.access(cargo, os.X_OK) and os.access('/usr/bin/musl-gcc', os.X_OK) and os.access('/usr/bin/cc', os.X_OK)):
        Fleet.must(['sudo', '-n', 'env', *(f'{key}={value}' for key, value in env.items() if 'proxy' in key.lower()), 'DEBIAN_FRONTEND=noninteractive',
                    'apt-get', 'install', '-y', '-q', 'build-essential', 'musl-tools'], 'cannot install the C linkers for the agent build', timeout=600)
        if not os.access(cargo, os.X_OK):
            Fleet.must(['sh', '-c', 'curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal',
                        ], 'cannot install Rust for the agent build', timeout=600)
    Fleet.must([str(Path(outer_home()) / '.cargo/bin/rustup'), 'target', 'add', 'x86_64-unknown-linux-musl'],
               'cannot add the static Linux target for the agent build', timeout=300)


def file_sha256(path):
    with open(path, 'rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def fetch_pin(pin, staged):
    """The pin's Linux artifacts, each checked against its pinned digest, and the pin as the folder's manifest."""
    staged.mkdir(parents=True)
    for key, artifact in pin['artifacts'].items():
        if key.endswith('linux-x86_64'):
            target = staged / artifact['path']
            Fleet.must(['curl', '--silent', '--show-error', '--fail', '--location', '--max-time', '180', '--output', str(target), artifact['url']],
                       f'cannot fetch the pinned {key}', timeout=190)
            if file_sha256(target) != artifact['sha256']:
                raise FleetError(f'the pinned {key} does not match its digest')
    (staged / 'manifest.json').write_text(json.dumps(pin, indent=2) + '\n')


def build_delivery(commit, staged):
    rust_toolchain()
    try:
        done = subprocess.run([str(AGENT_SOURCE / 'scripts/build-delivery'), str(staged), '--commit', commit], capture_output=True, text=True,
                              timeout=BUILD_SECONDS, env=build_env(), cwd=str(AGENT_SOURCE), stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise FleetError(f'cannot build the agent source {commit}: {type(error).__name__}') from error
    if done.returncode != 0:
        raise FleetError(f'cannot build the agent source {commit}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-200:]}')


def candidate_delivery(build=False):
    """`(manifest, folder, source)`: the delivery of the agent source commit, `source` `pin` when that commit is the pinned one, else
    `build`. The cache is keyed by both, so a local build never stands in for a pin of the same commit, nor a pin for a build, and
    `source` names the folder the delivery came from. The source must be clean before anything else is read. Only `build` fills a missing
    cache folder (a download of the pin's artifacts, or a build); a batch that finds none is an infrastructure failure that names the
    commit. A failed fill leaves no folder."""
    commit = agent_source_commit()
    pin = json.loads(AGENT_PIN.read_bytes())
    source = 'pin' if commit == pin['commit'] else 'build'
    folder = delivery_cache() / source / commit
    if not (folder / 'manifest.json').is_file():
        if not build:
            raise FleetError(f'no {source} delivery of the agent source {commit}: the proof run prepares it before its first batch')
        folder.parent.mkdir(parents=True, exist_ok=True)
        staged = folder.with_name(f'.{commit}-{os.getpid()}')
        shutil.rmtree(staged, ignore_errors=True)
        try:
            if source == 'pin':
                fetch_pin(pin, staged)
            else:
                build_delivery(commit, staged)
            try:
                staged.rename(folder)
            except OSError:
                if not (folder / 'manifest.json').is_file():   # another run of the same commit placed it first
                    raise
        finally:
            shutil.rmtree(staged, ignore_errors=True)   # a failed fill, or the loser of a race, leaves no partial artifacts
    manifest = json.loads((folder / 'manifest.json').read_bytes())
    if source == 'pin' and manifest != pin:
        raise FleetError(f'the cached delivery of {commit} is not the pin')
    return manifest, folder, source


def guest_manifest(manifest):
    """The delivery as the nested Nodes see it: its Linux artifacts where `place_delivery` pushes them. The nested Gateway reads `path`
    (AgentDelivery::localFile) and a converge downloads `url` on its Node: both are the pushed file."""
    artifacts = {key: {**artifact, 'path': f'{GUEST_DELIVERY}/{artifact["path"]}', 'url': f'file://{GUEST_DELIVERY}/{artifact["path"]}'}
                 for key, artifact in manifest['artifacts'].items() if key.endswith('linux-x86_64')}
    return {**manifest, 'artifacts': artifacts}


def place_delivery(manifest, folder, guests):
    """Give the nested Nodes the delivery: its Linux artifacts are pushed to each Node, where its URL names them, and the nested
    Gateway's delivery manifest names them. Returns the manifest that the observers install, and whether the Gateway's manifest changed
    (its long-running workers then read it again)."""
    for key, artifact in manifest['artifacts'].items():
        if key.endswith('linux-x86_64'):
            for guest in guests:
                Fleet.must(['incus', 'file', 'push', '--create-dirs', '--mode', '0644', str(folder / artifact['path']),
                            f'{guest}{GUEST_DELIVERY}/{artifact["path"]}'], f'cannot give {guest} the agent delivery', hosts=guest)
    manifest = guest_manifest(manifest)
    body = json.dumps(manifest, indent=2) + '\n'
    if AGENT_DELIVERY.is_file() and AGENT_DELIVERY.read_text() == body:
        return manifest, False
    staged = AGENT_DELIVERY.with_name(f'.manifest-{os.getpid()}.json')
    staged.write_text(body)
    staged.chmod(0o444)
    staged.replace(AGENT_DELIVERY)
    return manifest, True


def executor_order(request, what):
    """One call of tools/swamp-proof-guest/executor-order.php in the nested Gateway, as its managed user: its JSON answer."""
    command = ['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'runuser', '-u', 'orbit', '--', 'env', 'HOME=' + NODE_HOME,
               'ORBIT_HOME=' + NODE_HOME + '/.orbit', 'php', NODE_CHECKOUT + '/tools/swamp-proof-guest/executor-order.php']
    done = Fleet.must(command, what, timeout=60, stdin_text=json.dumps(request))
    try:
        return json.loads(done.stdout)
    except ValueError:
        raise FleetError(f'{what} [{GATEWAY_GUEST}]: exit 0, expected the executor helper JSON') from None


def executor_intents(node_ids):
    """The executor install of each Node as the nested Gateway's converge plans it (NodeExecutorInput): its keys plus the proof key's
    public half, and the machine bus, so engine orders reach the Node. A Gateway that runs the engine must give every Node the bus URL
    (C3, `check_bus`)."""
    planned = executor_order({'mode': 'install', 'nodes': node_ids}, 'cannot plan the executor install on the nested Gateway')
    try:
        intents, bus = planned['nodes'], planned['bus']
    except (KeyError, TypeError) as error:
        raise FleetError(f'cannot plan the executor install on the nested Gateway: {type(error).__name__}') from error
    check_bus(bus)
    if bus['engine']:
        for role, intent in intents.items():
            if intent is not None and not intent.get('bus_url'):
                raise FleetError(f'{role}: the nested Gateway runs the engine but planned the executor without a machine bus URL')
    return intents


def install_executors(fleet, manifest, controller, collections, phases=None):
    """Install and configure the delivery's executor on every nested Node, with the converge's own tasks
    (`tasks/node-executor.yml`), then verify that the file on disk and the running process are that executor. `{role: sha256}`."""
    want = manifest['artifacts'][EXECUTOR_KEY]['sha256']
    intents = executor_intents({role: node['node_id'] for role, node in fleet.nodes.items()})
    planned = {GUEST_PREFIX + role: intent for role, intent in intents.items() if intent is not None}
    for host, intent in planned.items():
        if intent.get('skip') is not None or intent.get('plan_error') is not None or intent.get('sha256') != want:
            condition = ('the plan skips the install' if intent.get('skip') is not None else
                         'the install plan was refused' if intent.get('plan_error') is not None else 'the planned digest differs')
            raise FleetError(f'{host}: the planned executor is not the delivery: {condition}')
    if not planned:
        raise FleetError('no nested Node runs an executor family')
    if phases:
        phases.lap('executor_plan')
    Fleet.must(['env', 'ANSIBLE_CONFIG=' + str(CHECKOUT / 'swamp/ansible/ansible.cfg'), 'ANSIBLE_COLLECTIONS_PATH=' + str(collections),
                str(controller / 'ansible-playbook'), '-i', ','.join(planned) + ',', '-e', json.dumps({'proof_executor_intents': planned}),
                str(CHECKOUT / 'swamp/ansible/proof-executors.yml')], 'proof-executors.yml: cannot install the delivery executor on the proof fleet',
               timeout=240, hosts=', '.join(planned), play=True)
    if phases:
        phases.lap('executors_play')
    digests = {}
    for host in planned:
        role = host[len(GUEST_PREFIX):]
        script = (f'pid=$(systemctl show -p MainPID --value {EXECUTOR_UNIT}); test "$pid" -gt 0 && '
                  f'sha256sum {EXECUTOR_PATH} /proc/$pid/exe | cut -d" " -f1')
        done = Fleet.must(['incus', 'exec', host, '--', 'sh', '-c', script], f'{host}: cannot read the running executor')
        found = done.stdout.split()
        if found != [want, want]:
            raise FleetError(f'{host}: verify the installed and running executor: exit 0, expected both digests to match the delivery')
        digests[role] = want
    if phases:
        phases.lap('executors_verify')
    return digests
# The outer machine is the machine this runner runs on and that holds the nested containers. Its facts come from this
# process alone: the user that runs it. Nothing here asks which kind of machine it is.
def outer_home():
    """The home of the user that runs the runner, as the operating system gives it (`HOME` can name another user's home after `sudo`)."""
    return pwd.getpwuid(os.getuid()).pw_dir


def outer_orbit_home():
    """The CLI home: where the CLI keeps its profiles and where the fleet start pins the nested CA. It is always in the user's home; the
    environment of the runner does not move it, because the fleet start does not read that environment."""
    return outer_home() + '/.orbit'


def outer_ca():
    """The nested CA that the fleet start pins on the outer machine."""
    return outer_orbit_home() + '/nested-ca.pem'


def cli_env():
    """The whole environment of a CLI call on the outer machine. The CLI refuses a home that another user owns, so the home is the runner's own."""
    return {'PATH': '/usr/local/bin:/usr/bin:/bin', 'HOME': outer_home(), 'ORBIT_HOME': outer_orbit_home(), 'COLUMNS': COLUMNS}


class Fleet:
    """`nodes` maps a role to `{instance, node_id, bridge}`: the Incus guest, the Node ID in the nested Gateway
    and the address the other Nodes use to reach it."""

    def __init__(self, nodes):
        self.nodes = nodes
        self.agent = None   # the agent delivery the prepared Nodes run: {commit, version, source, executor_sha256}
        self.executor = None   # its executor on the outer machine, which fixtures install on a Node: {file, sha256}
        self.setup = None   # how the batch setup ran: {phases: {name: seconds}, ...}
        self._checkout_shift = None

    def sh(self, node, command, timeout=60, stdin_text=None):
        try:
            return subprocess.run(['incus', 'exec', self.nodes[node]['instance'], '--', 'sh', '-c', command], capture_output=True, text=True,
                                  timeout=timeout, input=stdin_text, stdin=None if stdin_text is not None else subprocess.DEVNULL)
        except subprocess.TimeoutExpired as error:
            return subprocess.CompletedProcess(['incus', 'exec', node], 124, error.stdout or '', 'timeout')

    def checkout_shift(self):
        if self._checkout_shift is None:
            gateway = self.nodes['gateway']['instance']
            shift = self.must(['incus', 'config', 'device', 'get', gateway, 'checkout', 'shift'], 'cannot read the fleet checkout mode').stdout.strip()
            if shift not in ('true', 'false'):
                raise FleetError(f'unknown fleet checkout shift: {shift!r}')
            self._checkout_shift = shift
        return self._checkout_shift

    def cli_timeout(self, args):
        if release_operation(args):
            return COPY_OPERATION_SECONDS
        return COPY_OPERATION_SECONDS if node_operation(args) and self.checkout_shift() == 'false' else CLI_SECONDS

    def cli(self, args, timeout=None, form='json', node=None):
        """Run the CLI without a terminal. The human form leaves out `--json`. With `node` the call uses the prepared checkout on that
        Node, run as its managed user: the Gateway sees that Node as the caller."""
        timeout = self.cli_timeout(args) if timeout is None else timeout
        started = time.time()
        words = list(args)
        if form == 'json':
            words.insert(words.index('--') if '--' in words else len(words), '--json')
        if node:
            completed = self.incus_exec(node, [*NODE_ORBIT, *words], timeout)
        else:
            completed = subprocess.run([*ORBIT, *words], capture_output=True, text=True, timeout=timeout, env=cli_env(), cwd='/',
                                       stdin=subprocess.DEVNULL)
        try:
            parsed = json.loads(completed.stdout) if form == 'json' else None
        except ValueError:
            parsed = None
        return {'rc': completed.returncode, 'json': parsed, 'stdout': completed.stdout, 'stderr': completed.stderr,
                'secs': round(time.time() - started, 2), 'args': ['orbit', *words]}

    def doctor_healthy(self, timeout=40):
        """Doctor of the nested Gateway, read over its own API as the operator (as the fleet reset's readiness reads it), never through the
        orbit CLI: True when its body says healthy."""
        done = subprocess.run(['curl', '--silent', '--show-error', '--noproxy', '*', '--max-time', str(max(1, timeout - 5)), '--cacert', outer_ca(),
                               '-X', 'POST', '-H', 'Content-Type: application/json', '-d', '{}', f'https://{NESTED_GATEWAY}/api/v1/doctor'],
                              capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)
        return done.returncode == 0 and done.stdout.startswith('{"data":{"healthy":true')

    def operations(self, kind=None, target_type=None, target_id=None):
        """The operation:list API applies these filters before selecting the newest page. The CLI has no generic target filters."""
        query = urlencode({key: value for key, value in {'kind': kind, 'target_type': target_type, 'target_id': target_id}.items() if value is not None})
        done = subprocess.run(['curl', '--silent', '--show-error', '--fail-with-body', '--max-time', '60', '--cacert', outer_ca(),
                               f'https://{NESTED_GATEWAY}/api/v1/operations?{query}'],
                              capture_output=True, text=True, timeout=65, stdin=subprocess.DEVNULL)
        try:
            parsed = json.loads(done.stdout)
        except ValueError:
            parsed = None
        return {'rc': done.returncode, 'json': parsed, 'stdout': done.stdout, 'stderr': done.stderr}

    def api(self, request, timeout=240):
        """One public HTTP or MCP request to the nested Gateway as the operator, and the Operation it started when `request` asks to follow
        one (tools/swamp-proof-guest/api_call.py, whose wait for the Operation lives outside the step code)."""
        payload = {'url': f'https://{NESTED_GATEWAY}', 'ca': outer_ca(), **request}
        done = self.must([sys.executable, '-I', str(CHECKOUT / 'tools/swamp-proof-guest/api_call.py')],
                         f"{request['method']} {request['path']}", timeout=timeout, hosts=GATEWAY_GUEST, stdin_text=json.dumps(payload))
        try:
            return json.loads(done.stdout)
        except ValueError as error:
            raise FleetError(f"{request['method']} {request['path']} [{GATEWAY_GUEST}]: exit 0, the request helper printed no JSON") from error

    def incus_exec(self, node, argv, timeout=60):
        """A program as orbit with its primary and supplementary groups (work opens the checkout)."""
        return subprocess.run(['incus', 'exec', self.nodes[node]['instance'], '--cwd', NODE_HOME, '--env', 'HOME=' + NODE_HOME, '--env', 'COLUMNS=' + COLUMNS, '--', 'runuser', '-u', 'orbit', '--', *argv],
                              capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)

    def prepare_cli_callers(self, items):
        """Prepare each required caller once, before any case can take a Node lock.
        The outer machine supplies the default and gateway caller; only other Nodes need preparation."""
        callers = {step.args.get('as') for step in items if step.name == 'cli'} - {None, 'gateway'}
        for node in sorted(callers):
            if node not in self.nodes:
                raise FleetError(f'cli as {node}: not a Node of the fleet')
            try:
                self.prepare_node_cli(node)
            except subprocess.TimeoutExpired as error:
                raise FleetError(f'{node}: CLI caller preparation timed out after {error.timeout} seconds') from error

    def prepare_node_cli(self, node):
        """Make the tested CLI run on `node` as that Node: the checkout mounted, and a profile that names the nested Gateway.

        A restore of `base` takes both back when the Node had neither at the time, so the runner prepares required callers
        before scheduling cases. A step that cannot be done is a `FleetError` that names it, and not the exit status 127 of a missing program.
        """
        guest = self.nodes[node]['instance']
        shift = self.checkout_shift()
        mounted = subprocess.run(['incus', 'config', 'device', 'get', guest, 'checkout', 'source'], capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
        if mounted.returncode != 0 or mounted.stdout.strip() != str(CHECKOUT):
            # A copy holds this device and ID map in base. Changing raw.idmap here would remap a running Node.
            if shift == 'false':
                raise FleetError(f'{node}: the fleet base lacks the tested checkout; refresh the fleet before proving it')
            self.must(['incus', 'config', 'device', 'add', guest, 'checkout', 'disk', f'source={CHECKOUT}', f'path={NODE_CHECKOUT}', 'shift=true'], f'{node}: cannot mount the tested checkout')
        if shift == 'false':
            # The copy's checkout is group-accessible only. Its ID map preserves that GID; app-prod's seed has no work group yet.
            gid = str(CHECKOUT.stat().st_gid)
            group = subprocess.run(['incus', 'exec', guest, '--', 'getent', 'group', gid], capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
            if group.returncode == 2:
                self.must(['incus', 'exec', guest, '--', 'groupadd', '--gid', gid, 'work'], f'{node}: cannot create the checkout group')
                group_name = 'work'
            elif group.returncode == 0 and len(group.stdout.strip().split(':')) == 4 and group.stdout.strip().split(':')[2] == gid:
                group_name = group.stdout.split(':')[0]
            else:
                raise FleetError(f'{node}: cannot read the checkout group')
            self.must(['incus', 'exec', guest, '--', 'usermod', '--append', '--groups', group_name, 'orbit'], f'{node}: cannot give orbit the checkout group')
        # The CLI keeps its profiles in config.json under the home it is given; the call reads the file, which a restore of `base` may have taken away.
        if self.incus_exec(node, ['grep', '-q', f'"{PROFILE}"', NODE_HOME + '/.orbit/config.json']).returncode == 0:
            return
        self.must(['incus', 'exec', guest, '--', 'runuser', '-u', 'orbit', '--', 'install', '-d', '-m', '0700', NODE_HOME + '/.orbit'], f'{node}: cannot make the CLI home')
        self.must(['incus', 'file', 'push', outer_ca(), f'{guest}{NESTED_CA}', '--uid', NODE_USER, '--gid', NODE_USER, '--mode', '0644'],
                  f'{node}: cannot give the nested CA')
        added = self.incus_exec(node, [*NODE_ORBIT, 'gateway:add', NESTED_GATEWAY, f'--name={PROFILE}', '--use', '--accept-ca-change', f'--ca={NESTED_CA}', '--json'], 120)
        if added.returncode != 0:
            raise FleetError(f'{node}: the tested CLI cannot add the profile {PROFILE}: exit {added.returncode}, {(added.stderr or added.stdout).strip()[-200:]}')

    @staticmethod
    def must(argv, what, timeout=120, *, hosts=None, play=False, stdin_text=None, accepted=(0,)):
        if hosts is None:
            hosts = argv[2] if argv[:2] == ['incus', 'exec'] else 'proof controller'
        step = f'{what} [{hosts}]'
        preparation_event(step=step)
        try:
            done = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, input=stdin_text,
                                  stdin=None if stdin_text is not None else subprocess.DEVNULL)
        except subprocess.TimeoutExpired as error:
            summary = f'{step}: timed out after {timeout} seconds, exit unavailable'
            if RECORD_PREPARATION:
                preparation_event(output=summary + Fleet.command_output(error.stdout, error.stderr, play, full=True))
            raise FleetError(summary + Fleet.command_output(error.stdout, error.stderr, play)) from None
        except OSError as error:
            raise FleetError(f'{step}: could not start ({error.strerror or type(error).__name__}), exit unavailable') from None
        cause = f'timed out, exit {done.returncode}' if done.returncode == 124 else f'exit {done.returncode}'
        if RECORD_PREPARATION:
            detail = Fleet.command_output(done.stdout, done.stderr, play, full=True)
            preparation_event(output=f'{step}: {cause}{detail}')
        if accepted is not None and done.returncode not in accepted:
            detail = Fleet.command_output(done.stdout, done.stderr, play)
            raise FleetError(f'{step}: {cause}{detail}', returncode=done.returncode)
        return done

    @staticmethod
    def command_output(stdout, stderr, play, *, full=False):
        if play:
            detail = fleet_diagnostics.ansible_output(stdout, stderr, CHECKOUT / 'swamp/ansible', full=full)
        else:
            detail = fleet_diagnostics.command_tail(stdout, stderr)
        return f'\n{detail}' if detail else ''

    def cli_background(self, args):
        """Start the CLI in its own session and return a handle. The Gateway keeps the Operation when the handle stops the CLI."""
        process = subprocess.Popen([*ORBIT, *args], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                   env=cli_env(), cwd='/', start_new_session=True)
        return Background(process)

    def background(self, node, command, stop):
        """Start a shell command on a Node that runs until the case ends; `stop` is a shell command on that Node that ends it."""
        process = subprocess.Popen(['incus', 'exec', self.nodes[node]['instance'], '--', 'sh', '-c', command], stdin=subprocess.DEVNULL,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)
        return NodeBackground(process, lambda: self.sh(node, stop))

    def cli_tty(self, args, script, timeout=120):
        """Run the CLI in a terminal and answer its prompts (see terminal.py)."""
        started = time.time()
        done = terminal.drive([*ORBIT, *args], script, {**cli_env(), 'TERM': 'xterm-256color'}, timeout)
        return {'rc': done['rc'], 'json': None, 'stdout': done['text'], 'stderr': '', 'secs': round(time.time() - started, 2), 'args': ['orbit', *args]}


# The fleet fingerprint, read before each batch's setup: what a reset to `base` must bring back each time, so the live proof of a task
# copy compares batch 1's with batch 2's. One read-only Laravel call in the nested Gateway gives its pending migrations and the counts.
FINGERPRINT_PHP = (
    '$m = app("migrator"); $files = $m->getMigrationFiles(array_merge([database_path("migrations")], $m->paths()));'
    ' echo json_encode(["pending_migrations" => count(array_diff(array_keys($files), $m->getRepository()->getRan())),'
    ' "nodes" => App\\Models\\Node::count(), "access_grants" => App\\Models\\NodeAccess::count(),'
    ' "firewall_rules" => App\\Models\\FirewallRule::count(), "instances" => App\\Models\\Instance::count(),'
    ' "unended_operations" => App\\Models\\Operation::whereNotIn("status", App\\Domain\\Operations\\OperationStatus::terminalValues())->count()]), PHP_EOL;'
)
FINGERPRINT_KEYS = ('pending_migrations', 'nodes', 'access_grants', 'firewall_rules', 'instances', 'unended_operations')


FINGERPRINT_SECONDS = 60


def fingerprint(fleet, seconds=FINGERPRINT_SECONDS):
    """Doctor over the nested Gateway's API (`Fleet.doctor_healthy`) and the nested Gateway's counts, within `seconds` in total. Evidence,
    never a verdict: any read that fails or times out is named in `error`, and the batch goes on."""
    deadline = time.monotonic() + seconds
    found, errors = {}, []
    try:
        found['doctor_healthy'] = fleet.doctor_healthy(timeout=max(1, int(seconds * 2 / 3)))
    except Exception as error:  # evidence only: nothing here may stop the batch
        errors.append(f'doctor: {type(error).__name__}')
    try:
        left = int(deadline - time.monotonic())
        if left < 1:
            raise TimeoutError('no time left')
        done = fleet.incus_exec('gateway', ['php', NODE_CHECKOUT + '/apps/gateway/artisan', 'tinker', '--execute', FINGERPRINT_PHP], left)
        lines = [line for line in done.stdout.splitlines() if line.startswith('{')]
        counts = json.loads(lines[-1]) if done.returncode == 0 and lines else None
        if isinstance(counts, dict) and all(isinstance(counts.get(key), int) for key in FINGERPRINT_KEYS):
            found.update({key: counts[key] for key in FINGERPRINT_KEYS})
        else:
            errors.append(f'counts: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-160:]}')
    except Exception as error:  # evidence only
        errors.append(f'counts: {type(error).__name__}')
    return {**found, **({'error': '; '.join(errors)} if errors else {})}


class Background:
    """A CLI call that runs while a case goes on. `started` waits for its first line: the CLI prints it when the Gateway has admitted the
    request, so the Operation exists and holds its target."""

    def __init__(self, process):
        self.process = process

    def started(self, seconds):
        ready, _, _ = select.select([self.process.stdout], [], [], seconds)
        return bool(ready) and bool(self.process.stdout.readline())

    def finish(self, seconds):
        """Wait for the CLI to end on its own; stop it if it does not end in time."""
        try:
            self.process.wait(seconds)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait()
        self.process.stdout.close()


class NodeBackground(Background):
    """A program on a Node that runs until the case ends: `finish` stops it there first, then ends the local `incus exec`."""

    def __init__(self, process, stop):
        super().__init__(process)
        self.stop = stop

    def finish(self, seconds):
        self.stop()
        super().finish(min(seconds, 5))

    def ended(self):
        """What the program printed once it has ended on its own, or None while it runs. Its output goes to an unread pipe, so it is
        read only here, after the end."""
        if self.process.poll() is None:
            return None
        return (self.process.stdout.read() or '').strip()[-400:] if self.process.stdout and not self.process.stdout.closed else ''


def incus_guests():
    listed = Fleet.must(['incus', 'list', '--format', 'json'], 'list the nested Incus guests', timeout=60)
    try:
        return json.loads(listed.stdout)
    except ValueError:
        raise FleetError('list the nested Incus guests [proof controller]: exit 0, expected the Incus inventory JSON') from None


def bridge_address(guest, family='inet'):
    for name, interface in ((guest.get('state') or {}).get('network') or {}).items():
        if name in SKIPPED_INTERFACES:
            continue
        for address in interface.get('addresses', []):
            if address.get('family') == family and address.get('scope') == 'global':
                return address['address']
    return None


def discover(guests=None, node_ids=None):
    """Find the three nested guests by the names the nested fleet gives them: `nested-<role>`."""
    guests = incus_guests() if guests is None else guests
    running = {guest['name']: guest for guest in guests if guest.get('status') == 'Running'}
    nodes = {}
    ids = node_ids if node_ids is not None else listed_node_ids()
    for role in ROLES:
        guest = running.get(GUEST_PREFIX + role)
        if guest is None:
            raise FleetError(f'discover the fleet [{GUEST_PREFIX + role}]: the nested guest is not running')
        if role not in ids:
            raise FleetError(f'discover the fleet [{GUEST_PREFIX + role}]: the nested Gateway has no Node record')
        bridge = bridge_address(guest)
        if bridge is None:
            raise FleetError(f'discover the fleet [{GUEST_PREFIX + role}]: no bridge address')
        nodes[role] = {'instance': guest['name'], 'node_id': ids[role], 'bridge': bridge}
        if bridge6 := bridge_address(guest, 'inet6'):  # set by the batch setup `ipv6_addresses`, which runs in another process
            nodes[role]['bridge6'] = bridge6
    return Fleet(nodes)


NODE_IDS_PHP = 'echo json_encode(App\\Models\\Node::query()->pluck("id", "name")), PHP_EOL;'


def listed_node_ids():
    """The Node IDs by name, read from the nested Gateway's own database as its managed user: one read-only Laravel call, as the
    fingerprint's counts are read. Never the orbit CLI: the proof's own mechanics do not run through the command line under test."""
    done = Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--cwd', NODE_HOME, '--env', 'HOME=' + NODE_HOME, '--', 'runuser', '-u', 'orbit', '--',
                       'php', NODE_CHECKOUT + '/apps/gateway/artisan', 'tinker', '--execute', NODE_IDS_PHP],
                      'cannot read the Node IDs of the nested Gateway', timeout=60)
    lines = [line for line in done.stdout.splitlines() if line.startswith('{')]
    try:
        ids = json.loads(lines[-1]) if lines else None
    except ValueError:
        ids = None
    if not isinstance(ids, dict) or not all(isinstance(value, int) for value in ids.values()):
        raise FleetError(f'cannot read the Node IDs of the nested Gateway [{GATEWAY_GUEST}]: exit 0, expected the Node IDs JSON')
    return ids


def proof_controller():
    """The task image's pinned Ansible controller and collections paths, as the shape gate gives them. No observer is built here.
    A tool that is missing is a `FleetError` that names the path, and not a bare `[Errno 2]`."""
    preparation_event(step='prepare the pinned Ansible tools [proof controller]')
    shape = runpy.run_path(str(CHECKOUT / 'bin/swamp-shape-gate'))
    tools = shape['default_tools']()
    pinned = shape['SYSTEM_TOOLS'] / shape['venv_name']()
    try:
        controller = shape['tool_path'](tools)
    except (OSError, subprocess.CalledProcessError) as error:
        status = f'exit {error.returncode}' if isinstance(error, subprocess.CalledProcessError) else 'exit unavailable'
        raise FleetError(f'cannot prepare the proof controller: building the Ansible tools in {tools} failed ({status}); '
                         f'the pinned tools are not in {pinned}') from None
    for program in ('ansible-galaxy', 'ansible-playbook'):
        if not os.access(controller / program, os.X_OK):
            raise FleetError(f'cannot prepare the proof controller: {controller / program} is missing or not executable')
    return controller, shape['collections_path'](tools)


class Phases:
    """The seconds of each phase of the batch setup, in the order they ran (`phases` of the setup's line and the verdict)."""

    def __init__(self):
        self.secs = {}
        self.at = time.monotonic()

    def lap(self, name):
        now = time.monotonic()
        self.secs[name] = round(self.secs.get(name, 0) + now - self.at, 2)
        self.at = now


def bus_preflight():
    """C3: the machine bus the nested Gateway gives an executor install, read before the setup changes anything. A Gateway that runs the
    engine but gives no bus URL would install executors that never take an engine order: the batch's orders would wait out their
    budget. That is a setup failure that says why, never a slow case failure."""
    bus = executor_order({'mode': 'bus'}, 'cannot read the machine bus of the nested Gateway')
    check_bus(bus)
    return bus


def check_bus(bus):
    if not isinstance(bus, dict) or not isinstance(bus.get('engine'), bool):
        raise FleetError(f'cannot read the machine bus of the nested Gateway [{GATEWAY_GUEST}]: expected the machine bus state')
    if bus['engine'] and not bus.get('url'):
        raise FleetError('the nested Gateway runs the engine but gives no machine bus URL for the executor install (no Gateway Node with a '
                         'WireGuard address): its executors could take no engine order')


def prepare_observers():
    phases = Phases()
    built, folder, source = candidate_delivery()
    bus_preflight()
    phases.lap('bus_preflight')
    candidate, changed = place_delivery(built, folder, [GUEST_PREFIX + role for role in ROLES])
    phases.lap('delivery')
    # The guest's prerequisites are restored from base, but the checkout owns the callbacks, vault key patterns and proof release. Prepare through that
    # checkout's Ansible play before the discovery runs (`discover` reads Incus and the nested Gateway's database). A failed reload must stop
    # the proof, including on a later retry whose grant files already match the checkout.
    Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'timeout', '180', 'env',
                'ANSIBLE_CONFIG=' + NODE_CHECKOUT + '/swamp/ansible/ansible.cfg',
                '/opt/orbit/ansible/venv/bin/ansible-playbook', '-i', 'localhost,', '-e', '@/opt/orbit/bootstrap/control.yml',
                NODE_CHECKOUT + '/swamp/ansible/proof-gateway.yml'],
               'proof-gateway.yml: cannot prepare the nested Gateway prerequisites from the tested checkout', timeout=190, play=True)
    phases.lap('gateway_play')
    if changed:
        Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'restart', 'orbit-gateway-horizon.service'],
                   'cannot make the nested Gateway read the candidate agent delivery')
        phases.lap('horizon_restart')
    controller, collections = proof_controller()
    phases.lap('controller')
    Fleet.must([str(controller / 'ansible-galaxy'), 'collection', 'install', '-r', str(CHECKOUT / 'swamp/ansible/requirements.yml'),
                '-p', str(collections)], 'cannot prepare the proof controller collections')
    phases.lap('collections')
    Fleet.must(['env', 'ANSIBLE_CONFIG=' + str(CHECKOUT / 'swamp/ansible/ansible.cfg'),
                'ANSIBLE_COLLECTIONS_PATH=' + str(collections),
                str(controller / 'ansible-playbook'), '-i', ','.join(GUEST_PREFIX + role for role in ROLES) + ',',
                '-e', json.dumps({'proof_observer_release': candidate}),
                str(CHECKOUT / 'swamp/ansible/proof-observers.yml')],
               'proof-observers.yml: cannot prepare the candidate observers on the proof fleet',
               timeout=280, hosts=', '.join(GUEST_PREFIX + role for role in ROLES), play=True)
    phases.lap('observers_play')
    fleet = discover()
    phases.lap('discover')
    # Before any case: the delivery's executor, installed and configured as a converge does, and verified on disk and running.
    install_executors(fleet, candidate, controller, collections, phases)
    database_fixture(fleet, phases)
    executor = built['artifacts'][EXECUTOR_KEY]
    fleet.agent = {'commit': built['commit'], 'version': built['version'], 'source': source, 'executor_sha256': executor['sha256']}
    fleet.executor = {'file': str(folder / executor['path']), 'sha256': executor['sha256']}
    fleet.setup = {'phases': phases.secs}
    return fleet


# The managed database fixture (docs/reference/verification-cases.mdx#the-database-fixture): the database family served by the Rust
# Gateway, app-dev's executor enrolled as the database recipient through Orbit's own path, and one managed PostgreSQL and one MySQL server
# on app-dev, made through the Gateway's own database_server.create over HTTP. Enrollment is a `node:converge --base` of app-dev: its
# executor install makes the key pair on the Node and the converge reports the public half, which the Gateway records on the Node
# (docs/reference/executor.md#the-database-recipient-key). The setup never writes the key or the record. The servers still ride
# database_server.create's Swamp workflow until that operation migrates. Every step is idempotent: a base that already holds the
# fixture changes nothing.
DATABASE_NODE = 'app-dev'
DATABASE_SERVERS = (('proof-pgsql', 'pgsql'), ('proof-mysql', 'mysql'))
# Every family the proof jobs prove through the Rust Gateway, selected with the database fixture: the union of the `rust_families`
# of every cases file, so a command adds its family in its own file (docs/reference/verification-cases.mdx#file-keys).
PROOF_ROOT = Path(__file__).resolve().parents[1]


def rust_families(root=PROOF_ROOT):
    import spec

    return tuple(sorted({family for path in sorted(root.glob('*/*.cases.yaml'))
                         for family in spec.rust_families(spec.read_yaml(path), path)}))


RUST_FAMILIES = rust_families()
DATABASE_SECONDS = 420
RUST_UNITS = ('orbit-gateway-rust-worker.service', 'orbit-gateway-rust.service')
DATABASE_FACTS = NODE_CHECKOUT + '/tools/swamp-proof-guest/database-facts.php'


def database_facts(request, what):
    """One call of tools/swamp-proof-guest/database-facts.php in the nested Gateway, as its managed user: its JSON answer."""
    command = ['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'sh', '-c',
               f'cd {NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={NODE_HOME} php {DATABASE_FACTS}']
    done = Fleet.must(command, what, timeout=90, stdin_text=json.dumps(request))
    try:
        return json.loads(done.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        raise FleetError(f'{what} [{GATEWAY_GUEST}]: exit 0, expected the database facts JSON') from None


def database_recipient(fleet, node=DATABASE_NODE):
    """The executor database recipient the nested Gateway records on the Node (app-dev by default), or None."""
    return database_facts({'recipient': {'node': node}}, f'cannot read the database recipient of {node}').get('recipient')


# While the enrollment converge runs, the nested Gateway's `.env` as the base had it, kept beside it in the guest: the secrets in it
# never pass through the runner.
ENROLL_ENV_SAVED = '/run/orbit-proof-enroll/gateway-env'


def reload_gateway_config(why):
    """The nested Gateway reads a changed `.env` for its next Operation: its config cleared and Horizon restarted, as the `executor_key`
    step does."""
    Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'runuser', '-u', 'orbit', '--', 'php', NODE_CHECKOUT + '/apps/gateway/artisan',
                'config:clear'], f'cannot clear the nested Gateway config after {why}')
    Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'systemctl', 'restart', 'orbit-gateway-horizon.service'],
               f'cannot restart the nested Gateway Horizon after {why}')


def pin_enroll_key():
    """Pin the proof key on the nested Gateway for the enrollment converge, as the `executor_key` step does before a converge that must
    install the executor. A base pins no executor key, so its converge plans `executor.keys_missing`, installs no executor and reports no
    recipient (docs/reference/executor.md#rollout). True when the `.env` changed; `unpin_enroll_key` then puts the base's back."""
    env = NODE_CHECKOUT + '/apps/gateway/.env'
    Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'sh', '-eu', '-c',
                'umask 077; install -d -m 0700 "${2%/*}"; cat "$1" > "$2"', 'sh', env, ENROLL_ENV_SAVED],
               'cannot keep the nested Gateway .env before the enrollment')
    executor_order({'mode': 'key'}, 'cannot pin the executor proof key on the nested Gateway')
    same = Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'cmp', '-s', ENROLL_ENV_SAVED, env],
                      'cannot compare the nested Gateway .env', accepted=(0, 1))
    if same.returncode == 0:
        Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'rm', '-rf', ENROLL_ENV_SAVED.rsplit('/', 1)[0]],
                   'cannot remove the kept nested Gateway .env')
        return False
    reload_gateway_config('pinning the executor proof key')
    return True


def unpin_enroll_key():
    """Put back the `.env` the base had, so later cases find the Gateway as the base left it: a fixture that installs its own machine bus
    refuses a Gateway with only part of one (tools/swamp-proof-guest/clone_lifecycle.py `install`). The file keeps its inode: the nested
    `.env` is a bind mount."""
    env = NODE_CHECKOUT + '/apps/gateway/.env'
    Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'sh', '-eu', '-c', 'cat "$1" > "$2"; rm -rf "${1%/*}"', 'sh', ENROLL_ENV_SAVED, env],
               'cannot put back the nested Gateway .env after the enrollment')
    reload_gateway_config('unpinning the executor proof key')


def database_enroll(fleet, node=DATABASE_NODE):
    """Enroll the Node's executor (app-dev by default) as the database recipient the supported way: a base converge of the Node, whose
    executor install makes the key on the Node and whose result the Gateway records. Nothing when the Gateway already records one. The
    converge installs the executor only while the Gateway pins a key, so the proof key is pinned for it and the base's `.env` put back
    after."""
    if database_recipient(fleet, node):
        return
    node_id = fleet.nodes[node]['node_id']
    step = f'enroll the database recipient [{GUEST_PREFIX + node}]'
    pinned = pin_enroll_key()
    preparation_event(step=step)
    try:
        done = fleet.cli(['node:converge', str(node_id), '--base'])
    except subprocess.TimeoutExpired as error:
        raise FleetError(f'{step}: timed out after {error.timeout} seconds, exit unavailable') from None
    finally:
        if pinned:
            unpin_enroll_key()
    status = done['json'].get('status') if isinstance(done.get('json'), dict) else None
    if done['rc'] or status != 'succeeded':
        detail = Fleet.command_output(done['stdout'], done['stderr'], play=False)
        raise FleetError(f'{step}: the converge did not succeed, exit {done["rc"]}{detail}')
    if not database_recipient(fleet, node):
        raise FleetError(f'{node}: the converge succeeded but the Gateway records no database recipient')


def database_environment(families=RUST_FAMILIES):
    """The nested Gateway's `.env` with `families` (by default `RUST_FAMILIES`) on the Rust Gateway. True when it changed."""
    env = NODE_CHECKOUT + '/apps/gateway/.env'
    script = r"""set -eu
env=$1; shift
current=$(sed -n 's/^ORBIT_RUST_FAMILIES=//p' "$env" | tail -1)
families=$current
for family in "$@"; do
  case ",$families," in *",$family,"*) ;; *) families=${families:+$families,}$family ;; esac
done
[ "$families" = "$current" ] && exit 3
grep -v -e '^ORBIT_RUST_FAMILIES=' "$env" > "$env.next" || :
printf 'ORBIT_RUST_FAMILIES=%s\n' "$families" >> "$env.next"
chown --reference="$env" "$env.next"; chmod --reference="$env" "$env.next"
cat "$env.next" > "$env"; rm -f "$env.next"
"""
    done = Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'sh', '-c', script, 'sh', env, *families],
                      f'cannot select the {families[0]} family on the nested Gateway', timeout=60, accepted=(0, 3))
    return done.returncode == 0


def engine_kinds_environment(kinds):
    """The nested Gateway's `.env` with `kinds` in ORBIT_ENGINE_KINDS, as database_environment selects families: the engine kinds a
    proof's Rust plan needs. True when it changed."""
    env = NODE_CHECKOUT + '/apps/gateway/.env'
    script = r"""set -eu
env=$1; shift
current=$(sed -n 's/^ORBIT_ENGINE_KINDS=//p' "$env" | tail -1)
kinds=$current
for kind in "$@"; do
  case ",$kinds," in *",$kind,"*) ;; *) kinds=${kinds:+$kinds,}$kind ;; esac
done
[ "$kinds" = "$current" ] && exit 3
grep -v -e '^ORBIT_ENGINE_KINDS=' "$env" > "$env.next" || :
printf 'ORBIT_ENGINE_KINDS=%s\n' "$kinds" >> "$env.next"
chown --reference="$env" "$env.next"; chmod --reference="$env" "$env.next"
cat "$env.next" > "$env"; rm -f "$env.next"
"""
    done = subprocess.run(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'sh', '-c', script, 'sh', env, *kinds],
                          capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
    if done.returncode == 3:
        return False
    if done.returncode:
        raise FleetError(f'cannot add the engine kinds {", ".join(kinds)} on the nested Gateway: {(done.stderr or done.stdout).strip()[-200:]}')
    return True


def restart_rust_gateway(why):
    """Restart the nested Gateway's Rust units and its web services after its `.env` changed, and confirm the Rust units run."""
    Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'restart', *RUST_UNITS, *GATEWAY_SERVICES],
               f'cannot restart the nested Gateway after {why}')
    Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'is-active', '--quiet', *RUST_UNITS],
               f'the nested Rust Gateway did not come back after {why}')


# The Metrics fixture (metrics:credentials): the metrics family served by the Rust Gateway, the Metrics Node's executor enrolled as the
# recipient through a base converge (as the database fixture), the Metrics role enabled through the Gateway's own
# POST /api/v1/metrics, followed to its end, and a base converge of the Metrics Node after it: the role enables the executor's docker
# family, which a converge installs. The setup never writes a key, a credential or a record.
METRICS_FAMILIES = ('metrics',)
METRICS_SECONDS = 900


def metrics_fixture(fleet, node, enabled):
    database_enroll(fleet, node)
    if database_environment(METRICS_FAMILIES):
        restart_rust_gateway('selecting the metrics family')
    if not enabled:
        return
    status = fleet.api({'method': 'GET', 'path': '/api/v1/metrics/status', 'body': None, 'headers': {}, 'follow': None, 'seconds': 30})
    data = (status.get('body') or {}).get('data') if status.get('status') == 200 else None
    if not isinstance(data, dict):
        raise FleetError(f"cannot read the nested Gateway's Metrics status: HTTP {status.get('status')}")
    if data.get('enabled') is True:
        assignment = data.get('assignment')
        if isinstance(assignment, dict) and assignment.get('node_id') not in (None, fleet.nodes[node]['node_id']):
            raise FleetError(f'Metrics is enabled on another Node than {node}: {data.get("assignment")!r:.200}')
    else:
        made = fleet.api({'method': 'POST', 'path': '/api/v1/metrics', 'body': {'node_id': fleet.nodes[node]['node_id']}, 'headers': {},
                          'follow': 'data.id', 'seconds': METRICS_SECONDS}, timeout=METRICS_SECONDS + 30)
        operation = made.get('operation') or {}
        if made.get('status') != 202 or operation.get('status') != 'succeeded':
            raise FleetError(f"cannot enable Metrics on {node}: HTTP {made.get('status')}, Operation {operation.get('id')} "
                             f"{operation.get('status')} {operation.get('error_code')} {made.get('operation_error') or ''}".strip())
    # The metrics role enables the executor's docker family; a base converge installs the new enabled file.
    done = fleet.cli(['node:converge', str(fleet.nodes[node]['node_id']), '--base'])
    status = done['json'].get('status') if isinstance(done.get('json'), dict) else None
    if done['rc'] or status != 'succeeded':
        raise FleetError(f'{node}: the converge after enabling Metrics did not succeed: rc {done["rc"]}, {status}, '
                         f'{(done["stderr"] or done["stdout"]).strip()[-300:]}')


def base_converge(fleet, node):
    """A base converge of the Node through the product path (`node:converge <id> --base`), followed to its end: the executor families
    a role or the Linux default enables arrive only this way."""
    done = fleet.cli(['node:converge', str(fleet.nodes[node]['node_id']), '--base'])
    status = done['json'].get('status') if isinstance(done.get('json'), dict) else None
    if done['rc'] or status != 'succeeded':
        raise FleetError(f'{node}: the base converge did not succeed: rc {done["rc"]}, {status}, '
                         f'{(done["stderr"] or done["stdout"]).strip()[-300:]}')


def database_servers(fleet):
    """The fixture servers on app-dev, each made through POST /api/v1/database-servers and followed to its Operation's end."""
    listed = fleet.api({'method': 'GET', 'path': '/api/v1/database-servers', 'body': None, 'headers': {}, 'follow': None, 'seconds': 30})
    rows = (listed.get('body') or {}).get('data') if listed.get('status') == 200 else None
    if not isinstance(rows, list):
        raise FleetError(f"cannot list the nested Gateway's database servers: HTTP {listed.get('status')}")
    node_id = fleet.nodes[DATABASE_NODE]['node_id']
    held = {row.get('slug'): row for row in rows if isinstance(row, dict)}
    for slug, driver in DATABASE_SERVERS:
        row = held.get(slug)
        if row is not None:
            if row.get('driver') != driver or row.get('node_id') != node_id or row.get('status') != 'active':
                raise FleetError(f'the database fixture server {slug} [{GATEWAY_GUEST}] is not an active {driver} server on {DATABASE_NODE}')
            continue
        made = fleet.api({'method': 'POST', 'path': '/api/v1/database-servers', 'body': {'slug': slug, 'node_id': node_id, 'driver': driver},
                          'headers': {}, 'follow': 'data.id', 'seconds': DATABASE_SECONDS}, timeout=DATABASE_SECONDS + 30)
        operation = made.get('operation') or {}
        if made.get('status') != 202 or operation.get('status') != 'succeeded':
            raise FleetError(f"cannot make the database fixture server {slug}: HTTP {made.get('status')}, Operation "
                             f"{operation.get('status')} {operation.get('error_code')} {made.get('operation_error') or ''}".strip())


def rust_families_ready():
    """Whether the nested Gateway's `.env` selects every family of `RUST_FAMILIES`. A base prepared before a family joined the list
    lacks it, and its stamps still hold, so this is read on its own."""
    env = NODE_CHECKOUT + '/apps/gateway/.env'
    done = Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'sed', '-n', 's/^ORBIT_RUST_FAMILIES=//p', env],
                      'read the selected Rust families', timeout=60, accepted=None)
    lines = done.stdout.strip().splitlines()
    selected = set(lines[-1].split(',')) if done.returncode == 0 and lines else set()
    return set(RUST_FAMILIES) <= selected


def database_fixture_ready(fleet):
    """Whether the base holds app-dev's recorded database recipient and both fixture servers, active on app-dev (the stamps cover the
    `.env`)."""
    try:
        listed = fleet.api({'method': 'GET', 'path': '/api/v1/database-servers', 'body': None, 'headers': {}, 'follow': None, 'seconds': 30})
    except FleetError:
        return False
    rows = (listed.get('body') or {}).get('data') if listed.get('status') == 200 else None
    node_id = fleet.nodes[DATABASE_NODE]['node_id']
    held = {(row.get('slug'), row.get('driver'), row.get('node_id'), row.get('status')) for row in rows or [] if isinstance(row, dict)}
    try:
        if not database_recipient(fleet):
            return False
    except FleetError:
        return False
    return all((slug, driver, node_id, 'active') in held for slug, driver in DATABASE_SERVERS)


def database_fixture(fleet, phases=None):
    database_enroll(fleet)
    if phases:
        phases.lap('database_recipient')
    if database_environment():
        # systemctl restart returns once the units report started; one read confirms both run.
        restart_rust_gateway('selecting the Rust families')
    if phases:
        phases.lap('database_family')
    database_servers(fleet)
    if phases:
        phases.lap('database_servers')


# The Vault fixture (docs/reference/verification-cases.mdx#the-vault-fixture), the `vault` batch's setup. Orbit does not make a
# Vaultwarden server: the server and its account are a case input, someone else's service that an operator points vault:setup at.
# The Gateway's own state comes from product paths: the Rust Gateway's install puts the pinned CLI in place
# (swamp/ansible/files/gateway-web/orbit-bw-install), the extension and the Route are made through the API.
VAULT_NODE = 'app-dev'
VAULT_DOMAIN = 'vault-proof.orbit'
VAULT_PORT = 18222
# vaultwarden/server:1.37.5, linux/amd64 (apps/gateway-rust/swamp/vault/fixture/README.md).
VAULT_IMAGE = 'vaultwarden/server@sha256:4fe17f415f90087377d37c755e0ea3cf189dcc6794e49cdd2a9adbb4937d9e1f'
VAULT_CONTAINER = 'orbit-proof-vaultwarden'
VAULT_DATA = '/var/lib/orbit-proof/vaultwarden'
# The disposable account's credentials, private to the nested Gateway's orbit user. Only the facts helper reads them there; the
# `vault_credentials` step binds them for the requests the cases send.
VAULT_CREDENTIALS = '/var/lib/orbit-proof/vault/fixture.json'
VAULT_CLI = '/usr/local/libexec/orbit-bw'
VAULT_NODE_BIN = '/opt/orbit-bw/node/bin/node'
VAULT_SEED = NODE_CHECKOUT + '/tools/swamp-proof-guest/vault-seed.mjs'
VAULT_SECONDS = 300


def vault_fixture(fleet):
    """The `vault` batch's setup: the vault family on the Rust Gateway, the extension enabled, the planted Vaultwarden on app-dev behind a
    private Route, and its seeded account. Each step changes nothing when the fleet already holds it."""
    if fleet.sh('gateway', f'test -x {VAULT_CLI} && test -x {VAULT_NODE_BIN}').returncode:
        raise FleetError(f'the nested Gateway has no Vault CLI at {VAULT_CLI}: its Rust Gateway install (orbit-gateway-rust-install) did not run')
    if database_environment(('vault',)):
        Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'restart', *RUST_UNITS, *GATEWAY_SERVICES],
                   'cannot restart the nested Gateway after selecting the vault family')
        Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'is-active', '--quiet', *RUST_UNITS],
                   'the nested Rust Gateway did not come back after selecting the vault family')
    enabled = fleet.api({'method': 'POST', 'path': '/api/v1/extensions/vault/enable', 'body': {}, 'headers': {}, 'follow': None, 'seconds': 30})
    if enabled.get('status') not in (200, 201, 204):
        raise FleetError(f"cannot enable the vault extension: HTTP {enabled.get('status')}")
    vault_server(fleet)
    vault_route(fleet)
    vault_account(fleet)


def vault_server(fleet):
    """Case input, someone else's service: Vaultwarden on app-dev's loopback, pinned by digest, with its data where the facts read it."""
    script = f"""set -eu
if [ "$(docker inspect -f '{{{{.State.Running}}}}' {VAULT_CONTAINER} 2>/dev/null)" != true ]; then
  docker rm -f {VAULT_CONTAINER} >/dev/null 2>&1 || :
  install -d -m 0700 {VAULT_DATA}
  docker pull -q {VAULT_IMAGE} >/dev/null
  docker run -d --name {VAULT_CONTAINER} --restart unless-stopped -p 127.0.0.1:{VAULT_PORT}:80 -v {VAULT_DATA}:/data \
    -e DOMAIN=https://{VAULT_DOMAIN} -e SIGNUPS_ALLOWED=true -e SIGNUPS_VERIFY=false -e WEB_VAULT_ENABLED=false \
    -e LOGIN_RATELIMIT_SECONDS=1 -e LOGIN_RATELIMIT_MAX_BURST=1000 -e LOG_LEVEL=warn {VAULT_IMAGE} >/dev/null
fi
curl -fs -o /dev/null --retry 60 --retry-delay 1 --retry-all-errors --max-time 5 http://127.0.0.1:{VAULT_PORT}/alive
"""
    done = fleet.sh(VAULT_NODE, script, timeout=VAULT_SECONDS)
    if done.returncode:
        raise FleetError(f'cannot start the Vaultwarden fixture on {VAULT_NODE}: {(done.stderr or done.stdout).strip()[-300:]}')


def vault_route(fleet):
    """The private custom proxy Route to it, made through POST /api/v1/routes: the Gateway's CA signs its certificate."""
    listed = fleet.api({'method': 'GET', 'path': '/api/v1/routes', 'body': None, 'headers': {}, 'follow': None, 'seconds': 30})
    rows = (listed.get('body') or {}).get('data') if listed.get('status') == 200 else None
    if not isinstance(rows, list):
        raise FleetError(f"cannot list the nested Gateway's Routes: HTTP {listed.get('status')}")
    if any(isinstance(row, dict) and row.get('domain') == VAULT_DOMAIN and row.get('status') == 'active' for row in rows):
        return
    made = fleet.api({'method': 'POST', 'path': '/api/v1/routes',
                      'body': {'domain': VAULT_DOMAIN, 'node_id': fleet.nodes[VAULT_NODE]['node_id'], 'upstream': f'http://127.0.0.1:{VAULT_PORT}'},
                      'headers': {}, 'follow': 'data.id', 'seconds': VAULT_SECONDS}, timeout=VAULT_SECONDS + 30)
    operation = made.get('operation') or {}
    if made.get('status') not in (200, 202) or operation.get('status') != 'succeeded':
        raise FleetError(f"cannot make the Route {VAULT_DOMAIN}: HTTP {made.get('status')}, Operation "
                         f"{operation.get('status')} {operation.get('error_code')} {made.get('operation_error') or ''}".strip())


def vault_account(fleet):
    """Case input: the disposable account, its API key, organization and collection, registered through the Route from the nested
    Gateway (tools/swamp-proof-guest/vault-seed.mjs). The credentials stay in a 0600 file of the nested Gateway's orbit user."""
    script = f"""set -eu
[ -s {VAULT_CREDENTIALS} ] && exit 0
install -d -o orbit -g orbit -m 0700 "$(dirname {VAULT_CREDENTIALS})"
umask 077
runuser -u orbit -- env -i PATH=/usr/bin:/bin HOME={NODE_HOME} NODE_EXTRA_CA_CERTS={NODE_HOME}/.orbit/ca/root.pem \
  {VAULT_NODE_BIN} {VAULT_SEED} https://{VAULT_DOMAIN} {VAULT_CREDENTIALS}
"""
    done = fleet.sh('gateway', script, timeout=120)
    if done.returncode:
        raise FleetError(f'cannot seed the Vaultwarden account: {(done.stderr or done.stdout).strip()[-300:]}')


# The proof-ready base (docs/reference/verification-cases.mdx#the-proof-ready-base). `runner.py prepare-base` runs the whole batch setup
# once on the fleet that becomes the copy's `base` and stamps each nested guest with what it set up from and what it left. After a
# reset to that `base`, the job's batch setup verifies the stamps and skips the setup's Ansible plays when every one holds; any
# difference runs the whole setup, as before. The stamp is never trusted for what it says alone: the inputs are computed again from
# the checkout and the nested Gateway, and each guest's files and running programs are read again and must equal what the stamp
# recorded.
SETUP_STAMP = '/var/lib/orbit-proof/setup-stamp.json'
SETUP_SCHEMA = 1
# The checkout files that decide what the setup does; a file or folder that is missing counts as such.
SETUP_INPUTS = ('swamp/ansible/ansible.cfg', 'swamp/ansible/requirements.yml', 'swamp/ansible/proof-gateway.yml',
                'swamp/ansible/proof-observers.yml', 'swamp/ansible/proof-observer-facts.php', 'swamp/ansible/proof-executors.yml',
                'swamp/ansible/tasks', 'tools/swamp-proof-guest/executor-order.php', 'tools/swamp-proof-guest/setup_state.py',
                'swamp/proof/runner/fleet.py')
# What the setup leaves on each guest, and on the nested Gateway, is listed in the guest program that reads it
# (tools/swamp-proof-guest/setup_state.py `GUEST` and `GATEWAY`).
SETUP_STATE = CHECKOUT / 'tools/swamp-proof-guest/setup_state.py'
GATEWAY_SERVICES = ('orbit-gateway-horizon.service', 'orbit-gateway-schedule.service')


class BaseMiss(Exception):
    """The base is not proof-ready for this checkout; the message says why, and the whole setup runs."""


def files_digest(paths=SETUP_INPUTS, root=None):
    """The SHA-256 of the checkout's setup inputs: each file's path and content, folders walked in path order."""
    root = Path(root or CHECKOUT)
    digest = hashlib.sha256()
    for name in paths:
        top = root / name
        files = sorted(path for path in top.rglob('*') if path.is_file()) if top.is_dir() else [top]
        for path in files:
            body = file_sha256(path) if path.is_file() else 'absent'
            digest.update(f'{path.relative_to(root)}\0{body}\n'.encode())
    return digest.hexdigest()


def rendered_grants():
    """The SHA-256 of the Swamp grants the checkout renders for the nested Gateway (`orbit:bootstrap-control-plan`, as
    tasks/gateway-swamp-grants.yml renders them). Only the digest leaves this function."""
    done = Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--cwd', NODE_HOME, '--env', 'HOME=' + NODE_HOME, '--', 'runuser', '-u', 'orbit', '--',
                       'php', NODE_CHECKOUT + '/apps/gateway/artisan', 'orbit:bootstrap-control-plan', '--checkout=' + NODE_CHECKOUT + '/swamp'],
                      'cannot render the Swamp grants of the checkout')
    try:
        grants = json.loads(done.stdout)['grants']
    except (ValueError, KeyError, TypeError) as error:
        raise FleetError(f'cannot render the Swamp grants of the checkout: {type(error).__name__}') from error
    return hashlib.sha256(json.dumps(grants, sort_keys=True).encode()).hexdigest()


def setup_inputs(fleet, candidate):
    """What the setup of this checkout sets up from, as one SHA-256: the checkout's setup files, the delivery the Nodes get, the executor
    intents the nested Gateway plans now (keys and bus included) and the grants the checkout renders."""
    intents = executor_intents({role: node['node_id'] for role, node in fleet.nodes.items()})
    inputs = {'schema': SETUP_SCHEMA, 'files': files_digest(), 'delivery': candidate, 'intents': intents, 'grants': rendered_grants()}
    return hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()


def guest_state(guest):
    """`{stamp, state}` of one nested guest (tools/swamp-proof-guest/setup_state.py, run there from its source)."""
    gateway = ['--gateway'] if guest == GUEST_PREFIX + 'gateway' else []
    done = Fleet.must(['incus', 'exec', guest, '--', 'python3', '-I', '-c', SETUP_STATE.read_text(), '--stamp', SETUP_STAMP, *gateway],
                      f'{guest}: cannot read its setup state', timeout=60)
    try:
        found = json.loads(done.stdout.strip().splitlines()[-1])
        return {'stamp': found['stamp'], 'state': found['state']}
    except (ValueError, KeyError, TypeError, IndexError) as error:
        raise FleetError(f'{guest}: cannot read its setup state: {type(error).__name__}') from error


def each_guest(work):
    """`work(guest)` on the three nested guests at once; `{guest: result}`, the first error raised."""
    guests = [GUEST_PREFIX + role for role in ROLES]
    with concurrent.futures.ThreadPoolExecutor(len(guests)) as pool:
        return dict(zip(guests, pool.map(work, guests)))


def write_stamps(inputs, agent):
    """Stamp each guest with the inputs and the state it holds now: the end of `prepare-base`, before `base` is retaken."""
    states = each_guest(guest_state)
    for guest, found in states.items():
        stamp = {'schema': SETUP_SCHEMA, 'inputs': inputs, 'state': found['state'], 'agent': agent}
        folder = SETUP_STAMP.rsplit('/', 1)[0]
        script = f'set -e; mkdir -p {folder}; cat > {SETUP_STAMP}.next; chmod 0644 {SETUP_STAMP}.next; mv -f {SETUP_STAMP}.next {SETUP_STAMP}'
        Fleet.must(['incus', 'exec', guest, '--', 'sh', '-c', script], 'cannot write its setup stamp',
                   timeout=60, stdin_text=json.dumps(stamp) + '\n')
    return {guest: found['state'] for guest, found in states.items()}


def observers_ready(candidate):
    """The nested Gateway has the reports of the pinned observers (proof-observer-facts.php `ready`, one read)."""
    tag = f"{candidate['version']}+{candidate['artifacts']['linux-x86_64']['sha256'][:16]}"
    done = Fleet.must(['incus', 'exec', GATEWAY_GUEST, '--', 'timeout', '10', 'php', NODE_CHECKOUT + '/swamp/ansible/proof-observer-facts.php',
                       'ready', tag], 'check reports from the pinned observers', timeout=30, accepted=None)
    return done.returncode == 0


def sync_revision():
    """The tested revision the proof Gateway names (tasks/proof-gateway-release.yml): the checkout's HEAD in its REVISION file. A
    change restarts the Gateway's application services, as that play's handler does. True when it changed."""
    head = Fleet.must(['git', '-C', str(CHECKOUT), 'rev-parse', 'HEAD'], 'cannot read the tested revision').stdout.strip()
    revision = CHECKOUT / 'REVISION'
    if revision.is_file() and revision.read_text() == head + '\n':
        return False
    path = NODE_CHECKOUT + '/REVISION'
    Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'sh', '-c',
                f'set -e; printf "%s\\n" "$1" > {path}.next; chown orbit:orbit {path}.next; chmod 0644 {path}.next; mv -f {path}.next {path}',
                'revision', head], 'cannot record the tested revision')
    Fleet.must(['incus', 'exec', GUEST_PREFIX + 'gateway', '--', 'systemctl', 'restart', *GATEWAY_SERVICES],
               'cannot restart the proof Gateway application services')
    return True


def verify_base(phases, batch=True):
    """The setup on a proof-ready base: every stamp holds for this checkout and this fleet, so only the batch's own work runs. Raises
    `BaseMiss` with the first difference; the caller then runs the whole setup. `batch` False only checks: no batch work runs."""
    built, folder, source = candidate_delivery()
    bus_preflight()
    candidate = guest_manifest(built)
    if not AGENT_DELIVERY.is_file() or AGENT_DELIVERY.read_text() != json.dumps(candidate, indent=2) + '\n':
        raise BaseMiss('the nested Gateway delivery is not this agent delivery')
    phases.lap('delivery')
    fleet = discover()
    phases.lap('discover')
    with concurrent.futures.ThreadPoolExecutor(3) as pool:
        inputs = pool.submit(setup_inputs, fleet, candidate)
        ready = pool.submit(observers_ready, candidate)
        states = each_guest(guest_state)
        inputs, ready = inputs.result(), ready.result()
    phases.lap('stamps')
    for guest, found in states.items():
        stamp = found['stamp']
        if not stamp or stamp.get('schema') != SETUP_SCHEMA:
            raise BaseMiss(f'{guest} has no setup stamp')
        if stamp.get('inputs') != inputs:
            raise BaseMiss(f'{guest} was set up from other inputs')
        if stamp.get('state') != found['state']:
            raise BaseMiss(f'{guest} changed after its setup')
    if not ready:
        raise BaseMiss('the nested Gateway has no report of the pinned observers')
    if not database_fixture_ready(fleet):
        raise BaseMiss('the nested Gateway has no active database fixture servers on app-dev')
    if not rust_families_ready():
        raise BaseMiss(f'the nested Gateway does not select every Rust family of {", ".join(RUST_FAMILIES)}')
    if batch and sync_revision():
        phases.lap('revision')
    executor = built['artifacts'][EXECUTOR_KEY]
    fleet.agent = {'commit': built['commit'], 'version': built['version'], 'source': source, 'executor_sha256': executor['sha256']}
    fleet.executor = {'file': str(folder / executor['path']), 'sha256': executor['sha256']}
    return fleet


def prepare_fleet(mode='full'):
    """The batch setup in this process. `full` always runs the whole setup; `base` (the job, right after a reset) first verifies a
    proof-ready base and runs the whole setup only when it does not hold; `stamp` (`runner.py prepare-base`) runs the whole setup,
    stamps each guest, then verifies the stamps as `base` would; `check` (`runner.py prepare-base --check`) only verifies the stamps,
    changes nothing, and raises `BaseMiss` when one does not hold."""
    if mode == 'check':
        phases = Phases()
        fleet = verify_base(phases, batch=False)
        fleet.setup = {'phases': phases.secs, 'base': 'current'}
        return fleet
    if mode == 'base':
        phases = Phases()
        try:
            fleet = verify_base(phases)
            fleet.setup = {'phases': phases.secs, 'base': 'used'}
            return fleet
        except BaseMiss as miss:
            preparation_event(base_miss=str(miss))
            fleet = prepare_observers()
            fleet.setup = {'phases': {**{f'base_{name}': secs for name, secs in phases.secs.items()}, **fleet.setup['phases']},
                           'base': f'miss: {miss}'}
            return fleet
    fleet = prepare_observers()
    if mode == 'stamp':
        phases = Phases()
        candidate = guest_manifest(candidate_delivery()[0])
        inputs = setup_inputs(fleet, candidate)
        write_stamps(inputs, fleet.agent)
        phases.lap('stamp')
        try:
            verify_base(phases)
        except BaseMiss as miss:
            raise FleetError(f'the stamped base does not verify: {miss}') from miss
        fleet.setup['phases'].update(phases.secs)
        fleet.setup['base'] = 'stamped'
        fleet.setup['inputs'] = inputs
    return fleet


def prepare(mode='full', *, evidence=None):
    # One subprocess gives controller bootstrap, downloads and report readiness a single hard deadline.
    command = ['timeout', '330', sys.executable, str(Path(__file__).resolve())]
    if mode != 'full':
        command.append('--' + mode)
    if evidence is not None:
        command.append('--record-output')
    step = f'cannot prepare the proof fleet ({mode})'
    stderr, outcome = None, f'Preparation completed ({mode}), exit 0'
    try:
        try:
            done = subprocess.run(command, capture_output=True, text=True, timeout=340, stdin=subprocess.DEVNULL)
        except subprocess.TimeoutExpired as error:
            stderr = error.stderr
            last = fleet_diagnostics.events(stderr).get('step', 'starting the proof controller')
            raise FleetError(f'{step}: timed out after 340 seconds, exit unavailable; last step: {last}') from None
        except OSError as error:
            raise FleetError(f'{step} [proof controller]: could not start ({error.strerror or type(error).__name__}), exit unavailable') from None
        stderr = done.stderr
        return prepared_fleet(done, step)
    except FleetError as error:
        outcome = str(error)
        raise
    finally:
        if evidence is not None:
            try:
                fleet_diagnostics.write_log(evidence, stderr, outcome)
            except OSError as error:
                print(f'proof fleet setup log could not be written ({type(error).__name__})', file=sys.stderr)


def prepared_fleet(done, step):
    if done.returncode:
        events = fleet_diagnostics.events(done.stderr)
        if done.returncode == 124:
            cause = 'timed out after 330 seconds'
        else:
            cause = events.get('failure') or f"preparation subprocess stopped ({events.get('unexpected', 'no reported error')})"
        if 'failure' not in events:
            cause += '; last step: ' + events.get('step', 'starting the proof controller')
        if 'base_miss' in events:
            cause += '\nProof-ready base missed: ' + events['base_miss']
        raise FleetError(f'{step}: exit {done.returncode}, {cause}', returncode=done.returncode)
    try:
        prepared = json.loads(done.stdout)
        fleet = Fleet(prepared['nodes'])
        fleet.agent = prepared['agent']
        fleet.executor = prepared['executor']
        fleet.setup = prepared.get('setup')
        return fleet
    except (ValueError, TypeError, KeyError) as error:
        raise FleetError(f'{step} [proof controller]: exit 0, expected the fleet JSON ({type(error).__name__})') from None


def from_environment():
    # Case and batch entry points must prepare too: older released workflows can skip setup entirely.
    return prepare()


def evidence_root(env=os.environ):
    return Path(env.get('PROOF_EVIDENCE') or Path.cwd() / 'proof-evidence')


if __name__ == '__main__':
    try:
        prepared = prepare_fleet(sys.argv[1][2:] if len(sys.argv) > 1 and sys.argv[1] in ('--base', '--stamp', '--check') else 'full')
        print(json.dumps({'nodes': prepared.nodes, 'agent': prepared.agent, 'executor': prepared.executor, 'setup': prepared.setup}))
    except BaseMiss as miss:
        preparation_event(failure=f'stale: {miss}')
        sys.exit(4)
    except FleetError as error:
        preparation_event(failure=str(error))
        sys.exit(1)
    except Exception as error:
        preparation_event(unexpected=type(error).__name__)
        sys.exit(1)

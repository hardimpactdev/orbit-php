"""The agent under test (docs/cli/proof/proof.mdx#the-agent-under-test): the agent source must be clean before anything is selected; its
commit's delivery, the pin's artifacts or one build, is cached by that commit, and every batch's setup installs its executor and verifies
that the Nodes run it."""
import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import runner as runner_module
from fakes import completed

PINNED = 'a' * 40
CHANGED = 'b' * 40
AGENT_BYTES, EXECUTOR_BYTES = b'pinned agent', b'pinned executor'
PIN = {'commit': PINNED, 'version': '0.56.0', 'artifacts': {
    'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': hashlib.sha256(AGENT_BYTES).hexdigest(), 'url': 'https://example.test/orbit-agent-linux-x86_64'},
    'executor-linux-x86_64': {'path': 'orbit-executor-linux-x86_64', 'sha256': hashlib.sha256(EXECUTOR_BYTES).hexdigest(),
                              'url': 'https://example.test/orbit-executor-linux-x86_64'},
    'macos-aarch64': {'path': 'orbit-agent-macos-aarch64', 'sha256': '9' * 64, 'url': 'https://example.test/orbit-agent-macos-aarch64'}}}
BUILT = {'commit': CHANGED, 'version': '0.57.0', 'artifacts': {
    'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': '3' * 64},
    'executor-linux-x86_64': {'path': 'orbit-executor-linux-x86_64', 'sha256': '4' * 64}}}
SOURCE_PATHS = ['apps/agent', ':(glob)apps/gateway/extensions/*/agent/**']


class Machine:
    """A checkout with its pin, a home for the cache, and a shell that records each call."""

    def __init__(self, directory, source_commit, dirty='', build_fails=False, fetched=None):
        self.root = Path(directory)
        self.calls = []
        self.builds = 0
        self.source_commit = source_commit
        self.dirty = dirty
        self.build_fails = build_fails
        self.fetched = fetched or {'orbit-agent-linux-x86_64': AGENT_BYTES, 'orbit-executor-linux-x86_64': EXECUTOR_BYTES}
        (self.root / 'checkout/apps/gateway/resources/agent').mkdir(parents=True)
        (self.root / 'checkout/apps/gateway/resources/agent/frozen-manifest.json').write_text(json.dumps(PIN))
        (self.root / 'checkout/apps/agent/delivery').mkdir(parents=True)
        (self.root / 'checkout/apps/agent/source-paths.json').write_text(json.dumps(SOURCE_PATHS))
        (self.root / 'home').mkdir()

    def must(self, argv, what, timeout=120, **kwargs):
        self.calls.append(list(argv))
        if argv[0].endswith('scripts/source-commit'):
            return completed(0, self.source_commit + '\n')
        if argv[:3] == ['git', '-C', str(self.root / 'checkout')]:
            return completed(0, self.dirty)
        if argv[0] == 'curl':
            target = Path(argv[argv.index('--output') + 1])
            target.write_bytes(self.fetched[target.name])
        return completed(0, '')

    def run(self, argv, **kwargs):
        self.calls.append(list(argv))
        self.builds += 1
        out = Path(argv[1])
        out.mkdir(parents=True)
        (out / 'orbit-executor-linux-x86_64').write_bytes(b'partial')
        if self.build_fails:
            return completed(101, '', 'error: could not compile')
        (out / 'manifest.json').write_text(json.dumps(BUILT))
        return completed(0, '')

    def patches(self):
        checkout = self.root / 'checkout'
        return [patch.multiple(fleet_module, CHECKOUT=checkout, AGENT_SOURCE=checkout / 'apps/agent',
                               AGENT_PIN=checkout / 'apps/gateway/resources/agent/frozen-manifest.json',
                               AGENT_DELIVERY=checkout / 'apps/agent/delivery/manifest.json', outer_home=lambda: str(self.root / 'home')),
                patch.object(fleet_module.Fleet, 'must', side_effect=self.must),
                patch.object(fleet_module.subprocess, 'run', side_effect=self.run),
                patch.object(fleet_module, 'rust_toolchain', lambda: self.calls.append(['rust_toolchain']))]

    def cache(self):
        return self.root / 'home/.cache/orbit-proof/agent'

    def publish(self, pin):
        """The checkout's pin moves, as a merge of a newly published pin does; the agent source commit does not."""
        (self.root / 'checkout/apps/gateway/resources/agent/frozen-manifest.json').write_text(json.dumps(pin))


class CandidateDeliveryTest(unittest.TestCase):

    def machine(self, source_commit, **kwargs):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        machine = Machine(directory.name, source_commit, **kwargs)
        for patcher in machine.patches():
            patcher.start()
            self.addCleanup(patcher.stop)
        return machine

    def test_the_source_state_is_read_with_the_delivery_pathspecs_untracked_files_included(self):
        machine = self.machine(PINNED)
        fleet_module.candidate_delivery(build=True)
        status = [call for call in machine.calls if call[:3] == ['git', '-C', str(machine.root / 'checkout')]][0]
        self.assertEqual(status[3:], ['status', '--porcelain', '--untracked-files=all', '--', *SOURCE_PATHS])

    def test_dirty_agent_source_is_refused_before_the_pin_the_cache_or_a_build(self):
        for dirty in (' M apps/agent/crates/executor/src/bus.rs\n', 'M  apps/agent/Cargo.lock\n', '?? apps/agent/crates/firewall/src/probe.rs\n'):
            for commit in (PINNED, CHANGED):
                with self.subTest(dirty=dirty, commit=commit):
                    machine = self.machine(commit, dirty=dirty)
                    for source in ('pin', 'build'):
                        (machine.cache() / source / commit).mkdir(parents=True)
                        (machine.cache() / source / commit / 'manifest.json').write_text(json.dumps(BUILT))
                    machine.root.joinpath('checkout/apps/gateway/resources/agent/frozen-manifest.json').unlink()   # never read
                    with self.assertRaises(fleet_module.FleetError) as caught:
                        fleet_module.candidate_delivery(build=True)
                    self.assertIn('uncommitted or untracked', str(caught.exception))
                    self.assertEqual(machine.builds, 0)
                    self.assertFalse(any(call[0].endswith('scripts/source-commit') or call[0] == 'curl' for call in machine.calls))

    def test_the_pinned_agent_source_fetches_the_pin_once_and_builds_nothing(self):
        machine = self.machine(PINNED)
        manifest, folder, source = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, folder, source), (PIN, machine.cache() / 'pin' / PINNED, 'pin'))
        self.assertEqual((folder / 'orbit-executor-linux-x86_64').read_bytes(), EXECUTOR_BYTES)
        self.assertEqual(fleet_module.candidate_delivery(), (PIN, folder, 'pin'))
        self.assertEqual(machine.builds, 0)
        self.assertEqual(len([call for call in machine.calls if call[0] == 'curl']), 2)   # the two Linux artifacts, once

    def test_a_pinned_artifact_with_another_digest_leaves_no_folder(self):
        machine = self.machine(PINNED, fetched={'orbit-agent-linux-x86_64': AGENT_BYTES, 'orbit-executor-linux-x86_64': b'tampered'})
        with self.assertRaises(fleet_module.FleetError):
            fleet_module.candidate_delivery(build=True)
        self.assertEqual(list((machine.cache() / 'pin').iterdir()), [])

    def test_a_changed_agent_source_is_built_once_and_then_read_from_the_cache_of_its_commit(self):
        machine = self.machine(CHANGED)
        manifest, folder, source = fleet_module.candidate_delivery(build=True)
        again = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, folder, source), (BUILT, machine.cache() / 'build' / CHANGED, 'build'))
        self.assertEqual(again, (manifest, folder, source))
        self.assertEqual(machine.builds, 1)
        build = [call for call in machine.calls if call[0].endswith('scripts/build-delivery')][0]
        self.assertEqual(build[2:], ['--commit', CHANGED])

    def test_a_failed_build_removes_its_staging_and_partial_artifacts(self):
        machine = self.machine(CHANGED, build_fails=True)
        with self.assertRaises(fleet_module.FleetError) as caught:
            fleet_module.candidate_delivery(build=True)
        self.assertIn('exit 101', str(caught.exception))
        self.assertEqual(list((machine.cache() / 'build').iterdir()), [])

    def test_a_copy_that_built_the_source_runs_a_newly_published_pin_of_that_commit(self):
        machine = self.machine(CHANGED)
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, source), (BUILT, 'build'))
        published = {**PIN, 'commit': CHANGED}
        machine.publish(published)
        manifest, folder, source = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, source), (published, 'pin'))
        self.assertEqual((folder / 'orbit-executor-linux-x86_64').read_bytes(), EXECUTOR_BYTES)
        self.assertEqual(len([call for call in machine.calls if call[0] == 'curl']), 2)
        self.assertEqual(machine.builds, 1)
        self.assertEqual(folder, machine.cache() / 'pin' / CHANGED)

    def test_a_copy_that_fetched_the_pin_reports_the_pin_and_never_its_artifacts_as_a_build(self):
        machine = self.machine(PINNED)
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, source), (PIN, 'pin'))
        machine.publish({**PIN, 'commit': CHANGED})   # the pin moves on: the same source commit is now a build, never the fetched pin
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, source, machine.builds), (BUILT, 'build', 1))
        machine.publish(PIN)   # and back: the copy that also built the source runs the pin it fetched, and says so
        manifest, folder, source = fleet_module.candidate_delivery()
        self.assertEqual((manifest, source), (PIN, 'pin'))
        self.assertEqual((folder / 'orbit-executor-linux-x86_64').read_bytes(), EXECUTOR_BYTES)
        self.assertEqual(len([call for call in machine.calls if call[0] == 'curl']), 2)
        self.assertEqual(folder, machine.cache() / 'pin' / PINNED)

    def test_a_batch_never_builds_and_names_the_missing_commit(self):
        machine = self.machine(CHANGED)
        with self.assertRaises(fleet_module.FleetError) as caught:
            fleet_module.candidate_delivery()
        self.assertIn(CHANGED, str(caught.exception))
        self.assertEqual(machine.builds, 0)

    def test_the_delivery_is_given_to_every_node_by_a_local_url_and_named_in_the_gateway_delivery(self):
        machine = self.machine(CHANGED)
        built, folder, _source = fleet_module.candidate_delivery(build=True)
        candidate, changed = fleet_module.place_delivery(built, folder, ['nested-gateway', 'nested-app-dev'])
        self.assertTrue(changed)
        executor = candidate['artifacts']['executor-linux-x86_64']
        self.assertEqual((executor['url'], executor['path'], executor['sha256']),
                         ('file:///var/cache/orbit-proof/agent/orbit-executor-linux-x86_64', '/var/cache/orbit-proof/agent/orbit-executor-linux-x86_64', '4' * 64))
        pushes = [call[-1] for call in machine.calls if call[:3] == ['incus', 'file', 'push']]
        self.assertEqual(sorted(pushes), sorted(f'{guest}/var/cache/orbit-proof/agent/{name}' for guest in ('nested-gateway', 'nested-app-dev')
                                                for name in ('orbit-agent-linux-x86_64', 'orbit-executor-linux-x86_64')))
        self.assertEqual(json.loads(fleet_module.AGENT_DELIVERY.read_text()), candidate)
        self.assertEqual(fleet_module.place_delivery(built, folder, ['nested-gateway'])[1], False)


class InstallExecutorsTest(unittest.TestCase):
    """Each batch's setup installs the delivery's executor with the converge's tasks and verifies the file and the process."""

    NODES = {'gateway': {'instance': 'nested-gateway', 'node_id': 1}, 'app-dev': {'instance': 'nested-app-dev', 'node_id': 2},
             'app-prod': {'instance': 'nested-app-prod', 'node_id': 3}}

    def intent(self, sha='4' * 64):
        return {'skip': None, 'plan_error': None, 'sha256': sha, 'path': '/usr/local/libexec/orbit-executor'}

    def install(self, running):
        calls = []

        def must(argv, what, timeout=120, **kwargs):
            calls.append(list(argv))
            return completed(0, running[argv[2]] if argv[:2] == ['incus', 'exec'] else '')
        intents = {'gateway': self.intent(), 'app-dev': self.intent(), 'app-prod': None}
        with patch.object(fleet_module, 'executor_intents', return_value=intents), patch.object(fleet_module.Fleet, 'must', side_effect=must):
            digests = fleet_module.install_executors(fleet_module.Fleet(self.NODES), BUILT, Path('/ctl'), Path('/col'))
        return digests, calls

    def test_the_converge_tasks_install_on_each_node_with_a_family_and_the_running_digest_is_verified(self):
        digests, calls = self.install({'nested-gateway': '4' * 64 + '\n' + '4' * 64 + '\n', 'nested-app-dev': '4' * 64 + '\n' + '4' * 64 + '\n'})
        self.assertEqual(digests, {'gateway': '4' * 64, 'app-dev': '4' * 64})
        play = calls[0]
        self.assertTrue(play[-1].endswith('swamp/ansible/proof-executors.yml'))
        self.assertIn('nested-gateway,nested-app-dev,', play)
        self.assertEqual(set(json.loads(play[play.index('-e') + 1])['proof_executor_intents']), {'nested-gateway', 'nested-app-dev'})
        self.assertIn('/proc/$pid/exe', calls[1][-1])

    def test_a_running_executor_that_is_not_the_delivery_fails_the_setup(self):
        with self.assertRaises(fleet_module.FleetError) as caught:
            self.install({'nested-gateway': '4' * 64 + '\n' + '4' * 64 + '\n', 'nested-app-dev': '4' * 64 + '\n' + '5' * 64 + '\n'})
        self.assertIn('nested-app-dev', str(caught.exception))

    def test_a_planned_executor_that_is_not_the_delivery_installs_nothing(self):
        with patch.object(fleet_module, 'executor_intents', return_value={'app-dev': self.intent('5' * 64)}), \
                patch.object(fleet_module.Fleet, 'must') as must:
            with self.assertRaises(fleet_module.FleetError):
                fleet_module.install_executors(fleet_module.Fleet(self.NODES), BUILT, Path('/ctl'), Path('/col'))
        must.assert_not_called()


class BuildCommandTest(unittest.TestCase):

    def test_the_build_line_names_the_commit_its_source_and_its_executor(self):
        with patch.object(fleet_module, 'candidate_delivery', return_value=(BUILT, Path('/cache') / CHANGED, 'build')):
            with patch('builtins.print') as printed:
                self.assertEqual(runner_module.main(['build']), 0)
        self.assertEqual(json.loads(printed.call_args.args[0]),
                         {'build': 'ok', 'agent': {'commit': CHANGED, 'version': '0.57.0', 'source': 'build', 'executor_sha256': '4' * 64}})

    def test_a_failed_build_is_one_failed_line_and_a_failed_exit(self):
        with patch.object(fleet_module, 'candidate_delivery', side_effect=fleet_module.FleetError('cannot build the agent source')):
            with patch('builtins.print') as printed:
                self.assertEqual(runner_module.main(['build']), 1)
        self.assertEqual(json.loads(printed.call_args.args[0])['build'], 'failed')


if __name__ == '__main__':
    unittest.main()

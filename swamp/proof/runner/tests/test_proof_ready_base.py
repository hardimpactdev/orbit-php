"""The proof-ready base (docs/reference/verification-cases.mdx#the-proof-ready-base) and the setup's bus preflight: `prepare-base` runs
the whole batch setup once and stamps each nested guest; after a reset the job's setup trusts a stamp only when the inputs computed
again and each guest's state read again equal what it recorded. Anything else runs the whole setup."""
import contextlib
import io
import json
import subprocess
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

GUESTS = ['nested-gateway', 'nested-app-dev', 'nested-app-prod']
BUILT = {'commit': 'b' * 40, 'version': '0.57.0', 'artifacts': {
    'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': '3' * 64},
    'executor-linux-x86_64': {'path': 'orbit-executor-linux-x86_64', 'sha256': '4' * 64}}}
NODES = {'gateway': {'instance': 'nested-gateway', 'node_id': 1}, 'app-dev': {'instance': 'nested-app-dev', 'node_id': 2},
         'app-prod': {'instance': 'nested-app-prod', 'node_id': 3}}
INPUTS = 'i' * 64
SETUP_STATE = Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest/setup_state.py'


def stamp(inputs=INPUTS, state='s', schema=fleet_module.SETUP_SCHEMA):
    return {'schema': schema, 'inputs': inputs, 'state': state, 'agent': {}}


class Base:
    """A fleet whose guests hold `states` ({guest: {stamp, state}}) and whose checkout computes `inputs`."""

    def __init__(self, test, delivery):
        self.states = {guest: {'stamp': stamp(state=guest), 'state': guest} for guest in GUESTS}
        self.inputs = INPUTS
        self.ready = True
        self.database = True
        self.families = True
        self.revisions = 0
        self.full = 0
        for patcher in (patch.object(fleet_module, 'candidate_delivery', return_value=(BUILT, Path('/cache/build'), 'build')),
                        patch.object(fleet_module, 'bus_preflight', return_value={'engine': True, 'url': 'nats://10.45.0.1:4222'}),
                        patch.object(fleet_module, 'AGENT_DELIVERY', delivery),
                        patch.object(fleet_module, 'discover', side_effect=lambda: fleet_module.Fleet(NODES)),
                        patch.object(fleet_module, 'setup_inputs', side_effect=lambda fleet, candidate: self.inputs),
                        patch.object(fleet_module, 'observers_ready', side_effect=lambda candidate: self.ready),
                        patch.object(fleet_module, 'database_fixture_ready', side_effect=lambda fleet: self.database),
                        patch.object(fleet_module, 'rust_families_ready', side_effect=lambda: self.families),
                        patch.object(fleet_module, 'guest_state', side_effect=lambda guest: self.states[guest]),
                        patch.object(fleet_module, 'sync_revision', side_effect=self.sync_revision),
                        patch.object(fleet_module, 'prepare_observers', side_effect=self.prepare_observers)):
            patcher.start()
            test.addCleanup(patcher.stop)

    def sync_revision(self):
        self.revisions += 1
        return False

    def prepare_observers(self):
        self.full += 1
        fleet = fleet_module.Fleet(NODES)
        fleet.agent = {'commit': BUILT['commit']}
        fleet.setup = {'phases': {'gateway_play': 4.0}}
        return fleet


class ProofReadyBaseTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.delivery = Path(directory.name) / 'manifest.json'
        self.delivery.write_text(json.dumps(fleet_module.guest_manifest(BUILT), indent=2) + '\n')
        self.base = Base(self, self.delivery)

    def test_a_base_whose_every_stamp_holds_skips_the_whole_setup(self):
        fleet = fleet_module.prepare_fleet('base')
        self.assertEqual((fleet.setup['base'], self.base.full, self.base.revisions), ('used', 0, 1))
        self.assertEqual(set(fleet.setup['phases']), {'delivery', 'discover', 'stamps'})
        self.assertEqual(fleet.agent, {'commit': BUILT['commit'], 'version': '0.57.0', 'source': 'build', 'executor_sha256': '4' * 64})
        self.assertEqual(fleet.executor, {'file': '/cache/build/orbit-executor-linux-x86_64', 'sha256': '4' * 64})

    def test_any_difference_runs_the_whole_setup_and_says_why(self):
        def other_inputs(base):
            base.inputs = 'j' * 64

        def unstamped(base):
            base.states['nested-app-prod']['stamp'] = None

        def older_schema(base):
            base.states['nested-gateway']['stamp']['schema'] = fleet_module.SETUP_SCHEMA - 1

        def changed(base):
            base.states['nested-app-dev']['state'] = 'other'

        def unready(base):
            base.ready = False

        def no_database(base):
            base.database = False

        def no_family(base):
            base.families = False

        for change, why in ((other_inputs, 'nested-gateway was set up from other inputs'), (unstamped, 'nested-app-prod has no setup stamp'),
                            (older_schema, 'nested-gateway has no setup stamp'), (changed, 'nested-app-dev changed after its setup'),
                            (unready, 'no report of the pinned observers'), (no_database, 'no active database fixture servers'),
                            (no_family, 'does not select every Rust family')):
            with self.subTest(why=why):
                self.base = Base(self, self.delivery)
                change(self.base)
                fleet = fleet_module.prepare_fleet('base')
                self.assertEqual(self.base.full, 1)
                self.assertTrue(fleet.setup['base'].startswith('miss: ') and why in fleet.setup['base'], fleet.setup['base'])
                self.assertEqual(self.base.revisions, 0)   # nothing of the batch's own work ran on a base that did not hold
                self.assertIn('gateway_play', fleet.setup['phases'])

    def test_another_delivery_in_the_gateway_manifest_runs_the_whole_setup(self):
        self.delivery.write_text(json.dumps({'commit': 'c' * 40}))
        fleet = fleet_module.prepare_fleet('base')
        self.assertEqual((fleet.setup['base'], self.base.full), ('miss: the nested Gateway delivery is not this agent delivery', 1))

    def test_a_full_setup_never_reads_a_stamp(self):
        with patch.object(fleet_module, 'verify_base') as verify:
            fleet = fleet_module.prepare_fleet()
        verify.assert_not_called()
        self.assertEqual((self.base.full, fleet.setup), (1, {'phases': {'gateway_play': 4.0}}))

    def test_the_stamp_mode_runs_the_whole_setup_stamps_each_guest_then_verifies_its_stamps(self):
        written = []
        with patch.object(fleet_module, 'write_stamps', side_effect=lambda inputs, agent: written.append((inputs, agent))):
            fleet = fleet_module.prepare_fleet('stamp')
        self.assertEqual((self.base.full, written), (1, [(INPUTS, {'commit': BUILT['commit']})]))
        self.assertEqual((fleet.setup['base'], fleet.setup['inputs']), ('stamped', INPUTS))
        self.assertIn('stamps', fleet.setup['phases'])

    def test_a_stamped_base_that_does_not_verify_fails_the_preparation(self):
        self.base.states['nested-app-dev']['state'] = 'moving'   # the state changes between the stamp and its check
        with patch.object(fleet_module, 'write_stamps'), self.assertRaisesRegex(fleet_module.FleetError, 'does not verify: nested-app-dev changed'):
            fleet_module.prepare_fleet('stamp')

    def test_the_mode_reaches_the_preparation_process(self):
        done = completed(0, json.dumps({'nodes': NODES, 'agent': {}, 'executor': {}, 'setup': {'base': 'used'}}))
        with patch.object(fleet_module.subprocess, 'run', return_value=done) as must:
            fleet = fleet_module.prepare('base')
        self.assertEqual(must.call_args.args[0][-1], '--base')
        self.assertEqual(fleet.setup, {'base': 'used'})
        with patch.object(fleet_module.subprocess, 'run', return_value=done) as must:
            fleet_module.prepare()
        self.assertFalse(must.call_args.args[0][-1].startswith('--'))


class ReadinessProbeTest(unittest.TestCase):
    def test_observer_and_rust_probe_errors_are_base_misses(self):
        failed = completed(124, 'database,websocket', 'execution did not complete')
        with patch.object(fleet_module.subprocess, 'run', return_value=failed):
            self.assertFalse(fleet_module.observers_ready(fleet_module.guest_manifest(BUILT)))
            self.assertFalse(fleet_module.rust_families_ready())


class CheckTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.delivery = Path(directory.name) / 'manifest.json'
        self.delivery.write_text(json.dumps(fleet_module.guest_manifest(BUILT), indent=2) + '\n')
        self.base = Base(self, self.delivery)

    def test_a_check_verifies_the_stamps_and_changes_nothing(self):
        fleet = fleet_module.prepare_fleet('check')
        self.assertEqual((fleet.setup['base'], self.base.full, self.base.revisions), ('current', 0, 0))
        self.base.states['nested-app-dev']['state'] = 'other'
        with self.assertRaisesRegex(fleet_module.BaseMiss, 'nested-app-dev changed'):
            fleet_module.prepare_fleet('check')
        self.assertEqual(self.base.full, 0)

    def test_the_check_command_says_current_stale_or_failed(self):
        for error, code, word in ((None, 0, 'current'), ('cannot prepare the proof fleet: exit 4, stale: nested-app-dev changed', 4, 'stale'),
                                  ('cannot prepare the proof fleet: exit 1, nested node missing', 1, 'failed')):
            with self.subTest(word=word):
                out = io.StringIO()
                with patch.object(fleet_module, 'prepare', side_effect=fleet_module.FleetError(error, returncode=code) if error else None) as prepared, \
                        patch.object(fleet_module, 'candidate_delivery') as delivery, contextlib.redirect_stdout(out):
                    self.assertEqual(runner_module.main(['prepare-base', '--check']), code)
                self.assertEqual(prepared.call_args.args, ('check',))
                delivery.assert_not_called()
                self.assertEqual(json.loads(out.getvalue())['prepare_base'], word)


class StampTest(unittest.TestCase):
    def test_each_guest_gets_a_stamp_of_the_inputs_and_its_own_state(self):
        runs = []

        def run(argv, input=None, **kwargs):
            runs.append((argv, input))
            return completed(0, '')
        states = {guest: {'stamp': None, 'state': 'state-of-' + guest} for guest in GUESTS}
        with patch.object(fleet_module, 'guest_state', side_effect=lambda guest: states[guest]), \
                patch.object(fleet_module.subprocess, 'run', side_effect=run):
            fleet_module.write_stamps(INPUTS, {'commit': 'b' * 40})
        self.assertEqual(sorted(argv[2] for argv, _ in runs), sorted(GUESTS))
        for argv, body in runs:
            self.assertIn(fleet_module.SETUP_STAMP, argv[-1])
            self.assertEqual(json.loads(body), {'schema': fleet_module.SETUP_SCHEMA, 'inputs': INPUTS, 'state': 'state-of-' + argv[2],
                                                'agent': {'commit': 'b' * 40}})

    def test_the_inputs_change_with_the_checkout_files_the_delivery_the_intents_and_the_grants(self):
        values = {'files': 'f', 'intents': {'app-dev': {'bus_url': 'nats://a'}}, 'grants': 'g'}

        def inputs(candidate=BUILT):
            with patch.object(fleet_module, 'files_digest', return_value=values['files']), \
                    patch.object(fleet_module, 'executor_intents', return_value=values['intents']), \
                    patch.object(fleet_module, 'rendered_grants', return_value=values['grants']):
                return fleet_module.setup_inputs(fleet_module.Fleet(NODES), candidate)
        first = inputs()
        self.assertEqual(first, inputs())
        seen = {first}
        for key, value in (('files', 'f2'), ('intents', {'app-dev': {'bus_url': None}}), ('grants', 'g2')):
            values[key] = value
            seen.add(inputs())
        seen.add(inputs({**BUILT, 'version': '0.58.0'}))
        self.assertEqual(len(seen), 5)

    def test_the_checkout_files_digest_follows_content_and_missing_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'tasks').mkdir()
            (root / 'tasks/a.yml').write_text('a')
            first = fleet_module.files_digest(('tasks', 'play.yml'), root)
            self.assertEqual(first, fleet_module.files_digest(('tasks', 'play.yml'), root))
            (root / 'play.yml').write_text('p')
            second = fleet_module.files_digest(('tasks', 'play.yml'), root)
            (root / 'tasks/a.yml').write_text('b')
            self.assertEqual(len({first, second, fleet_module.files_digest(('tasks', 'play.yml'), root)}), 3)

    def test_the_setup_inputs_include_the_setup_code_itself(self):
        for name in ('swamp/proof/runner/fleet.py', 'tools/swamp-proof-guest/setup_state.py', 'tools/swamp-proof-guest/executor-order.php',
                     'swamp/ansible/tasks', 'swamp/ansible/requirements.yml'):
            self.assertIn(name, fleet_module.SETUP_INPUTS)
            self.assertTrue((fleet_module.CHECKOUT / name).exists(), name)


class GuestStateTest(unittest.TestCase):
    """tools/swamp-proof-guest/setup_state.py, run from its source by a real python3, as on a guest."""

    def state(self, root, *extra):
        done = subprocess.run([sys.executable, '-I', '-c', SETUP_STATE.read_text(), '--stamp', str(root / 'stamp.json'), *extra, '--',
                               str(root / 'bin/agent'), str(root / 'etc'), str(root / 'none*')], capture_output=True, text=True, timeout=30, check=True)
        return json.loads(done.stdout.strip().splitlines()[-1])

    def test_the_state_follows_content_and_mode_and_the_stamp_is_read_back(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'bin').mkdir()
            (root / 'etc/sub').mkdir(parents=True)
            (root / 'bin/agent').write_bytes(b'agent')
            (root / 'etc/sub/node').write_text('2\n')
            first = self.state(root)
            self.assertEqual(first, {'stamp': None, 'state': first['state']})
            self.assertEqual(self.state(root)['state'], first['state'])
            (root / 'etc/sub/node').write_text('3\n')
            changed = self.state(root)['state']
            (root / 'etc/sub/node').write_text('2\n')
            self.assertEqual(self.state(root)['state'], first['state'])
            (root / 'bin/agent').chmod(0o700)
            moded = self.state(root)['state']
            self.assertEqual(len({first['state'], changed, moded}), 3)
            (root / 'stamp.json').write_text(json.dumps(stamp()))
            self.assertEqual(self.state(root)['stamp'], stamp())
            (root / 'stamp.json').write_text('not json')
            self.assertIsNone(self.state(root)['stamp'])

    def test_a_unit_that_does_not_run_counts_as_such(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'bin').mkdir()
            (root / 'etc').mkdir()
            (root / 'bin/agent').write_bytes(b'agent')
            self.assertNotEqual(self.state(root)['state'], self.state(root, '--unit', 'orbit-none.service')['state'])


class BusPreflightTest(unittest.TestCase):
    def test_an_engine_without_a_bus_url_fails_before_anything_is_installed(self):
        with patch.object(fleet_module, 'executor_order', return_value={'engine': True, 'url': None}):
            with self.assertRaisesRegex(fleet_module.FleetError, 'runs the engine but gives no machine bus URL'):
                fleet_module.bus_preflight()
        with patch.object(fleet_module, 'candidate_delivery', return_value=(BUILT, Path('/cache/build'), 'build')), \
                patch.object(fleet_module, 'executor_order', return_value={'engine': True, 'url': None}), \
                patch.object(fleet_module, 'place_delivery') as place, patch.object(fleet_module.Fleet, 'must') as must:
            with self.assertRaises(fleet_module.FleetError):
                fleet_module.prepare_observers()
        place.assert_not_called()
        must.assert_not_called()

    def test_a_gateway_without_the_engine_or_with_a_url_passes(self):
        for bus in ({'engine': False, 'url': None}, {'engine': True, 'url': 'nats://10.45.0.1:4222'}):
            with patch.object(fleet_module, 'executor_order', return_value=bus):
                self.assertEqual(fleet_module.bus_preflight(), bus)

    def test_an_unreadable_bus_answer_fails(self):
        for bus in (None, {'url': None}, {'engine': 'yes'}):
            with self.subTest(bus=bus), patch.object(fleet_module, 'executor_order', return_value=bus):
                with self.assertRaisesRegex(fleet_module.FleetError, 'cannot read the machine bus'):
                    fleet_module.bus_preflight()

    def test_an_engine_whose_planned_executor_has_no_bus_url_is_refused(self):
        planned = {'nodes': {'gateway': {'bus_url': 'nats://10.45.0.1:4222'}, 'app-dev': {'bus_url': None}, 'app-prod': None},
                   'bus': {'engine': True, 'url': 'nats://10.45.0.1:4222'}}
        with patch.object(fleet_module, 'executor_order', return_value=planned):
            with self.assertRaisesRegex(fleet_module.FleetError, 'app-dev: the nested Gateway runs the engine but planned the executor without'):
                fleet_module.executor_intents({'gateway': 1, 'app-dev': 2, 'app-prod': 3})
        planned['bus'] = {'engine': False, 'url': None}
        with patch.object(fleet_module, 'executor_order', return_value=planned):
            self.assertEqual(fleet_module.executor_intents({'gateway': 1})['app-dev'], {'bus_url': None})


class PrepareBaseCommandTest(unittest.TestCase):
    def run_command(self, prepare):
        out = io.StringIO()
        with patch.object(fleet_module, 'candidate_delivery', return_value=(BUILT, Path('/cache/build'), 'build')) as delivery, \
                patch.object(fleet_module, 'prepare', side_effect=prepare) as prepared, contextlib.redirect_stdout(out):
            code = runner_module.main(['prepare-base'])
        return code, json.loads(out.getvalue().strip().splitlines()[-1]), delivery, prepared

    def test_it_builds_then_prepares_and_stamps_and_names_the_inputs(self):
        fleet = fleet_module.Fleet(NODES)
        fleet.setup = {'phases': {'stamp': 1.0}, 'base': 'stamped', 'inputs': INPUTS}
        code, line, delivery, prepared = self.run_command(lambda mode: fleet)
        self.assertEqual(code, 0)
        self.assertEqual(delivery.call_args.kwargs, {'build': True})
        self.assertEqual(prepared.call_args.args, ('stamp',))
        self.assertEqual((line['prepare_base'], line['inputs'], line['agent']['commit']), ('ok', INPUTS, BUILT['commit']))

    def test_a_failure_is_one_failed_line_and_exit_1(self):
        def broken(mode):
            raise fleet_module.FleetError('the stamped base does not verify: nested-app-dev changed after its setup')
        code, line, _, _ = self.run_command(broken)
        self.assertEqual((code, line['prepare_base']), (1, 'failed'))
        self.assertIn('does not verify', line['failed'][0])


if __name__ == '__main__':
    unittest.main()

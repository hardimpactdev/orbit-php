"""The standalone proof job (`runner job <family>:<command>`) against the fake fleet: the cases file it finds, the order of build, reset,
setup and cases, the verdict JSON and the exit status. The fleet reset is the shared callable, replaced here by a recorder; its own
tests are swamp/tests/instance_fleet_reset_test.py."""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import runner
import spec
from fakes import FakeFleet

PROOF = Path(__file__).resolve().parents[2]
CASES = Path(__file__).resolve().parent / 'fixtures' / 'allow.cases.yaml'
MANIFEST = {'commit': 'c' * 40, 'version': '0.57.0', 'artifacts': {fleet_module.EXECUTOR_KEY: {'sha256': '5' * 64}}}
RESET = {'snapshot': 'base', 'club_key': 'present', 'migrated': False, 'pids_removed': [], 'secs': {'total': 16.0}}


class JobTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.events = []
        self.fleet = FakeFleet()
        self.verdicts = {}   # case id -> the verdict `run_case` gives; passed when absent
        self.reset_error = {}   # batch -> the ResetError message of its reset
        self.prepare_logs = []
        self.prepare_modes = []   # the mode of each fleet preparation
        self.batch = None

    def reset(self, host, snapshot, **options):
        self.events.append(('reset', snapshot))
        self.project = runner.os.environ.get('INCUS_PROJECT')
        self.host_project = host.project
        if self.batch in self.reset_error:
            raise runner.fleet_reset.ResetError(self.reset_error[self.batch])
        return {**RESET, 'snapshot': snapshot}

    def prepare(self, mode='full', *, evidence=None):
        self.events.append(('prepare',))
        self.prepare_modes.append(mode)
        self.prepare_logs.append(evidence)
        return self.fleet

    def run_case(self, case, fleet, loaded, root, negative=False, discovery=0):
        self.events.append(('case', case.id))
        verdict = self.verdicts.get(case.id, 'passed')
        result = {'id': case.id, 'verdict': verdict, 'secs': 1.0}
        if verdict != 'passed':
            result.update({'cause': 'assertion', 'failed': [f'expect[0] probe: {case.id} stayed blocked']})
        return result

    def job(self, *extra, env=None, build=None):
        def delivery(build=False):
            self.events.append(('build',))
            self.build_env_key = runner.os.environ.get('ORBIT_PROOF_CLUB_KEY')
            if isinstance(build_result, Exception):
                raise build_result
            return MANIFEST, Path('/cache'), 'build'
        build_result = build

        def batch_cases(loaded, name, only=None):
            self.batch = name
            return real_batch_cases(loaded, name, only)
        real_batch_cases = runner.batch_cases
        argv = ['job', 'firewall:allow', '--file', str(CASES), '--evidence', self.directory.name, *extra]
        out = io.StringIO()
        self.log = io.StringIO()
        with patch.object(fleet_module, 'candidate_delivery', side_effect=delivery), \
                patch.object(runner.fleet_reset, 'reset', side_effect=self.reset), \
                patch.object(fleet_module, 'prepare', side_effect=self.prepare), \
                patch.object(runner, 'run_case', side_effect=self.run_case), \
                patch.object(runner, 'batch_cases', side_effect=batch_cases), \
                patch.dict(runner.os.environ, env or {}, clear=False), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(self.log):
            code = runner.main(argv)
        line = json.loads(out.getvalue().strip().splitlines()[-1]) if code != 3 else None
        verdict = json.loads(Path(line['verdict']).read_text()) if line else None
        return code, line, verdict

    def test_the_job_builds_once_then_resets_sets_up_and_runs_each_batch_in_plan_order(self):
        code, line, verdict = self.job()
        self.assertEqual(code, 0)
        plan = spec.plan(spec.load(CASES, runner.BATCHES))
        expected = [('build',)]
        for batch in plan:
            expected += [('reset', 'base'), ('prepare',)] + [('case', case_id) for case_id in batch['cases']]
        # Cases of a batch may run several at a time: compare each batch's cases as a set, in place.
        self.assertEqual([event[0] for event in self.events], [event[0] for event in expected])
        self.assertEqual(sorted(self.events), sorted(expected))
        self.assertTrue(verdict['ok'])
        self.assertEqual(verdict['summary'], {'total': sum(len(batch['cases']) for batch in plan), 'passed': verdict['summary']['total'],
                                              'failed': 0, 'unrun': 0})
        self.assertEqual([batch['batch'] for batch in verdict['batches']], [batch['batch'] for batch in plan])
        self.assertEqual(line['ok'], True)
        # Each preparation follows its batch's reset, so it may verify a proof-ready base; the verdict keeps how it ran.
        self.assertEqual(self.prepare_modes, ['base'] * len(plan))
        self.assertEqual(self.prepare_logs, [Path(verdict['evidence']) / ('batch-' + batch['batch']) / 'fleet-setup.log' for batch in plan])
        self.assertEqual({str(batch['prepare']) for batch in verdict['batches']}, {str(self.fleet.setup)})

    def test_the_verdict_names_the_orbit_commit_the_agent_timings_and_each_case_with_its_batch_and_evidence(self):
        _, _, verdict = self.job()
        self.assertRegex(verdict['orbit']['commit'] or '', r'^[0-9a-f]{40}$')
        self.assertIn('dirty', verdict['orbit'])
        self.assertEqual(verdict['agent'], {'commit': 'c' * 40, 'version': '0.57.0', 'source': 'build', 'executor_sha256': '5' * 64})
        self.assertEqual(set(verdict['secs']), {'build', 'total'})
        self.assertEqual(set(verdict['batches'][0]['secs']), {'reset', 'setup', 'cases'})
        self.assertEqual(verdict['batches'][0]['reset']['snapshot'], 'base')
        case = verdict['cases'][0]
        self.assertEqual(case['batch'], 'fresh-fleet')
        self.assertTrue(case['evidence'].startswith(verdict['evidence']))
        self.assertEqual(verdict['file'], str(CASES.relative_to(fleet_module.CHECKOUT)))
        self.assertIn('started_at', verdict)
        self.assertIn('ended_at', verdict)

    def test_one_failed_case_fails_the_job_and_keeps_its_reasons(self):
        self.verdicts['conflict'] = 'failed'
        code, line, verdict = self.job()
        self.assertEqual(code, 1)
        self.assertFalse(verdict['ok'])
        self.assertEqual(verdict['summary']['failed'], 1)
        failed = next(case for case in verdict['cases'] if case['id'] == 'conflict')
        self.assertEqual(failed['failed'], ['expect[0] probe: conflict stayed blocked'])
        self.assertEqual((line['ok'], line['failed']), (False, 1))

    def test_an_unrun_case_fails_the_job(self):
        self.verdicts['family-ipv6'] = 'unrun'
        code, _, verdict = self.job()
        self.assertEqual((code, verdict['ok'], verdict['summary']['unrun']), (1, False, 1))

    def test_a_failed_reset_leaves_its_batch_unrun_with_the_reason_and_the_next_batch_still_runs(self):
        self.reset_error['fresh-fleet'] = 'the Club key is missing: /run/orbit-club/swamp-club-api-key is absent or empty in the copy'
        code, _, verdict = self.job()
        self.assertEqual(code, 1)
        fresh = [case for case in verdict['cases'] if case['batch'] == 'fresh-fleet']
        self.assertTrue(fresh and all(case['verdict'] == 'unrun' and case['cause'] == 'infrastructure' for case in fresh))
        self.assertTrue(fresh[0]['failed'][0].startswith('fleet reset: the Club key is missing'))
        self.assertIn('error', verdict['batches'][0]['reset'])
        self.assertTrue(all(case['verdict'] == 'passed' for case in verdict['cases'] if case['batch'] == 'dual-stack'))
        self.assertNotIn(('case', 'new-restricted-allow'), self.events)

    def test_a_failed_build_runs_no_reset_and_no_case(self):
        code, _, verdict = self.job(build=fleet_module.FleetError('cannot build the agent source c: exit 101'))
        self.assertEqual(code, 1)
        self.assertEqual(self.events, [('build',)])
        self.assertTrue(all(case['verdict'] == 'unrun' and case['failed'][0].startswith('build: cannot build') for case in verdict['cases']))
        self.assertEqual(verdict['summary']['unrun'], verdict['summary']['total'])

    def test_a_failed_setup_leaves_the_batch_unrun(self):
        self.fleet = None
        recap = '\n'.join(f'{host} : ok=6 changed=4 unreachable=0 failed=0 skipped=1 rescued=0 ignored=0'
                          for host in ('nested-app-dev', 'nested-app-prod', 'nested-gateway'))
        message = 'cannot prepare the proof fleet: exit 1, proof-observers.yml: exit 2, FAILED [nested-app-dev]\nPLAY RECAP\n' + recap
        def broken(mode='full', *, evidence=None):
            self.events.append(('prepare',))
            raise fleet_module.FleetError(message)
        with patch.object(self, 'prepare', side_effect=broken):
            code, _, verdict = self.job('--batch', 'fresh-fleet')
        self.assertEqual(code, 1)
        self.assertTrue(all(case['failed'][0].startswith('batch setup: FleetError: cannot prepare') for case in verdict['cases']))
        self.assertEqual(verdict['batches'][0]['setup']['failed'], ['FleetError: ' + message])
        self.assertIn(message, self.log.getvalue())

    def test_batch_setup_keeps_the_original_limit_for_other_failures(self):
        message = 'assertion failed: ' + ('x' * 200) + 'private-tail'
        def fail_setup(run, items, phase, failures, deadline):
            failures.append(message)
        with patch.object(runner, 'run_steps', side_effect=fail_setup):
            code, _, verdict = self.job('--batch', 'fresh-fleet')
        self.assertEqual(code, 1)
        self.assertEqual(verdict['batches'][0]['setup']['failed'], [message[:200]])
        self.assertNotIn('private-tail', json.dumps(verdict))

        out = io.StringIO()
        with patch.object(runner, 'setup_batch', return_value={
            'failed': [message], 'secs': 0, 'fleet': self.fleet, 'fingerprint': None, 'agent': None, 'setup': None,
        }), contextlib.redirect_stdout(out):
            code = runner.main(['setup', 'fresh-fleet', '--file', str(CASES)])
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(out.getvalue())['failed'], [message[:200]])

    def test_one_batch_only_and_an_unknown_batch_is_refused(self):
        code, line, verdict = self.job('--batch', 'dual-stack')
        self.assertEqual((code, [batch['batch'] for batch in verdict['batches']]), (0, ['dual-stack']))
        # A partial pass says so, with the full plan's count, in the verdict and in the summary line.
        plan = spec.plan(spec.load(CASES, runner.BATCHES))
        chosen = next(len(batch['cases']) for batch in plan if batch['batch'] == 'dual-stack')
        self.assertEqual(verdict['scope'], {'partial': True, 'batches': ['dual-stack'], 'batch_filter': ['dual-stack'], 'case_filter': None,
                                            'planned_cases': sum(len(batch['cases']) for batch in plan), 'selected_cases': chosen})
        self.assertLess(chosen, verdict['scope']['planned_cases'])
        self.assertEqual((line['partial'], line['batches'], line['planned_cases']), (True, ['dual-stack'], verdict['scope']['planned_cases']))
        _, line, verdict = self.job()
        self.assertFalse(verdict['scope']['partial'])
        self.assertEqual(verdict['scope']['selected_cases'], verdict['scope']['planned_cases'])
        self.assertNotIn('partial', line)
        code, _, _ = self.job('--batch', 'nope')
        self.assertEqual(code, 3)

    def test_named_cases_run_alone_in_their_batches_and_the_verdict_says_partial(self):
        code, line, verdict = self.job('--case', 'family-ipv6', '--case', 'conflict', '--case', 'conflict')
        self.assertEqual(code, 0)
        # Each kept batch still resets and sets up; only the named cases run, and a batch with none of them is dropped.
        self.assertEqual(sorted(event[1] for event in self.events if event[0] == 'case'), ['conflict', 'family-ipv6'])
        self.assertEqual([event[0] for event in self.events].count('reset'), 2)
        self.assertEqual([(batch['batch'], batch['cases']) for batch in verdict['batches']],
                         [('fresh-fleet', ['conflict']), ('dual-stack', ['family-ipv6'])])
        plan = spec.plan(spec.load(CASES, runner.BATCHES))
        self.assertEqual(verdict['scope'], {'partial': True, 'batches': ['fresh-fleet', 'dual-stack'], 'batch_filter': None,
                                            'case_filter': ['family-ipv6', 'conflict'],
                                            'planned_cases': sum(len(batch['cases']) for batch in plan), 'selected_cases': 2})
        self.assertEqual(verdict['summary'], {'total': 2, 'passed': 2, 'failed': 0, 'unrun': 0})
        self.assertTrue(line['partial'])

    def test_a_named_case_outside_the_chosen_batches_is_refused_before_any_build(self):
        code, _, verdict = self.job('--batch', 'fresh-fleet', '--case', 'conflict')
        self.assertEqual((code, [batch['batch'] for batch in verdict['batches']]), (0, ['fresh-fleet']))
        self.assertEqual(verdict['scope']['case_filter'], ['conflict'])
        self.events.clear()
        code, _, _ = self.job('--batch', 'fresh-fleet', '--case', 'family-ipv6')
        self.assertEqual((code, self.events), (3, []))

    def test_an_unknown_case_is_refused_before_any_build(self):
        code, _, _ = self.job('--case', 'nope')
        self.assertEqual(code, 3)
        self.assertEqual(self.events, [])

    def test_a_waiting_case_is_refused(self):
        text = CASES.read_text().replace('uncovered:', 'waits:\n  later: "Needs a fixture that does not exist yet."\n\nuncovered:', 1)
        text = text.replace('  - id: conflict\n', '  - id: conflict\n    waits: later\n', 1)
        waiting = Path(self.directory.name) / 'allow.cases.yaml'
        waiting.write_text(text)
        with contextlib.redirect_stderr(io.StringIO()) as err:
            code = runner.main(['job', 'firewall:allow', '--file', str(waiting), '--evidence', self.directory.name, '--case', 'conflict'])
        self.assertEqual(code, 3)
        self.assertIn('case conflict of firewall:allow waits (Needs a fixture that does not exist yet.)', err.getvalue())

    def test_the_snapshot_project_and_verdict_path_come_from_arguments_else_the_environment(self):
        target = Path(self.directory.name) / 'out' / 'v.json'
        env = {'ORBIT_PROOF_SNAPSHOT': 'base-env', 'ORBIT_PROOF_INCUS_PROJECT': 'proofs', 'ORBIT_PROOF_VERDICT': str(target)}
        code, line, verdict = self.job(env=env)
        self.assertEqual(self.project, 'proofs')   # the steps' Incus calls run in that project
        self.assertEqual(self.host_project, 'proofs')   # and the reset names it on each call, since `sudo -n` drops INCUS_PROJECT
        self.assertEqual(code, 0)
        self.assertEqual(line['verdict'], str(target))
        self.assertEqual((verdict['snapshot'], verdict['incus_project']), ('base-env', 'proofs'))
        self.assertEqual({event[1] for event in self.events if event[0] == 'reset'}, {'base-env'})
        self.events.clear()
        _, _, verdict = self.job('--snapshot', 'base-arg', env=env)
        self.assertEqual(verdict['snapshot'], 'base-arg')

    def test_the_club_key_is_passed_to_the_reset_and_never_written_to_the_verdict(self):
        given = {}
        def reset(host, snapshot, **options):
            given.update(options)
            return {**RESET, 'club_key': 'given'}
        with patch.object(self, 'reset', side_effect=reset):
            _, _, verdict = self.job('--club-key-file', '/run/beast/club-key', env={'ORBIT_PROOF_CLUB_KEY': 'secret-text'})
        self.assertEqual((given['club_key_file'], given['club_key_text']), ('/run/beast/club-key', 'secret-text'))
        self.assertNotIn('secret-text', json.dumps(verdict))
        # Read once, then gone from the environment: the build and every later child process start without it.
        self.assertIsNone(self.build_env_key)

    def test_the_job_mechanics_never_call_the_orbit_cli(self):
        # The fake fleet records every CLI call; with no case CLI steps run, the build, reset, setup and fingerprint make none.
        self.job()
        self.assertEqual(self.fleet.cli_calls, [])
        self.assertTrue(self.fleet.doctor_reads)   # the fingerprint read Doctor over the API instead

    def test_a_job_with_no_case_does_not_pass(self):
        self.assertFalse(runner.job_passed([]))
        self.assertTrue(runner.job_passed([{'verdict': 'passed'}]))
        self.assertFalse(runner.job_passed([{'verdict': 'passed'}, {'verdict': 'unrun'}]))


class CasesFileTest(unittest.TestCase):
    def test_a_command_finds_the_cases_file_that_declares_it(self):
        self.assertEqual(runner.cases_file_of('firewall:allow'), PROOF / 'firewall/allow.cases.yaml')
        self.assertEqual(runner.cases_file_of('node:role:add'), PROOF / 'node/role-add.cases.yaml')

    def test_a_file_that_declares_another_command_is_not_taken(self):
        with tempfile.TemporaryDirectory() as root:
            (Path(root) / 'firewall').mkdir()
            (Path(root) / 'firewall/allow.cases.yaml').write_text('command: firewall:deny\n')
            (Path(root) / 'firewall/opening.cases.yaml').write_text('# x\ncommand: "firewall:allow"  # the command\n')
            self.assertEqual(runner.cases_file_of('firewall:allow', Path(root)), Path(root) / 'firewall/opening.cases.yaml')

    def test_an_unknown_or_malformed_command_is_refused(self):
        for command in ('firewall:nope', 'allow', ':allow', 'firewall/../x:y'):
            with self.subTest(command=command), self.assertRaises(spec.SpecError):
                runner.cases_file_of(command)

    def test_a_file_whose_command_differs_from_the_job_is_refused(self):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            code = runner.main(['job', 'firewall:deny', '--file', str(CASES)])
        self.assertEqual(code, 3)
        self.assertIn('declares command firewall:allow, not firewall:deny', err.getvalue())


if __name__ == '__main__':
    unittest.main()

"""bin/task-check selects, labels, limits and reports its parts as docs/reference/implementation-loop.md states.

These cases need no vendor folder, so CI runs them. tools/test_task_check.py holds the real failures, which need a
seeded checkout."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import shlex
import shutil
import signal
import subprocess
import tempfile
import time
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
check = runpy.run_path(str(ROOT / 'bin/task-check'))


def disposable_receipt(root, commit, tree, parts, write=check['write_receipt']):
    """A test's run of main() checks no real candidate: it writes no receipt into this checkout, where it would replace the
    receipt of a real run. A run on a disposable repository writes its own."""
    if Path(root).resolve() != ROOT:
        write(root, commit, tree, parts)


check['main'].__globals__['write_receipt'] = disposable_receipt
Part = check['Part']
JOBS = {job: False for job in check['PEST_JOBS']}
GATEWAY_TEST = 'apps/gateway/tests/Feature/InstanceDestroyRouteHoldReleaseTest.php'
IDENTITY = {'GIT_AUTHOR_NAME': 'test', 'GIT_AUTHOR_EMAIL': 'test@orbit.invalid',
            'GIT_COMMITTER_NAME': 'test', 'GIT_COMMITTER_EMAIL': 'test@orbit.invalid'}


def pest_plan(jobs, paths, fixtures=()):
    with patch.object(check['contract'], 'changed_fixtures', return_value=list(fixtures)):
        return {name: (files, status, detail) for name, _project, files, status, detail
                in check['pest_plan']({**JOBS, **jobs}, paths, 'BASE')}


GATEWAY_PINS = ['apps/gateway/tests/Feature/Domain/Nodes/GatewayRuntimeFilesTest.php',
                'apps/gateway/tests/Feature/Extensions/Conn/ConnThreadStartTest.php',
                'apps/gateway/tests/Feature/Http/CollectionAccessContractTest.php',
                'apps/gateway/tests/Feature/InstanceNodeServiceTargetsTest.php',
                'apps/gateway/tests/Feature/NestedFleetHostingTest.php']
GATEWAY_PIN_NAMES = ('GatewayRuntimeFilesTest, NestedFleetHostingTest, ConnThreadStartTest, '
                     'InstanceNodeServiceTargetsTest, CollectionAccessContractTest')


class PestSelectionTest(unittest.TestCase):
    def test_a_selected_job_runs_its_changed_tests_and_pin_tests_and_leaves_its_suite_to_ci(self):
        plan = pest_plan({'gateway-tests': True}, [GATEWAY_TEST, 'apps/gateway/app/Domain/Nodes/NodeConfig.php'])
        self.assertEqual(plan['pest apps/gateway'], (sorted([GATEWAY_TEST, *GATEWAY_PINS]), 'run',
                                                     f'1 changed or mapped, 5 pin test files: {GATEWAY_PIN_NAMES}'))
        self.assertEqual(plan['pest apps/gateway suite'], ([], 'skipped', 'CI runs the full suite'))

    def test_a_change_to_app_code_alone_runs_the_pin_tests_of_its_selected_job(self):
        plan = pest_plan({'gateway-tests': True}, ['apps/gateway/app/Domain/Nodes/NodeConfig.php'])
        self.assertEqual(plan['pest apps/gateway'], (GATEWAY_PINS, 'run',
                                                     f'0 changed or mapped, 5 pin test files: {GATEWAY_PIN_NAMES}'))
        self.assertEqual(plan['pest apps/cli'], ([], 'not selected', 'CI does not select the cli-tests job'))

    def test_a_changed_pin_test_runs_once(self):
        plan = pest_plan({'gateway-tests': True}, [GATEWAY_PINS[0]])
        self.assertEqual(plan['pest apps/gateway'], (GATEWAY_PINS, 'run',
                                                     f'0 changed or mapped, 5 pin test files: {GATEWAY_PIN_NAMES}'))

    def test_the_cli_pin_test_comes_with_the_cli_job(self):
        plan = pest_plan({'cli-tests': True}, [])
        self.assertEqual(plan['pest apps/cli'], (['apps/cli/tests/Feature/CommandSurfaceTest.php'], 'run',
                                                 '0 changed or mapped, 1 pin test files: CommandSurfaceTest'))
        self.assertEqual(plan['pest apps/gateway'], ([], 'not selected', 'CI does not select the gateway-tests job'))

    def test_tasks_production_files_map_to_gateway_and_cli_tasks_suites(self):
        cases = [
            ('apps/gateway/app/Models/Task.php',
             ['apps/gateway/tests/Feature/Tasks/TaskCheckPartsTest.php',
              'apps/gateway/tests/Feature/Domain/Tasks/TaskContainerTest.php',
              'apps/gateway/tests/Unit/Domain/Tasks/PullRequestGateTest.php',
              'apps/gateway/tests/Feature/Http/TaskCompleteTest.php',
              'apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php',
              'apps/gateway/tests/Feature/Database/RepairTaskCheckStartCommitsTest.php']),
            ('apps/gateway/routes/api/tasks.php',
             ['apps/gateway/tests/Feature/Http/TaskCompleteTest.php',
              'apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php']),
            ('apps/gateway/app/Domain/Tasks/TaskTurn.php',
             ['apps/gateway/tests/Feature/Tasks/TaskTurnContractTest.php',
              'apps/gateway/tests/Feature/Domain/Tasks/TaskContainerTest.php',
              'apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php']),
            ('apps/gateway/app/Domain/Tasks/direct-operations.php',
             ['apps/gateway/tests/Feature/Domain/Tasks/TaskContainerTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskPullRequestContractTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskPublishTest.php',
              'apps/gateway/tests/Feature/Tasks/ScheduledCollectorOutputTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskSyncTest.php']),
            ('apps/gateway/app/Http/Controllers/Api/AgentThreadsController.php',
             ['apps/gateway/tests/Feature/Tasks/TaskTurnContractTest.php',
              'apps/gateway/tests/Feature/Domain/Tasks/TaskContainerTest.php',
              'apps/gateway/tests/Feature/Http/TaskFamilyTest.php']),
            ('apps/gateway/app/Models/AgentThread.php',
             ['apps/gateway/tests/Feature/Tasks/TaskTurnContractTest.php',
              'apps/gateway/tests/Feature/Domain/Tasks/TaskContainerTest.php']),
            ('apps/gateway/app/Http/Controllers/Api/DependencyBatchMergeController.php',
             ['apps/gateway/tests/Feature/Tasks/TaskMergeRoundTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskGitHubTokensTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskPullRequestGateTest.php']),
            ('apps/gateway/config/task_pull_requests.php',
             ['apps/gateway/tests/Unit/Domain/Tasks/PullRequestGateTest.php',
              'apps/gateway/tests/Feature/Tasks/TaskPullRequestContractTest.php']),
            ('apps/gateway/database/migrations/2027_01_31_000000_repair_task_check_start_commits.php',
             ['apps/gateway/tests/Feature/Database/RepairTaskCheckStartCommitsTest.php']),
        ]
        for path, expected_tests in cases:
            with self.subTest(path=path):
                files, status, detail = pest_plan({'gateway-tests': True}, [path])['pest apps/gateway']
                self.assertEqual(status, 'run')
                for expected in expected_tests:
                    self.assertIn(expected, files)
                for pin in GATEWAY_PINS:
                    self.assertIn(pin, files)
                self.assertIn('changed or mapped, 5 pin test files', detail)
        cli_cases = [
            ('apps/cli/app/Commands/Tasks/CheckTaskGroupCommand.php', []),
            ('apps/cli/app/Commands/Concerns/ReadsTaskAgentOptions.php', []),
            ('apps/cli/app/Commands/Projects/Concerns/ParsesTaskWorkspaceRouted.php',
             ['apps/cli/tests/Feature/Projects/ProjectCommandsTest.php']),
            ('apps/cli/app/Commands/AiRouter/TaskGuardAiRouterCommand.php',
             ['apps/cli/tests/Feature/AiRouter/AiRouterCommandsTest.php']),
        ]
        for cli_path, extra in cli_cases:
            with self.subTest(path=cli_path):
                cli_files, cli_status, _detail = pest_plan({'cli-tests': True}, [cli_path])['pest apps/cli']
                self.assertEqual(cli_status, 'run')
                self.assertIn('apps/cli/tests/Feature/Tasks/TaskCommandsTest.php', cli_files)
                self.assertIn('apps/cli/tests/Feature/Extensions/TasksExtensionTest.php', cli_files)
                self.assertIn('apps/cli/tests/Feature/CommandSurfaceTest.php', cli_files)
                for expected in extra:
                    self.assertIn(expected, cli_files)

    def test_mcp_manifest_test_runs_build_api_when_docs_impact_did_not_run(self):
        calls = []
        mcp_test = 'apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php'
        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 1,
                                                    'timed': lambda name, commands, *_args, **_kwargs: calls.extend(commands) or Part(name, 'passed', 1.5)}):
            part = check['pest']('pest apps/gateway', 'apps/gateway', [mcp_test], 'detail', time.monotonic() + 30, api_built=False)
        self.assertEqual(part.status, 'passed')
        self.assertEqual(part.seconds, 3.0)
        self.assertEqual(calls[0], ['bin/build-api'])
        self.assertIn('vendor/bin/pest', calls[1])
        calls.clear()
        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 1,
                                                    'timed': lambda name, commands, *_args, **_kwargs: calls.extend(commands) or Part(name, 'passed', 1.5)}):
            part = check['pest']('pest apps/gateway', 'apps/gateway', [mcp_test], 'detail', time.monotonic() + 30, api_built=True)
        self.assertEqual(part.status, 'passed')
        self.assertEqual(part.seconds, 1.5)
        self.assertEqual(len(calls), 1)
        self.assertIn('vendor/bin/pest', calls[0])

    def test_parallel_pest_does_not_admit_workers_when_deadline_elapsed_after_build_api(self):
        mcp_test = 'apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php'
        files = [mcp_test, GATEWAY_PINS[0]]
        with patch.dict(check['pest'].__globals__, {
            'pest_workers': lambda: 2,
            'timed': lambda name, *_args, **_kwargs: Part(name, 'passed', 5.0),
            'run': self.fail,
        }):
            part = check['pest']('pest apps/gateway', 'apps/gateway', files, 'detail', time.monotonic() - 1, api_built=False)
        self.assertEqual(part.status, 'FAILED')
        self.assertEqual(part.seconds, 5.0)
        self.assertIn('budget: not started, no time left', part.detail)

    def test_renaming_a_tasks_file_out_of_tasks_still_selects_tasks_tests(self):
        with tempfile.TemporaryDirectory() as scratch:
            repo = Path(scratch)
            git = lambda *args: subprocess.run(['git', *args], cwd=repo, check=True, capture_output=True,
                                               env={**os.environ, **IDENTITY})
            git('init', '-q')
            (repo / 'apps/gateway/app/Domain/Tasks').mkdir(parents=True)
            (repo / 'apps/gateway/app/Support').mkdir(parents=True)
            (repo / 'apps/gateway/app/Domain/Tasks/TaskTurn.php').write_text('<?php\n// ' + 'x' * 200 + '\n')
            git('add', '.')
            git('commit', '-qm', 'start')
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=repo, text=True).strip()
            git('mv', 'apps/gateway/app/Domain/Tasks/TaskTurn.php', 'apps/gateway/app/Support/Turn.php')
            for committed in (False, True):
                if committed:
                    git('commit', '-qm', 'rename')
                with patch.dict(check['policy_paths'].__globals__, {'ROOT': repo}):
                    all_paths = check['policy_paths'](base, committed, ['apps/gateway/app/Support/Turn.php'])
                self.assertIn('apps/gateway/app/Domain/Tasks/TaskTurn.php', all_paths)
                files, status, _detail = pest_plan({'gateway-tests': True}, all_paths)['pest apps/gateway']
                self.assertEqual(status, 'run')
                self.assertIn('apps/gateway/tests/Feature/Tasks/TaskTurnContractTest.php', files)

    def test_parallel_pest_prioritizes_failing_worker_output_over_passing_noise(self):
        files = [GATEWAY_PINS[0], GATEWAY_PINS[1]]
        noise = '\n'.join(f'passing line {index}' for index in range(200))

        def fake_run(argv, *_args, **_kwargs):
            if str(Path(GATEWAY_PINS[0]).relative_to('apps/gateway')) in argv:
                return 1, 'ASSERTION_FAILED: expected true to be false\n'
            return 0, noise

        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 2, 'run': fake_run}):
            part = check['pest']('pest apps/gateway', 'apps/gateway', files, 'detail', time.monotonic() + 30)
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('ASSERTION_FAILED: expected true to be false', part.output)
        self.assertNotIn('passing line 199', part.output)

    def test_parallel_pest_cancellation_stops_active_workers_and_prevents_queued_work(self):
        files = [GATEWAY_PINS[0], GATEWAY_PINS[1], GATEWAY_PINS[2]]
        with tempfile.TemporaryDirectory() as scratch:
            started_flag = Path(scratch) / 'started'
            script = ['python3', '-c', f'import pathlib, time; pathlib.Path({str(started_flag)!r}).write_text("1"); time.sleep(30)']
            previous = signal.getsignal(signal.SIGTERM)
            self.addCleanup(signal.signal, signal.SIGTERM, previous)
            check['exit_on_sigterm']()

            def trigger():
                deadline = time.monotonic() + 5
                while not started_flag.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                os.kill(os.getpid(), signal.SIGTERM)

            import threading
            t0 = time.monotonic()
            killer = threading.Thread(target=trigger, daemon=True)
            killer.start()
            with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 2,
                                                        'pest_argv': lambda *_args, **_kwargs: script}):
                with self.assertRaises(SystemExit):
                    check['pest']('pest apps/gateway', 'apps/gateway', files, 'detail', time.monotonic() + 60)
            self.assertLess(time.monotonic() - t0, 10)

    def test_exact_selected_tests_run_under_one_and_multiple_workers(self):
        files = [GATEWAY_PINS[0], GATEWAY_PINS[1], GATEWAY_PINS[2]]
        # 1 worker: single sequential invocation with all exact files and no --parallel.
        calls = []
        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 1,
                                                    'timed': lambda name, commands, *_args, **_kwargs: calls.extend(commands) or Part(name, 'passed')}):
            part = check['pest']('pest apps/gateway', 'apps/gateway', files, 'detail', time.monotonic() + 30)
        self.assertEqual(part.status, 'passed')
        self.assertEqual(len(calls), 1)
        self.assertNotIn('--parallel', calls[0])
        self.assertEqual(calls[0][-3:], [str(Path(file).relative_to('apps/gateway')) for file in files])
        # >1 workers: partitions exact files across concurrent non-ParaTest invocations (no single-path limit).
        ran = []
        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 2,
                                                    'run': lambda argv, *_args, **_kwargs: ran.append(argv) or (0, '')}):
            part = check['pest']('pest apps/gateway', 'apps/gateway', files, 'detail', time.monotonic() + 30)
        self.assertEqual(part.status, 'passed')
        self.assertEqual(len(ran), 2)
        for argv in ran:
            self.assertNotIn('--parallel', argv)
        seen = sorted(arg for argv in ran for arg in argv if arg.startswith('tests/'))
        self.assertEqual(seen, sorted(str(Path(file).relative_to('apps/gateway')) for file in files))
        # Whole suite with >1 workers uses --parallel --processes=N.
        whole = []
        with patch.dict(check['pest'].__globals__, {'pest_workers': lambda: 3,
                                                    'timed': lambda name, commands, *_args, **_kwargs: whole.extend(commands) or Part(name, 'passed')}):
            check['pest']('pest packages/php-sdk', 'packages/php-sdk', None, 'the whole suite', time.monotonic() + 30)
        self.assertIn('--parallel', whole[0])
        self.assertIn('--processes=3', whole[0])

    def test_every_pin_test_file_exists_in_a_project_of_a_pest_job(self):
        for project, files in check['PIN_TESTS'].items():
            self.assertIn(project, check['PEST_JOBS'].values())
            for file in files:
                self.assertTrue((ROOT / project / file).is_file(), f'{project}/{file}')

    def test_a_selected_suite_without_a_test_to_run_is_skipped_not_unselected(self):
        plan = pest_plan({'docs': True}, [])
        self.assertNotIn('pest apps/docs', plan)
        self.assertEqual(plan['pest apps/docs suite'], ([], 'skipped', 'CI runs the full suite'))

    def test_a_job_ci_does_not_select_is_not_selected_and_adds_no_pin_test(self):
        plan = pest_plan({}, [GATEWAY_TEST, 'apps/gateway/app/Domain/Tasks/TaskTurn.php'])
        self.assertEqual(plan['pest apps/gateway'], ([], 'not selected', 'CI does not select the gateway-tests job'))
        self.assertEqual(plan['pest apps/cli'], ([], 'not selected', 'CI does not select the cli-tests job'))
        self.assertNotIn('pest apps/gateway suite', plan)

    def test_the_sdk_job_runs_the_whole_sdk_suite(self):
        self.assertEqual(pest_plan({'sdk-tests': True}, [])['pest packages/php-sdk'], (None, 'run', 'the whole suite'))

    def test_a_changed_sdk_fixture_runs_the_cli_tests_that_bin_cli_contract_names(self):
        plan = pest_plan({'cli-tests': True}, ['packages/php-sdk/fixtures/nodes/node-list/default.json'],
                         fixtures=['nodes/node-list/default'])
        files, status, _detail = plan['pest apps/cli']
        self.assertEqual(status, 'run')
        self.assertEqual(files, sorted([*(str(path.relative_to(ROOT)) for path in check['contract'].replay_tests('nodes/node-list/default')),
                                        'apps/cli/tests/Feature/CommandSurfaceTest.php']))
        self.assertIn('apps/cli/tests/Feature/Nodes/NodeContractTest.php', files)

    def test_the_pest_line_names_its_changed_and_pin_test_files(self):
        detail = '0 changed or mapped, 1 pin test files: CommandSurfaceTest'
        with patch.dict(check['pest'].__globals__, {'timed': lambda name, *_args, **_kwargs: Part(name, 'passed', 3.0)}):
            part = check['pest']('pest apps/cli', 'apps/cli', ['apps/cli/tests/Feature/CommandSurfaceTest.php'], detail,
                                 time.monotonic() + 30)
        self.assertEqual((part.status, part.detail), ('passed', detail))


class PhpstanSelectionTest(unittest.TestCase):
    def test_only_changed_files_inside_the_analysed_paths_are_analysed(self):
        paths = ['apps/gateway/app/Domain/Tasks/TaskTurn.php', GATEWAY_TEST, 'tools/phpstan/NoInlineVarOverrideRule.php',
                 'packages/php-sdk/src/Requests/Tasks/CancelTaskRequest.php']
        self.assertEqual(check['phpstan_files'](paths, 'apps/gateway'),
                         ['apps/gateway/app/Domain/Tasks/TaskTurn.php', 'tools/phpstan/NoInlineVarOverrideRule.php'])

    def test_the_docs_app_has_no_static_job(self):
        self.assertNotIn('apps/docs', check['STATIC_JOBS'].values())


class BudgetTest(unittest.TestCase):
    def test_the_budget_stops_a_fixed_part_and_fails_it(self):
        started = time.monotonic()
        part = check['timed']('docs-lint', [['sleep', '30']], started + 1)
        self.assertLess(time.monotonic() - started, 10)
        self.assertEqual(part.status, 'FAILED')
        self.assertEqual(part.detail, 'budget: stopped after 1s')

    def test_a_part_without_time_left_does_not_start_and_fails(self):
        part = check['timed']('check-flows', [['false']], time.monotonic() - 1)
        self.assertEqual((part.status, part.detail), ('FAILED', 'budget: not started, no time left'))

    def test_a_budget_cut_core_part_exits_one_while_fixtures_deferral_exits_zero(self):
        jobs = {**JOBS, 'docs': False, 'api-reference': False, 'swamp': False, 'cli-tests': True}
        plan = {'shards': [], 'self_hosted_shards': [], 'unmapped': []}
        stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', []),
                 'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths,
                 'ci_plan': lambda _base, _head: (jobs, plan, ''), 'capacity_errors': lambda _plan, _table: []}
        with patch.object(check['contract'], 'changed_fixtures', return_value=[]), \
                patch.dict(check['main'].__globals__, stubs), redirect_stdout(io.StringIO()):
            self.assertEqual(check['main'](['--only', 'pest', '--budget', '0']), 1)
        with patch.dict(check['main'].__globals__, {**stubs, 'fixtures': lambda *_args: Part('fixtures', 'skipped', 0, 'deferred to CI: 1 units, 60s declared: a.ts')}), \
                redirect_stdout(io.StringIO()):
            self.assertEqual(check['main'](['--only', 'fixtures', '--budget', '0']), 0)

    def test_a_failure_within_the_budget_fails(self):
        part = check['timed']('pint apps/cli', [['true'], ['false']], time.monotonic() + 30)
        self.assertEqual((part.status, part.detail), ('FAILED', 'exit 1: false'))

    def test_a_unit_whose_host_program_is_missing_is_named_and_does_not_run(self):
        budget, table, _defaults = check['units'].configuration()
        runtime, load = 'swamp/tests/ansible_instance_host_runtime_test.ts', 'swamp/tests/gateway_swamp_load_test.ts'
        # The repository declares the programs in the fixture metadata, not this command.
        self.assertEqual(table[runtime]['host_programs'], ['zip', 'unzip'])
        plan = {'shards': [{'units': [f'{runtime}#0/2', load]}], 'self_hosted_shards': [], 'budget': budget,
                'units': {f'{runtime}#0/2': {'declared_seconds': 60}, load: {'declared_seconds': 60}}}
        present = {'unzip': '/usr/bin/unzip', 'jq': '/usr/bin/jq'}
        with patch.object(check['shutil'], 'which', side_effect=present.get), \
                patch.dict(check['fixtures'].__globals__, {'run': self.fail}):
            part = check['fixtures'](plan, time.monotonic() + 5, table, [])
        self.assertEqual(part.status, 'skipped')
        self.assertEqual(part.detail, f'1 not runnable here: zip missing in this copy ({runtime}#0/2); '
                                      f'deferred to CI: 1 units, 60s declared: {load}')

    def test_the_schedules_fixture_is_named_not_runnable_in_a_copy_without_jq(self):
        budget, table, _defaults = check['units'].configuration()
        schedules = 'swamp/tests/swamp_node_schedules_test.ts'
        # Its release load script exits 127 in 4 of its 8 cases without jq.
        self.assertEqual(table[schedules]['host_programs'], ['jq', 'timeout'])
        plan = {'shards': [{'units': [schedules]}], 'self_hosted_shards': [], 'budget': budget,
                'units': {schedules: {'declared_seconds': 7}}}
        with patch.object(check['shutil'], 'which', side_effect={'timeout': '/usr/bin/timeout'}.get), \
                patch.dict(check['fixtures'].__globals__, {'run': self.fail}):
            part = check['fixtures'](plan, time.monotonic() + 5, table, [])
        self.assertEqual(part.status, 'skipped')
        self.assertEqual(part.detail, f'1 not runnable here: jq missing in this copy ({schedules})')


class DirectFixtureTest(unittest.TestCase):
    """The check finds the directly touched fixtures with the input mapping of bin/ci-units, the planner's own."""

    def test_a_fixture_file_its_input_and_its_metadata_touch_it_directly(self):
        _budget, table, _defaults = check['units'].configuration()
        fleet = 'swamp/tests/ansible_instance_fleet_test.ts'
        units = check['units']
        self.assertIn(fleet, units.direct_files([fleet], table))
        self.assertIn(fleet, units.direct_files([f'.github/ci/fixtures/{fleet}.toml'], table))
        exact = next((file, pattern) for file, fixture in table.items() for pattern in fixture['inputs'] if not any(c in pattern for c in '*?{['))
        self.assertIn(exact[0], units.direct_files([exact[1]], table))
        # The machinery selects the canary set, not a fixture directly.
        self.assertEqual(units.direct_files(['bin/ci-units', 'docs/reference/tasks.md'], table), set())


class FixtureRunTest(unittest.TestCase):
    UNITS = ['swamp/tests/a_test.ts', 'swamp/tests/b_test.ts', 'swamp/tests/c_test.ts']
    # b_test.ts declares a script input, so a change to it touches b directly.
    TABLE = {'swamp/tests/a_test.ts': {'inputs': []}, 'swamp/tests/b_test.ts': {'inputs': ['swamp/scripts/b.sh']},
             'swamp/tests/c_test.ts': {'inputs': []}}

    def plan(self, seconds=80, costs=None):
        budget, _table, _defaults = check['units'].configuration()
        costs = costs or dict.fromkeys(self.UNITS, seconds)
        return {'shards': [{'units': self.UNITS}], 'self_hosted_shards': [], 'budget': budget,
                'units': {unit: {'declared_seconds': costs[unit]} for unit in self.UNITS}}

    def fixtures(self, plan, left, code, status, output='', workers=1, paths=(), cut=()):
        calls = []

        def run(argv, cwd=None, env=None, timeout=None):
            calls.append(argv)
            units = json.loads(argv[argv.index('--units') + 1])
            statuses = status if isinstance(status, dict) else dict.fromkeys(units, status)
            Path(argv[argv.index('--times') + 1]).write_text(json.dumps([
                {'unit': unit, 'status': statuses.get(unit, 'passed'), **({'cut': True} if unit in cut else {})} for unit in units]))
            return code, output

        with patch.dict(check['fixtures'].__globals__, {'run': run, 'fixture_workers': lambda: workers}):
            return check['fixtures'](plan, time.monotonic() + left, self.TABLE, list(paths)), calls

    def ran(self, calls):
        return json.loads(calls[0][calls[0].index('--units') + 1])

    def test_the_units_the_change_touches_directly_run_first(self):
        costs = {'swamp/tests/a_test.ts': 5, 'swamp/tests/b_test.ts': 60, 'swamp/tests/c_test.ts': 70}
        _part, calls = self.fixtures(self.plan(costs=costs), 500, 0, 'passed', paths=['swamp/tests/c_test.ts', 'swamp/scripts/b.sh'])
        self.assertEqual(self.ran(calls), ['swamp/tests/b_test.ts', 'swamp/tests/c_test.ts', 'swamp/tests/a_test.ts'])
        # Without a direct change, the cheapest units run first.
        _part, calls = self.fixtures(self.plan(costs=costs), 500, 0, 'passed')
        self.assertEqual(self.ran(calls), self.UNITS)

    def test_the_other_units_that_fit_run_and_the_rest_is_deferred_to_ci_without_failing(self):
        costs = {'swamp/tests/a_test.ts': 70, 'swamp/tests/b_test.ts': 60, 'swamp/tests/c_test.ts': 5}
        part, calls = self.fixtures(self.plan(costs=costs), 95, 0, 'passed', paths=['swamp/tests/a_test.ts'])
        self.assertEqual(self.ran(calls), ['swamp/tests/a_test.ts', 'swamp/tests/c_test.ts'])
        self.assertEqual((part.status, part.detail), ('passed', '2 of 3 planned units passed; '
                                                      'deferred to CI: 1 units, 60s declared: swamp/tests/b_test.ts'))
        self.assertEqual(check['report']([part], 'a' * 40, 1)[-1],
                         'Task check PASSED with incomplete coverage (budget exhausted; CI must finish) against aaaaaaaaaaaa in 1.0s')

    def test_all_ignored_units_are_named_in_the_fixtures_part(self):
        part, calls = self.fixtures(self.plan(10), 200, 0, 'skipped')
        self.assertIn('--allow-all-ignored', calls[0])
        self.assertEqual(part.status, 'skipped')
        self.assertEqual(part.detail, '0 of 3 planned units passed; all cases ignored: ' + ', '.join(self.UNITS))
        a, b, c = self.UNITS
        part, _ = self.fixtures(self.plan(10), 200, 1, {a: 'skipped', b: 'FAILED', c: 'passed'})
        self.assertEqual(part.status, 'FAILED')
        self.assertEqual(part.detail, f'1 of 3 planned units passed; failed: {b}; all cases ignored: {a}')

    def test_a_unit_that_ran_and_failed_fails_the_check(self):
        part, _calls = self.fixtures(self.plan(), 110, 1, {'swamp/tests/a_test.ts': 'FAILED'}, 'a failed')
        self.assertEqual((part.status, part.output), ('FAILED', 'a failed'))
        self.assertIn('0 of 3 planned units passed; failed: swamp/tests/a_test.ts; deferred to CI: 2 units, 160s declared', part.detail)

    def test_a_unit_the_runner_cut_without_a_failed_assertion_is_a_warning_and_one_cut_after_a_failure_fails(self):
        a, b, c = self.UNITS
        # The runner marks a clean cut: an over-budget unit, and one that the shard deadline kept from starting.
        part, _calls = self.fixtures(self.plan(10), 200, 0, {a: 'OVER BUDGET', b: 'NOT RUN'}, cut=[a, b])
        self.assertEqual(part.status, 'passed')
        self.assertEqual(part.detail, f'1 of 3 planned units passed; over budget, not run to the end (warning): {a}, {b}')
        # Without the mark an assertion failed before the cut: the unit fails the check, as a failed unit does.
        part, _calls = self.fixtures(self.plan(10), 200, 1, {a: 'OVER BUDGET', b: 'OVER BUDGET'}, 'a failed', cut=[b])
        self.assertEqual((part.status, part.output), ('FAILED', 'a failed'))
        self.assertIn(f'failed: {a}; over budget, not run to the end (warning): {b}', part.detail)
        # Only cut units: nothing passed, nothing failed, and the result line says that coverage is incomplete.
        part, _calls = self.fixtures(self.plan(10), 200, 0, 'OVER BUDGET', cut=self.UNITS)
        self.assertEqual(part.status, 'skipped')
        self.assertEqual(check['report']([part], 'a' * 40, 1)[-1],
                         'Task check PASSED with incomplete coverage (budget exhausted; CI must finish) against aaaaaaaaaaaa in 1.0s')
        # The check's own time ran out while another unit ran: the earlier clean cut keeps its mark and stays a warning.
        part, _calls = self.fixtures(self.plan(10), 200, None, {a: 'OVER BUDGET', b: 'CANCELLED', c: 'NOT RUN'}, cut=[a])
        self.assertEqual(part.status, 'skipped')
        self.assertIn(f'over budget, not run to the end (warning): {a}', part.detail)
        self.assertIn(f'deferred to CI: 2 units, 20s declared: {b}, {c}', part.detail)

    def test_a_failed_tool_setup_fails_and_is_no_deferral(self):
        part, _calls = self.fixtures(self.plan(10), 200, 1, 'NOT RUN', 'Fixture tool setup FAILED; every selected case is NOT RUN')
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('not run: ' + ', '.join(self.UNITS), part.detail)
        self.assertNotIn('deferred', part.detail)
        self.assertIn('Fixture tool setup FAILED', part.output)

    def test_units_the_checks_own_timeout_stops_are_deferred_to_ci(self):
        part, _calls = self.fixtures(self.plan(10), 200, None, 'NOT RUN')
        self.assertEqual(part.status, 'skipped')
        self.assertIn('deferred to CI: 3 units, 30s declared: ' + ', '.join(self.UNITS), part.detail)
        part, _calls = self.fixtures(self.plan(10), 200, 1, 'CANCELLED')
        self.assertEqual(part.status, 'skipped')

    def test_units_pack_into_and_run_with_the_check_process_count(self):
        # 100 s left for three 80 s units: one worker admits one, four workers admit three.
        part, calls = self.fixtures(self.plan(), 110, 0, 'passed', workers=1)
        self.assertEqual(self.ran(calls), ['swamp/tests/a_test.ts'])
        self.assertEqual(calls[0][calls[0].index('--workers') + 1], '1')
        self.assertIn('deferred to CI: 2 units, 160s declared: swamp/tests/b_test.ts, swamp/tests/c_test.ts', part.detail)
        _part, calls = self.fixtures(self.plan(), 110, 0, 'passed', workers=4)
        self.assertEqual(len(self.ran(calls)), 3)
        self.assertEqual(calls[0][calls[0].index('--workers') + 1], '4')

    def test_the_fixture_workers_follow_orbit_check_processes(self):
        with patch.dict(os.environ, {'ORBIT_CHECK_PROCESSES': '1'}):
            self.assertEqual(check['fixture_workers'](), 1)

    def test_a_capacity_row_of_the_ci_plan_is_named(self):
        _budget, table, _defaults = check['units'].configuration()
        plan = {'shards': [], 'self_hosted_shards': [], 'unmapped': [],
                'capacity': [{'file': 'swamp/tests/maintenance_resources_test.ts', 'seconds': 900, 'self_hosted': False, 'shards': 3, 'workers': 12},
                             {'unplaced': ['swamp/tests/maintenance_resources_test.ts']}]}
        self.assertEqual(check['capacity_errors'](plan, table),
                         ['CAPACITY: `swamp/tests/maintenance_resources_test.ts` needs 900 declared seconds, 3 shards / 12 workers, '
                          'above the pull request shard limit. Required checks will fail.',
                          'CAPACITY: 1 selected units do not fit the shard limit and are not run: '
                          '["swamp/tests/maintenance_resources_test.ts"]. Required checks will fail.'])
        self.assertEqual(check['capacity_errors']({**plan, 'capacity': []}, table), [])


class CapacityPreflightTest(unittest.TestCase):
    def test_fixture_planning_uses_the_prepared_python_when_available(self):
        gate = check['units'].gate
        calls = []

        def run(argv):
            calls.append(argv)
            if argv[1] == 'bin/ci-build-plan':
                return 0, '{"jobs": {}}'
            Path(argv[argv.index('--plan-json') + 1]).write_text('{}')
            return 0, ''

        with tempfile.TemporaryDirectory() as scratch, \
                patch.object(gate, 'default_tools', return_value=Path(scratch)), \
                patch.object(gate, 'venv_name', return_value='venv-test'), \
                patch.object(gate, 'tool_path', side_effect=AssertionError('planning must not install tools')), \
                patch.dict(check['ci_plan'].__globals__, {'run': run}):
            venv = Path(scratch) / 'venv-test'
            venv.mkdir()
            self.assertEqual(check['ci_plan']('base', 'head'), ({}, {}, ''))
            self.assertEqual(calls[-1][:3], ['python3', 'bin/ci-units', 'plan'])
            (venv / '.complete').touch()
            self.assertEqual(check['ci_plan']('base', 'head'), ({}, {}, ''))
            self.assertEqual(calls[-1][:3], [str(venv / 'bin/python3'), 'bin/ci-units', 'plan'])

    def test_real_host_input_plan_refuses_overflow_before_any_optional_check(self):
        units = check['units']
        budget, table, defaults = units.configuration()
        # Reproduce the host_updates selection of #3908 through the real planner, with no free shard.
        budget = {**budget, 'runner_shards': 0, 'max_runner_shards': 0}
        # Keep the real host_updates registry entry; unrelated mandatory reservations are tested by the pool suite.
        table = {name: fixture for name, fixture in table.items() if name.endswith('/ansible_instance_host_updates_test.ts')}
        plan = units.plan(['swamp/ansible/tasks/instance-host.yml'], budget, table, defaults)
        unplaced = units.unplaced_units(plan)
        self.assertTrue(any('ansible_instance_host_updates_test.ts' in unit for unit in unplaced))
        jobs = {**JOBS, 'docs': False, 'api-reference': False, 'swamp': False}
        for only in ('ci-plan', 'pest', 'fixtures'):
            with self.subTest(only=only):
                output = io.StringIO()
                stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', ['swamp/ansible/tasks/instance-host.yml']),
                         'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths,
                         'ci_plan': lambda _base, _head: (jobs, plan, ''),
                         'pest_plan': lambda *_args: self.fail('Pest started before capacity refusal'),
                         'fixtures': lambda *_args: self.fail('Fixtures started before capacity refusal')}
                with patch.dict(check['main'].__globals__, stubs), redirect_stdout(output):
                    code = check['main'](['--only', only, '--budget', '0'])
                self.assertEqual(code, 1)
                self.assertIn('fixture-capacity: FAILED', output.getvalue())
                self.assertIn('ansible_instance_host_updates_test.ts', output.getvalue())

    def test_named_gap_is_not_an_unplaceable_required_selection(self):
        plan = {'shards': [], 'self_hosted_shards': [], 'unmapped': [],
                'not_run': [{'file': 'swamp/gap.py', 'units': ['swamp/gap.py'], 'reason': 'capacity gap per ADR 0262'}]}
        jobs = {**JOBS, 'docs': False, 'api-reference': False, 'swamp': False}
        stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', []),
                 'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths, 'ci_plan': lambda _base, _head: (jobs, plan, '')}
        with patch.dict(check['main'].__globals__, stubs), redirect_stdout(io.StringIO()):
            self.assertEqual(check['main'](['--only', 'ci-plan']), 0)


class FixturePopulationTest(unittest.TestCase):
    def test_a_planned_fixture_is_checked_even_when_its_own_file_did_not_change(self):
        fixtures = {'swamp/tests/maintenance_resources_test.ts': {'cases': ['a', 'b']}, 'swamp/tests/frankenphp_proxy_test.ts': {'cases': ['a']},
                    'swamp/tests/unplanned_test.ts': {'cases': ['a']}, 'swamp/tests/instance_clone_test.py': {'cases': ['test_a']}}
        plan = {'shards': [{'units': ['swamp/tests/maintenance_resources_test.ts#0/2', 'swamp/tests/instance_clone_test.py']}],
                'self_hosted_shards': [{'units': ['swamp/tests/frankenphp_proxy_test.ts']}]}
        units = check['units']
        with patch.object(units, 'configuration', return_value=({}, fixtures, [])), \
                patch.object(units, 'collect', return_value={'cases': ['a', 'b', 'c']}) as collect:
            part = check['fixture_population'](plan, time.monotonic() + 60)
        # CI compares a Deno fixture's registered cases in its PR units, hosted and self-hosted; the table load checks a Python fixture.
        self.assertEqual([call.args[0] for call in collect.call_args_list],
                         ['swamp/tests/maintenance_resources_test.ts', 'swamp/tests/frankenphp_proxy_test.ts'])
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('not stored: ["c"]', part.output)


class CollectionTimeoutTest(unittest.TestCase):
    def population(self, error):
        fixtures = {'swamp/tests/maintenance_resources_test.ts': {'cases': ['a']}}
        plan = {'shards': [{'units': ['swamp/tests/maintenance_resources_test.ts']}], 'self_hosted_shards': []}
        units = check['units']
        with patch.object(units, 'configuration', return_value=({}, fixtures, [])), patch.object(units, 'collect', side_effect=error):
            return check['fixture_population'](plan, time.monotonic() + 60)

    def test_a_collection_timeout_fails_fixture_population(self):
        part = self.population(subprocess.TimeoutExpired(['deno'], 15))
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('budget skipped: swamp/tests/maintenance_resources_test.ts (collection over 15s)', part.detail)

    def test_partial_collection_fails_fixture_population(self):
        fixtures = {'swamp/tests/maintenance_resources_test.ts': {'cases': ['a']},
                    'swamp/tests/frankenphp_proxy_test.ts': {'cases': ['b']}}
        plan = {'shards': [{'units': ['swamp/tests/maintenance_resources_test.ts', 'swamp/tests/frankenphp_proxy_test.ts']}],
                'self_hosted_shards': []}
        units = check['units']
        with patch.object(units, 'configuration', return_value=({}, fixtures, [])), \
                patch.object(units, 'collect', side_effect=[{'cases': ['a']}, subprocess.TimeoutExpired(['deno'], 15)]):
            part = check['fixture_population'](plan, time.monotonic() + 60)
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('1 of 2 planned fixtures collected; budget skipped: swamp/tests/frankenphp_proxy_test.ts (collection over 15s)', part.detail)

    def test_a_collection_error_fails(self):
        part = self.population(subprocess.CalledProcessError(1, ['deno']))
        self.assertEqual(part.status, 'FAILED')
        self.assertIn('collection failed', part.output)


class StartCommitTest(unittest.TestCase):
    def setUp(self):
        self.repo = Path(tempfile.mkdtemp(prefix='task-check-base-'))
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        self.git('init', '--quiet', '--initial-branch=main')

    def git(self, *args):
        return subprocess.run(['git', '-C', str(self.repo), *args], check=True, capture_output=True, text=True,
                              env={**os.environ, **IDENTITY}).stdout.strip()

    def commit(self, name):
        (self.repo / name).write_text(name)
        self.git('add', name)
        self.git('commit', '--quiet', '-m', name)
        return self.git('rev-parse', 'HEAD')

    def test_sigterm_removes_the_candidate_worktree(self):
        head = self.commit('first')
        previous = signal.getsignal(signal.SIGTERM)
        self.addCleanup(signal.signal, signal.SIGTERM, previous)
        check['exit_on_sigterm']()
        with patch.dict(check['candidate_checkout'].__wrapped__.__globals__, {'ROOT': self.repo}):
            with self.assertRaises(SystemExit):
                with check['candidate_checkout'](head, False) as worktree:
                    self.assertTrue((worktree / 'first').is_file())
                    os.kill(os.getpid(), signal.SIGTERM)
                    time.sleep(5)
        self.assertFalse(worktree.parent.exists())
        self.assertEqual(self.git('worktree', 'list', '--porcelain').count('worktree '), 1)
        self.assertFalse((self.repo / '.git/worktrees').exists() and any((self.repo / '.git/worktrees').iterdir()))

    def test_a_branch_at_its_start_starts_at_the_seed(self):
        seed = self.commit('seed')
        self.git('update-ref', 'refs/remotes/origin/main', seed)
        self.git('checkout', '--quiet', '-b', 'task')
        self.commit('work')
        (self.repo / 'untracked').write_text('')
        self.assertEqual(check['changes'](self.repo, None), (False, seed, 'origin/main', ['untracked', 'work']))

    def newer_main(self):
        """A copy whose task branch did work on the seed, then a newer main fetched into origin/main from a bundle."""
        seed = self.commit('seed')
        self.git('update-ref', 'refs/remotes/origin/main', seed)
        self.git('checkout', '--quiet', '-b', 'task')
        self.commit('work')
        self.git('checkout', '--quiet', '--detach', 'main')
        newer = self.commit('newer')
        self.git('update-ref', 'refs/remotes/origin/main', newer)
        self.git('checkout', '--quiet', 'task')
        return seed, newer

    def test_a_branch_that_merged_a_newer_main_starts_at_that_main(self):
        _seed, newer = self.newer_main()
        self.git('merge', '--quiet', '--no-edit', 'origin/main')
        self.assertEqual(check['changes'](self.repo, None), (True, newer, 'origin/main', ['work']))

    def test_a_branch_rebased_on_a_newer_main_starts_at_that_main(self):
        _seed, newer = self.newer_main()
        self.git('rebase', '--quiet', 'origin/main')
        self.assertEqual(check['changes'](self.repo, None), (True, newer, 'origin/main', ['work']))

    def test_head_on_a_main_ahead_of_origin_main_counts_its_own_commits(self):
        seed = self.commit('seed')
        self.git('update-ref', 'refs/remotes/origin/main', seed)
        self.commit('unpushed')
        self.assertEqual(check['changes'](self.repo, None), (True, seed, 'origin/main', ['unpushed']))

    def test_without_origin_main_the_start_commit_is_the_merge_base_with_main(self):
        seed = self.commit('seed')
        self.git('checkout', '--quiet', '-b', 'task')
        self.commit('work')
        self.assertEqual(check['changes'](self.repo, None), (True, seed, 'main', ['work']))

    def test_an_explicit_start_commit_is_used_as_given(self):
        first = self.commit('first')
        self.commit('seed')
        self.git('checkout', '--quiet', '-b', 'task')
        self.commit('work')
        self.assertEqual(check['changes'](self.repo, first), (True, first, first, ['seed', 'work']))


class ReceiptTest(unittest.TestCase):
    setUp, git, commit = StartCommitTest.setUp, StartCommitTest.git, StartCommitTest.commit

    def receipt(self):
        path = Path(self.git('rev-parse', '--path-format=absolute', '--git-path', 'orbit-handoff/delivery.json'))
        self.assertIn('.git', path.parts)
        return json.loads(path.read_text())

    def test_the_receipt_names_the_checked_commit_and_each_part(self):
        head = self.commit('first')
        tree = self.git('rev-parse', 'HEAD^{tree}')
        check['write_receipt'](self.repo, head, tree, [Part('ci-plan', 'passed', 0.52), Part('pest', 'FAILED', 12.04, 'exit 1')])
        self.assertEqual(self.receipt(), {'commit': head, 'tree': tree, 'parts': [{'name': 'ci-plan', 'result': 'passed', 'seconds': 0.5},
                                                                    {'name': 'pest', 'result': 'FAILED', 'seconds': 12.0}]})
        self.assertEqual(self.git('status', '--porcelain'), '')

    def test_a_run_that_stops_early_still_writes_its_receipt(self):
        self.git('checkout', '--quiet', '--orphan', 'task')
        head = self.commit('first')
        with patch.dict(check['main'].__globals__, {'ROOT': self.repo}), redirect_stdout(io.StringIO()):
            self.assertEqual(check['main']([]), 1)
        self.assertEqual(self.receipt(), {'commit': head, 'tree': self.git('rev-parse', 'HEAD^{tree}'),
                                          'parts': [{'name': 'start-commit', 'result': 'FAILED', 'seconds': 0.0}]})

    def test_the_receipt_tree_holds_uncommitted_and_untracked_work(self):
        self.git('checkout', '--quiet', '--orphan', 'task')
        self.commit('first')
        (self.repo / 'first').write_text('changed')
        (self.repo / 'new').write_text('new')
        with patch.dict(check['main'].__globals__, {'ROOT': self.repo}), redirect_stdout(io.StringIO()):
            check['main']([])
        tree = self.receipt()['tree']
        self.assertEqual((self.git('show', tree + ':first'), self.git('show', tree + ':new')), ('changed', 'new'))
        # The index is untouched.
        self.assertEqual(self.git('status', '--porcelain'), 'M first\n?? new')

    def test_a_stubbed_run_writes_no_receipt_into_this_checkout(self):
        path = Path(subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', '--path-format=absolute', '--git-path',
                                             'orbit-handoff/delivery.json'], text=True).strip())
        before = path.read_bytes() if path.exists() else None
        check['main'].__globals__['write_receipt'](ROOT, 'HEAD', 'HEAD', [])
        self.assertEqual(path.read_bytes() if path.exists() else None, before)


class ReportTest(unittest.TestCase):
    def test_one_line_per_part_then_the_result(self):
        parts = [Part('ci-plan', 'passed', 0.52, 'jobs: docs'),
                 Part('phpstan apps/gateway', 'skipped', 120.0, 'budget: stopped after 120s'),
                 Part('pest apps/gateway suite', 'skipped', 0, 'CI runs the full suite'),
                 Part('pest packages/php-sdk', 'FAILED', 1.04, 'exit 1: pest; the whole suite', 'output'),
                 Part('pest apps/cli', 'not selected', 0, 'CI does not select the cli-tests job')]
        lines = check['report'](parts, '0123456789abcdef', 130.04)
        self.assertEqual(lines[:7], ['', 'Task check summary',
                                     '  passed       ci-plan (0.5s; jobs: docs)',
                                     '  skipped      phpstan apps/gateway (120.0s; budget: stopped after 120s)',
                                     '  skipped      pest apps/gateway suite (0.0s; CI runs the full suite)',
                                     '  FAILED       pest packages/php-sdk (1.0s; exit 1: pest; the whole suite)',
                                     '  not selected pest apps/cli (0.0s; CI does not select the cli-tests job)'])
        self.assertEqual(lines[7:9], ['Last lines of pest packages/php-sdk:', 'output'])
        self.assertTrue(lines[9].startswith('Not in this check: '))
        self.assertEqual(lines[-1], 'Task check FAILED against 0123456789ab in 130.0s')
        self.assertEqual(check['report'](parts[:3], '0123456789abcdef', 1)[-1],
                         'Task check PASSED with incomplete coverage (budget exhausted; CI must finish) against 0123456789ab in 1.0s')

    def test_budget_deferrals_and_stops_cannot_read_as_full_coverage(self):
        for detail in ('budget: stopped after 40s', 'budget: not started, no time left',
                       '1 of 2 planned fixtures collected; budget skipped: b.ts',
                       '1 of 2 planned units passed; deferred to CI: 1 units, 90s declared: b.ts'):
            with self.subTest(detail=detail):
                lines = check['report']([Part('fixtures', 'passed', 1, detail)], 'a' * 40, 1)
                self.assertIn('PASSED with incomplete coverage (budget exhausted; CI must finish)', lines[-1])
        lines = check['report']([Part('pest apps/gateway suite', 'skipped', 0, 'CI runs the full suite')], 'a' * 40, 1)
        self.assertIn('Task check PASSED against', lines[-1])


    def test_the_summary_stays_within_its_bound_and_names_every_part(self):
        # Check 21615: a fixtures line of every budget-skipped unit was longer than the stored 16 KiB tail.
        skipped = 'budget skipped: ' + ', '.join(f'swamp/tests/unit_{index}_test.ts#0/2' for index in range(800))
        failures = '\n'.join(f'FAILED case {index} ' + 'x' * 500 for index in range(400))
        parts = [Part('ci-plan', 'passed', 1.0)]
        parts += [Part(f'pest project-{index}', 'FAILED', 40.0, 'exit 1', failures) for index in range(6)]
        parts.append(Part('fixtures', 'skipped', 200.0, skipped))
        lines = check['report'](parts, '0123456789abcdef', 206.6)
        self.assertLessEqual(len('\n'.join(lines).encode()) + 1, check['SUMMARY_BYTES'])
        self.assertTrue(all(len(line.encode()) <= check['LINE_BYTES'] for line in lines))
        summary = lines[2:2 + len(parts)]
        self.assertEqual([line[15:].split(' (')[0] for line in summary], [part.name for part in parts])
        self.assertTrue(summary[-1].startswith('  skipped      fixtures (200.0s; budget skipped: '))
        self.assertTrue(summary[-1].endswith(f'… ({len(f"  skipped      fixtures (200.0s; {skipped})".encode())} bytes)'))
        for index in range(6):
            block = lines.index(f'Last lines of pest project-{index}:')
            # Each failed part shows its newest lines, up to its share of the bound.
            self.assertTrue(lines[block + 1].startswith('FAILED case '))
        self.assertTrue(lines[lines.index('Last lines of pest project-1:') - 1].startswith('FAILED case 399 '))
        self.assertEqual(lines[-2:], [check['NOT_IN_CHECK'], 'Task check FAILED against 0123456789ab in 206.6s'])

    def test_every_part_output_is_bounded_whatever_made_it(self):
        # Such as an error message or the stale-fixture and capacity rows, which no command printed.
        part = Part('fixture-population', 'FAILED', 0, 'the fixture table does not load',
                    'x' * 5000 + '\n' + '\n'.join(f'row {index}' for index in range(200)))
        rows = part.output.splitlines()
        self.assertEqual((rows[0], rows[-1], len(rows)), ('…', 'row 199', check['OUTPUT_LINES'] + 1))
        self.assertTrue(all(len(row.encode()) <= check['LINE_BYTES'] for row in rows))
        self.assertTrue(Part('ci-plan', 'FAILED', 0, '', 'y' * 5000).output.endswith('… (5000 bytes)'))
        self.assertEqual(Part('ci-plan', 'passed').output, '')

    def test_a_very_long_output_line_keeps_its_start_and_names_its_size(self):
        text = 'first\n' + 'é' * 10000 + '\nlast\n'
        rows = check['tail'](text).splitlines()
        self.assertEqual(rows[0], 'first')
        self.assertEqual(rows[2], 'last')
        self.assertTrue(rows[1].endswith('… (20000 bytes)'))
        self.assertLessEqual(len(rows[1].encode()), check['LINE_BYTES'])
        self.assertTrue(rows[1].startswith('é' * 100))


class CiPolicyTest(unittest.TestCase):
    """Expensive checks follow their inputs, without skipping unconditional budget and capacity checks."""

    def policy(self, commands, seconds=30):
        with patch.dict(check['ci_policy'].__globals__, {'CI_POLICY': commands}):
            return check['ci_policy'](time.monotonic() + seconds, '')

    def test_the_part_runs_the_commands_of_cis_policy_job(self):
        step = check['ci_job']('ci-policy')
        self.assertIn('    name: CI policy\n', step)
        commands = [shlex.split(line.strip()) for line in step.splitlines() if line.strip().startswith('python3 -m unittest discover')]
        self.assertEqual(check['CI_POLICY'], commands)
        self.assertEqual(len(commands), 2)

    def test_a_file_that_a_policy_test_reads_runs_policy_tests_and_names_it(self):
        ran = []
        jobs = {**JOBS, 'docs': False, 'api-reference': False, 'swamp': False}
        stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', ['.agents/swamp-upstream/skills/swamp/SKILL.md']),
                 'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths, 'ci_plan': lambda _base, _head: (jobs, {'shards': [], 'self_hosted_shards': [], 'unmapped': []}, ''),
                 'run': lambda argv, *_args, **_kwargs: ran.append(argv) or (0, '')}
        output = io.StringIO()
        with patch.dict(check['main'].__globals__, stubs), redirect_stdout(output):
            code = check['main'](['--only', 'ci-policy'])
        self.assertEqual(ran, check['ci_policy_commands'](['.agents/swamp-upstream/skills/swamp/SKILL.md']))
        self.assertEqual(code, 0)
        self.assertIn('  passed       ci-policy (', output.getvalue())
        self.assertIn('selected by .agents/swamp-upstream/skills/swamp/SKILL.md, which a policy test reads', output.getvalue())

    def test_ci_policy_scopes_only_explicit_tasks_allowlist_and_runs_full_suite_otherwise(self):
        discover = lambda name: ['python3', '-m', 'unittest', 'discover', '-s', 'tools', '-p', name]
        self.assertEqual(check['ci_policy_commands'](['bin/task-check']), check['CI_POLICY'])
        # Allowlisted Tasks files run their complete audited set of policy test files via unittest discover.
        self.assertEqual(check['ci_policy_commands'](['apps/gateway/app/Domain/Tasks/TaskTurn.php']),
                         [discover('test_ci_task_check.py')])
        self.assertEqual(check['ci_policy_commands'](['apps/gateway/app/Domain/Tasks/direct-operations.php']),
                         [discover('test_ci_build_plan.py'), discover('test_ci_table.py'), discover('test_ci_task_check.py')])
        # Any non-allowlisted policy-read path runs full CI_POLICY.
        for path in ('swamp/proof/selection.txt',
                     'swamp/proof/batches.yaml',
                     'apps/docs/phpunit.xml',
                     'packages/php-sdk/phpunit.xml.dist',
                     '.agents/swamp-upstream/skills/swamp/SKILL.md',
                     '.agents/swamp-upstream/skills/swamp-getting-started/references/tracks.md',
                     'apps/agent/scripts/source-commit'):
            with self.subTest(path=path):
                self.assertEqual(check['ci_policy_commands']([path]), check['CI_POLICY'])
                # Mixed diffs (allowlisted Tasks file + non-allowlisted policy-read file) also run full CI_POLICY.
                self.assertEqual(check['ci_policy_commands'](['apps/gateway/app/Domain/Tasks/TaskTurn.php', path]),
                                 check['CI_POLICY'])

    def test_a_docs_page_that_no_policy_test_reads_leaves_the_part_to_ci(self):
        ran = []
        jobs = {**JOBS, 'docs': True, 'api-reference': False, 'swamp': False}
        stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', ['docs/reference/tasks.md']),
                 'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths, 'ci_plan': lambda _base, _head: (jobs, {'shards': [], 'self_hosted_shards': [], 'unmapped': []}, ''),
                 'run': lambda argv, *_args, **_kwargs: ran.append(argv) or (0, '')}
        output = io.StringIO()
        with patch.dict(check['main'].__globals__, stubs), redirect_stdout(output):
            check['main'](['--only', 'ci-policy'])
        self.assertEqual(ran, [])
        self.assertIn('not selected ci-policy (0.0s; no changed path is read by a policy test', output.getvalue())

    def test_the_tooling_trees_and_each_file_a_policy_test_reads_select_it_and_no_other_does(self):
        trees = 'bin/, tools/, .github/ select it whole'
        for path in ('bin/ci-units', 'tools/base64.py', 'tools/notes/README.md', '.github/new-config.yml'):
            with self.subTest(path=path):
                self.assertEqual(check['ci_policy_input']([path]), f'selected by {path}; {trees}')
        # Opened in the recorded run, or checked for existence by a policy test.
        for path in ('swamp/ansible/tasks/instance-fleet.yml', '.agents/swamp-upstream/skills/swamp-getting-started/references/tracks.md',
                     'apps/agent/src/commands/ci_runner.rs', 'apps/cli/design/Flows/node-add.json',
                     'apps/docs/composer.json', 'docs/reference/compute-drivers.md',
                     'apps/gateway/tests/.pest/shards.json', 'apps/cli/tests/Feature/CommandSurfaceTest.php',
                     'apps/gateway/app/Domain/Tasks/TaskTurn.php', GATEWAY_TEST, '.node-version'):
            with self.subTest(path=path):
                self.assertEqual(check['ci_policy_input']([path]), f'selected by {path}, which a policy test reads')
        for path in ('docs/reference/tasks.md', 'apps/pi-server/src/main.ts', 'apps/web/src/main.ts',
                     'swamp/docs/automatic-deploy.md', 'swamp/ansible/tasks/apt-proxy.yml', 'swamp/manifest.yaml',
                     '.agents/skills/orbit-tasks/SKILL.md',
                     'apps/cli/design/Flows/NodeAddFlowCommand.php',
                     'apps/cli/tests/Expected/database-connections/database-create/postgres.json'):
            with self.subTest(path=path):
                self.assertIsNone(check['ci_policy_input']([path]))

    def test_every_listed_read_names_a_tracked_file_or_folder_outside_the_tooling_trees(self):
        tracked = subprocess.check_output(['git', 'ls-files'], cwd=ROOT, text=True).splitlines()
        for glob in check['CI_POLICY_READS']:
            with self.subTest(glob=glob):
                rules = check['units'].selection.input_rules([glob])
                self.assertTrue(any(check['units'].selection.matches(path, rules) for path in tracked), glob)
                self.assertFalse(glob.startswith(check['CI_POLICY_TREES']), glob)

    def test_a_renamed_file_selects_by_its_old_name(self):
        with tempfile.TemporaryDirectory() as scratch:
            repo = Path(scratch)
            run = lambda *args: subprocess.run(['git', *args], cwd=repo, check=True, capture_output=True,
                                                env={**os.environ, **IDENTITY})
            run('init', '-q')
            (repo / 'docs/reference').mkdir(parents=True)
            (repo / 'docs/reference/compute-drivers.md').write_text('# Compute drivers\n' * 20)
            run('add', '.')
            run('commit', '-qm', 'start')
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=repo, text=True).strip()
            run('mv', 'docs/reference/compute-drivers.md', 'docs/reference/compute-driver-guide.md')
            with patch.dict(check['policy_paths'].__globals__, {'ROOT': repo}):
                # Uncommitted, then committed: git names the rename by its new name alone.
                for committed in (False, True):
                    if committed:
                        run('commit', '-qm', 'rename')
                    paths = check['policy_paths'](base, committed, ['docs/reference/compute-driver-guide.md'])
                    self.assertIn('docs/reference/compute-drivers.md', paths)
        self.assertEqual(check['ci_policy_input'](paths), 'selected by docs/reference/compute-drivers.md, which a policy test reads')

    def test_expensive_checks_follow_their_inputs_not_the_pr_docs_job(self):
        cases = [([], []), (['packages/php-sdk/tests/Unit/Requests/Tasks/TaskRequestsTest.php'], []),
                 (['apps/web/src/main.ts'], []),
                 (['bin/task-check'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['tools/test_ci_units.py'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['.github/ci/checks.toml'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['docs/reference/tasks.md'], ['check-flows', 'docs-lint']),
                 (['apps/docs/app/Documentation/DocsImpact.php'], ['check-flows', 'docs-lint']),
                 (['swamp/workflows/workflow-operation-instance-create.yaml'], ['check-flows', 'docs-lint']),
                 (['apps/agent/src/commands/ci_runner.rs'], ['ci-policy']),
                 # bin/check-executor-actions reads every executor crate's literals.
                 (['apps/agent/crates/power/src/lib.rs'], ['check-flows']),
                 (['apps/pi-server/src/main.ts'], []),
                 (['.node-version'], ['ci-policy']),
                 (['apps/gateway/app/Support/ValidatedData.php'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['swamp/extensions/behaviors/operations/node/ci_host_spec.ts'], ['ci-policy']),
                 (['apps/gateway/resources/ci-runner/hold.py'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['apps/gateway/resources/machine-software/core.yaml'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['apps/gateway/app/Domain/Tasks/direct-operations.php'], ['check-flows', 'docs-lint', 'ci-policy']),
                 (['packages/php-sdk/src/Requests/Tasks/CancelTaskRequest.php'], ['check-flows', 'docs-lint'])]
        for paths, expected in cases:
            with self.subTest(paths=paths):
                ran = []
                jobs = {**JOBS, 'docs': True, 'api-reference': False, 'swamp': False}
                stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', paths),
                         'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths,
                         'ci_plan': lambda _base, _head: (jobs, {'shards': [], 'self_hosted_shards': [], 'unmapped': []}, ''),
                         'timed': lambda name, *_args, **_kwargs: ran.append(name) or Part(name, 'passed'),
                         'ci_policy': lambda _deadline, _input, _paths=(): ran.append('ci-policy') or Part('ci-policy', 'passed')}
                with patch.dict(check['main'].__globals__, stubs), redirect_stdout(io.StringIO()):
                    code = check['main'](['--only', 'ci-policy,docs-lint,check-flows'])
                self.assertEqual(code, 0)
                self.assertEqual(ran, expected)

    def test_a_selected_part_passes_or_fails_with_its_command(self):
        self.assertEqual(self.policy([['true'], ['true']]).status, 'passed')
        part = self.policy([['true'], ['false']])
        self.assertEqual((part.status, part.detail), ('FAILED', 'exit 1: false'))

    def test_the_budget_stops_it_and_fails_it(self):
        started = time.monotonic()
        part = self.policy([['sleep', '30']], seconds=1)
        self.assertLess(time.monotonic() - started, 10)
        self.assertEqual((part.status, part.detail), ('FAILED', 'budget: stopped after 1s'))

    def test_pest_runs_before_swamp_shape_policy_and_fixtures(self):
        order = []
        jobs = {**JOBS, 'docs': False, 'api-reference': False, 'swamp': True}
        stubs = {'changes': lambda _root, _base: (True, 'a' * 40, 'origin/main', ['tools/test_ci_units.py']),
                 'candidate_head': lambda _committed: 'HEAD', 'policy_paths': lambda _base, _committed, paths: paths,
                 'ci_plan': lambda _base, _head: (jobs, {'shards': [], 'self_hosted_shards': [], 'unmapped': []}, ''),
                 'timed': lambda name, *_args, **_kwargs: order.append(name) or Part(name, 'passed'),
                 'ci_policy': lambda _deadline, _input, _paths=(): order.append('ci-policy') or Part('ci-policy', 'passed'),
                 'fixture_population': lambda _plan, _deadline, _table: order.append('fixture-population') or Part('fixture-population', 'passed'),
                 'pest_plan': lambda _jobs, _paths, _base: order.append('pest') or [],
                 'fixtures': lambda _plan, _deadline, _table, _paths: order.append('fixtures') or Part('fixtures', 'passed'),
                 'capacity_errors': lambda _plan, _table: []}
        output = io.StringIO()
        with patch.dict(check['main'].__globals__, stubs), redirect_stdout(output):
            check['main'](['--only', 'fixtures,pest,fixture-population,ci-policy,swamp-shape'])
        self.assertEqual(order, ['pest', 'swamp-shape', 'fixture-population', 'ci-policy', 'fixtures'])
        self.assertLess(check['PARTS'].index('fixture-population'), check['PARTS'].index('ci-policy'))
        self.assertEqual(check['DEFAULT_BUDGET'], 420)
        # The run starts by naming CI's per-unit time caps.
        self.assertEqual(output.getvalue().splitlines()[1], check['ci_caps']())


class CiLimitTest(unittest.TestCase):
    """Pest uses CI's override or its enforced project default, and the check names that effective cap."""

    def argv(self, project):
        calls = []
        with patch.dict(check['pest'].__globals__, {'timed': lambda name, commands, *_args, **_kwargs: calls.extend(commands) or Part(name, 'passed')}):
            check['pest'](f'pest {project}', project, [], '', time.monotonic() + 30)
        return calls[0]

    def test_the_gateway_pest_part_uses_cis_five_second_limit(self):
        self.assertEqual(check['ci_time_limit']('gateway-tests'), 5)
        self.assertIn('--default-time-limit=5', self.argv('apps/gateway'))

    def test_every_pest_part_passes_exactly_the_limit_of_its_ci_job(self):
        for job, project in check['PEST_JOBS'].items():
            with self.subTest(job=job):
                block = check['ci_job'](job)
                ci = [flag for line in block.splitlines() if 'vendor/bin/pest' in line or 'composer test' in line
                      for flag in line.split() if flag.startswith('--default-time-limit=')]
                if project == 'apps/gateway':
                    self.assertEqual(ci, [])
                    ci = ['--default-time-limit=5']
                elif project == 'apps/cli':
                    self.assertEqual(ci, [])
                    ci = ['--default-time-limit=5']
                self.assertEqual([flag for flag in self.argv(project) if flag.startswith('--default-time-limit=')], ci)

    def test_the_limit_is_read_from_the_workflow(self):
        workflow = Path(tempfile.mkdtemp(prefix='task-check-ci-')) / 'ci.yml'
        self.addCleanup(shutil.rmtree, workflow.parent, ignore_errors=True)
        workflow.write_text((ROOT / '.github/workflows/ci.yml').read_text().replace(
            'vendor/bin/pest --parallel --shard=', 'vendor/bin/pest --parallel --default-time-limit=7 --shard='))
        with patch.dict(check['ci_time_limit'].__globals__, {'CI_WORKFLOW': workflow}):
            self.assertIn('--default-time-limit=7', self.argv('apps/gateway'))
            self.assertNotIn('--default-time-limit=7', self.argv('apps/cli'))

    def deliverable_limit(self, directory):
        output = io.StringIO()
        with redirect_stdout(output):
            self.assertEqual(check['main'](['--ci-time-limit', directory]), 0)
        return output.getvalue()

    def test_a_deliverable_asks_for_cis_limit_of_the_pest_project_that_holds_its_directory(self):
        # Check 2579: a deliverable's own Pest run got phpunit.xml's 2 s on a loaded copy, where CI's 5 s holds.
        self.assertEqual(self.deliverable_limit('apps/gateway'), 'ci-time-limit: 5\n')
        self.assertEqual(self.deliverable_limit('apps/gateway/tests/Feature'), 'ci-time-limit: 5\n')
        self.assertEqual(self.deliverable_limit('./apps/gateway/'), 'ci-time-limit: 5\n')

    def test_a_project_ci_passes_no_limit_to_and_a_non_pest_directory_answer_none(self):
        for directory in ('packages/php-sdk', '.', 'swamp', 'apps/gateway-other'):
            with self.subTest(directory=directory):
                self.assertEqual(self.deliverable_limit(directory), 'ci-time-limit: none\n')
        self.assertEqual(self.deliverable_limit('apps/cli'), 'ci-time-limit: 5\n')

    def test_a_directory_outside_the_checkout_is_refused_not_answered_with_no_limit(self):
        for directory in ('/srv/workspace/apps/gateway', '../apps/gateway', 'apps/../../x'):
            with self.subTest(directory=directory), redirect_stdout(io.StringIO()), patch('sys.stderr', io.StringIO()):
                with self.assertRaises(SystemExit) as stopped:
                    check['main'](['--ci-time-limit', directory])
                self.assertEqual(stopped.exception.code, 2)

    def test_the_deliverable_limit_is_read_from_the_workflow(self):
        workflow = Path(tempfile.mkdtemp(prefix='task-check-ci-')) / 'ci.yml'
        self.addCleanup(shutil.rmtree, workflow.parent, ignore_errors=True)
        workflow.write_text((ROOT / '.github/workflows/ci.yml').read_text().replace(
            'vendor/bin/pest --parallel --shard=', 'vendor/bin/pest --parallel --default-time-limit=7 --shard='))
        with patch.dict(check['ci_time_limit'].__globals__, {'CI_WORKFLOW': workflow}):
            self.assertEqual(self.deliverable_limit('apps/gateway'), 'ci-time-limit: 7\n')

    def test_the_project_default_is_read_without_a_workflow_override(self):
        with tempfile.TemporaryDirectory() as scratch:
            project = Path(scratch) / 'apps/gateway'
            project.mkdir(parents=True)
            config = project / 'phpunit.xml'
            config.write_text('<phpunit enforceTimeLimit="true" defaultTimeLimit="9"/>')
            with patch.dict(check['ci_time_limit'].__globals__, {'ROOT': Path(scratch)}):
                self.assertEqual(check['ci_time_limit']('gateway-tests'), 9)
                config.write_text('<phpunit enforceTimeLimit="false" defaultTimeLimit="9"/>')
                self.assertIsNone(check['ci_time_limit']('gateway-tests'))

    def test_the_limit_lookup_runs_no_check(self):
        started = time.monotonic()
        result = subprocess.run([str(ROOT / 'bin/task-check'), '--ci-time-limit', 'apps/gateway'], capture_output=True,
                                text=True, timeout=30, cwd=tempfile.gettempdir())
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, 'ci-time-limit: 5\n', ''))
        self.assertLess(time.monotonic() - started, 10)

    def test_the_check_names_cis_per_unit_cap(self):
        budget = tomllib.loads((ROOT / '.github/ci/checks.toml').read_text())['budget']
        caps = check['ci_caps']()
        self.assertIn(f"declares at most {budget['shard_seconds']}s and is stopped at {budget['unit_ceiling_seconds']}s", caps)
        self.assertIn('apps/gateway 5s', caps)


VALID_OPENAPI = '{"openapi": "3.1.0", "info": {"title": "Orbit", "version": "1.0.0"}, "paths": {"/api/v1/health": {}}}\n'


class WebCheckTest(unittest.TestCase):
    def _stubs(self, paths, jobs, run_fn, root=None):
        plan = {'shards': [], 'self_hosted_shards': [], 'unmapped': []}
        stubs = {
            'changes': lambda _root, _base: (True, '0' * 40, 'origin/main', paths),
            'candidate_head': lambda _committed: '1' * 40,
            'policy_paths': lambda _base, _committed, changed: changed,
            'ci_plan': lambda _base, _head: (jobs, plan, ''),
            'capacity_errors': lambda _plan, _table: [],
            'run': run_fn,
        }
        if root is not None:
            stubs['ROOT'] = root
            stubs['write_receipt'] = lambda *_a, **_kw: None
            stubs['review'] = {
                **check['review'],
                'working_tree': lambda _root: '2' * 40,
                'git': lambda _root, *args: str(root / '.git'),
                'docs_impact_command': lambda _root, _base, _common: ['bin/docs-impact'],
            }
        return stubs

    def test_web_check_runs_on_web_only_diff_generating_openapi_and_reuses_it_after_docs_impact(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            tsc = root / 'apps/web/node_modules/.bin/tsc'
            tsc.parent.mkdir(parents=True)
            tsc.write_text('#!/bin/sh\nexit 0\n')
            openapi = root / 'docs/openapi.json'
            openapi.parent.mkdir(parents=True)
            openapi.write_text(VALID_OPENAPI)

            # Web-only diff: api-reference is False, web is True -> runs bin/docs-openapi, bun run types, tsc --noEmit
            calls = []
            def fake_run(argv, cwd=root, env=None, timeout=None, tracker=None):
                calls.append((argv, Path(cwd)))
                return 0, ''

            jobs = {**JOBS, 'api-reference': False, 'web': True}
            stubs = self._stubs(['apps/web/src/App.tsx'], jobs, fake_run, root=root)
            output = io.StringIO()
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(output):
                code = check['main'](['--only', 'web-check'])
            self.assertEqual(code, 0)
            self.assertIn('==> web-check: passed', output.getvalue())
            self.assertEqual(calls, [
                (['bin/docs-openapi'], root),
                (['bun', 'run', 'types'], root / 'apps/web'),
                (['./node_modules/.bin/tsc', '--noEmit'], root / 'apps/web'),
            ])

            # API diff with docs-impact + web-check: docs-impact runs bin/build-api, web-check reuses docs/openapi.json
            calls.clear()
            jobs = {**JOBS, 'api-reference': True, 'web': True}
            stubs = self._stubs(['apps/gateway/routes/api/tasks.php'], jobs, fake_run, root=root)
            output = io.StringIO()
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(output):
                code = check['main'](['--only', 'docs-impact,web-check'])
            self.assertEqual(code, 0)
            self.assertIn('==> web-check: passed', output.getvalue())
            argvs = [argv for argv, _cwd in calls]
            self.assertEqual(argvs.count(['bin/build-api']), 1)
            self.assertNotIn(['bin/docs-openapi'], argvs)
            self.assertIn(['bun', 'run', 'types'], argvs)
            self.assertIn(['./node_modules/.bin/tsc', '--noEmit'], argvs)

    def test_web_check_is_not_selected_when_ci_does_not_select_web_job(self):
        calls = []
        jobs = {**JOBS, 'api-reference': False, 'web': False}
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as scratch:
            stubs = self._stubs(['docs/reference/tasks.md'], jobs,
                                lambda *a, **kw: (calls.append(a), (0, ''))[1], root=Path(scratch))
            with patch.dict(check['main'].__globals__, stubs), redirect_stdout(output):
                code = check['main'](['--only', 'web-check'])
        self.assertEqual(code, 0)
        self.assertIn('==> web-check: not selected', output.getvalue())
        self.assertEqual(calls, [])

    def test_web_check_fails_with_setup_hint_when_bun_or_node_modules_missing(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            (root / 'apps/web').mkdir(parents=True)
            with patch.dict(check['web_check'].__globals__, {'ROOT': root}), patch('shutil.which', return_value=None):
                part = check['web_check'](time.monotonic() + 30)
            self.assertEqual(part.status, 'FAILED')
            self.assertIn('bun', part.detail)

            with patch.dict(check['web_check'].__globals__, {'ROOT': root}), \
                    patch('shutil.which', return_value='/usr/bin/bun'):
                part = check['web_check'](time.monotonic() + 30)
            self.assertEqual(part.status, 'FAILED')
            self.assertIn('bun install', part.detail)

    def test_web_check_exits_one_on_typescript_compiler_error(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            tsc = root / 'apps/web/node_modules/.bin/tsc'
            tsc.parent.mkdir(parents=True)
            tsc.write_text('#!/bin/sh\nexit 0\n')
            openapi = root / 'docs/openapi.json'
            openapi.parent.mkdir(parents=True)
            openapi.write_text(VALID_OPENAPI)

            def fake_run(argv, cwd=root, env=None, timeout=None, tracker=None):
                if argv == ['./node_modules/.bin/tsc', '--noEmit']:
                    return 2, "src/App.tsx(10,5): error TS2322: Type 'number' is not assignable to type 'string'.\n"
                return 0, ''

            jobs = {**JOBS, 'api-reference': False, 'web': True}
            stubs = self._stubs(['apps/web/src/App.tsx'], jobs, fake_run, root=root)
            output = io.StringIO()
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(output):
                code = check['main'](['--only', 'web-check'])
            self.assertEqual(code, 1)
            self.assertIn('==> web-check: FAILED', output.getvalue())
            self.assertIn('TS2322', output.getvalue())

    def test_docs_openapi_load_routes_bypasses_cached_routes(self):
        import ast
        source = (ROOT / 'bin/docs-openapi').read_text()
        tree = ast.parse(source, filename=str(ROOT / 'bin/docs-openapi'))
        fn = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'load_routes')
        seen = {}

        def fake_run_json(args, cwd, env=None):
            seen['args'], seen['cwd'], seen['env'] = args, cwd, env
            return []

        namespace = {'os': os, 'pathlib': __import__('pathlib'), 'tempfile': tempfile,
                     'GW': ROOT / 'apps/gateway', 'run_json': fake_run_json}
        exec(compile(ast.Module(body=[fn], type_ignores=[]), str(ROOT / 'bin/docs-openapi'), 'exec'), namespace)
        self.assertEqual(namespace['load_routes'](), [])
        self.assertEqual(seen['args'], ['php', 'artisan', 'route:list', '--json', '--path=api'])
        self.assertIn('APP_ROUTES_CACHE', seen['env'])
        cache_path = Path(seen['env']['APP_ROUTES_CACHE'])
        self.assertNotEqual(cache_path, ROOT / 'apps/gateway/bootstrap/cache/routes-v7.php')
        self.assertFalse(cache_path.exists())

    def test_web_check_launch_error_fails_cleanly_and_updates_delivery_receipt(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.name', 'test'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.email', 'test@orbit.invalid'], cwd=root, check=True)
            (root / 'README.md').write_text('seed\n')
            subprocess.run(['git', 'add', 'README.md'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'seed'], cwd=root, check=True)

            # Seed a prior passing delivery receipt for the same commit/tree.
            receipt_path = root / '.git' / check['RECEIPT']
            receipt_path.parent.mkdir(parents=True, exist_ok=True)
            receipt_path.write_text(json.dumps({'commit': '1' * 40, 'tree': '2' * 40,
                                                'parts': [{'name': 'web-check', 'result': 'passed', 'seconds': 0.1}]}) + '\n')

            # Non-executable tsc + executable stub bun + valid openapi.json.
            tsc = root / 'apps/web/node_modules/.bin/tsc'
            tsc.parent.mkdir(parents=True)
            tsc.write_text('#!/bin/sh\nexit 0\n')
            tsc.chmod(0o644)
            openapi = root / 'docs/openapi.json'
            openapi.parent.mkdir(parents=True)
            openapi.write_text(VALID_OPENAPI)
            fake_bin = root / 'fake-bin'
            fake_bin.mkdir()
            fake_bun = fake_bin / 'bun'
            fake_bun.write_text('#!/bin/sh\nexit 0\n')
            fake_bun.chmod(0o755)
            fake_openapi = root / 'bin/docs-openapi'
            fake_openapi.parent.mkdir(parents=True)
            fake_openapi.write_text('#!/bin/sh\nexit 0\n')
            fake_openapi.chmod(0o755)

            plan = {'shards': [], 'self_hosted_shards': [], 'unmapped': []}
            jobs = {**JOBS, 'api-reference': False, 'web': True}
            stubs = {
                'ROOT': root,
                'changes': lambda _root, _base: (True, '0' * 40, 'origin/main', ['apps/web/src/App.tsx']),
                'candidate_head': lambda _committed: '1' * 40,
                'policy_paths': lambda _base, _committed, changed: changed,
                'ci_plan': lambda _base, _head: (jobs, plan, ''),
                'capacity_errors': lambda _plan, _table: [],
            }
            output = io.StringIO()
            env_path = f"{fake_bin}:{os.environ.get('PATH', '')}"
            with patch.dict(os.environ, {'PATH': env_path}), patch.dict(check['main'].__globals__, stubs), \
                    redirect_stdout(output):
                code = check['main'](['--only', 'web-check'])
            self.assertEqual(code, 1)
            self.assertIn('==> web-check: FAILED', output.getvalue())
            self.assertIn('./node_modules/.bin/tsc', output.getvalue())
            receipt = json.loads(receipt_path.read_text())
            web_parts = [part for part in receipt['parts'] if part['name'] == 'web-check']
            self.assertEqual(len(web_parts), 1)
            self.assertEqual(web_parts[0]['result'], 'FAILED')

    def test_web_check_reuses_openapi_after_pest_build_api_and_partial_docs_failures(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            tsc = root / 'apps/web/node_modules/.bin/tsc'
            tsc.parent.mkdir(parents=True)
            tsc.write_text('#!/bin/sh\nexit 0\n')
            openapi = root / 'docs/openapi.json'
            openapi.parent.mkdir(parents=True)
            openapi.write_text(VALID_OPENAPI)

            pest_stub = {
                'pest_plan': lambda *_a, **_kw: [(
                    'pest apps/gateway', 'apps/gateway',
                    ['apps/gateway/tests/Feature/Http/Mcp/TaskBriefContractMcpTest.php'], 'run', '1 mapped',
                )],
                'ci_time_limit': lambda _job: 5,
                'pest_workers': lambda: 1,
            }

            # 1. --only=docs-lint,pest,web-check: docs-lint runs bin/docs-openapi once, pest runs bin/build-api with ORBIT_REUSE_OPENAPI=1, web-check reuses it
            calls = []
            def fake_run(argv, cwd=root, env=None, timeout=None, tracker=None):
                calls.append((argv, env))
                return 0, ''

            jobs = {**JOBS, 'gateway-tests': True, 'api-reference': True, 'web': True}
            stubs = {**self._stubs(['apps/gateway/app/Models/Task.php'], jobs, fake_run, root=root), **pest_stub}
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(io.StringIO()):
                code = check['main'](['--only', 'docs-lint,pest,web-check'])
            self.assertEqual(code, 0)
            argvs = [argv for argv, _env in calls]
            self.assertEqual(argvs.count(['bin/docs-openapi']), 1)
            self.assertIn((['bin/build-api'], {'ORBIT_REUSE_OPENAPI': '1'}), calls)
            self.assertIn(['bun', 'run', 'types'], argvs)

            # 2. --only=docs-impact,web-check when bin/build-api writes fresh docs/openapi.json and then fails in MCP step
            calls.clear()
            openapi.unlink()
            def fail_mcp_inside_build_api(argv, cwd=root, env=None, timeout=None, tracker=None):
                calls.append((argv, env))
                if argv == ['bin/build-api']:
                    openapi.write_text(VALID_OPENAPI)
                    return 1, 'mcp tools failed\n'
                return 0, ''

            jobs = {**JOBS, 'api-reference': True, 'web': True}
            stubs = self._stubs(['apps/gateway/routes/api/tasks.php'], jobs, fail_mcp_inside_build_api, root=root)
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(io.StringIO()):
                code = check['main'](['--only', 'docs-impact,web-check'])
            self.assertEqual(code, 1)
            argvs = [argv for argv, _env in calls]
            self.assertEqual(argvs.count(['bin/build-api']), 1)
            self.assertNotIn(['bin/docs-openapi'], argvs)
            self.assertIn(['bun', 'run', 'types'], argvs)

            # 3. --only=pest,web-check when bin/build-api writes fresh docs/openapi.json and then fails in MCP step
            calls.clear()
            openapi.unlink()
            jobs = {**JOBS, 'gateway-tests': True, 'api-reference': True, 'web': True}
            stubs = {**self._stubs(['apps/gateway/app/Models/Task.php'], jobs, fail_mcp_inside_build_api, root=root), **pest_stub}
            with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                    redirect_stdout(io.StringIO()):
                code = check['main'](['--only', 'pest,web-check'])
            self.assertEqual(code, 1)
            argvs = [argv for argv, _env in calls]
            self.assertEqual(argvs.count(['bin/build-api']), 1)
            self.assertNotIn(['bin/docs-openapi'], argvs)
            self.assertIn(['bun', 'run', 'types'], argvs)

            # 4. Failing bin/build-api (e.g. exit 19 without writing openapi) fails both docs-impact and manifest-dependent pest
            for only in ('docs-impact', 'pest'):
                calls.clear()
                def broken_build_api(argv, cwd=root, env=None, timeout=None, tracker=None):
                    calls.append(argv)
                    if argv == ['bin/build-api']:
                        return 19, 'bin/build-api broken\n'
                    return 0, ''

                stubs = {**self._stubs(['apps/gateway/app/Models/Task.php'], jobs, broken_build_api, root=root), **pest_stub}
                with patch.dict(check['main'].__globals__, stubs), redirect_stdout(io.StringIO()):
                    code = check['main'](['--only', only])
                self.assertEqual(code, 1)
                self.assertIn(['bin/build-api'], calls)

    def test_docs_lint_skips_openapi_generation_when_missing_on_docs_or_tooling_or_mixed_web_only_docs_lint(self):
        cases = [
            (['docs/reference/tasks.md'], False),
            (['bin/task-check'], False),
            (['docs/reference/tasks.md', 'apps/web/src/App.tsx'], True),
            (['bin/task-check', 'apps/web/src/App.tsx'], True),
        ]
        for changed, web_selected in cases:
            with self.subTest(changed=changed), tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch)
                calls = []
                def fake_run(argv, cwd=root, env=None, timeout=None, tracker=None):
                    calls.append(argv)
                    return 0, ''

                jobs = {**JOBS, 'api-reference': False, 'web': web_selected}
                stubs = self._stubs(changed, jobs, fake_run, root=root)
                with patch.dict(check['main'].__globals__, stubs), redirect_stdout(io.StringIO()):
                    code = check['main'](['--only', 'docs-lint'])
                self.assertEqual(code, 0)
                self.assertNotIn(['bin/docs-openapi'], calls)
                self.assertEqual(calls, [['composer', 'docs-build'], ['composer', 'docs-lint']])

    def test_truncated_or_empty_openapi_is_regenerated_before_docs_build_and_reused_by_web_check(self):
        for bad_content in ('{', '{}\n'):
            with self.subTest(bad_content=bad_content), tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch)
                tsc = root / 'apps/web/node_modules/.bin/tsc'
                tsc.parent.mkdir(parents=True)
                tsc.write_text('#!/bin/sh\nexit 0\n')
                openapi = root / 'docs/openapi.json'
                openapi.parent.mkdir(parents=True)
                openapi.write_text(bad_content)

                calls = []
                def fake_run(argv, cwd=root, env=None, timeout=None, tracker=None):
                    calls.append((argv, Path(cwd)))
                    if argv == ['bin/docs-openapi']:
                        openapi.write_text(VALID_OPENAPI)
                    return 0, ''

                jobs = {**JOBS, 'api-reference': False, 'web': True}
                stubs = self._stubs(['docs/reference/tasks.md', 'apps/web/src/App.tsx'], jobs, fake_run, root=root)
                with patch.dict(check['main'].__globals__, stubs), patch('shutil.which', return_value='/usr/bin/bun'), \
                        redirect_stdout(io.StringIO()):
                    code = check['main'](['--only', 'docs-lint,web-check'])
                self.assertEqual(code, 0)
                argvs = [argv for argv, _cwd in calls]
                self.assertEqual(argvs.count(['bin/docs-openapi']), 1)
                self.assertLess(argvs.index(['bin/docs-openapi']), argvs.index(['composer', 'docs-build']))
                self.assertIn(['bun', 'run', 'types'], argvs)

    def test_build_api_artifacts_clears_inherited_reuse_openapi_when_not_built_in_this_run(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            seen_env = root / 'seen-env.txt'
            fake_build_api = root / 'bin/build-api'
            fake_build_api.parent.mkdir(parents=True)
            fake_build_api.write_text(f'#!/bin/sh\nprintf "%s" "${{ORBIT_REUSE_OPENAPI:-unset}}" > {shlex.quote(str(seen_env))}\n')
            fake_build_api.chmod(0o755)
            with patch.dict(os.environ, {'ORBIT_REUSE_OPENAPI': '1'}), \
                    patch.dict(check['build_api_artifacts'].__globals__, {'ROOT': root}):
                failed, _seconds, openapi_built, mcp_built = check['build_api_artifacts'](
                    'docs-impact', time.monotonic() + 30, openapi_built=False, mcp_built=False, need_mcp=True)
            self.assertIsNone(failed)
            self.assertTrue(openapi_built)
            self.assertTrue(mcp_built)
            self.assertEqual(seen_env.read_text(), '0')

            with patch.dict(os.environ, {'ORBIT_REUSE_OPENAPI': '0'}), \
                    patch.dict(check['build_api_artifacts'].__globals__, {'ROOT': root}):
                failed, _seconds, openapi_built, mcp_built = check['build_api_artifacts'](
                    'pest apps/gateway', time.monotonic() + 30, openapi_built=True, mcp_built=False, need_mcp=True)
            self.assertIsNone(failed)
            self.assertTrue(openapi_built)
            self.assertTrue(mcp_built)
            self.assertEqual(seen_env.read_text(), '1')


if __name__ == '__main__':
    unittest.main()

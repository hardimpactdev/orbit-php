"""PR documentation policy runs in Required, with visible reasons treated as data."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml
from test_ci_build_plan import plan
from test_ci_delivery import delivery, needs_for

ROOT = Path(__file__).resolve().parents[1]
CI = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())


class DocsImpactPolicyTest(unittest.TestCase):
    def test_only_code_events_start_ci_and_every_pr_selects_docs(self):
        self.assertIsNone(CI[True]['pull_request'])
        jobs = CI['jobs']
        selection = next(step for step in jobs['changes']['steps'] if step.get('id') == 'plan')
        self.assertIn('args+=(--pull-request)', selection['run'])
        self.assertIn('"${args[@]}"', selection['run'])
        self.assertIn('docs', jobs['required']['needs'])
        self.assertEqual(jobs['docs']['timeout-minutes'], 3)
        checkout = jobs['docs']['steps'][0]['with']
        self.assertEqual(checkout['ref'], '${{ github.sha }}')
        self.assertEqual(checkout['fetch-depth'], 0)

    def test_body_is_data_and_the_actual_shell_step_propagates_gate_failure(self):
        steps = CI['jobs']['docs']['steps']
        step = next(step for step in steps if 'bin/docs-impact --gate' in step.get('run', ''))
        self.assertEqual(step['if'], "github.event_name == 'pull_request' || github.event_name == 'merge_group'")
        self.assertEqual(CI['jobs']['docs']['permissions'], {'contents': 'read', 'pull-requests': 'read'})
        self.assertEqual(step['env']['GH_TOKEN'], '${{ github.token }}')
        self.assertEqual(step['env']['PR_HEAD'], '${{ github.event.pull_request.head.sha }}')
        self.assertEqual(step['env']['DOCS_IMPACT_BASE'], "${{ (github.event_name != 'merge_group' || github.event.merge_group.base_ref == 'refs/heads/main') && needs.changes.outputs.delivery_base || 'HEAD^1' }}")
        self.assertEqual(step['env']['QUEUE_REF'], '${{ github.event.merge_group.head_ref }}')
        self.assertLess(next(i for i, s in enumerate(steps) if 'bin/build-api' in s.get('run', '')), steps.index(step))
        for body, code, api_failure, moved in ((None, 0, False, False), ('Docs-unaffected: docs/a.md: $(touch injected); `touch injected`', 1, False, False), ('valid', 1, True, False), ('valid', 1, False, True)):
            with self.subTest(body=body), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / 'bin').mkdir()
                (root / 'event.json').write_text(json.dumps({'pull_request': {'body': 'STALE EVENT BODY'}}))
                (root / 'live.json').write_text(json.dumps({'body': body, 'head': {'sha': 'moved' if moved else 'checked-head'}}))
                gh = root / 'bin/gh'
                gh.write_text('#!/usr/bin/env python3\nimport json,sys\nfrom pathlib import Path\n'
                              'Path("api-args.json").write_text(json.dumps(sys.argv[1:]))\n'
                              + ('sys.exit(1)\n' if api_failure else 'print(Path("live.json").read_text())\n'))
                gh.chmod(0o755)
                command = root / 'bin/docs-impact'
                command.write_text('#!/usr/bin/env python3\nimport json,os,sys\nfrom pathlib import Path\n'
                                   'assert not {"GH_TOKEN", "GITHUB_TOKEN", "COMPOSER_AUTH"}.intersection(os.environ)\n'
                                   'Path("args.json").write_text(json.dumps(sys.argv[1:]))\n'
                                   f'sys.exit({code})\n')
                command.chmod(0o755)
                result = subprocess.run(['bash', '-e', '-c', step['run']], cwd=root,
                                        env={'GH_TOKEN': 'fixture', 'GITHUB_TOKEN': 'fixture', 'COMPOSER_AUTH': '{}',
                                             'GITHUB_EVENT_PATH': str(root / 'event.json'),
                                             'RUNNER_TEMP': directory, 'GITHUB_OUTPUT': str(root / 'output'), 'GH_REPO': 'owner/repo', 'PR_NUMBER': '123',
                                             'PR_HEAD': 'checked-head', 'DOCS_IMPACT_BASE': 'b' * 40, 'PATH': str(root / 'bin') + os.pathsep + os.environ['PATH']},
                                        capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(json.loads((root / 'api-args.json').read_text()), ['api', 'repos/owner/repo/pulls/123'])
                if api_failure or moved:
                    self.assertFalse((root / 'args.json').exists(), 'A failed live read or moved head must never reach the gate')
                    continue
                self.assertEqual((root / 'docs-impact-pr-body.txt').read_text(), body or '')
                self.assertEqual(json.loads((root / 'args.json').read_text()),
                                 ['--gate', '--base', 'b' * 40, '--pr-body-file', str(root / 'docs-impact-pr-body.txt')])
                self.assertFalse((root / 'injected').exists())

    def test_the_merge_queue_run_reads_the_body_of_the_queued_pull_request_again(self):
        # A waiver removed after the pull request's own green run must not merge: the queue run reads the live body.
        step = next(step for step in CI['jobs']['docs']['steps'] if 'bin/docs-impact --gate' in step.get('run', ''))
        main = 'refs/heads/main'
        migration = 'refs/heads/feat/gateway-rust-migration'
        queue = 'refs/heads/gh-readonly-queue/main/pr-123-' + 'a' * 40
        phase1_queue = queue.replace('/main/', '/feat/gateway-rust-migration/')
        for target, ref, body, code, reads in (
                (main, queue, 'Docs-unaffected: docs/a.md: reason', 0, True),
                (main, queue, '', 1, True),
                (migration, phase1_queue, 'valid', 0, True),
                (migration, queue, 'valid', 1, False),
                (main, 'refs/heads/main', 'valid', 1, False),
                (main, '', 'valid', 1, False)):
            with self.subTest(target=target, ref=ref, body=body), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / 'bin').mkdir()
                # The live head differs from the event: a merge group has no pull request head to compare.
                (root / 'live.json').write_text(json.dumps({'body': body, 'head': {'sha': 'queued-head'}}))
                gh = root / 'bin/gh'
                gh.write_text('#!/usr/bin/env python3\nimport json,sys\nfrom pathlib import Path\n'
                              'Path("api-args.json").write_text(json.dumps(sys.argv[1:]))\n'
                              'print(Path("live.json").read_text())\n')
                gh.chmod(0o755)
                command = root / 'bin/docs-impact'
                command.write_text('#!/usr/bin/env python3\nimport sys\nfrom pathlib import Path\n'
                                   'body = Path(sys.argv[sys.argv.index("--pr-body-file") + 1]).read_text()\n'
                                   'Path("gate-body.txt").write_text(body)\n'
                                   'sys.exit(0 if body else 1)\n')
                command.chmod(0o755)
                result = subprocess.run(['bash', '-e', '-c', step['run']], cwd=root,
                                        env={'RUNNER_TEMP': directory, 'GH_REPO': 'owner/repo', 'PR_NUMBER': '', 'PR_HEAD': '',
                                             'QUEUE_REF': ref, 'QUEUE_TARGET': target, 'DOCS_IMPACT_BASE': 'b' * 40,
                                             'PATH': str(root / 'bin') + os.pathsep + os.environ['PATH']},
                                        capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual((root / 'api-args.json').exists(), reads)
                if reads:
                    self.assertEqual(json.loads((root / 'api-args.json').read_text()), ['api', 'repos/owner/repo/pulls/123'])
                    self.assertEqual((root / 'gate-body.txt').read_text(), body)
                else:
                    self.assertIn('names no pull request', result.stderr)
        self.assertTrue(plan.select(['tools/no-covered-path.txt'], merge_group=True)['jobs']['docs'])

    def test_uncovered_pr_still_blocks_required_when_docs_fails_or_is_skipped(self):
        self.assertTrue(plan.select(['tools/no-covered-path.txt'], pull_request=True)['jobs']['docs'])
        for status in ('failure', 'skipped', 'cancelled'):
            needs = needs_for()
            needs['docs']['result'] = status
            with self.subTest(status=status), patch.dict(os.environ, PROOF_REQUIRED='false', SELF_HOSTED_FIXTURES='none'), self.assertRaisesRegex(SystemExit, 'docs'):
                delivery.validate(needs)


class HandoffBodyTest(unittest.TestCase):
    def test_fresh_process_uses_only_its_checkout_branch_body_without_exported_environment(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = {'PATH': os.environ['PATH']}
            subprocess.run(['git', 'init', '-q', '-b', 'task/123'], cwd=root, env=env, check=True)
            subprocess.run(['git', '-c', 'user.name=Test', '-c', 'user.email=test@example.test',
                            'commit', '--allow-empty', '-qm', 'base'], cwd=root, env=env, check=True)
            common = root / '.git'
            body = common / 'orbit/proposed-pr-bodies/task/123.md'
            body.parent.mkdir(parents=True)
            body.write_text('Docs-unaffected: docs/reference/tasks.md: Match the existing contract.\n')
            program = ('import json,runpy,sys; from pathlib import Path; '
                       'f=runpy.run_path(sys.argv[1])["docs_impact_command"]; '
                       'print(json.dumps(f(Path(sys.argv[2]), "HEAD", Path(sys.argv[3]))))')

            def command():
                return json.loads(subprocess.check_output(
                    ['python3', '-c', program, str(ROOT / 'bin/review-check'), str(root), str(common)],
                    env=env, text=True, timeout=10))

            expected = [str(root / 'bin/docs-impact'), '--gate', '--base', 'HEAD']
            self.assertEqual(command(), expected + ['--waiver-file', str(body)])
            env['ORBIT_DOCS_PR_BODY_FILE'] = '/explicit/proposed-body.md'
            self.assertEqual(command(), expected)  # PHP reads the explicit input; no implicit file overrides it.
            env.pop('ORBIT_DOCS_PR_BODY_FILE')
            subprocess.run(['git', 'switch', '-qc', 'other'], cwd=root, env=env, check=True)
            # The gate names the branch's waiver file even when it is absent.
            self.assertEqual(command(), expected + ['--waiver-file', str(common / 'orbit/proposed-pr-bodies/other.md')])
            subprocess.run(['git', 'checkout', '-q', '--detach'], cwd=root, env=env, check=True)
            self.assertEqual(command(), expected)


if __name__ == '__main__':
    unittest.main()

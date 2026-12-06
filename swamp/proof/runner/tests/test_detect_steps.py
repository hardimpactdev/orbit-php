"""The project:maintenance:inspect proof's group steps (steps.py `detect_*`): the `group` input of detect_plant, Orbit's package request
built on the runner by swamp/proof/project/detect/batch-request.ts, the plant and clear flows, and detect_facts' settle wait."""
import json
import shutil
import subprocess
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import steps

# Head b with release set p2, as the changed-lockfile case expects the inspection to hold it.
INSPECTION = {
    'source_commit': 'b' * 40,
    'targets': [
        {'path': '.', 'manager': 'composer', 'package': 'acme/major-lib', 'version': '2.0.0', 'purpose': 'major', 'advisories': [], 'advisoryUrls': []},
        {'path': '.', 'manager': 'composer', 'package': 'acme/secure-lib', 'version': '1.0.1', 'purpose': 'security',
         'advisories': ['PKSA-proof-0001'], 'advisoryUrls': ['https://advisories.example.test/PKSA-proof-0001']},
    ],
}
# The key the cases file asserts for that batch.
KEY = 'batch-8df930de1492ccf9530856c5c38f6277f5fde461208abf6de92e607ccf95f24e'
REQUEST = {'action': 'create_group', 'project_id': 900001, 'key': KEY, 'input': {'brief': f'Swamp schedule: {KEY}'}, 'maintenance': {}}


def fake_run():
    return SimpleNamespace(names={}, calls=0, evidence={}, fleet=Mock(),
                           evidence_text=lambda name, text: None)


class GroupArgsTest(unittest.TestCase):
    def test_shapes_and_defaults(self):
        self.assertEqual(steps.detect_group_args({'shape': 'fixed'}), {'shape': 'fixed', 'refused': False, 'count': 1, 'as': None})
        self.assertEqual(steps.detect_group_args({'shape': 'fixed', 'refused': True, 'count': 2, 'as': 'g'}),
                         {'shape': 'fixed', 'refused': True, 'count': 2, 'as': 'g'})
        self.assertEqual(steps.detect_group_args({'clear': True}), {'clear': True})
        for shape in steps.DETECT_SHAPES:
            self.assertEqual(steps.detect_group_args({'shape': shape})['shape'], shape)

    def test_refuses_what_the_helper_cannot_plant(self):
        for group in ({'shape': 'cancelled'}, {}, 'fixed', {'shape': 'edited', 'refused': True}, {'shape': 'fixed', 'count': 0},
                      {'shape': 'fixed', 'count': 4}, {'shape': 'fixed', 'count': True}, {'shape': 'fixed', 'refused': 'yes'},
                      {'shape': 'fixed', 'colour': 'red'}, {'clear': True, 'shape': 'fixed'}, {'shape': 'fixed', 'as': ''}):
            with self.subTest(group=group), self.assertRaises(steps.Infra):
                steps.detect_group_args(group)


class BatchRequestTest(unittest.TestCase):
    def test_no_inspection_or_no_target_is_infrastructure(self):
        for inspection in (None, {'source_commit': 'b' * 40, 'targets': []}):
            with self.subTest(inspection=inspection), self.assertRaisesRegex(steps.Infra, 'no inspection with targets'):
                steps.detect_batch_request(inspection)

    def test_sends_the_fixture_snapshot_and_reads_the_last_line(self):
        done = subprocess.CompletedProcess([], 0, 'noise\n' + json.dumps(REQUEST) + '\n', '')
        with patch.object(steps.subprocess, 'run', return_value=done) as run:
            self.assertEqual(steps.detect_batch_request(INSPECTION), REQUEST)
        sent = json.loads(run.call_args.kwargs['input'])
        self.assertEqual(sent['project'], {'id': 900001, 'repository': steps.DETECT_REPOSITORY, 'default_branch': 'main', 'check': 'composer check'})
        self.assertEqual(sent['source_commit'], 'b' * 40)
        self.assertEqual(sent['targets'], INSPECTION['targets'])
        self.assertTrue(run.call_args.args[0][-1].endswith(steps.DETECT_BATCH_REQUEST))

    def test_a_failed_or_odd_script_is_infrastructure(self):
        for done in (subprocess.CompletedProcess([], 1, '', 'project.maintenance_not_configured'),
                     subprocess.CompletedProcess([], 0, 'not json', ''), subprocess.CompletedProcess([], 0, 'null', '')):
            with self.subTest(done=done), patch.object(steps.subprocess, 'run', return_value=done), self.assertRaises(steps.Infra):
                steps.detect_batch_request(INSPECTION)
        with patch.object(steps.subprocess, 'run', side_effect=FileNotFoundError('deno')), self.assertRaisesRegex(steps.Infra, 'deno'):
            steps.detect_batch_request(INSPECTION)

    @unittest.skipUnless(shutil.which('deno'), 'deno is not installed')
    def test_the_script_builds_orbits_request_for_the_fixture_batch(self):
        request = steps.detect_batch_request(INSPECTION)
        self.assertEqual(request['key'], KEY)
        self.assertEqual(request['action'], 'create_group')
        self.assertEqual(request['project_id'], 900001)
        brief = request['input']['brief'].splitlines()
        self.assertEqual(brief[-1], f'Swamp schedule: {KEY}')
        self.assertIn('Blocked findings retained: 0', brief)
        self.assertEqual([d['id'] for d in request['input']['deliverables']], ['project-check', 'package', 'dependency-lock'])
        self.assertEqual(request['maintenance']['mode'], 'package')
        self.assertEqual(request['maintenance']['project']['projectId'], 900001)
        self.assertEqual(request['maintenance']['targets'], INSPECTION['targets'])
        self.assertEqual(request['maintenance']['source_commit'], 'b' * 40)


class PlantGroupTest(unittest.TestCase):
    def test_plant_reads_the_inspection_builds_the_request_and_binds_the_ids(self):
        run = fake_run()
        answers = [{'inspection': INSPECTION}, {'ids': [41, 42], 'key': KEY}]
        with patch.object(steps, 'detect_helper', side_effect=answers) as helper, \
                patch.object(steps, 'detect_batch_request', return_value=REQUEST) as build:
            self.assertEqual(steps.detect_plant(run, {'group': {'shape': 'fixed', 'count': 2, 'as': 'planted'}}), [])
        build.assert_called_once_with(INSPECTION)
        self.assertEqual(helper.call_args_list[1].args[1],
                         {'group': {'project': 900001, 'plant': {'shape': 'fixed', 'count': 2}, 'request': REQUEST}})
        self.assertEqual(run.names, {'planted': 41, 'planted_ids': [41, 42], 'batch_key': KEY})

    def test_refused_is_sent_and_a_short_plant_is_infrastructure(self):
        run = fake_run()
        with patch.object(steps, 'detect_helper', side_effect=[{'inspection': INSPECTION}, {'ids': []}]) as helper, \
                patch.object(steps, 'detect_batch_request', return_value=REQUEST), self.assertRaisesRegex(steps.Infra, 'planted'):
            steps.detect_plant(run, {'group': {'shape': 'fixed', 'refused': True}})
        self.assertEqual(helper.call_args_list[1].args[1]['group']['plant'], {'shape': 'fixed', 'count': 1, 'refused': True})

    def test_clear_cancels_busy_groups_through_the_api_then_clears_again(self):
        run = fake_run()
        run.fleet.api.return_value = {'status': 202, 'operation': {'status': 'succeeded'}}
        answers = [{'removed': [5], 'busy': [7]}, {'removed': [7], 'busy': []}]
        with patch.object(steps, 'detect_helper', side_effect=answers) as helper:
            steps.detect_plant(run, {'group': {'clear': True}})
        self.assertEqual([call.args[1] for call in helper.call_args_list], [{'group': {'project': 900001, 'clear': True}}] * 2)
        request = run.fleet.api.call_args.args[0]
        self.assertEqual((request['method'], request['path'], request['body'], request['follow']),
                         ('POST', '/api/v1/tasks/7/cancel', {'discard': True}, 'data.id'))

    def test_clear_with_nothing_busy_calls_no_api_and_a_failed_cancel_is_infrastructure(self):
        run = fake_run()
        with patch.object(steps, 'detect_helper', return_value={'removed': [], 'busy': []}):
            steps.detect_plant(run, {'group': {'clear': True}})
        run.fleet.api.assert_not_called()
        run.fleet.api.return_value = {'status': 202, 'operation': {'status': 'failed'}}
        with patch.object(steps, 'detect_helper', return_value={'removed': [], 'busy': [7]}), self.assertRaisesRegex(steps.Infra, 'cancel of group 7'):
            steps.detect_plant(run, {'group': {'clear': True}})


class FactsSettleTest(unittest.TestCase):
    def test_settle_waits_in_the_guest_before_the_read(self):
        run = fake_run()
        run.fleet.sh.return_value = subprocess.CompletedProcess([], 0, '', '')
        answers = [{'settled': True}, {'inspection': None, 'groups': [{'id': 3, 'provision_taken': True}], 'group_count': 1}]
        with patch.object(steps, 'detect_helper', side_effect=answers) as helper:
            failures = steps.detect_facts(run, {'settle_seconds': 150, 'expect': [{'path': 'groups[id=3].provision_taken', 'equals': True}]})
        self.assertEqual(failures, [])
        self.assertEqual(helper.call_args_list[0].args[1], {'settle': {'project': 900001, 'seconds': 150}})
        self.assertEqual(helper.call_args_list[1].args[1], {'read': {'project': 900001}})

    def test_no_settle_reads_once(self):
        run = fake_run()
        run.fleet.sh.return_value = subprocess.CompletedProcess([], 0, '', '')
        with patch.object(steps, 'detect_helper', return_value={'inspection': None, 'groups': [], 'group_count': 0}) as helper:
            self.assertEqual(steps.detect_facts(run, {'expect': [{'path': 'group_count', 'equals': 0}]}), [])
        helper.assert_called_once()


if __name__ == '__main__':
    unittest.main()


class DetectRequestsTest(unittest.TestCase):
    def test_counts_only_the_inspections_requests_not_another_clients(self):
        rows = [
            {'service': 'github', 'method': 'GET', 'path': '/repos/orbit--proof/detect-fixture/installation', 'credential': 'jwt', 'scope': None},
            {'service': 'github', 'method': 'POST', 'path': '/app/installations/7/access_tokens', 'credential': 'jwt', 'scope': 'contents'},
            {'service': 'github', 'method': 'GET', 'path': '/repos/orbit--proof/detect-fixture/commits/main', 'credential': 'token', 'scope': 'contents'},
            # The CI runner collector: its own token, its Actions reads and an App listing.
            {'service': 'github', 'method': 'POST', 'path': '/app/installations/7/access_tokens', 'credential': 'jwt', 'scope': 'actions'},
            {'service': 'github', 'method': 'GET', 'path': '/repos/orbit--proof/detect-fixture/actions/runs', 'credential': 'token', 'scope': 'actions'},
            {'service': 'github', 'method': 'GET', 'path': '/app/installations', 'credential': 'jwt', 'scope': None},
            {'service': 'github', 'method': 'GET', 'path': '/repos/orbit--proof/detect-fixture/git/trees/a', 'credential': 'none', 'scope': None},
            {'service': 'packagist', 'method': 'GET', 'path': '/p2/acme/util.json', 'credential': 'none', 'scope': None},
        ]
        run = SimpleNamespace(fleet=Mock())
        run.fleet.sh.return_value = SimpleNamespace(stdout=''.join(json.dumps(row) + '\n' for row in rows), returncode=0)
        facts = steps.detect_requests(run)
        self.assertEqual((facts['count'], facts['token_mints'], facts['commit_reads'], facts['unauthenticated_repository_reads']), (4, 1, 1, 1))

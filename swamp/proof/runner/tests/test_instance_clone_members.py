"""The member fixture, retry readbacks and the clone's Reverb hold."""

import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import spec
import steps
from clone_lifecycle import EXECUTOR_UNIT, ProofFailure
from step_ops import instance_clone as members

PROOF = Path(__file__).resolve().parents[2]
SCHEDULE = '12345678-1234-1234-1234-123456789abc'


class CloneMemberProofTest(unittest.TestCase):
    def setUp(self):
        self.lane = Mock(project=12, prod_id=4, prefix='proof-clones-fedcba98', candidates={'main': {'instance': 19}})
        self.lane.targets = {'proof': {'instance': 22, 'operation': 41, 'status': 'failed', 'error_code': 'instance.clone_publication_failed'}}
        self.run = SimpleNamespace(clone_lane=self.lane, names={}, event_capture='/run/capture', fleet=Mock(), calls=1)

    def test_every_new_case_loads_both_public_definition_calls_and_its_own_batch(self):
        cases = spec.load(PROOF / 'instance/clone.cases.yaml', PROOF / 'batches.yaml').cases
        expanded = [case for case in cases if case.batch.startswith('prod-clone-members')]
        self.assertEqual(len(expanded), 6)
        self.assertEqual(len({case.batch for case in expanded}), len(expanded))
        for case in expanded:
            with self.subTest(case=case.id):
                methods = [(step.args['method'], step.args['path']) for step in case.setup if step.name == 'api']
                self.assertEqual(methods, [('POST', 'projects/${member_project}/process-definitions'),
                                           ('POST', 'projects/${member_project}/schedule-definitions'),
                                           ('PUT', 'instances/${member_candidate}/environment/CLONE_PROOF_VALUE')])
                self.assertTrue(case.exclusive)
        self.assertIs(steps.FUNCTIONS['prod_clone_member_run'], members.prod_clone_member_run)

    def test_waits_for_the_private_subscription_before_resuming_the_executor(self):
        timeline = Mock()
        self.lane.systemctl = timeline.signal
        self.run.fleet.sh = timeline.sh
        timeline.sh.return_value.returncode = 0
        self.lane.db.return_value = [{'request_id': 'request-41'}]

        def clone(_name, *, after_admit, **_kwargs):
            timeline.admit()
            after_admit(41)
            timeline.poll()

        self.lane.clone_run.side_effect = clone
        with patch.object(members, 'events', return_value=[]) as events:
            self.assertEqual(members.prod_clone_member_run(self.run, {'name': 'proof'}), [])
        self.assertEqual(timeline.mock_calls, [
            call.signal('app-prod', 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT),
            call.admit(),
            call.sh('gateway', 'test -f /run/capture.operation-41.ready'),
            call.signal('app-prod', 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT),
            call.poll(),
        ])
        self.assertEqual(events.call_args.args[1]['has'][2]['where'][0]['equals'], 'private-operation.41')
        self.assertEqual(events.call_args.args[1]['has'][3]['where'][1]['equals'], 'request-41')

    def test_resumes_the_executor_when_admission_or_ack_fails(self):
        self.lane.clone_run.side_effect = ProofFailure('admission failed')
        with self.assertRaisesRegex(ProofFailure, 'admission failed'):
            members.prod_clone_member_run(self.run, {'name': 'proof'})
        self.assertEqual(self.lane.systemctl.call_args.args[-2:], ('--signal=CONT', EXECUTOR_UNIT))

    def test_reads_member_state_and_files_and_checks_ids_on_retry(self):
        process = {'id': 42, 'name': 'clone-worker', 'status': 'failed', 'error_code': 'instance.clone_publication_failed',
                   'desired_state': 'stopped', 'source_definition_id': 'definition-one'}
        schedule = {'id': SCHEDULE, 'status': 'failed', 'error_code': process['error_code'], 'desired_timer_state': 'disabled',
                    'source_definition_id': 'definition-two'}
        self.lane.db.side_effect = [[process], [schedule], [{**process, 'id': 43}], [schedule]]
        self.assertEqual(members.prod_clone_member_facts(self.run, {'name': 'proof', 'command': '731'}), [])
        self.assertEqual(self.lane.guest.call_args.args[-7:], (
            'orbit-process-42-clone-worker.service', f'orbit-schedule-{SCHEDULE}.service', f'orbit-schedule-{SCHEDULE}.timer',
            '/home/orbit-app-12/.env', 42, SCHEDULE, '731',
        ))
        with self.assertRaisesRegex(ProofFailure, 'retry replaced the member records'):
            members.prod_clone_member_facts(self.run, {'name': 'proof', 'command': '732'})

    def test_refusal_uses_a_request_header_and_checks_member_rollback(self):
        answer = {'status': 409, 'request_id': 'request-42', 'body': {'error': {'code': 'instance.executor_unavailable'}}}
        self.lane.db.side_effect = [[{'instances': 1, 'operations': 0, 'routes': 0, 'processes': 0, 'schedules': 0}],
                                    [{'instances': 1, 'operations': 0, 'routes': 0, 'processes': 1, 'schedules': 0}]]
        with patch.object(members, 'reply_call', return_value=(answer, None)) as reply:
            self.assertEqual(members.prod_clone_member_refused(self.run, {'name': 'unavailable'}), ['refused clone recorded state'])
        self.assertEqual(reply.call_args.args[3]['path'], '/api/v1/instances/19/clone')
        self.assertEqual(self.lane.set_family.call_args_list, [call('host', False), call('host', True)])

    def test_refusal_uses_the_mcp_tool_and_cli_command(self):
        counts = {'activities': 1, 'operations': 2, 'instances': 1, 'routes': 0, 'processes': 0, 'schedules': 0}
        self.lane.db.return_value = [counts]
        with patch.object(members, 'mcp', return_value=[]) as mcp, patch.object(members, 'cli', return_value=[]) as cli:
            for caller in ('mcp', 'cli'):
                self.assertEqual(members.prod_clone_member_refused(self.run, {'name': 'unavailable', 'caller': caller}), [])
        self.assertEqual(mcp.call_args.args[1]['arguments']['candidate'], 19)
        self.assertEqual(mcp.call_args.args[1]['expect']['json'], [{'path': 'status', 'equals': 409}])
        self.assertEqual(cli.call_args.args[1]['run'][:4], ['instance:clone', 19, 4, 'unavailable'])
        self.assertEqual(self.lane.set_family.call_args_list, [call('host', False), call('host', True)] * 2)

    def test_directory_conflict_checks_both_untouched_foreign_path_and_absent_sibling(self):
        with patch.object(members, 'member_identity', return_value=({'id': 42}, {'id': SCHEDULE})):
            self.lane.guest.side_effect = ['', 'symlink\nabsent\nowned aside', 'symlink\nabsent\nchanged aside', 'symlink\nrestored\nowned aside']
            params = {'name': 'proof', 'kind': 'symlink'}
            members.prod_clone_member_conflict(self.run, {**params, 'phase': 'plant'})
            with self.assertRaisesRegex(ProofFailure, 'changed member paths'):
                members.prod_clone_member_conflict(self.run, {**params, 'phase': 'check'})
            with self.assertRaisesRegex(ProofFailure, 'isolated sibling timer is present'):
                members.prod_clone_member_conflict(self.run, {**params, 'phase': 'check'})

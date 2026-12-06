"""The sleep proof's helper protocol, fault cleanup and measured cutoff."""
import sys
import unittest
from pathlib import Path
from subprocess import CompletedProcess
from types import SimpleNamespace
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
from clone_lifecycle import ProofFailure  # noqa: E402
from step_ops import instance_sleep as sleep  # noqa: E402
from steps import Infra  # noqa: E402


class SleepProofTest(unittest.TestCase):
    def setUp(self):
        self.run = SimpleNamespace(event_capture='orbit', event_listener=object(), fleet=Mock())
        self.lane = SimpleNamespace(run=self.run, node='app-dev', node_id=2, renewed=12, systemctl=Mock(),
                                    gateway_app='/proof/apps/gateway', node_checkout='/proof', guest=Mock(return_value='absent'))
        self.run.clone_lane = self.lane

    def reply(self, body, status=0):
        self.run.fleet.sh.return_value = CompletedProcess([], status, stdout=body, stderr='')

    def test_reads_json_after_diagnostics_and_preserves_null_while_polling(self):
        self.reply('PHP diagnostic\n{"ok":true,"data":{"launch":24}}\n')
        self.assertEqual(sleep.case_input(self.lane, 'conn-restore', 12, 'absent'), {'launch': 24})
        node, command = self.run.fleet.sh.call_args.args
        self.assertEqual(node, 'gateway')
        self.assertIn('instance-sleep-fault.php conn-restore 12 absent', command)
        self.reply('{"ok":true,"data":null}\n')
        self.assertIsNone(sleep.case_input(self.lane, 'drop-receipt', 2, 24, 12))

    def test_keeps_error_envelopes_and_rejects_malformed_results(self):
        for body, status, message in [
            (b'partial output', 124, 'exit 124, no JSON result'),
            ('diagnostic\n[]', 0, 'no JSON result'),
            ('{"ok":true}', 0, 'invalid result data'),
            ('{"ok":true,"data":false}', 0, 'invalid result data'),
            ('{"ok":false,"error":"schedule.target_unsupported"}', 1, 'schedule.target_unsupported'),
        ]:
            with self.subTest(body=body):
                self.reply(body, status)
                with self.assertRaisesRegex(Infra, message):
                    sleep.case_input(self.lane, 'container-timer', 12)

    def test_lost_receipt_keeps_delivery_paused_through_journal_settlement(self):
        timeline = Mock()
        self.lane.admitted = Mock(return_value={'id': 42})
        self.lane.terminal = timeline.terminal
        original = self.run.event_listener

        def subscribe(run, channel):
            timeline.subscribe(channel)
            run.event_capture, run.event_listener = 'private', object()

        with patch.object(sleep, 'consumer', timeline.consumer), patch.object(sleep, 'case_input', timeline.helper), \
                patch.object(sleep, 'check_sleep_hold', timeline.hold), patch.object(sleep, 'subscribe_events', side_effect=subscribe), \
                patch.object(sleep, 'events', return_value=[]) as events, patch.object(sleep, 'facts', return_value=[]) as facts:
            timeline.helper.return_value = {'kept': False, 'line': {'status': 'done'}}
            self.assertEqual(sleep.sleep_receipt_fault(self.run, {'fault': 'drop'}), [])
        self.assertEqual(timeline.mock_calls, [
            call.consumer(self.lane, 'pause', 'receipts'),
            call.helper(self.lane, 'drop-receipt', 2, 42, 12),
            call.subscribe('private-operation.42'),
            call.hold(self.lane, 'instances/12/sleep', 42, 'drop'),
            call.terminal(42, seconds=150),
            call.consumer(self.lane, 'resume', 'receipts'),
        ])
        self.assertEqual(events.call_args.args[1]['has'][0]['event'], 'operation.updated')
        self.assertEqual(facts.call_args.args[2]['operation'], 42)
        self.assertEqual(self.run.event_capture, 'orbit')
        self.assertIs(self.run.event_listener, original)

    def test_expired_order_resumes_executor_and_consumer_when_recovery_fails(self):
        self.lane.admitted = Mock(return_value={'id': 42})
        self.lane.db = Mock(return_value=[{'resend_at_ms': None}])

        def observe(read, message, *_args, **_kwargs):
            if 'signed order' in message:
                return read()
            self.assertIsNone(read())
            raise ProofFailure(message)

        with patch.object(sleep, 'consumer') as consumer, patch.object(sleep, 'case_input', return_value={
            'line': {'expires_ms': 10_000},
        }), patch.object(sleep, 'wait_for', side_effect=observe):
            with self.assertRaisesRegex(ProofFailure, 'did not leave a recovery deadline'):
                sleep.sleep_receipt_fault(self.run, {'fault': 'expire'})
        unit = 'orbit-executor.service'
        self.assertEqual(self.lane.systemctl.call_args_list, [
            call('app-dev', 'kill', '--kill-whom=main', '--signal=STOP', unit),
            call('app-dev', 'kill', '--kill-whom=main', '--signal=CONT', unit),
        ])
        self.assertEqual(consumer.call_args_list, [call(self.lane, 'pause', 'orders'), call(self.lane, 'resume', 'orders')])

    def test_nested_btrfs_fixture_retries_the_same_default_with_the_directory_layout(self):
        self.lane.guest.side_effect = ['{"driver":"btrfs"}', '', '']
        self.lane.project = 15
        self.lane.admitted = Mock(return_value={'id': 42, 'target_id': 12})
        self.lane.terminal = Mock(return_value={
            'error_code': 'instance.container_container_failed',
            'failed_step': 'container', 'result': {'recovery': {'state': 'retained_for_retry'}},
        })
        self.lane.instance = Mock(return_value=12)
        self.lane.record = Mock()
        with patch.object(sleep, 'case_input', return_value={'instance': 12}) as helper:
            self.assertEqual(sleep.SleepLane.nested_default(self.lane), 12)
        helper.assert_called_once_with(self.lane, 'legacy-nested-default', 12, 42)
        self.lane.instance.assert_called_once_with('default', seed=True)

    def test_routed_fixture_uses_the_route_from_instance_creation(self):
        self.lane.db = Mock(return_value=[{'domain': 'renewed.proof.test'}])
        with patch.object(sleep, 'facts', return_value=[]) as facts:
            self.assertEqual(sleep.sleep_route(self.run, {}), [])
        facts.assert_called_once_with(self.run, {}, {'domain': 'renewed.proof.test'})
        query = self.lane.db.call_args.args[0]
        self.assertIn('route_targets.instance_id=12', query)
        self.assertIn('routes.sites_published=1', query)

    def test_node_refusal_uses_the_agent_ca(self):
        self.lane.db = Mock(return_value=[{'n': 0}])
        self.run.evidence_text = Mock()
        refused = {'status': 403, 'body': {'error': {'code': 'node_access.required'}}, 'request_id': 'request'}
        with patch.object(sleep, 'api_from', return_value=refused) as api_from:
            self.assertEqual(sleep.sleep_refusal(self.run, {'code': 'node_access.required', 'as': 'app-prod'}), [])
        api_from.assert_called_once_with(self.run, 'app-prod', {
            'method': 'POST', 'path': '/api/v1/instances/12/sleep', 'headers': {}, 'ca': '/etc/orbit/agent/ca.pem',
        })

    def test_expired_order_waits_for_the_recovery_deadline(self):
        expiry = 9_000
        first = {'first_order_expires_ms': expiry, 'sends': 1, 'first_sent_ms': 1000,
                 'resend_ms': 90_000, 'resend_at_ms': 91_000}
        recovered = {**first, 'resend_at_ms': 105_000}
        self.lane.admitted = Mock(return_value={'id': 42})
        self.lane.db = Mock(side_effect=[[first], [recovered]])
        self.lane.terminal = Mock(return_value={'error_code': 'engine.order_not_run'})

        def observe(read, message, *_args, **_kwargs):
            if 'signed order' in message:
                return read()
            self.assertIsNone(read())
            return read()

        with patch.object(sleep, 'consumer'), patch.object(sleep, 'case_input', return_value={
            'line': {'expires_ms': expiry},
        }), patch.object(sleep, 'wait_for', side_effect=observe), patch.object(sleep, 'check_sleep_hold'), \
                patch.object(sleep, 'facts', return_value=[]) as facts:
            self.assertEqual(sleep.sleep_receipt_fault(self.run, {'fault': 'expire'}), [])
        self.assertEqual(facts.call_args.args[2]['observation'], recovered)
        self.lane.terminal.assert_called_once_with(42, expect='failed', seconds=45)

    def test_idle_sweep_restarts_timer_and_reports_refusal_reason(self):
        self.reply('')
        self.lane.terminal = Mock()
        with patch.object(sleep, 'case_input', return_value={
            'operation': None, 'initial_reason': 'watching', 'reason': 't3_unreadable',
        }):
            with self.assertRaisesRegex(ProofFailure, 'watching, t3_unreadable'):
                sleep.sleep_idle_sweep(self.run, {})
        self.lane.terminal.assert_not_called()
        self.assertEqual(self.lane.systemctl.call_args_list, [
            call('gateway', 'stop', 'orbit-runtime-hibernator.timer'),
            call('gateway', 'stop', 'orbit-runtime-hibernator.service'),
            call('gateway', 'start', 'orbit-runtime-hibernator.timer'),
        ])

    def test_measured_cutoff_includes_exactly_32_mib_in_frozen_outcome(self):
        cutoff = 32 << 20
        frozen = {'operation': {'residual_anon_bytes': cutoff, 'sleep': 'frozen'}, 'pid': 24, 'freeze': '1'}
        stopped = {'operation': {'residual_anon_bytes': cutoff + 1, 'sleep': 'stopped', 'prepared': 'skipped'},
                   'status': 'Stopped', 'pid': 0}
        sleep.measured_outcome(frozen, 24)
        sleep.measured_outcome(stopped, 24)
        frozen['operation']['residual_anon_bytes'] += 1
        with self.assertRaisesRegex(ProofFailure, 'guest did not stop'):
            sleep.measured_outcome(frozen, 24)

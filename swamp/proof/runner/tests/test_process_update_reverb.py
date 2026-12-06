"""Check the private Reverb subscription gate for fast Process updates."""
import shlex
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import steps
from fakes import completed
from step_ops.process_update import process_operation_subscription


class ProcessOperationSubscriptionTest(unittest.TestCase):
    def test_waits_for_the_operation_specific_marker(self):
        run = self.run_for_wait(0)

        self.assertEqual(process_operation_subscription(run, {'operation': 23}), [])

        call = run.fleet.sh.call_args_list[1]
        argv = shlex.split(call.args[1])
        self.assertEqual(call.args[0], 'gateway')
        self.assertEqual(argv[:4], ['timeout', '15', 'sh', '-c'])
        self.assertIn('until test -f "$1"', argv[4])
        self.assertEqual(argv[-1], '/tmp/process update.jsonl.operation-23.ready')
        self.assertEqual(call.kwargs['timeout'], 20)

    def test_times_out_without_treating_the_global_subscription_as_ready(self):
        run = self.run_for_wait(124)

        with self.assertRaisesRegex(steps.Infra, r'private-operation\.23 .* ready in 15 seconds'):
            process_operation_subscription(run, {'operation': '23'})

        self.assertEqual(run.fleet.sh.call_count, 3)

    def run_for_wait(self, code):
        capture = '/tmp/process update.jsonl'
        sh = Mock(side_effect=[completed(code=1), completed(code=code), completed(code=1)])
        return SimpleNamespace(event_capture=capture, fleet=SimpleNamespace(sh=sh))

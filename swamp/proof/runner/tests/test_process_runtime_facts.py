"""Verify the systemd facts exposed to Process proofs."""
import json
import shlex
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import runner
import spec
from fakes import FakeFleet, completed
from step_ops.process_update import process_runtime_facts


class ProcessRuntimeFactsTest(unittest.TestCase):
    def test_reads_systemd_sub_state_with_the_other_unit_properties(self):
        with tempfile.TemporaryDirectory() as directory:
            run = runner.Run(FakeFleet(), spec.Spec('process:destroy', 'process/destroy', 'app-dev', [], [], []), directory)
            unit = 'orbit-process-23-proof.service'
            run.fleet.sh = Mock(side_effect=[
                completed(out='LoadState=not-found\nActiveState=inactive\nSubState=dead\n'),
                completed(code=1),
            ])

            failures = process_runtime_facts(run, {
                'on': 'app-dev', 'runtime': 'systemd', 'name': unit,
                'expect': [{'path': 'state', 'equals': 'inactive'}, {'path': 'sub_state', 'equals': 'dead'}],
            })

            self.assertEqual(failures, [])
            reads = [shlex.split(call.args[1]) for call in run.fleet.sh.call_args_list
                     if call.args[1].startswith('systemctl show ')]
            self.assertEqual(len(reads), 1)
            self.assertIn('--property=SubState', reads[0])
            self.assertEqual(reads[0][-2:], ['--', unit])
            receipt, = Path(directory).glob('process-runtime-*.json')
            self.assertEqual(json.loads(receipt.read_text())['sub_state'], 'dead')

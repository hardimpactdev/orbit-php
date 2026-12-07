"""Verify the scoped inputs for the missing-account and timeout cases."""
import json
import sqlite3
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from fakes import completed
from step_ops import process_update
from steps import Infra


class ProcessUpdateFaultsTest(unittest.TestCase):
    def test_account_fixture_requires_getent_to_report_a_missing_key(self):
        run = SimpleNamespace(fleet=SimpleNamespace(sh=Mock(return_value=completed(code=2))))
        args = {'on': 'app-dev', 'user': 'proof-update-missing'}
        with patch.object(process_update, 'nodes_of', return_value=['app-dev']):
            self.assertEqual(process_update.process_account_absent(run, args), [])
            run.fleet.sh.assert_called_once_with('app-dev', 'getent passwd proof-update-missing', timeout=10)
            run.fleet.sh.return_value = completed(code=0)
            with self.assertRaisesRegex(Infra, 'expected an absent account'):
                process_update.process_account_absent(run, args)

    def test_expiry_touches_only_the_queued_timeout_fixture(self):
        db = sqlite3.connect(':memory:')
        self.addCleanup(db.close)
        db.row_factory = sqlite3.Row
        db.executescript("""
            CREATE TABLE processes (id INTEGER PRIMARY KEY, name TEXT);
            CREATE TABLE operations (
                id INTEGER PRIMARY KEY, target_id INTEGER, target_type TEXT, kind TEXT, status TEXT, state TEXT
            );
            INSERT INTO processes VALUES (10, 'proof-update-timeout'), (11, 'other');
        """)
        state = json.dumps({'engine': {'owner': 'rust', 'start_pending': True, 'admitted_ms': 100, 'deadline_ms': 200}})
        db.executemany('INSERT INTO operations VALUES (?, ?, ?, ?, ?, ?)', [
            (20, 10, 'process', 'process.update', 'queued', state),
            (21, 10, 'process', 'process.update', 'running', state),
            (22, 11, 'process', 'process.update', 'queued', state),
            (23, 10, 'process', 'process.update', 'queued', state),
        ])
        run = object()

        def execute(_, sql):
            return [dict(row) for row in db.execute(sql)]

        with patch.object(process_update, 'gateway_rows', side_effect=execute):
            self.assertEqual(process_update.process_expire_update(run, {'operation': 20, 'process': 10}), [])
            for operation, process in ((20, 10), (21, 10), (22, 11), (23, 11)):
                with self.subTest(operation=operation, process=process):
                    with self.assertRaisesRegex(Infra, 'queued, undispatched timeout fixture'):
                        process_update.process_expire_update(run, {'operation': operation, 'process': process})

        self.assertEqual(
            [tuple(row) for row in db.execute("SELECT id, json_extract(state, '$.engine.deadline_ms') FROM operations ORDER BY id")],
            [(20, 100), (21, 200), (22, 200), (23, 200)],
        )

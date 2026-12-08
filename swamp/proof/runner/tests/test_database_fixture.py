"""The managed database fixture of the base preparation (fleet.py `database_fixture`): app-dev enrolled by its own converge, servers made
only when missing, through the API."""
import contextlib
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fleet as fleet_module  # noqa: E402

NODES = {'gateway': {'instance': 'nested-gateway', 'node_id': 1}, 'app-dev': {'instance': 'nested-app-dev', 'node_id': 3},
         'app-prod': {'instance': 'nested-app-prod', 'node_id': 4}}


class FakeApi(fleet_module.Fleet):
    def __init__(self, rows, made_status='succeeded', converge=None):
        super().__init__(NODES)
        self.rows = rows
        self.made_status = made_status
        self.requests = []
        self.converge = converge or {'rc': 0, 'json': {'status': 'succeeded'}, 'stdout': '', 'stderr': ''}
        self.calls = []

    def cli(self, args, timeout=None, form='json', node=None):
        self.calls.append(list(args))
        return self.converge

    def api(self, request, timeout=240):
        self.requests.append(request)
        if request['method'] == 'GET':
            return {'status': 200, 'body': {'data': self.rows}}
        return {'status': 202, 'body': {'data': {'id': 7}}, 'operation': {'status': self.made_status, 'error_code': None}}


class RecordingApi(FakeApi):
    """Records the enrollment converge among the guest commands `guest` records."""
    def __init__(self, events, timeout=False):
        super().__init__([])
        self.events = events
        self.timeout = timeout

    def cli(self, args, timeout=None, form='json', node=None):
        self.events.append('converge')
        if self.timeout:
            raise subprocess.TimeoutExpired(args, 600)
        return super().cli(args, timeout, form, node)


@contextlib.contextmanager
def guest(events=None, env_changed=True):
    """The nested Gateway commands of the enrollment, recorded by what they do, never run: `env_changed` is whether the proof key's pin
    changed the `.env`."""
    events = [] if events is None else events

    def must(argv, what, timeout=120, **kwargs):
        command = ' '.join(argv)
        name = ('keep-env' if 'install -d' in command else 'restore-env' if 'cat "$1" > "$2"; rm' in command
                else 'compare-env' if ' cmp ' in command else 'drop-kept-env' if ' rm -rf ' in command
                else 'clear-config' if 'config:clear' in command else 'restart-horizon' if 'orbit-gateway-horizon' in command else command)
        events.append(name)
        code = (1 if env_changed else 0) if name == 'compare-env' else 0
        return subprocess.CompletedProcess(argv, code, '', '')

    def order(request, what):
        events.append(request['mode'])
        return {'public_key': 'p' * 44, 'changed': env_changed}

    with patch.object(fleet_module.Fleet, 'must', side_effect=must), patch.object(fleet_module, 'executor_order', side_effect=order), \
            patch.object(fleet_module, 'preparation_event'):
        yield events


def server(slug, driver, status='active', node_id=3):
    return {'slug': slug, 'driver': driver, 'node_id': node_id, 'status': status}


class DatabaseFixtureTest(unittest.TestCase):
    def test_only_missing_servers_are_made_through_the_api_and_followed(self):
        fleet = FakeApi([server('proof-pgsql', 'pgsql')])
        fleet_module.database_servers(fleet)
        posts = [request for request in fleet.requests if request['method'] == 'POST']
        self.assertEqual([post['body'] for post in posts], [{'slug': 'proof-mysql', 'node_id': 3, 'driver': 'mysql'}])
        self.assertEqual((posts[0]['path'], posts[0]['follow']), ('/api/v1/database-servers', 'data.id'))

    def test_a_held_server_of_another_shape_or_a_failed_create_stops_the_setup(self):
        for rows, status in (([server('proof-pgsql', 'mysql'), server('proof-mysql', 'mysql')], 'succeeded'),
                             ([server('proof-pgsql', 'pgsql', status='failed')], 'succeeded'),
                             ([server('proof-pgsql', 'pgsql')], 'failed')):
            with self.subTest(rows=rows, status=status), self.assertRaises(fleet_module.FleetError):
                fleet_module.database_servers(FakeApi(rows, status))

    def test_the_base_is_ready_only_with_the_recipient_and_both_servers_active_on_app_dev(self):
        both = [server('proof-pgsql', 'pgsql'), server('proof-mysql', 'mysql')]
        with patch.object(fleet_module, 'database_recipient', return_value='k' * 44):
            self.assertTrue(fleet_module.database_fixture_ready(FakeApi(both)))
            for rows in (both[:1], [both[0], server('proof-mysql', 'mysql', node_id=4)], [both[0], server('proof-mysql', 'mysql', 'provisioning')]):
                with self.subTest(rows=rows):
                    self.assertFalse(fleet_module.database_fixture_ready(FakeApi(rows)))
        with patch.object(fleet_module, 'database_recipient', return_value=None):
            self.assertFalse(fleet_module.database_fixture_ready(FakeApi(both)))

    def test_enrollment_is_a_base_converge_of_app_dev_only_when_no_recipient_is_recorded(self):
        fleet = FakeApi([])
        with patch.object(fleet_module, 'database_recipient', return_value='k' * 44):
            fleet_module.database_enroll(fleet)
        self.assertEqual(fleet.calls, [])
        with patch.object(fleet_module, 'database_recipient', side_effect=[None, 'k' * 44]), guest():
            fleet_module.database_enroll(fleet)
        self.assertEqual(fleet.calls, [['node:converge', '3', '--base']])

    def test_the_enrollment_converge_runs_with_the_proof_key_pinned_and_the_base_env_put_back_after(self):
        # A base pins no executor key: without the proof key the converge plans executor.keys_missing and reports no recipient.
        fleet = RecordingApi(events := [])
        with patch.object(fleet_module, 'database_recipient', side_effect=[None, 'k' * 44]), guest(events, env_changed=True):
            fleet_module.database_enroll(fleet)
        converge = events.index('converge')
        self.assertIn('key', events[:converge])
        self.assertLess(events.index('keep-env'), events.index('key'))
        self.assertIn('restart-horizon', events[events.index('key'):converge])
        self.assertIn('restore-env', events[converge:])
        self.assertIn('restart-horizon', events[events.index('restore-env'):])

    def test_a_key_the_base_already_pins_is_left_as_it_is(self):
        fleet = RecordingApi(events := [])
        with patch.object(fleet_module, 'database_recipient', side_effect=[None, 'k' * 44]), guest(events, env_changed=False):
            fleet_module.database_enroll(fleet)
        self.assertNotIn('restore-env', events)
        self.assertNotIn('restart-horizon', events)
        self.assertIn('drop-kept-env', events)

    def test_the_base_env_is_put_back_when_the_converge_times_out(self):
        fleet = RecordingApi(events := [], timeout=True)
        with patch.object(fleet_module, 'database_recipient', return_value=None), guest(events, env_changed=True), \
                self.assertRaises(fleet_module.FleetError):
            fleet_module.database_enroll(fleet)
        self.assertIn('restore-env', events[events.index('converge'):])

    def test_a_failed_converge_or_one_that_records_no_recipient_stops_the_setup(self):
        failed = {'rc': 1, 'json': {'status': 'failed'}, 'stdout': '', 'stderr': 'boom'}
        for converge, recorded in ((failed, [None, None]), (None, [None, None])):
            with self.subTest(converge=converge), self.assertRaises(fleet_module.FleetError), \
                    patch.object(fleet_module, 'database_recipient', side_effect=recorded), guest():
                fleet_module.database_enroll(FakeApi([], converge=converge))

    def test_the_rust_gateway_restarts_only_when_the_env_changed(self):
        fleet = FakeApi([server('proof-pgsql', 'pgsql'), server('proof-mysql', 'mysql')])
        for changed, restarts in ((True, 2), (False, 0)):
            with self.subTest(changed=changed), \
                    patch.object(fleet_module, 'database_enroll') as enroll, \
                    patch.object(fleet_module, 'database_environment', return_value=changed) as environment, \
                    patch.object(fleet_module.Fleet, 'must') as must:
                fleet_module.database_fixture(fleet)
                enroll.assert_called_once_with(fleet)
                environment.assert_called_once_with()
                self.assertEqual(must.call_count, restarts)


if __name__ == '__main__':
    unittest.main()

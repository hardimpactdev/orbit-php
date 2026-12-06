"""Tests for the prep-only runner steps, with no live fleet."""
import contextlib
import io
import json
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))

import api_call
import spec
import steps
from step_ops import (
    instance_complete,
    instance_connection_environment,
    instance_fixture,
    instance_mail_update,
    instance_migrate_fixture,
    instance_node_service_detach,
    process_destroy,
    process_update,
)


def done(stdout='', returncode=0):
    return subprocess.CompletedProcess(['fixture'], returncode, stdout, '')


def fake_run(*answers):
    return SimpleNamespace(
        fleet=SimpleNamespace(nodes={'app-dev': {'node_id': 3}}, sh=Mock(side_effect=answers)),
        names={}, evidence_text=Mock(), calls=0, sleep=Mock(),
    )


class PrepFixtureTest(unittest.TestCase):
    def env_step(self, root, kind):
        return subprocess.run([sys.executable, '-I', '-c', process_destroy.ENV_SCRIPT, str(root), '42', kind],
                              check=False, capture_output=True, text=True, timeout=5)

    def test_digest_fixture_uses_no_environment_values_and_counts_links_separately(self):
        with tempfile.TemporaryDirectory() as home:
            root = Path(home)
            answer = self.env_step(root, 'historic-digest')
            self.assertEqual(json.loads(answer.stdout), {'present': True, 'digests': 1, 'other': 0})
            stale = root / '42' / ('0' * 64 + '.env')
            self.assertEqual(stale.read_bytes(), b'')
            stale.unlink()
            self.assertEqual(self.env_step(root, 'digest-link').returncode, 0)
            self.assertTrue(stale.is_symlink())
            self.assertEqual(json.loads(self.env_step(root, 'read').stdout), {'present': True, 'digests': 0, 'other': 1})

    def test_env_fixture_refuses_to_act_through_directory_link(self):
        with tempfile.TemporaryDirectory() as home:
            root = Path(home)
            outside = root / 'outside'
            outside.mkdir()
            (root / '42').symlink_to(outside, target_is_directory=True)
            self.assertNotEqual(self.env_step(root, 'historic-digest').returncode, 0)
            self.assertEqual(list(outside.iterdir()), [])

    def test_retired_fixture_copies_only_captured_product_unit(self):
        unit = '[Unit]\nX-Orbit-Process-ID=42\n'
        run = fake_run(done(unit), done(), done('[{"id":42}]'))
        args = {'on': 'app-dev', 'process': 42, 'name': 'proof-retired'}
        rows = [{'runtime': 'systemd', 'retired_runtime': None}, {'runtime': 'docker', 'retired_runtime': None}]
        with patch.object(process_destroy, 'owned_process', side_effect=rows):
            self.assertEqual(process_destroy.process_retired_fixture(run, {**args, 'action': 'capture'}), [])
            self.assertEqual(process_destroy.process_retired_fixture(run, {**args, 'action': 'restore'}), [])
        calls = run.fleet.sh.call_args_list
        self.assertEqual(calls[1].kwargs['stdin_text'], unit)
        self.assertIn("retired_runtime='systemd'", calls[2].kwargs['stdin_text'])
        self.assertEqual(run.process_retired_units, {})

    def test_docker_readback_retains_identity_and_volume_without_env(self):
        run = fake_run(done('Present=true\nId=abc\nVolume=proof-data\nHealth=healthy\nHealthcheck=true\n'))
        self.assertEqual(process_update.process_runtime_facts(run, {
            'on': 'app-dev', 'runtime': 'docker', 'name': 'proof-box', 'save': {'id': 'before'},
            'expect': [{'path': 'volumes', 'equals': ['proof-data']}, {'path': 'health', 'equals': 'healthy'}],
        }), [])
        self.assertEqual(run.names, {'before': 'abc'})
        self.assertNotIn('.Config.Env', run.fleet.sh.call_args.args[1])
        self.assertNotIn('.Config.Healthcheck.Test', run.fleet.sh.call_args.args[1])
        command = run.fleet.sh.call_args.args[1]
        self.assertIn('index .State "Health"', command)
        self.assertIn('index .Config "Healthcheck"', command)

    def test_missing_unit_is_a_fact_when_manager_reports_not_found(self):
        run = fake_run(done('LoadState=not-found\nMainPID=0\n', 1))
        self.assertEqual(process_update.process_runtime_facts(run, {
            'on': 'app-dev', 'runtime': 'systemd', 'name': 'proof-gone.service',
            'expect': [{'path': 'load_state', 'equals': 'not-found'}, {'path': 'main_pid', 'equals': 0}],
        }), [])

    def test_historical_dotenv_edit_only_touches_mail_assignment(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / '.env'
            path.write_bytes(b'KEEP=original\nMAIL_MAILER=log\n')
            answer = subprocess.run([sys.executable, '-I', '-c', instance_fixture.DOTENV_SCRIPT, str(path), 'missing-mailer'],
                                    check=False, capture_output=True, text=True, timeout=5)
            self.assertEqual(answer.returncode, 0)
            self.assertEqual(path.read_bytes(), b'KEEP=original\n')
            self.assertEqual(answer.stdout, '')

    def test_guest_target_rejects_mismatched_runtime_before_host_call(self):
        run = fake_run()
        with patch.object(instance_fixture, 'gateway_rows', return_value=[
            {'node_id': 3, 'incus_project': 'orbit-instances', 'container_name': 'instance-7'},
        ]), self.assertRaisesRegex(steps.Infra, 'canonical'):
            instance_fixture.guest_command(run, 6, ['true'])
        run.fleet.sh.assert_not_called()

    def test_guest_target_allows_canonical_nested_project(self):
        run = fake_run(done())
        with patch.object(instance_fixture, 'gateway_rows', return_value=[
            {'node_id': 3, 'incus_project': 'orbit-instances-nested', 'container_name': 'instance-6'},
        ]):
            instance_fixture.guest_command(run, 6, ['systemctl', 'is-system-running'])
        self.assertEqual(shlex.split(run.fleet.sh.call_args.args[1])[:6],
                         ['incus', 'exec', '--project', 'orbit-instances-nested', 'instance-6', '--'])

    def test_checkpoint_returns_failure_if_operation_already_settled(self):
        run = fake_run()
        with patch.object(instance_fixture, 'checkpoint_rows', return_value=[
            {'operation': 'succeeded', 'name': 'read', 'step': 'succeeded'},
        ]):
            failures = instance_fixture.fixture_operation_checkpoint(run, {'operation': 4, 'step': 'read'})
        self.assertIn('expected held', failures[0])
        run.sleep.assert_not_called()

    def test_checkpoint_accepts_sent_step_only_when_requested(self):
        run = fake_run()
        with patch.object(instance_fixture, 'checkpoint_rows', return_value=[
            {'operation': 'running', 'name': 'read', 'step': 'sent'},
        ]):
            self.assertEqual(instance_fixture.fixture_operation_checkpoint(run, {'operation': 4, 'step': 'read'}), [])

    def test_completion_retry_fixture_only_accepts_its_returned_id(self):
        run = fake_run()
        with patch.object(instance_complete, 'gateway_rows', return_value=[]) as sql:
            with self.assertRaisesRegex(steps.Infra, 'idle active product clone'):
                instance_complete.instance_completion_retry_fixture(run, {'instance': 41})
            self.assertIn("o.kind='instance.create'", sql.call_args.args[1])

    def test_missing_registration_fixture_removes_the_product_clones_own_row(self):
        run = fake_run()
        answers = [[{'id': 41}], [{'instance_id': 41}]]
        with patch.object(instance_complete, 'gateway_rows', side_effect=answers) as rows:
            self.assertEqual(instance_complete.instance_completion_retry_fixture(
                run, {'instance': 41, 'registration': 'missing'},
            ), [])
        self.assertIn('FROM conn_environments WHERE instance_id=41', rows.call_args.args[1])
        self.assertEqual(rows.call_count, 2)

    def test_nested_completion_fixture_converges_before_creating_the_default_and_copy(self):
        run = fake_run(done())
        lane = Mock()
        lane.prefix = 'proof-clones-ab1234cd'
        lane.gateway_app = '/home/orbit/orbit/apps/gateway'
        lane.node_id = 3
        lane.api.side_effect = [(201, {'id': 42}, None), (200, {}, None)]
        lane.admitted.return_value = {'id': 43}
        lane.instance.side_effect = [44, 45]
        with patch('conn_renew.RenewLane', return_value=lane):
            self.assertEqual(instance_complete.nested_completion_fixture(run, {'save': {'instance': 'instance'}}), [])
        self.assertEqual(run.names['instance'], 45)
        self.assertEqual(lane.api.call_args.args, ('PATCH', 'nodes/3', {'nested_fleet': True}))
        lane.admitted.assert_called_once_with('POST', 'nodes/3/converge', {'full': True}, 'nested-completion-host')
        self.assertEqual([call.args for call in lane.instance.call_args_list], [('default',), ('proof-complete-fleet',)])
        self.assertEqual(lane.instance.call_args_list[0].kwargs, {'seed': True})
        self.assertIn('UpdateProjectAction', run.fleet.sh.call_args.args[1])

    def test_completion_facts_saves_link_without_payload(self):
        run = fake_run()
        with patch.object(instance_complete, 'gateway_rows', return_value=[{'id': 42, 'kind': 'complete', 'status': 'succeeded'}]):
            self.assertEqual(instance_complete.instance_completion_facts(run, {
                'instance': 41, 'expect': [{'path': 'complete.status', 'equals': 'succeeded'}], 'save': {'complete.id': 'op'},
            }), [])
        self.assertEqual(run.names, {'op': 42})

    def test_mail_probe_only_accepts_product_ports(self):
        run = fake_run()
        with patch.object(instance_mail_update, 'guest_command') as command, self.assertRaisesRegex(steps.Infra, 'two Orbit mail ports'):
            instance_mail_update.mailpit_smtp(run, {'instance': 1, 'port': 22})
        command.assert_not_called()

    def test_mail_dnat_restore_uses_exact_rule_and_ordinal(self):
        run = fake_run(done('[4,["--dport","1025","--to-destination","172.17.0.2:1025"]]'), done())
        args = {'on': 'app-dev', 'process': 42}
        with patch.object(instance_mail_update, 'owned_process', return_value={'runtime': 'docker'}):
            self.assertEqual(instance_mail_update.mailpit_dnat_fault(run, {**args, 'action': 'install'}), [])
            self.assertEqual(instance_mail_update.mailpit_dnat_fault(run, {**args, 'action': 'clear'}), [])
        self.assertEqual(shlex.split(run.fleet.sh.call_args.args[1]),
                         ['iptables', '-w', '-t', 'nat', '-I', 'DOCKER', '4',
                          '--dport', '1025', '--to-destination', '172.17.0.2:1025'])

    def test_guest_listener_requires_transient_unit_to_own_expected_port(self):
        run = fake_run()
        with patch.object(instance_node_service_detach, 'guest_command', side_effect=[done(), done(returncode=1), done()]) as command:
            self.assertEqual(instance_node_service_detach.instance_guest_listener(run, {
                'instance': 12, 'port': 1025, 'family': 'v6', 'action': 'install',
            }), [])
        self.assertIn('--unit', command.call_args_list[0].args[2])
        self.assertIn('sport = :1025', command.call_args.args[2])
        run.sleep.assert_called_once()

    def test_guest_power_targets_only_resolved_runtime(self):
        run = fake_run(done())
        with patch.object(instance_node_service_detach, 'guest_target', return_value=('app-dev', 'orbit-instances', 'instance-12')):
            self.assertEqual(instance_node_service_detach.instance_guest_power_fixture(run, {'instance': 12, 'state': 'stop'}), [])
        self.assertEqual(run.fleet.sh.call_args.args[1], 'incus stop --project orbit-instances instance-12 --timeout 30')


    def test_fixture_jobs_plan_every_case_as_standalone_http_or_runner_setup(self):
        fixture_dir = Path(__file__).parent / 'fixtures' / 'prep'
        cases_files = sorted(fixture_dir.glob('*.yaml'))
        self.assertEqual(len(cases_files), 6)
        for file in cases_files:
            with self.subTest(file=file.name):
                planned = spec.load(file, Path(__file__).resolve().parents[2] / 'batches.yaml')
                self.assertGreater(len(planned.cases), 1)
                self.assertFalse(planned.waiting)
                for case in planned.cases:
                    self.assertTrue(case.setup, case.id)
                    self.assertNotIn('cli', [step.name for step in spec.case_steps(case)])
                    for step in case.setup:
                        if step.name == 'env_host_fixture':
                            self.assertRegex(step.args['name'], r'^[a-z]+$')

    def test_guest_probe_distinguishes_closed_socket_from_missing_guest(self):
        run = fake_run()
        args = {'instance': 1, 'port': 18483, 'host': '127.0.0.1', 'expect': 'closed'}
        with patch.object(instance_node_service_detach, 'guest_command', side_effect=[done('closed'), done(returncode=1)]):
            self.assertEqual(instance_node_service_detach.instance_guest_tcp(run, args), [])
            with self.assertRaisesRegex(steps.Infra, 'failed to run'):
                instance_node_service_detach.instance_guest_tcp(run, args)

    def test_guest_displace_uses_recorded_project_for_both_calls(self):
        run = fake_run(done(), done())
        with patch.object(instance_node_service_detach, 'guest_target',
                          return_value=('app-dev', 'orbit-instances', 'instance-12')):
            self.assertEqual(instance_node_service_detach.instance_guest_move_fixture(
                run, {'instance': 12, 'action': 'displace'}), [])
        calls = [call.args[1] for call in run.fleet.sh.call_args_list]
        self.assertEqual(calls, ['incus --project orbit-instances stop instance-12 --timeout 30',
                                 'incus --project orbit-instances rename instance-12 proof-displaced-instance-12'])

    def test_guest_restore_renames_then_uses_plain_incus_start(self):
        run = fake_run(done(), done(), done())
        with patch.object(instance_node_service_detach, 'guest_target',
                          return_value=('app-dev', 'orbit-instances', 'instance-12')):
            self.assertEqual(instance_node_service_detach.instance_guest_move_fixture(
                run, {'instance': 12, 'action': 'restore'}), [])
            self.assertEqual(instance_node_service_detach.instance_guest_power_fixture(
                run, {'instance': 12, 'state': 'start'}), [])
        calls = [call.args[1] for call in run.fleet.sh.call_args_list]
        self.assertEqual(calls, ['incus --project orbit-instances rename proof-displaced-instance-12 instance-12',
                                 'incus --project orbit-instances start instance-12',
                                 'incus start --project orbit-instances instance-12'])

    def test_service_unit_fault_stops_and_replaces_exact_owned_socket(self):
        run = fake_run()
        with patch.object(instance_node_service_detach, 'guest_command') as command:
            self.assertEqual(instance_node_service_detach.instance_node_service_outside_fixture(
                run, {'instance': 12, 'port': 18483, 'kind': 'unit'}), [])
        self.assertIn('orbit-node-service-18483.socket', command.call_args_list[1].args[2])
        self.assertIn('ListenStream=127.0.0.1:18483', command.call_args.kwargs['stdin'])

    def test_refresh_fault_checks_web_unit_before_install(self):
        run = fake_run()
        with patch.object(instance_fixture, 'guest_command') as command:
            self.assertEqual(instance_fixture.instance_guest_refresh_fault(run, {'instance': 12, 'action': 'install'}), [])
        self.assertEqual(command.call_args_list[0].args[2],
                         ['systemctl', 'is-active', '--quiet', 'orbit-frankenphp.service'])
        self.assertIn('ExecStartPre=/bin/false', command.call_args.kwargs['stdin'])

    def test_reservation_wait_does_not_read_pairing(self):
        run = fake_run()
        replies = [[{'state': 'open', 'create_status': 'running'}], [{'state': 'open', 'create_status': 'succeeded'}]]
        with patch.object(instance_complete, 'gateway_rows', side_effect=replies) as rows:
            self.assertEqual(instance_complete.conn_reservation_ready_fixture(
                run, {'reservation': 'bf64eb09-8280-4b79-b28f-786e7eff902e'}), [])
        for call in rows.call_args_list:
            self.assertIn('o.id=r.create_operation_id', call.args[1])
            self.assertNotIn('pairing', call.args[1])

    def test_migration_checkout_refuses_to_clone_unrelated_repository(self):
        run = fake_run()
        run.fleet.api = Mock(return_value={'status': 200, 'body': {'data': {
            'slug': 'webtest', 'repository_url': 'https://github.com/example/private.git', 'default_branch': 'main',
        }}})
        with patch.object(instance_migrate_fixture, 'env_host_fixture') as plant, self.assertRaisesRegex(steps.Infra, 'public Laravel'):
            instance_migrate_fixture.historical_migration_checkout(
                run, {'project': 2, 'name': 'demo', 'save': {'instance': 'instance'}})
        plant.assert_not_called()

    def test_mail_reserved_setting_is_isolated_to_policy_probe(self):
        run = fake_run(done('instance.dev_band_reserved'))
        self.assertEqual(instance_mail_update.mailpit_reserved_config_fixture(run, {'instance': 12}), [])
        argv = run.fleet.sh.call_args.args[1]
        self.assertIn("config()->set", argv)
        self.assertNotIn('systemctl', argv)
        self.assertNotIn('.env', argv)

    def test_unread_reply_never_records_response_or_operation_payload(self):
        run = fake_run()
        run.fleet.api = Mock(return_value={'status': 202, 'body': {'data': {'id': 42}}})
        with patch.object(process_update, 'owned_process'):
            self.assertEqual(process_update.process_unread_reply(run, {
                'on': 'app-dev', 'process': 41, 'name': 'proof-unread', 'method': 'DELETE', 'key': 'prep-drop-reply',
            }), [])
        self.assertIsNone(run.fleet.api.call_args.args[0]['follow'])
        self.assertEqual(run.names, {})
        run.evidence_text.assert_not_called()

    def test_image_readback_reports_tags_and_digests_without_pulling(self):
        run = fake_run(done('busybox 1.36 sha256:digest\nvalkey/valkey 8.1 <none>\n'))
        self.assertEqual(process_update.process_image_fixture_facts(run, {
            'on': 'app-dev', 'images': ['busybox@sha256:digest', 'valkey/valkey:8.1', 'valkey/valkey:8.0'],
        }), [])
        _, content = run.evidence_text.call_args.args
        self.assertEqual(json.loads(content), {
            'busybox@sha256:digest': True, 'valkey/valkey:8.1': True, 'valkey/valkey:8.0': False,
        })
        self.assertNotIn('pull', run.fleet.sh.call_args.args[1])


    def test_environment_drift_writes_only_key_on_admitted_fixture(self):
        run = fake_run()
        with patch.object(instance_connection_environment, 'gateway_rows',
                          return_value=[{'env_key': 'PROOF_DRIFT'}]) as sql:
            self.assertEqual(instance_connection_environment.instance_env_key_drift(
                run, {'instance': 41, 'operation': 42}), [])
        text = sql.call_args.args[1]
        self.assertIn("SET env_key='PROOF_DRIFT'", text)
        self.assertIn("kind='instance.connection_environment'", text)
        self.assertNotIn('env_value=', text)

    def test_partial_withdrawal_checks_product_marker_before_unlinking(self):
        run = fake_run()
        with patch.object(instance_node_service_detach, 'guest_command') as command:
            self.assertEqual(instance_node_service_detach.instance_node_service_outside_fixture(
                run, {'instance': 12, 'port': 18483, 'kind': 'partial-withdrawal'}), [])
        argv = command.call_args.args[2]
        self.assertLess(argv[2].index('grep -qxF'), argv[2].index('rm --'))
        self.assertIn('/etc/systemd/system/orbit-node-service-18483.socket', argv)


    def test_named_http_caller_gets_the_pinned_root_on_stdin_without_a_checkout(self):
        with tempfile.TemporaryDirectory() as home:
            root = Path(home)
            helper = root / 'tools/swamp-proof-guest/api_call.py'
            helper.parent.mkdir(parents=True)
            helper.write_text('print("proof helper")')
            ca = root / 'nested-ca.pem'
            ca.write_text('fixture CA')
            run = fake_run(done('{"status":403}'))
            run.fleet.nodes['app-prod'] = {'node_id': 4}
            with patch.object(steps.fleet_module, 'CHECKOUT', root), patch.object(steps.fleet_module, 'outer_ca', return_value=ca):
                result = steps.api_from(run, 'app-prod', {'method': 'DELETE', 'path': '/api/v1/processes/4'})
            args = run.fleet.sh.call_args
            self.assertEqual(result, {'status': 403})
            self.assertEqual(args.args[0], 'app-prod')
            self.assertEqual(shlex.split(args.args[1]), ['python3', '-I', '-c', 'print("proof helper")'])
            self.assertEqual(json.loads(args.kwargs['stdin_text']), {
                'method': 'DELETE', 'path': '/api/v1/processes/4', 'url': 'https://10.45.0.1', 'ca_pem': 'fixture CA',
            })

    def test_api_helper_uses_one_temporary_pin_for_reply_and_operation_poll(self):
        pin = 'fixture CA'
        request = {'method': 'POST', 'url': 'https://10.45.0.1', 'path': '/api/v1/processes',
                   'follow': 'data.id', 'ca_pem': pin}
        seen = []

        def exchange(_, ca, method, path, *_args):
            seen.append((Path(ca), method, path))
            self.assertEqual(Path(ca).read_text(), pin)
            payload = '{"data":{"id":17}}' if method == 'POST' else '{"data":{"status":"succeeded"}}'
            return (202 if method == 'POST' else 200), 'request-id', payload, 0.01

        out = io.StringIO()
        with patch.object(api_call.sys, 'stdin', io.StringIO(json.dumps(request))), patch.object(api_call, 'curl', exchange), contextlib.redirect_stdout(out):
            api_call.main()
        self.assertEqual(json.loads(out.getvalue())['operation']['status'], 'succeeded')
        self.assertEqual([method for _, method, _ in seen], ['POST', 'GET'])
        self.assertEqual(seen[0][0], seen[1][0])
        self.assertFalse(seen[0][0].exists())
        self.assertNotIn(pin, out.getvalue())

    def test_every_fixture_plan_exercises_its_app_prod_access_refusal(self):
        fixture_dir = Path(__file__).parent / 'fixtures' / 'prep'
        for file in sorted(fixture_dir.glob('*.yaml')):
            with self.subTest(file=file.name):
                planned = spec.load(file, Path(__file__).resolve().parents[2] / 'batches.yaml')
                access = [step for case in planned.cases for step in spec.case_steps(case)
                          if step.name == 'api' and step.args.get('as') == 'app-prod']
                self.assertEqual(len(access), 1)
                self.assertEqual(access[0].args['expect'], {'status': 403, 'code': 'node_access.required', 'request': 'none'})


    def test_guest_mail_readback_recognizes_product_quoted_smtp(self):
        script = ('import json, re, sys\n' + instance_fixture.MAIL_STATE
                  + '\nprint(json.dumps([mail_state([line.encode() for line in rows]) for rows in json.load(sys.stdin)]))')
        rows = [['MAIL_MAILER=smtp'], ['MAIL_MAILER="smtp"'], ["MAIL_MAILER='smtp'"],
                ['MAIL_MAILER="log"'], ['MAIL_MAILER=smtp', 'MAIL_MAILER="smtp"']]
        answer = subprocess.run([sys.executable, '-I', '-c', script], input=json.dumps(rows),
                                check=True, capture_output=True, text=True, timeout=5)
        self.assertEqual(json.loads(answer.stdout), ['smtp', 'smtp', 'smtp', 'other', 'ambiguous'])


if __name__ == '__main__':
    unittest.main()

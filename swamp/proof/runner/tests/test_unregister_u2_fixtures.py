"""Tests for the routed unregister fixtures."""
import json
import subprocess
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'runner'))
sys.path.insert(0, str(ROOT.parent / 'tools/swamp-proof-guest'))

import spec  # noqa: E402
import steps  # noqa: E402
from step_ops import instance_unregister_u2 as fixtures  # noqa: E402


class UnregisterU2FixtureTest(unittest.TestCase):
    def test_plan_covers_every_routed_fixture(self):
        path = ROOT / 'runner/tests/fixtures/prep/instance-unregister-u2.yaml'
        cases = spec.load(path, ROOT / 'batches.yaml')
        self.assertEqual(len(cases.cases), 14)
        self.assertTrue(all(case.setup for case in cases.cases))
        self.assertFalse(cases.waiting)
        by_id = {case.id: case for case in cases.cases}
        self.assertIs(by_id['private-local'].setup[0].args['pooled'], False)
        self.assertIs(by_id['pooled-sibling'].setup[0].args['pooled'], True)
        self.assertEqual(by_id['cluster-router'].setup[3].args['path'], 'clusters/${cluster}/router/${app-prod.id}')
        self.assertEqual(by_id['ingress-public'].setup[3].args['path'], 'clusters/${cluster}/router/${app-dev.id}')

    def test_cluster_activate_follows_the_operation_before_reading_the_cluster(self):
        run = SimpleNamespace(evidence_text=Mock())
        replies = [{'status': 202, 'body': {'data': {'id': 42}}},
                   {'status': 200, 'body': {'data': {'state': 'active'}}}]
        with (
            patch.object(fixtures.fleet, 'outer_ca', return_value='/tmp/proof-ca'),
            patch.object(fixtures.api_call, 'request_api', side_effect=replies) as call,
            patch.object(fixtures.api_call, 'follow', return_value=({'status': 'succeeded'}, None)) as follow,
        ):
            self.assertEqual(fixtures.unregister_route_cluster_activate(run, {'cluster': 9, 'key': 'u2-router'}), [])
        activation = call.call_args_list[0].args[0]
        self.assertEqual((activation['method'], activation['path']), ('POST', '/api/v1/clusters/9/activate'))
        self.assertEqual(activation['headers'], {'Idempotency-Key': 'u2-router'})
        self.assertEqual(follow.call_args.args[1], 42)
        self.assertEqual(follow.call_args.args[0]['ca'], '/tmp/proof-ca')
        self.assertEqual(call.call_args.args[0]['path'], '/api/v1/clusters/9')

    def test_cluster_activate_requires_durable_active_state_after_a_synchronous_reply(self):
        run = SimpleNamespace(evidence_text=Mock())
        replies = [{'status': 200, 'body': {'data': {'state': 'active'}}},
                   {'status': 200, 'body': {'data': {'state': 'inactive'}}}]
        with (
            patch.object(fixtures.fleet, 'outer_ca', return_value='/tmp/proof-ca'),
            patch.object(fixtures.api_call, 'request_api', side_effect=replies),
            patch.object(fixtures.api_call, 'follow') as follow,
        ):
            self.assertEqual(fixtures.unregister_route_cluster_activate(run, {'cluster': 9, 'key': 'u2-router'}),
                             ['Cluster 9 did not read back active'])
        follow.assert_not_called()

    def test_history_updates_only_the_product_route_and_its_checkout(self):
        answer = subprocess.CompletedProcess(['sqlite3'], 0, '[{"id":42}]', '')
        run = SimpleNamespace(fleet=SimpleNamespace(sh=Mock(return_value=answer)))
        self.assertEqual(fixtures.unregister_route_history(run, {
            'route': 42, 'checkout': 21, 'case': 'retained-placement', 'other_node': 4,
        }), [])
        sql = run.fleet.sh.call_args.kwargs['stdin_text']
        self.assertIn('transition_node_id=4', sql)
        self.assertIn("id=42 AND domain GLOB 'u2-*'", sql)
        self.assertIn('route_id=42 AND instance_id=21', sql)
        self.assertIn('count(*) FROM route_targets WHERE route_id=42)=1', sql)

    def test_public_history_requires_the_owned_private_cluster_route(self):
        answer = subprocess.CompletedProcess(['sqlite3'], 0, '[{"id":42}]', '')
        run = SimpleNamespace(fleet=SimpleNamespace(sh=Mock(return_value=answer)))
        self.assertEqual(fixtures.unregister_route_history(run, {
            'route': 42, 'checkout': 21, 'case': 'public-ingress',
        }), [])
        sql = run.fleet.sh.call_args.kwargs['stdin_text']
        self.assertIn("SET publication='public',replacement_step='public-activated'", sql)
        self.assertIn("AND publication='private' AND cluster_id IS NOT NULL AND node_id IS NULL", sql)

    def test_checkout_uses_public_project_and_records_the_observed_commit(self):
        project = {'status': 201, 'body': {'data': {'id': 42}}}
        run = SimpleNamespace(fleet=SimpleNamespace(api=Mock(side_effect=[project, {'status': 200}])), names={'target': 21})
        path = '/home/orbit/proof-env-ab1234cd-main'
        commit = 'a' * 40
        readback = {'checkout': path, 'repository': fixtures.SOURCE}
        with (
            patch.object(fixtures.steps, 'env_host_fixture', return_value=[]),
            patch.object(fixtures, 'guest', side_effect=[readback, {}]) as guest,
            patch.object(fixtures, 'host', return_value=commit),
            patch.object(fixtures, 'hashes', return_value='digest'),
        ):
            self.assertEqual(fixtures.unregister_route_checkout(run, {'name': 'main', 'save': 'target'}), [])
        self.assertEqual(run.env_project, 42)
        self.assertEqual(run.fleet.api.call_args_list[0].args[0]['body']['root'], 'public')
        self.assertEqual(run.fleet.api.call_args.args[0]['path'], '/api/v1/instances/21/environment/APP_NAME')
        guest.assert_called_with(run, 'finish-checkout', instance=21, commit=commit)
        self.assertEqual(run.names['target_path'], path)

    def test_pooled_checkout_requires_live_fpm_and_records_its_version(self):
        run = SimpleNamespace(names={'target': 21}, unregister_route_project=42,
                              fleet=SimpleNamespace(api=Mock(return_value={'status': 200})))
        commit = 'a' * 40
        readback = {'checkout': '/home/orbit/proof-env-ab1234cd-main', 'repository': fixtures.SOURCE}
        with (
            patch.object(fixtures.steps, 'env_host_fixture', return_value=[]),
            patch.object(fixtures, 'guest', side_effect=[readback, {}]) as guest,
            patch.object(fixtures, 'host', side_effect=[commit, '']) as host,
            patch.object(fixtures, 'hashes', return_value='digest'),
        ):
            self.assertEqual(fixtures.unregister_route_checkout(run, {'name': 'main', 'save': 'target', 'pooled': True}), [])
            host.assert_called_with(run, 'app-dev', 'systemctl is-active --quiet "php$1-fpm.service"', fixtures.SHARED_PHP)
            guest.assert_called_with(run, 'finish-checkout', instance=21, commit=commit, php_version=fixtures.SHARED_PHP)

    def test_pool_readback_checks_distinct_checkouts_and_sockets(self):
        run = SimpleNamespace(evidence_text=Mock())
        with patch.object(fixtures, 'host') as host:
            self.assertEqual(fixtures.unregister_route_shared_pools(run, {'first': 21, 'second': 22}), [])
            self.assertEqual(host.call_args.args[3:], (fixtures.SHARED_PHP, 21, 22))
            self.assertIn('test -S "/run/php/orbit-app-instance-$id.sock"', host.call_args.args[2])
            with self.assertRaisesRegex(steps.Infra, 'requires two checkouts'):
                fixtures.unregister_route_shared_pools(run, {'first': 21, 'second': 21})

    def test_route_busy_fixture_requires_an_open_update(self):
        run = SimpleNamespace(fleet=SimpleNamespace(api=Mock(side_effect=[
            {'status': 200, 'body': {'data': {'kind': 'route.update', 'status': 'running'}}},
            {'status': 200, 'body': {'data': {'kind': 'route.update', 'status': 'succeeded'}}},
        ])))
        self.assertEqual(fixtures.unregister_route_update_open(run, {'operation': 7}), [])
        self.assertEqual(fixtures.unregister_route_update_open(run, {'operation': 7}),
                         ['unregister Route update was not open: HTTP 200 state succeeded'])

    def test_lan_fixture_checks_the_exact_router_address(self):
        result = subprocess.CompletedProcess(['ufw'], 0, 'Status: active\n'
                                             '[ 1] 443/tcp ALLOW IN  10.23.2.3\n'
                                             '[ 2] 443/tcp ALLOW IN  10.23.2.30\n'
                                             '[ 3] 443/tcp ALLOW IN  10.23.2.3  # operator\n', '')
        run = SimpleNamespace(fleet=SimpleNamespace(sh=Mock(return_value=result)), evidence_text=Mock())
        with patch.object(fixtures.steps, 'nodes_of', return_value=['app-dev']):
            self.assertEqual(fixtures.unregister_route_lan_facts(run, {
                'on': 'app-dev', 'source': '10.23.2.3', 'present': True,
            }), [])
        self.assertEqual(json.loads(run.evidence_text.call_args.args[1]),
                         {'source': '10.23.2.3', 'rules': [
                             {'n': 1, 'to': '443/tcp', 'action': 'ALLOW', 'from': '10.23.2.3', 'comment': ''},
                         ]})

    def test_lan_fixture_records_the_live_address_through_node_update(self):
        reply = subprocess.CompletedProcess(['ip'], 0, '[{"addr_info":[{"local":"10.23.2.3"}]}]', '')
        answer = {'status': 200, 'body': {'data': {'lan_ip': '10.23.2.3'}}}
        run = SimpleNamespace(fleet=SimpleNamespace(sh=Mock(return_value=reply), api=Mock(return_value=answer),
                                                  nodes={'app-prod': {'node_id': 4}}))
        with patch.object(fixtures.steps, 'nodes_of', return_value=['app-prod']):
            self.assertEqual(fixtures.unregister_route_record_lan(run, {'on': 'app-prod'}), [])
        request = run.fleet.api.call_args.args[0]
        self.assertEqual((request['method'], request['path'], request['body']),
                         ('PATCH', '/api/v1/nodes/4', {'lan_ip': '10.23.2.3'}))


if __name__ == '__main__':
    unittest.main()

"""Case inputs for metrics:exporter:enable."""

import shlex

import registry
from steps import Infra, nodes_of


@registry.step('exporter_legacy_fpm_rules', ('setup',), {'on', 'source', 'address'}, set())
def exporter_legacy_fpm_rules(run, args):
    """Plant the exact FPM pair in the order Swamp inserted it."""
    node = nodes_of(run, 'exporter_legacy_fpm_rules', args['on'])[0]
    for action, source in [('deny', 'any'), ('allow', args['source'])]:
        command = shlex.join(['ufw', 'insert', '1', action, 'in', 'on', 'orbit', 'proto', 'tcp', 'from', source,
                              'to', args['address'], 'port', '9114', 'comment', f'orbit:metrics-service-fpm-{action}'])
        if run.fleet.sh(node, command).returncode:
            raise Infra(f'{node}: cannot plant the legacy FPM {action} rule')
    return []

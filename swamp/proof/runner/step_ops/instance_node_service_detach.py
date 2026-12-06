"""Live guest conflicts and reachability for the detach and mail fixtures."""
import re
import shlex

import registry
from steps import Infra

from step_ops.instance_fixture import guest_command, guest_target

LISTENER = r"""
import socket
import sys
import time

family, port = sys.argv[1:]
with socket.socket(socket.AF_INET6 if family == 'v6' else socket.AF_INET) as listener:
    if family == 'v6':
        listener.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
    listener.bind(('::1' if family == 'v6' else '127.0.0.1', int(port)))
    listener.listen()
    time.sleep(600)
"""

PROBE = r"""
import socket
import sys

try:
    with socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=3):
        print('open')
except OSError:
    print('closed')
"""


def fixture_port(value):
    if type(value) is not int or not (value in (1025, 2525) or 18000 <= value <= 18999):
        raise Infra('guest fixture port must be an Orbit mail port or a 18xxx test port')
    return str(value)


@registry.step('instance_guest_listener', ('setup', 'act'), {'instance', 'port', 'family', 'action'}, lock='global')
def instance_guest_listener(run, args):
    """A labelled outside TCP listener, with bounded lifetime and a readiness check."""
    port = fixture_port(args['port'])
    family, action = args['family'], args['action']
    if family not in ('v4', 'v6'):
        raise Infra('instance_guest_listener: family must be v4 or v6')
    instance = args['instance']
    unit = f'orbit-proof-listener-{family}-{port}.service'
    if action == 'clear':
        guest_command(run, instance, ['systemctl', 'stop', unit])
        return []
    if action != 'install':
        raise Infra('instance_guest_listener: action must be install or clear')
    guest_command(run, instance, ['systemd-run', '--quiet', '--collect', '--unit', unit,
                                  '--property=RuntimeMaxSec=600', '/usr/bin/python3', '-I', '-c', LISTENER, family, port])
    # Verify this unit owns the socket. An already-live foreign listener is
    # not proof that the transient unit started or bound.
    script = ('pid=$(systemctl show -p MainPID --value "$1"); '
              'test "$pid" -gt 0 && ss -H -ltnp "$2" | grep -q "pid=$pid,"')
    for _ in range(20):
        done = guest_command(run, instance, ['sh', '-ec', script, 'sh', unit, 'sport = :' + port], check=False)
        if not done.returncode:
            return []
        run.sleep(0.25)
    return ['instance_guest_listener: the transient unit did not bind the proof port']


@registry.step('instance_guest_tcp', ('setup', 'expect'), {'instance', 'host', 'port', 'expect'}, lock='read')
def instance_guest_tcp(run, args):
    """TCP reachability from the product guest, with no system or secret output."""
    port = fixture_port(args['port'])
    host, expect = args['host'], args['expect']
    if not isinstance(host, str) or not re.fullmatch(r'[A-Za-z0-9.:-]{1,253}', host):
        raise Infra('instance_guest_tcp: invalid host')
    if expect not in ('open', 'closed'):
        raise Infra('instance_guest_tcp: expect must be open or closed')
    done = guest_command(run, args['instance'], ['python3', '-I', '-c', PROBE, host, port], check=False)
    observed = done.stdout.strip()
    if done.returncode or observed not in ('open', 'closed'):
        raise Infra(f'instance_guest_tcp: probe failed to run (exit {done.returncode})')
    return [] if observed == expect else [f'instance_guest_tcp: expected {host}:{port} to be {expect}']


@registry.step('instance_guest_power_fixture', ('setup', 'act'), {'instance', 'state'}, lock='global')
def instance_guest_power_fixture(run, args):
    """Labelled outside guest stop/start on the exact product runtime, like a host event."""
    state = args['state']
    if state not in ('start', 'stop'):
        raise Infra('instance_guest_power_fixture: state must be start or stop')
    host, project, name = guest_target(run, args['instance'])
    argv = ['incus', state, '--project', project, name]
    if state == 'stop':
        argv.extend(['--timeout', '30'])
    done = run.fleet.sh(host, shlex.join(argv), timeout=40)
    if done.returncode:
        raise Infra(f'instance_guest_power_fixture: {state} failed (exit {done.returncode})')
    return []


@registry.step('instance_node_service_outside_fixture', ('setup',), {'instance', 'port', 'kind'}, lock='global')
def instance_node_service_outside_fixture(run, args):
    """A competing listener or replaced unit on the exact product Node-service port."""
    port = fixture_port(args['port'])
    if not port.startswith('18'):
        raise Infra('instance_node_service_outside_fixture: expected a proof service port')
    instance, kind = args['instance'], args['kind']
    if kind not in ('listener', 'unit', 'partial-withdrawal'):
        raise Infra('instance_node_service_outside_fixture: expected listener, unit or partial-withdrawal')
    name = 'orbit-node-service-' + port
    socket = name + '.socket'
    guest_command(run, instance, ['systemctl', 'is-active', '--quiet', socket])
    guest_command(run, instance, ['systemctl', 'stop', socket, name + '.service'])
    if kind == 'listener':
        return instance_guest_listener(run, {'instance': instance, 'port': args['port'], 'family': 'v4', 'action': 'install'})
    if kind == 'partial-withdrawal':
        path = '/etc/systemd/system/' + socket
        script = ('test -f "$1" && test ! -L "$1" && grep -qxF "# Managed by Orbit: attached Node service." "$1" && '
                  'systemctl disable "$2" && rm -- "$1" && systemctl daemon-reload')
        guest_command(run, instance, ['sh', '-ec', script, 'sh', path, socket])
        return []
    if kind == 'unit':
        path = '/etc/systemd/system/' + socket
        script = ('test -f "$1" && test ! -L "$1" && grep -q "^# Managed by Orbit" "$1" && '
                  'test ! -e "$1.proof-original" && test ! -L "$1.proof-original" && '
                  'mv -- "$1" "$1.proof-original" && (set -C; umask 022; cat > "$1") && systemctl daemon-reload')
        content = f'# Foreign fixture socket\n[Socket]\nListenStream=127.0.0.1:{port}\n'
        guest_command(run, instance, ['sh', '-ec', script, 'sh', path], stdin=content)
        return []


@registry.step('instance_guest_move_fixture', ('setup', 'act'), {'instance', 'action'}, lock='global')
def instance_guest_move_fixture(run, args):
    """Labelled guest identity drift while preserving the original in the same nested Incus project."""
    host, project, name = guest_target(run, args['instance'])
    action, displaced = args['action'], 'proof-displaced-' + name
    if action == 'displace':
        operations = [['stop', name, '--timeout', '30'], ['rename', name, displaced]]
    elif action == 'restore':
        operations = [['rename', displaced, name], ['start', name]]
    else:
        raise Infra('instance_guest_move_fixture: expected displace or restore')
    for command in operations:
        result = run.fleet.sh(host, shlex.join(['incus', '--project', project, *command]), timeout=45)
        if result.returncode:
            raise Infra(f'instance_guest_move_fixture: {command[0]} failed on the nested guest (exit {result.returncode})')
    return []

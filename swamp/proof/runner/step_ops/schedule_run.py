"""Prove retained Schedule callbacks with timers installed through the public API."""

import json
import re
import shlex
import time

import registry
from clone_lifecycle import CloneLane, require
from steps import (
    Infra,
    check_reply,
    default_candidate,
    fleet_module,
    json_line,
    newest_operation,
    reply_call,
)


def guest(run, mode, **fields):
    script = fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/schedule-callback-facts.php'
    result = run.fleet.sh('gateway', shlex.join(['runuser', '-u', 'orbit', '--', 'php', script]),
                          stdin_text=json.dumps({'mode': mode, **fields}))
    if result.returncode or not result.stdout.strip():
        raise Infra(f'Schedule callback proof helper {mode} exited {result.returncode}')
    return json_line(result.stdout.strip().splitlines()[-1])


def node_id(run, name):
    return int(run.fleet.nodes[name]['node_id'])


def host(run, node, *args):
    result = run.fleet.sh(node, shlex.join(args))
    if result.returncode:
        raise Infra(f'{node}: {args[0]} exited {result.returncode}: {result.stderr.strip()[-200:]}')
    return result.stdout.strip()


def save(run, args, data):
    for field, name in args.get('save', {}).items():
        run.names[name] = data[field]


@registry.step('schedule_callback_http', ('act',), {'on', 'path', 'expect'}, {'method', 'key', 'save'}, names_node=True)
def schedule_callback_http(run, args):
    """Use the retained service's trust bundle for the request from the Node."""
    method = args.get('method', 'POST')
    path = '/api/v1/' + args['path']
    label = f'{method} {path} from {args["on"]}'
    headers = {'Idempotency-Key': args['key']} if 'key' in args else {}
    answer, before = reply_call(run, label, {**args, 'as': args['on']}, {
        'method': method, 'path': path, 'body': None, 'headers': headers,
        'url': 'https://gateway.orbit', 'ca': '/etc/orbit/agent/ca.pem',
    })
    failures = check_reply(run, label, args, answer, answer.get('body'))
    if before is not None and newest_operation(run) > before:
        failures.append(f'{label}: recorded a new Operation')
    return failures


@registry.step('schedule_callback_ungrant', ('setup',), {'on'}, lock='global', names_node=True)
def schedule_callback_ungrant(run, args):
    """Remove any base-image grants via the public API. The proof never adds a grant."""
    consumer = node_id(run, args['on'])
    for serving in guest(run, 'access', node=consumer)['outgoing']:
        answer, _ = reply_call(run, 'remove proof caller grant', {}, {
            'method': 'DELETE', 'path': f'/api/v1/nodes/{serving}/access/{consumer}', 'body': None, 'headers': {},
        })
        if answer['status'] != 200:
            return [f'deleting an existing access edge returned HTTP {answer["status"]}']
    return ['proof peer still has a grant'] if guest(run, 'access', node=consumer)['outgoing'] else []


@registry.step('schedule_callback_legacy', ('setup',), {'on', 'shape', 'enabled', 'save'}, {'instance'}, lock='global', names_node=True)
def schedule_callback_legacy(run, args):
    """Case input: the historical row only. The API installs any units the case exercises."""
    fixture = guest(run, 'plant', node=node_id(run, args['on']), shape=args['shape'],
                    enabled=args['enabled'], instance=args.get('instance'),
                    destination=node_id(run, 'app-dev'))
    run.evidence_text(f'legacy-schedule-{fixture["id"]}.json', json.dumps(fixture, indent=2))
    save(run, args, fixture)
    return []


@registry.step('schedule_callback_fire', ('act',), {'on', 'schedule', 'status'}, {'save'}, lock='global', names_node=True)
def schedule_callback_fire(run, args):
    """Observe a real systemd fire before the separate HTTP check. Stop the fixture timer after the first fire."""
    node, schedule = args['on'], args['schedule']
    timer = f'orbit-schedule-{schedule}.timer'
    service = f'orbit-schedule-{schedule}.service'
    host(run, node, 'systemctl', 'is-enabled', '--quiet', timer)
    host(run, node, 'systemctl', 'is-active', '--quiet', timer)
    deadline = time.monotonic() + 155
    while time.monotonic() < deadline:
        evidence = guest(run, 'facts', node=node_id(run, node), schedule=schedule)
        if evidence['activity'] and evidence['activity']['status'] != 'running':
            host(run, node, 'systemctl', 'stop', timer)
            evidence['unit_result'] = host(run, node, 'systemctl', 'show', '-p', 'Result', '--value', service)
            evidence['curl_exit'] = host(run, node, 'systemctl', 'show', '-p', 'ExecMainStatus', '--value', service)
            run.evidence_text('timer-fire.json', json.dumps(evidence, indent=2))
            if args['status'] == 403:
                if evidence['activity']['error_code'] == 'node_access.required' and evidence['curl_exit'] == '22':
                    return []
                return ['systemd timer did not hit the expected base authorization refusal']
            return accepted_fire(run, args, evidence)
        run.sleep(1)
    host(run, node, 'systemctl', 'stop', timer)
    return ['the systemd timer made no completed Schedule callback within 155 seconds']


def accepted_fire(run, args, evidence):
    if evidence['activity']['status'] != 'succeeded' or len(evidence['operations']) != 1 or evidence['outgoing']:
        return ['the timer did not create one run and leave caller access empty']
    operation = evidence['operations'][0]
    key = operation['key'] or ''
    if operation['request_id'] != evidence['activity']['request_id'] or re.fullmatch(r'[0-9a-f]{32}', key) is None:
        return ['the recorded run did not use the systemd invocation key and callback request ID']
    CloneLane(run, fleet_module).terminal(operation['id'], seconds=180)
    facts = guest(run, 'facts', node=node_id(run, args['on']), schedule=args['schedule'])
    run.evidence_text('timer-terminal.json', json.dumps(facts, indent=2))
    save(run, args, {'operation': operation['id'], 'key': key})
    fire_file = f'/home/orbit/{facts["name"]}.fires'
    actual = host(run, args['on'], 'cat', fire_file)
    if facts['last_run_status'] != 'success' or actual != 'fired' or len(facts['operations']) != 1:
        return ['the timer did not produce one command effect and one successful latest-run projection']
    return []


@registry.step('schedule_callback_timer_disabled', ('setup',), {'on', 'schedule'}, names_node=True)
def schedule_callback_timer_disabled(run, args):
    unit = f'orbit-schedule-{args["schedule"]}.timer'
    result = run.fleet.sh(args['on'], shlex.join(['systemctl', 'show', '-p', 'UnitFileState', '-p', 'ActiveState', unit]))
    if result.returncode or set(result.stdout.splitlines()) != {'ActiveState=inactive', 'UnitFileState=disabled'}:
        return ['the installed historical timer is not disabled and inactive']
    return []


@registry.step('schedule_callback_no_run', ('expect',), {'on', 'schedule'}, {'keep'}, lock='read', names_node=True)
def schedule_callback_no_run(run, args):
    data = guest(run, 'facts', node=node_id(run, args['on']), schedule=args['schedule'])
    run.evidence_text('refusal-facts.json', json.dumps(data, indent=2))
    expected = [int(args['keep'])] if 'keep' in args else []
    operations = [row['id'] for row in data['operations']]
    return ['callback changed Run receipts or granted node access'] if operations != expected or data['outgoing'] else []


@registry.step('schedule_callback_terminal', ('expect',), {'operation'}, lock='read')
def schedule_callback_terminal(run, args):
    operation = int(args['operation'])
    CloneLane(run, fleet_module).terminal(operation, seconds=180)
    return []


@registry.step('schedule_callback_release_fixture', ('setup',), {'save'}, lock='global')
def schedule_callback_release_fixture(run, args):
    """Create and deploy the default Project's release through its public API."""
    lane = CloneLane(run, fleet_module)
    code, rows, error = lane.api('GET', 'instances')
    require(code == 200, f'could not find the default Instance: HTTP {code} {error}')
    candidate = default_candidate(rows, node_id(run, 'app-dev'))
    clone = lane.admitted('POST', f'instances/{candidate}/clone', {
        'node_id': node_id(run, 'app-prod'), 'name': 'production', 'preview_name': 'preview',
    }, 'schedule-callback-clone')
    finished = lane.terminal(clone['id'], seconds=700)
    instance = int(finished['result']['instance_id'])
    code, _, error = lane.api('POST', f'instances/{instance}/deploy-steps', {
        'name': 'composer', 'command': 'composer install --no-dev --no-interaction --prefer-dist --no-progress --optimize-autoloader',
        'timeout_seconds': 600,
    })
    require(code == 201, f'could not create the deploy step: HTTP {code} {error}')
    deploy = lane.admitted('POST', f'instances/{instance}/deploy', {}, 'schedule-callback-deploy')
    deployed = lane.terminal(deploy['id'], seconds=800)
    require(deployed['result'].get('release'), 'the Instance has no serving production release')
    save(run, args, {'instance': instance})
    return []


CONTAINER_PROBES = r'''
    set -eu
    proxy=${HTTPS_PROXY:-${https_proxy:-}}
    case "$proxy" in http://*:3128) ;; *) exit 2 ;; esac
    request() {
        curl --disable --silent --max-time 8 --request POST --output /dev/null \
            --write-out '%{http_code} %{http_connect} %{exitcode}\n' "$@" || :
    }
    request --noproxy '*' --resolve "gateway.orbit:443:$1" "https://gateway.orbit$2"
    request --noproxy '' "https://gateway.orbit$2"
'''


@registry.step('schedule_callback_guest_target', ('setup',), {'on', 'save'}, lock='global', names_node=True)
def schedule_callback_guest_target(run, args):
    """Probe a Schedule the host would be allowed to run, independently of the container's own Schedule."""
    identifier = node_id(run, args['on'])
    fixture = guest(run, 'plant', node=identifier, shape='node', enabled=True, destination=identifier)
    save(run, args, fixture)
    return []


@registry.step('schedule_callback_container_probe', ('act',), {'on', 'project', 'container', 'schedule'}, lock='read', names_node=True)
def schedule_callback_container_probe(run, args):
    """Verify direct and proxied guest requests cannot reach Schedule admission."""
    lines = host(run, args['on'], 'incus', 'exec', '--project', args['project'], args['container'], '--',
                 'sh', '-c', CONTAINER_PROBES, 'sh', fleet_module.NESTED_GATEWAY, f'/api/v1/schedules/{args["schedule"]}/run').splitlines()
    if len(lines) != 2 or any(re.fullmatch(r'\d{3} \d{3} \d+', line) is None for line in lines):
        return ['the container did not report both network checks']
    direct, proxy = [tuple(map(int, line.split())) for line in lines]
    run.evidence_text('container-callback-paths.json', json.dumps({'direct': direct, 'proxy': proxy}))
    refused = [(direct[0] == 0 and direct[2] in (7, 28, 56), 'direct WireGuard'),
               (proxy[0] == 0 and proxy[1] == 403, 'egress proxy')]
    return [f'{name} did not refuse the container callback' for ok, name in refused if not ok]

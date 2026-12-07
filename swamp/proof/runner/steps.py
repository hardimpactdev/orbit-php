"""The steps of a case. Each step function takes the Run and its resolved arguments and returns a list of failures.

A step that cannot run raises `Infra`. A failure of a `setup` step makes the case `unrun`; in `act` and `expect` it fails the case.
"""
import base64
import errno
import importlib
import json
import math
import os
import random
import re
import shlex
import subprocess
import sys
import time
from pathlib import Path

import fleet as fleet_module
import registry
import spec

# The prompt driver and the ufw shim loop by nature, so they live with the guest programs, outside the Swamp-shape
# rules for step code.
sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'tools/swamp-proof-guest'))
import terminal  # noqa: E402

LISTENER = (Path(__file__).resolve().parent / 'listener.py').read_text()
PROBE = (Path(__file__).resolve().parent / 'probe.py').read_text()
UFW_SHIM = (Path(__file__).resolve().parents[3] / 'tools/swamp-proof-guest/ufw-shim.sh').read_text()
UFW_ROW = re.compile(r'^\[\s*(\d+)\]\s+(.+?)\s+(ALLOW|DENY|REJECT|LIMIT)(?: IN| OUT| FWD)?\s{2,}(.+?)(?:\s+#\s*(.*))?$')
PROBE_SECONDS = 3
SHIM_DIR = '/var/tmp/proof-ufw'
IPV6_PREFIX = 'fd42:232:2::'   # a ULA /64 for the proof bridge; the host part is the last octet of the IPv4 address
BUSY_SECONDS = 120
CLEANUP_SECONDS = 60
# The agent reports the firewall at a host tick every 60 s, in a phase the runner cannot know after a restore of the base snapshot.
# A report that follows the change needs at most one tick plus the time to deliver it: wait until this long after `act`.
REPORT_SECONDS = 65
STDERR_TAIL = 160   # the characters a failed CLI call keeps of its stderr
# The Gateway counts an agent as offline after 15 s without an event.
OFFLINE_SECONDS = 20
CLI_EXPECT = {'exit', 'status', 'code', 'skipped', 'request', 'human', 'steps', 'json'}
LIST_ROWS = {'firewall:list': 'rules'}
# The parts of a list answer that `record` reads, per Node: `rules` and `managed` are lists, `unmatched` is the list under `live`,
# and `live` is the one object that holds the state of the report.
RECORD_SECTIONS = ('rules', 'managed', 'unmatched', 'live')
BASELINE_PROVIDERS = ('ufw', 'rules', 'firewall_records', 'operations', 'listeners', 'node_records')


class Infra(Exception):
    """A step could not run: the case fails with cause infrastructure."""


class NotBuilt(Infra):
    pass


class Unrun(Exception):
    """A precondition did not hold: the case is unrun."""


class Failed(Exception):
    """An assertion failed and dependent steps cannot continue."""


def ufw_rows(run, node):
    text = run.fleet.sh(node, 'ufw status numbered').stdout
    rows = []
    for line in text.splitlines():
        match = UFW_ROW.match(line.strip())
        if match:
            rows.append({'n': int(match[1]), 'to': match[2].strip(), 'action': match[3], 'from': match[4].strip(), 'comment': (match[5] or '').strip()})
    return text, rows


def family_rows(rows, family):
    """Rows of one family; the rows of IPv6 carry the `(v6)` mark or an IPv6 source. Without a family all rows stay."""
    if family is None:
        return rows
    # ufw marks a line for anywhere with `(v6)`; a line from one IPv6 address shows the address alone.
    marked = [row for row in rows if '(v6)' in row['to'] or '(v6)' in row['from'] or ':' in row['from']]
    return marked if int(family) == 6 else [row for row in rows if row not in marked]


def protocols(args):
    found = args.get('proto', 'tcp')
    found = found if isinstance(found, list) else [found]
    unknown = [item for item in found if item not in ('tcp', 'udp')]
    if unknown:
        raise Infra(f'protocol must be tcp or udp, not {unknown}')
    return found


def family_of(args, step, allowed=(4, 6)):
    family = int(args.get('family', 4))
    if family not in allowed:
        raise NotBuilt(f'{step}: family {family} is not built')
    return family


@registry.step('listener', ('setup',), {'on'}, {'proto', 'family', 'ports', 'block'}, names_node=True)
def listener(run, args):
    node, family = args['on'], family_of(args, 'listener')
    block = args.get('block')
    size = int(block.get('size', 0)) if block else 0
    if block and not (block.get('as') and 2 <= size <= 50):
        raise Infra('listener block needs as and a size of 2 to 50')
    used = run.fleet.sh(node, 'ss -Htlun').stdout
    avoid = {int(value) for value in run.names.values() if str(value).isdigit()}
    ports = {}
    for name in args.get('ports') or []:
        ports[name] = free_run(used, avoid, 1)
        avoid.add(ports[name])
    numbers = list(ports.values())
    if block:
        low = free_run(used, avoid, size)
        numbers += range(low, low + size)
    for proto in protocols(args):
        log = f'/tmp/proof-listen-{numbers[0]}-{proto}.log'
        run.fleet.sh(node, 'cat > /tmp/proof-listen.py', stdin_text=LISTENER)
        # The listener detaches only after every port listens, and prints its pid: no wait is needed.
        started = run.fleet.sh(node, f"rm -f {log}; python3 /tmp/proof-listen.py {log} {proto} {family} {' '.join(map(str, numbers))}")
        if started.returncode:
            raise Infra(f'listener on {node} did not start: {started.stderr.strip()[-200:]}')
        refused = local_refusals(run, node, proto, family, numbers)
        if refused:
            return [f'listener on {node} does not accept {proto} connections locally on port {" ".join(refused)}']
    run.names.update({name: str(port) for name, port in ports.items()})
    if block:
        run.names.update({f"{block['as']}.lo": str(low), f"{block['as']}.mid": str(low + size // 2),
                          f"{block['as']}.hi": str(low + size - 1), f"{block['as']}.spec": f'{low}:{low + size - 1}'})
    return []


def free_run(used, avoid, count):
    """The first of `count` consecutive ports that nothing listens on (`used` is `ss` output) and the case does not hold."""
    for _ in range(50):
        low = random.randint(47000, 47900 - count)
        if not any(f':{port} ' in used or port in avoid for port in range(low, low + count)):
            return low
    raise Infra('no free test ports')


def local_refusals(run, node, proto, family, numbers):
    """The ports of a new listener that do not answer on the Node itself, found in one call."""
    address = '::1' if family == 6 else '127.0.0.1'
    check = f'python3 -c {shlex.quote(PROBE)} {address} "$port" {proto} {family} 3'
    return run.fleet.sh(node, f"for port in {' '.join(map(str, numbers))}; do {check} || echo $port; done").stdout.split()


@registry.step('ufw_rule', ('setup',), {'on', 'action', 'proto', 'port'}, {'as', 'from', 'above', 'below', 'family', 'comment', 'in_interface'}, names_node=True, expand=('proto', 'family'))
def ufw_rule(run, args):
    family_of(args, 'ufw_rule', (4,))
    node, port, proto = args['on'], args['port'], protocols(args)[0]
    name = args.get('as') or 'rule'
    comment = args.get('comment') or 'proof:' + name
    if "'" in comment:
        raise Infra('ufw_rule comment holds no quote')
    in_interface = args.get('in_interface')
    if in_interface is not None and not re.fullmatch(r'[A-Za-z0-9._-]+', str(in_interface)):
        raise Infra(f'ufw_rule invalid in_interface: {in_interface!r}')
    source = args.get('from', 'any')
    anchor = args.get('above') or args.get('below')
    if anchor in run.rules and proto not in run.rules[anchor]:
        raise Unrun(f'ufw_rule {name}: anchor {anchor} has no {proto} rule')
    anchor_rule = run.rules[anchor][proto] if anchor in run.rules else {'comment': anchor}
    mark = anchor_rule['comment']
    position = None
    if anchor:
        found = [row['n'] for row in family_rows(ufw_rows(run, node)[1], 4) if matches(row, anchor_rule)]
        if not found:
            raise Unrun(f'ufw_rule {name}: no row to place it relative to: {anchor}')
        position = found[0] if args.get('above') else found[0] + 1
    iface = f'in on {in_interface} ' if in_interface else ''
    words = f"{args['action']} {iface}proto {proto} from {source} to any port {port} comment '{comment}'"
    inserted = run.fleet.sh(node, f'ufw insert {position} {words}' if position else f'ufw {words}')
    if inserted.returncode:
        return [f'ufw_rule {name} failed: {(inserted.stdout + inserted.stderr).strip()[-200:]}']
    to = f'{port}/{proto} on {in_interface}' if in_interface else f'{port}/{proto}'
    run.rules.setdefault(name, {})[proto] = {'to': to, 'action': args['action'].upper(), 'from': 'Anywhere' if source == 'any' else source, 'comment': comment}
    rows = family_rows(ufw_rows(run, node)[1], 4)
    mine = [row['n'] for row in rows if row['comment'] == comment and row['to'] == to]  # one name may stand for a row per protocol
    if len(mine) != 1:
        return [f'ufw_rule {name}: expected one row with the comment, found {len(mine)}']
    if anchor:
        other = [row['n'] for row in rows if matches(row, anchor_rule)]
        if not other or (mine[0] > other[0]) == bool(args.get('above')):
            return [f'ufw_rule {name} is not {"above" if args.get("above") else "below"} {anchor}']
        if args.get('above') and source == 'any':
            return place_v6_line(run, node, {**args, 'proto': proto, 'comment': comment}, mark)
    return []


def place_v6_line(run, node, rule, mark):
    """A rule for both families gets an IPv6 line, and ufw puts it at the end of the IPv6 rules, below the IPv6 allowance for the proof
    network. Move it above the IPv6 line of the anchor, as the IPv4 line is."""
    rows = ufw_rows(run, node)[1]
    v4 = family_rows(rows, 4)
    v6 = [row for row in rows if row not in v4]
    anchor = [row['n'] for row in v6 if row['comment'] == mark]
    mine = [row['n'] for row in v6 if row['comment'] == rule['comment'] and row['to'] == f"{rule['port']}/{rule['proto']} (v6)"]
    if not anchor or not mine or mine[0] < anchor[0]:
        return []
    deleted = run.fleet.sh(node, f'ufw --force delete {mine[0]}')
    words = f"{rule['action']} proto {rule['proto']} from ::/0 to ::/0 port {rule['port']} comment '{rule['comment']}'"
    inserted = run.fleet.sh(node, f'ufw insert {anchor[0]} {words}') if not deleted.returncode else deleted
    if inserted.returncode:
        return [f"ufw_rule {rule.get('as') or 'rule'}: the IPv6 line did not move above {mark}: {(inserted.stdout + inserted.stderr).strip()[-200:]}"]
    return []


def probe_result(run, source, target, args):
    family, proto = family_of(args, 'probe'), protocols(args)[0]
    address = run.fleet.nodes[target]['bridge6' if family == 6 else 'bridge']
    if proto == 'tcp' and family == 4:
        result = run.fleet.sh(source, f"timeout {PROBE_SECONDS} bash -c 'echo > /dev/tcp/{address}/{args['port']}'", timeout=PROBE_SECONDS + 20)
    else:
        result = run.fleet.sh(source, f"python3 -c {shlex.quote(PROBE)} {address} {args['port']} {proto} {family} {PROBE_SECONDS}", timeout=PROBE_SECONDS + 20)
    if result.returncode == 0:
        return 'connected'
    return 'blocked' if result.returncode == 124 else 'refused'


@registry.step('probe', spec.SECTIONS, {'from', 'to', 'port', 'expect'}, {'id', 'proto', 'family'}, lock='read', expand=('from', 'proto', 'port', 'family'))
def probe(run, args):
    family = family_of(args, 'probe')
    if family == 6 and 'bridge6' not in run.fleet.nodes[args['to']]:
        raise Infra(f"probe over IPv6: {args['to']} has no IPv6 address; the batch needs ipv6_addresses")
    observed = probe_result(run, args['from'], args['to'], args)
    expected = {'connect': 'connected', 'blocked': 'blocked'}.get(args['expect'])
    if expected is None:
        raise Infra(f"probe expect is connect or blocked, not {args['expect']}")
    if observed == expected:
        return []
    return [f"probe{' ' + args['id'] if args.get('id') else ''}: {args['from']} to {args['port']}/{args.get('proto', 'tcp')}{' (v6)' if family == 6 else ''} {observed}, expected {args['expect']}"]


def operation_ids(run, cli_args=None):
    """Audit the calls' actual write scopes. Unknown or cross-Node calls are exclusive and use an unfiltered audit."""
    calls = [cli_args] if cli_args is not None else [step.args for step in run.cli_steps]
    if not calls:
        # A case without CLI calls writes through `api` or `mcp` on its target Node: audit that Node's firewall Operations.
        result = run.keep(run.fleet.operations(None, 'node_firewall', run.fleet.nodes[run.target]['node_id']), 'json')
        rows = result['json'].get('data') if isinstance(result['json'], dict) else None
        if result['rc'] or not isinstance(rows, list):
            raise Infra('operation:list failed or returned no Operations list')
        return {row['id'] for row in rows if isinstance(row, dict) and type(row.get('id')) is int}
    scopes = [spec.cli_scope(args, run.fleet.nodes) for args in calls]
    queries = {(kind, target_type, run.fleet.nodes[node]['node_id']) for kind, target_type, node in scopes} if all(scopes) else set()
    case_scopes = [spec.cli_scope(step.args) for step in run.cli_steps]
    if not scopes or any(scope is None or scope[2] != run.target for scope in scopes + case_scopes):
        queries = {(None, None, None)}
    ids = set()
    for query in sorted(queries):
        result = run.keep(run.fleet.operations(*query), 'json')
        document = result['json']
        if result['rc'] or not isinstance(document, dict) or not isinstance(document.get('data'), list):
            raise Infra('operation:list failed or returned no Operations list')
        rows = document['data']
        if any(not isinstance(row, dict) or type(row.get('id')) is not int or row['id'] < 1 for row in rows):
            raise Infra('operation:list returned an invalid Operation ID')
        ids.update(row['id'] for row in rows)
    return ids


def skip_reasons(node):
    """The reason codes a JSON document gives under a key that names a skip, such as `skipped`."""
    if isinstance(node, dict):
        for key, value in node.items():
            if 'skip' in key.lower():
                yield from (item for item in (value if isinstance(value, list) else [value]) if isinstance(item, str))
            yield from skip_reasons(value)
    elif isinstance(node, list):
        for item in node:
            yield from skip_reasons(item)


@registry.step('cli', ('setup', 'act'), {'run'}, {'forms', 'tty', 'expect', 'as', 'save'})
def cli(run, args):
    expect = args.get('expect') or {}
    unknown = set(expect) - CLI_EXPECT
    if unknown:
        raise Infra(f'cli expect {sorted(unknown)} is unknown')
    script = args.get('tty')
    if script is not None and args.get('forms'):
        raise Infra('cli tty runs in the human form: do not set forms')
    forms = ['human'] if script is not None else args.get('forms') or ['json']
    if not set(forms) <= {'json', 'human'}:
        raise Infra(f'cli forms are json and human, not {forms}')
    if expect.get('request', 'none') != 'none':
        raise Infra('cli expect request is none')
    if 'skipped' in expect and 'json' not in forms:
        raise Infra('cli expect skipped is read from the JSON form: add json to forms')
    if 'steps' in expect:
        wanted = expect['steps']
        if not isinstance(wanted, dict) or set(wanted) != {'name', 'count'} or not isinstance(wanted['name'], str) or not wanted['name'].strip() or type(wanted['count']) is not int or wanted['count'] < 0:
            raise Infra('cli expect steps needs a name and a nonnegative integer count')
        if 'json' not in forms:
            raise Infra('cli expect steps is read from the JSON form: add json to forms')
    if ('json' in expect or args.get('save')) and 'json' not in forms:
        raise Infra('cli structured expectations and save need the JSON form')
    argv = [str(item) for item in args['run']]
    # The default is the candidate CLI of the outer VM, which acts for the fleet as its operator; `gateway` is that same caller.
    caller = args.get('as')
    caller = None if caller in (None, 'gateway') else caller
    if caller and caller not in run.fleet.nodes:
        raise Infra(f'cli as {caller}: not a Node of the fleet')
    if caller and script is not None:
        raise NotBuilt('cli as with tty is not built')
    before = max(operation_ids(run, args), default=0) if 'request' in expect else None
    failures = []
    for form in forms:
        label = f'cli {argv[0]}' + ('' if len(forms) == 1 and script is None else f' ({"tty" if script is not None else form})')
        try:
            result = run.cli_tty(argv, script) if script is not None else run.cli(argv, form, caller)
        except terminal.TerminalError as error:  # the command did not prompt as the case expects: a finding, not a broken runner
            failures.append(f'{label}: {error}')
            continue
        except fleet_module.FleetError as error:  # the tested CLI could not be made ready on the Node: the fleet, not the command
            raise Infra(str(error)) from error
        found = check_result(run, label, form, forms, result, expect)
        if found:
            run.failed_calls.append(failed_call(argv, result))
        failures.extend(found)
        if form == 'json':
            for path, name in (args.get('save') or {}).items():
                run.names[name] = json_value(result['json'], path)
    if before is not None and (created := {number for number in operation_ids(run, args) if number > before}):
        failures.append(f'cli {argv[0]}: created Operation {sorted(created)}, expected no request')
    return failures


def error_code(document):
    """The error code of a CLI JSON document: an Operation's `error_code` or a refusal's `error.code`."""
    error = document.get('error')
    return document.get('error_code') or (error.get('code') if isinstance(error, dict) else None)


def failed_call(argv, result):
    """What a verdict keeps of a CLI call that did not do what the case expects: its command, exit code, error code and the end of
    its stderr on one line. A refusal before admission has no Operation, so this is all that names its cause."""
    document = result.get('json') if isinstance(result.get('json'), dict) else {}
    stderr = ' '.join(terminal.plain(result.get('stderr') or '').split())
    return {'run': argv[0], 'exit': result['rc'], 'code': error_code(document), 'stderr': stderr[-STDERR_TAIL:]}


def check_result(run, label, form, forms, result, expect):
    failures = []
    if 'exit' in expect and result['rc'] != expect['exit']:
        failures.append(f"{label}: exit {result['rc']}, expected {expect['exit']}")
    if form == 'json':
        document = result['json'] if isinstance(result['json'], dict) else {}
        operation = {}
        if 'status' in expect and document.get('status') != expect['status']:
            failures.append(f"{label}: status {document.get('status')}, expected {expect['status']}" + ('' if document else ' (no JSON)'))
        if 'code' in expect:
            code = error_code(document)
            if code != expect['code']:
                failures.append(f"{label}: code {code}, expected {expect['code']}")
        if 'skipped' in expect and expect['skipped'] not in skip_reasons(document):
            failures.append(f"{label}: not skipped with {expect['skipped']}")
        if 'steps' in expect:
            step_failures, operation = check_operation_steps(run, label, document, expect['steps'])
            failures.extend(step_failures)
        failures.extend(check_json(document, expect.get('json') or []))
        return operation_failures(failures, {**document, **operation})
    # The human form has no JSON: the code and the status are read from the JSON form when the call has one.
    text = terminal.plain(result['stdout'] + result['stderr'])
    for wanted in [expect['human']] if isinstance(expect.get('human'), str) else expect.get('human') or []:
        if wanted not in text:
            failures.append(f'{label}: the output lacks {wanted!r}')
    if 'json' not in forms and 'code' in expect and expect['code'] not in text:
        failures.append(f"{label}: the output lacks the code {expect['code']}")
    found = re.search(r'Operation:\s*(\d+)', text)
    document = {}
    if found and (failures or ('json' not in forms and 'status' in expect)):
        document = run.cli(['operation:show', found[1]])['json'] or {}
    if 'json' not in forms and 'status' in expect:
        status = document.get('status')
        if status != expect['status']:
            failures.append(f"{label}: status {status}, expected {expect['status']}" + ('' if found else ' (no Operation in the output)'))
    return operation_failures(failures, document)


def operation_failures(failures, document):
    """Keep public Operation diagnostics in verdicts too; private error details stay in the VM receipt."""
    fields = ', '.join(f'{key}={document[key]!r}' for key in ('failed_step', 'error_code')
                       if isinstance(document.get(key), str) and document[key])
    return [f'{message} ({fields})' for message in failures] if fields else failures


def path_parts(path):
    """The segments of a dotted path. A segment in double quotes is one literal key, dots and slashes included:
    result.files."/etc/orbit/agent/config.toml".digest."""
    parts = re.findall(r'"([^"]*)"|([^.]+)', path)
    if '.'.join(f'"{quoted}"' if quoted or (not plain) else plain for quoted, plain in parts) != path:
        raise Infra(f'JSON path {path}: malformed')
    return [(quoted, True) if quoted or not plain else (plain, False) for quoted, plain in parts]


def json_value(document, path):
    """A dotted path, with optional array index or unique row selection: nodes[id=7].roles; a quoted segment is one literal
    key. Missing is not null."""
    value = document
    for part, literal in path_parts(path):
        if literal:
            if not isinstance(value, dict) or part not in value:
                raise Infra(f'JSON path {path}: missing {part}')
            value = value[part]
            continue
        match = re.fullmatch(r'([^\[\]]+)(?:\[(?:([a-z_][a-z0-9_]*)=)?([a-zA-Z0-9_-]+)\])?', part)
        if not match or not isinstance(value, dict) or match[1] not in value:
            raise Infra(f'JSON path {path}: missing {part}')
        value = value[match[1]]
        if match[3] is not None:
            if not isinstance(value, list):
                raise Infra(f'JSON path {path}: {part} is not a list')
            if match[2] is not None:
                expected = int(match[3]) if match[3].isdigit() else match[3]
                selected = [row for row in value if isinstance(row, dict) and row.get(match[2]) == expected]
            elif match[3].isdigit():
                selected = value[int(match[3]):int(match[3]) + 1]
            else:
                raise Infra(f'JSON path {path}: {part} needs an index or field selector')
            if len(selected) != 1:
                raise Infra(f'JSON path {path}: {part} selects {len(selected)} rows')
            value = selected[0]
    return value


def check_json(document, assertions):
    if not isinstance(assertions, list) or any(not isinstance(item, dict) or not isinstance(item.get('path'), str)
                                               or set(item) not in ({'path', 'equals'}, {'path', 'absent'}, {'path', 'present'}, {'path', 'at_most'})
                                               or ('absent' in item and item['absent'] is not True)
                                               or ('present' in item and item['present'] is not True)
                                               or ('at_most' in item and not finite_number(item['at_most'])) for item in assertions):
        raise Infra('JSON assertions need path and equals, absent: true, present: true, or a finite numeric at_most')
    failures = []
    for assertion in assertions:
        try:
            actual = json_value(document, assertion['path'])
        except Infra as error:
            if not assertion.get('absent'):
                failures.append(str(error))
            continue
        if assertion.get('absent'):
            failures.append(f"JSON path {assertion['path']}: expected absent")
        elif assertion.get('present'):
            continue
        elif 'at_most' in assertion:
            if not finite_number(actual) or actual > assertion['at_most']:
                failures.append(f"JSON path {assertion['path']}: {actual!r}, expected a number at most {assertion['at_most']!r}")
        elif actual != assertion['equals']:
            failures.append(f"JSON path {assertion['path']}: {actual!r}, expected {assertion['equals']!r}")
    return failures


def finite_number(value):
    return type(value) is int or (type(value) is float and math.isfinite(value))


def check_operation_steps(run, label, document, wanted):
    operation_id = document.get('id')
    if not operation_id:
        return [f'{label}: no Operation ID for steps'], {}
    result = run.cli(['operation:show', str(operation_id)])
    if result['rc'] != 0:
        return [f'{label}: could not read Operation steps'], {}
    operation = result['json'] or {}
    rows = operation.get('steps')
    if not isinstance(rows, list) or any(not isinstance(row, dict) or not isinstance(row.get('name'), str) or not isinstance(row.get('status'), str) for row in rows):
        return [f'{label}: Operation step data is missing or invalid'], operation
    pattern = re.compile(re.escape(wanted['name']) + r'(?:-([0-9]+)-\1)?')
    count = sum(bool(pattern.fullmatch(row['name'])) and row['status'] in ('running', 'succeeded', 'failed') for row in rows)
    if count != wanted['count']:
        return [f"{label}: ran {count} steps named {wanted['name']}, expected {wanted['count']}"], operation
    return [], operation


def matches(row, wanted):
    """Every key of `wanted` equals the row's value; a list as the wanted value matches any of its items. The word `present` matches
    any value that is not null."""
    return all(row.get(key) is not None if value == 'present' else str(row.get(key)) in (map(str, value) if isinstance(value, list) else [str(value)])
               for key, value in wanted.items())


@registry.step('ufw', ('expect',), {'on', 'rows'}, {'family', 'absent'}, lock='read', names_node=True)
def ufw(run, args):
    node = args['on']
    text, rows = ufw_rows(run, node)
    rows = family_rows(rows, args.get('family'))
    run.evidence_text(f'ufw-{node}-{int(time.time())}.txt', text)

    def wanted(item):
        if 'ref' in item:
            bindings = run.rules.get(item['ref'])
            if bindings is None:
                raise Infra(f"ufw ref {item['ref']} was not bound by a ufw_rule")
            reference = bindings[next(reversed(bindings))]
            found = {key: reference[key] for key in ('to', 'action', 'from', 'comment')}
            if args.get('family') is not None and int(args['family']) == 6:  # the IPv6 line of a rule for both families
                found.update(to=found['to'] + ' (v6)', **{'from': found['from'] + ' (v6)'} if found['from'] == 'Anywhere' else {})
            return found
        return {key: item[key] for key in ('to', 'action', 'from', 'comment') if key in item}

    failures, last = [], 0
    for item in args['rows']:
        found = [row for row in rows if matches(row, wanted(item))]
        label = item.get('ref') or wanted(item)
        if len(found) != 1:
            failures.append(f'ufw {node}: {label} appears {len(found)} times, expected 1')
        elif found[0]['n'] < last:
            failures.append(f'ufw {node}: {label} is out of order (row {found[0]["n"]})')
        else:
            last = found[0]['n']
    for item in args.get('absent') or []:
        if any(matches(row, wanted(item)) for row in rows):
            failures.append(f'ufw {node}: {item.get("ref") or wanted(item)} is present, expected absent')
    return failures


LIST_PATHS = {'firewall:list': 'firewall-rules'}


def record_rows(run, command, node=None, options=(), section='rules', via='cli'):
    """The rows of one part of the answer of a list command, each with the name of its Node. Without `node` the list covers every Node.
    `via: api` reads the same answer from the public API (GET /api/v1/firewall-rules), with no CLI in between; it takes no `args`."""
    key = LIST_ROWS.get(command)
    if key is None:
        raise NotBuilt(f'record of {command} is not built')
    if section not in RECORD_SECTIONS:
        raise Infra(f'record section is one of {RECORD_SECTIONS}, not {section}')
    if via == 'api':
        if options:
            raise Infra('record via api takes no args')
        path = f'/api/v1/{LIST_PATHS[command]}' + (f"?node={run.fleet.nodes[node]['node_id']}" if node else '')
        try:
            answer = run.fleet.api({'method': 'GET', 'path': path, 'body': None, 'headers': {}})
        except fleet_module.FleetError as error:
            raise Infra(str(error)) from error
        if answer['status'] != 200 or not isinstance(answer.get('body'), dict):
            raise Infra(f"{command} via api: HTTP {answer['status']}")
        items = answer['body'].get('data') or []
    else:
        words = [command, *map(str, options)] + (['--node=' + str(run.fleet.nodes[node]['node_id'])] if node else [])
        result = run.cli(words)
        if result['rc'] or not isinstance(result['json'], dict):
            raise Infra(f"{command} failed: exit {result['rc']}")
        items = result['json'].get('nodes') or []
    # `firewall:list` answers per Node: {"nodes": [{"node_id": 1, "node": "app-dev", "rules": [...], "live": {..., "unmatched": [...]}}]};
    # the API's `data` holds the same entries.
    rows = []
    for item in items:
        live = item.get('live') or {}
        part = {'rules': item.get(key), 'managed': item.get('managed'), 'unmatched': live.get('unmatched'), 'live': [live] if live else []}[section]
        rows.extend({'node': item.get('node'), **row} for row in part or [])
    return rows


def in_order(label, rows, wanted):
    """Each wanted row has a match, and the first match of each comes after the match of the one before it."""
    failures, last = [], -1
    for item in wanted:
        places = [index for index, row in enumerate(rows) if matches(row, item)]
        if not places:
            failures.append(f'{label}: no row matches {json.dumps(item, sort_keys=True)}')
        elif later := [index for index in places if index > last]:
            last = later[0]
        else:
            failures.append(f'{label}: {json.dumps(item, sort_keys=True)} comes before a row that must come first')
    return failures


@registry.step('record', ('expect',), {'list'}, {'node', 'where', 'count', 'min', 'order', 'args', 'section', 'via'}, lock='read', names_node=True)
def record(run, args):
    if not {'count', 'min', 'order'} & set(args):
        raise Infra('record needs count, min or order')
    node, section, where = args.get('node'), args.get('section', 'rules'), args.get('where') or {}
    found = [row for row in record_rows(run, args['list'], node, args.get('args') or [], section, args.get('via', 'cli')) if matches(row, where)]
    label = f"record {args['list']} {node or 'all Nodes'} {section}"
    failures = []
    if 'count' in args and len(found) != args['count']:
        failures.append(f"{label}: {len(found)} rows match {json.dumps(where, sort_keys=True)}, expected {args['count']}")
    if 'min' in args and len(found) < args['min']:
        failures.append(f"{label}: {len(found)} rows match {json.dumps(where, sort_keys=True)}, expected at least {args['min']}")
    return failures + (in_order(label, found, args['order']) if 'order' in args else [])


@registry.step('service', ('setup', 'act', 'expect'), {'on', 'name', 'state'}, set(), names_node=True)
def service(run, args):
    """`active` or `inactive` checks a unit; `stop` and `start` change it; `pause` and `resume` freeze and thaw every process of
    the unit (SIGSTOP, SIGCONT) without restarting it. The case's cleanup starts a unit it stopped and resumes a unit it paused,
    so a failed case leaves neither down. Cleanup resumes every unit the case ever paused, resumed or not (SIGCONT is harmless)."""
    node = nodes_of(run, 'service', args['on'])[0]
    if args['state'] not in ('active', 'inactive', 'stop', 'start', 'pause', 'resume'):
        raise Infra('service state is active, inactive, stop, start, pause or resume')
    if args['state'] in ('pause', 'resume'):
        signal = 'SIGSTOP' if args['state'] == 'pause' else 'SIGCONT'
        done = run.fleet.sh(node, shlex.join(['systemctl', 'kill', '--signal=' + signal, args['name']]))
        run.evidence_text('service-' + args['name'] + '.txt', done.stdout + done.stderr)
        paused = run.__dict__.setdefault('paused_services', [])
        if done.returncode:
            return [f'service {node}: {args["state"]} failed: {done.stderr}']
        if args['state'] == 'pause' and (node, args['name']) not in paused:
            paused.append((node, args['name']))
        return []
    verb = args['state'] if args['state'] in ('stop', 'start') else 'is-active'
    done = run.fleet.sh(node, shlex.join(['systemctl', verb, args['name']]))
    run.evidence_text('service-' + args['name'] + '.txt', done.stdout + done.stderr)
    stopped = run.__dict__.setdefault('stopped_services', [])
    if args['state'] == 'stop':
        if done.returncode == 0 and (node, args['name']) not in stopped:
            stopped.append((node, args['name']))
        return [] if done.returncode == 0 else [f'service {node}: stop failed: {done.stderr}']
    if args['state'] == 'start':
        if done.returncode == 0 and (node, args['name']) in stopped:
            stopped.remove((node, args['name']))
        return [] if done.returncode == 0 else [f'service {node}: start failed: {done.stderr}']
    return [] if done.stdout.strip() == args['state'] else [f'service {node} {args["name"]}: {done.stdout.strip()}, expected {args["state"]}']


@registry.step('package', ('expect',), {'on', 'any'}, set(), lock='read', names_node=True)
def package(run, args):
    node = nodes_of(run, 'package', args['on'])[0]
    for name in args['any']:
        done = run.fleet.sh(node, shlex.join(['dpkg-query', '-W', '-f=${db:Status-Status}', name]))
        if done.returncode == 0 and done.stdout.strip() == 'installed':
            return []
    return [f'package {node}: none of {args["any"]} is installed']


@registry.step('ansible_changes', ('expect',), {'operation', 'phases', 'changed'}, set())
def ansible_changes(run, args):
    command = ['runuser', '-u', 'orbit', '--', 'env', 'HOME=/home/orbit', 'ORBIT_HOME=/home/orbit/.orbit',
               'php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/ansible-recaps.php']
    done = run.fleet.sh('gateway', shlex.join(command), timeout=120, stdin_text=json.dumps(args))
    if done.returncode:
        raise Infra(f'Ansible recap read: {done.stderr[-500:]}')
    try:
        document = json.loads(done.stdout)
    except ValueError as error:
        raise Infra('Ansible recap read returned no JSON') from error
    run.evidence_text('ansible-recaps.json', json.dumps(document, indent=2))
    return check_ansible_changes(document, args)


def check_ansible_changes(document, args):
    failures = []
    for phase in args['phases']:
        observed = document.get(phase, {})
        hosts = observed.get('hosts', [])
        if observed.get('status') != 'succeeded' or not hosts:
            failures.append(f'Ansible {phase}: missing successful phase recap')
        for host in hosts:
            if host.get('changed') != args['changed'] or host.get('failed') != 0 or host.get('unreachable') != 0:
                failures.append(f'Ansible {phase}: {host}')
    return failures


@registry.step('doctor', ('expect',), {'node', 'drift'}, set(), lock='read', names_node=True)
def doctor(run, args):
    node = args['node']
    run.sleep(run.acted + REPORT_SECONDS - time.time())
    result = run.cli(['doctor', '--node=' + str(run.fleet.nodes[node]['node_id'])])
    summary = (result['json'] or {}).get('summary') or {}
    if result['rc'] == 0 and summary.get('drift') == args['drift']:
        return []
    return [f"doctor {node}: exit {result['rc']}, drift {summary.get('drift')}, expected {args['drift']}"]


def nodes_of(run, step, value):
    """The Nodes a step names, one name or a list, checked against the fleet."""
    names = value if isinstance(value, list) else [value]
    unknown = [name for name in names if name not in run.fleet.nodes]
    if unknown:
        raise Infra(f'{step}: not Nodes of the fleet: {unknown}')
    return names


@registry.step('agent_report', ('setup',), {'node'}, set(), lock='global')
def agent_report(run, args):
    """Wait for one report of every agent after the change the case made. The agents report at a tick of 60 s whose phase is not
    known, so the wait is the same as the one of `doctor`; it is one call, whatever the number of Nodes."""
    nodes_of(run, 'agent_report', args['node'])
    run.sleep(REPORT_SECONDS)
    return []


@registry.step('node_down', ('setup',), {'node'}, set(), lock='global')
def node_down(run, args):
    """Stop the agent and SSH of a Node, then wait until the Gateway counts the agent as offline. The restore of `base` brings the Node back."""
    node = nodes_of(run, 'node_down', args['node'])
    if len(node) != 1:
        raise Infra('node_down stops one Node')
    stopped = run.fleet.sh(node[0], 'systemctl stop orbit-agent ssh.socket ssh.service')
    if stopped.returncode:
        raise Infra(f'node_down {node[0]}: {stopped.stderr.strip()[-200:]}')
    run.sleep(OFFLINE_SECONDS)
    return []


@registry.step('node_access_remove', ('setup',), {'consumer', 'serving'}, set(), lock='global')
def node_access_remove(run, args):
    """Remove the access of the consumer Node to the serving Node, with the CLI of the operator."""
    consumer = nodes_of(run, 'node_access_remove', args['consumer'])[0]
    serving = nodes_of(run, 'node_access_remove', args['serving'])[0]
    result = run.cli(['node:access:remove', str(run.fleet.nodes[consumer]['node_id']), str(run.fleet.nodes[serving]['node_id']), '--force'])
    if result['rc']:
        return [f"node_access_remove {args['consumer']} {args['serving']}: exit {result['rc']}"]
    return []


def recorded_guest(run, payload):
    """Test support on the mounted candidate Gateway, as its managed user. Never a production endpoint."""
    disabled = 'curl_exec,curl_multi_exec,fsockopen,pfsockopen,stream_socket_client,exec,shell_exec,passthru,system,proc_open,popen'
    command = ['runuser', '-u', 'orbit', '--', 'env', 'HOME=/home/orbit', 'ORBIT_HOME=/home/orbit/.orbit',
               'php', '-d', 'disable_functions=' + disabled, fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/recorded-read.php']
    done = run.fleet.sh('gateway', shlex.join(command), stdin_text=json.dumps(payload))
    if done.returncode:
        raise Infra(f'recorded Gateway support: exit {done.returncode}: {(done.stderr or done.stdout)[-500:]}')
    try:
        return json.loads(done.stdout)
    except ValueError as error:
        raise Infra('recorded Gateway support returned no JSON') from error


def executor_guest(run, payload):
    """The executor proof signer on the nested Gateway, as its managed user (tools/swamp-proof-guest/executor-order.php)."""
    command = ['runuser', '-u', 'orbit', '--', 'env', 'HOME=/home/orbit', 'ORBIT_HOME=/home/orbit/.orbit',
               'php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/executor-order.php']
    done = run.fleet.sh('gateway', shlex.join(command), stdin_text=json.dumps(payload))
    if done.returncode:
        raise Infra(f'executor proof signer: exit {done.returncode}: {(done.stderr or done.stdout)[-500:]}')
    try:
        return json.loads(done.stdout)
    except ValueError as error:
        raise Infra('executor proof signer returned no JSON') from error


@registry.step('executor_key', ('setup',), set(), set(), lock='global')
def executor_key(run, args):
    """Make the proof-only key on the nested Gateway and pin its public half there (docs/reference/executor.md#proof-key). A new pin
    takes effect for the next Operation: the Gateway's config is cleared and Horizon restarted."""
    key = executor_guest(run, {'mode': 'key'})
    run.evidence_text('executor-proof-public-key.txt', key['public_key'] + '\n')
    if key['changed']:
        clear = ['runuser', '-u', 'orbit', '--', 'php', fleet_module.NODE_CHECKOUT + '/apps/gateway/artisan', 'config:clear']
        for command in (shlex.join(clear), 'systemctl restart orbit-gateway-horizon.service'):
            done = run.fleet.sh('gateway', command, timeout=120)
            if done.returncode:
                raise Infra(f'executor proof key: {command}: exit {done.returncode}: {(done.stderr or done.stdout)[-300:]}')
    return []


RELAY = '/usr/local/libexec/orbit-executor'
# How each caller reaches the executor's socket on the Node. Only `relay` is an allowed caller from a shell: the observer is the other.
EXECUTOR_CALLERS = {
    'relay': f'sudo -n -u orbit-executor-relay {RELAY} relay',
    'root_outside_observer': f'{RELAY} relay',
    'relay_other_program': ("runuser -u orbit-executor-relay -- python3 -c 'import socket, sys; s = socket.socket(socket.AF_UNIX); "
                            's.connect("/run/orbit-executor.sock"); s.sendall(sys.stdin.buffer.read() + b"\\n"); s.shutdown(socket.SHUT_WR); '
                            "sys.stdout.write(s.recv(65536).decode())'"),
}


# Report the kernel's connect result before the relay can wrap it as a generic I/O error.
EXECUTOR_SOCKET_PROBE = shlex.join(['runuser', '-u', 'nobody', '--', 'python3', '-c', """
import socket

with socket.socket(socket.AF_UNIX) as connection:
    try:
        connection.connect('/run/orbit-executor.sock')
    except OSError as error:
        print(error.errno)
    else:
        print(0)
"""])

EXECUTOR_JOURNAL = '/var/lib/orbit/executor/journal'
# A proof.noop finishes in milliseconds once the observer hands it over: after the last publish the step waits this long, once,
# and then reads the executor's journal and log a single time.
EXECUTOR_RESULT_SECONDS = 3


def executor_refusals(run, node, since, refusal):
    """The executor's log since `since`, and how many of its lines hold `refusal`."""
    log = run.fleet.sh(node, shlex.join(['journalctl', '-u', 'orbit-executor.service', '--since', since, '--no-pager', '-o', 'cat'])).stdout
    return log, len([line for line in log.splitlines() if refusal in line])


def executor_done(run, node):
    """The executor journal's `done` records, one per action that ran."""
    records = (json_line(line) for line in run.fleet.sh(node, shlex.join(['cat', EXECUTOR_JOURNAL])).stdout.splitlines())
    return [record for record in records if record.get('record') == 'done']


def json_line(line):
    try:
        value = json.loads(line)
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


# The Gateway signs an order to expire 5 s after it signs it: a replay must reach the executor before that.
EXECUTOR_ORDER_EXPIRY_MS = 5000


@registry.step('executor_publish', ('act', 'expect'), {'on', 'operation', 'expect'}, {'count', 'tamper', 'replay'})
def executor_publish(run, args):
    """Publish signed proof.noop orders as `executor-order` on the Node's channel through the nested Gateway's own signer and
    publisher, so they reach the executor only through the observer (ADR 0266 slice 2). `tamper` makes one order security test's
    order. `replay: true` publishes each order twice, the exact same wire, before the one wait, so the second copy arrives inside
    the first one's expiry; its action must then have run exactly once. After one wait of EXECUTOR_RESULT_SECONDS, `done: true`
    needs a `done` journal record of every first copy and saves the latency from the Gateway's publish to the executor's result as
    evidence; `refused: <code>` needs each order, or each replayed copy, refused on the observer path with that code. A replay's
    refusal may carry the first result or not, as the copies race: the proof checks the security property, not the timing."""
    node = nodes_of(run, 'executor_publish', args['on'])[0]
    # `operation` only names the evidence: the Gateway's proof support gives each order its own numeric Operation id.
    payload = {'mode': 'publish', 'node': run.fleet.nodes[node]['node_id'], 'count': args.get('count', 1)}
    payload.update({key: args[key] for key in ('tamper', 'replay') if key in args})
    expect = args['expect']
    refusal = 'from Observer: ' + expect.get('refused', '')
    since = run.fleet.sh(node, 'date -u +%Y-%m-%dT%H:%M:%S').stdout.strip()
    # `since` has whole seconds, so an earlier step's refusal can fall inside it: count only the refusals after this publish.
    before = executor_refusals(run, node, since, refusal)[1] if 'refused' in expect else 0
    orders = executor_guest(run, payload)['orders']
    firsts = [order for order in orders if not order.get('replay')]
    replays = [order for order in orders if order.get('replay')]
    run.sleep(EXECUTOR_RESULT_SECONDS)
    failures = [f'executor {node}: replay of {order["operation"]} published {order["published_ms"] - first["published_ms"]} ms after it, '
                f'past the {EXECUTOR_ORDER_EXPIRY_MS} ms expiry'
                for first, order in zip(firsts, replays) if order['published_ms'] - first['published_ms'] >= EXECUTOR_ORDER_EXPIRY_MS]
    if 'refused' in expect:
        log, count = executor_refusals(run, node, since, refusal)
        run.evidence_text(f'executor-ws-{args["operation"]}.txt', log)
        wanted = len(replays) if replays else len(orders)
        failures += [] if count - before >= wanted else [
            f'executor {node} over the WebSocket: {wanted - (count - before)} of {wanted} orders not refused with "{refusal}" within {EXECUTOR_RESULT_SECONDS} s']
    records = executor_done(run, node) if expect.get('done') or replays else []
    runs = [record.get('operation') for record in records]
    failures += [f'executor {node}: Operation {order["operation"]} ran {runs.count(order["operation"])} times for an order and its replay, not once'
                 for order in replays if runs.count(order['operation']) != 1]
    if expect.get('done'):
        failures += executor_latency(run, node, args['operation'], firsts, records)
    return failures


def executor_latency(run, node, label, orders, records):
    """Every order has a `done` journal record; the latency from the Gateway's publish to that record goes to the evidence."""
    done = {record.get('nonce'): record for record in records}
    found = [(order, done[order['nonce']]) for order in orders if order['nonce'] in done]
    if len(found) < len(orders):
        return [f'executor {node} over the WebSocket: {len(orders) - len(found)} of {len(orders)} orders have no done record within {EXECUTOR_RESULT_SECONDS} s']
    summary = latency_summary([record['at_ms'] - order['published_ms'] for order, record in found])
    summary['statuses'] = sorted({journal_status(record) for _, record in found})
    run.evidence_text(f'executor-ws-{label}.json', json.dumps(summary, indent=2) + '\n')
    return [] if summary['statuses'] == ['done'] else [f'executor {node}: results {summary["statuses"]}']


def journal_status(record):
    """How a journal `done` record's action ended: the executor nests it as `outcome.status`."""
    outcome = record.get('outcome')
    return outcome.get('status') if isinstance(outcome, dict) else None


def latency_summary(values):
    """p50, p95 and max of a list of latencies in milliseconds, with the sorted list."""
    latencies = sorted(values)
    return {'count': len(latencies), 'p50_ms': latencies[len(latencies) // 2],
            'p95_ms': latencies[min(len(latencies) - 1, (len(latencies) * 95) // 100)], 'max_ms': latencies[-1], 'latencies_ms': latencies}


def executor_runs(run, node, operation):
    """How many times the executor ran the action of one Operation: its `done` journal records."""
    return [record.get('operation') for record in executor_done(run, node)].count(operation)


@registry.step('executor_round_trip', ('act', 'expect'), {'on', 'operation'}, {'count'})
def executor_round_trip(run, args):
    """`count` round trips on the waiting request's path (ADR 0266 slice 3), one after another, through the nested Gateway's proof
    support: each records an `executor.proof` Operation, publishes its signed order as `executor-order`, and waits for the result
    with ExecutorResultWait within ORBIT_EXECUTOR_WAIT_MS. Every trip needs an observed `accepted` before `done`, the same
    result recorded on its Operation by the listener, and one run in the executor's journal. The latency from publish to the result in the waiter
    goes to the evidence as p50, p95 and max."""
    node = nodes_of(run, 'executor_round_trip', args['on'])[0]
    answer = executor_guest(run, {'mode': 'round_trip', 'node': run.fleet.nodes[node]['node_id'], 'count': args.get('count', 1)})
    trips = answer['round_trips']
    runs = [record.get('operation') for record in executor_done(run, node)]
    summary = latency_summary([trip['latency_ms'] for trip in trips])
    accepted = [trip['accepted_ms'] for trip in trips if trip['accepted_ms'] is not None]
    summary.update({'wait_bound_ms': answer['wait_ms'], 'accepted_ms': latency_summary(accepted) if accepted else None,
                    'statuses': sorted({trip['status'] for trip in trips})})
    run.evidence_text(f'executor-round-trip-{args["operation"]}.json', json.dumps({'summary': summary, 'round_trips': trips}, indent=2) + '\n')
    failures = [] if len(trips) == args.get('count', 1) else [f'executor {node}: {len(trips)} round trips, expected {args.get("count", 1)}']
    for trip in trips:
        operation = trip['operation']
        line = trip['line'] or {}
        if trip['status'] != 'done' or line.get('repeat') is not False:
            failures.append(f'executor {node}: Operation {operation} waited {trip["status"]}, line {line}')
        elif trip['accepted_ms'] is None:
            failures.append(f'executor {node}: Operation {operation} completed without prior acceptance')
        if trip['recorded'] != trip['line']:
            failures.append(f'executor {node}: Operation {operation} recorded {trip["recorded"]}, the waiter got {trip["line"]}')
        if runs.count(operation) != 1:
            failures.append(f'executor {node}: Operation {operation} ran {runs.count(operation)} times, not once')
    return failures


def first_result(line):
    """A result line without what a repeat changes: the `repeat` mark and the Node's clock."""
    return {key: value for key, value in (line or {}).items() if key not in ('repeat', 'node_clock_ms')}


@registry.step('executor_power', ('act', 'expect'), {'on', 'instance', 'operation'}, {'action', 'vite_port'})
def executor_power(run, args):
    """One signed sleep/discard on a durable proof Operation, with an independent read of its on-Node receipt.
    When given a Vite port, confirm the clone's T3 service is active and Vite serves its client before sending the order."""
    node = nodes_of(run, 'executor_power', args['on'])[0]
    action = args.get('action', 'sleep')
    if 'vite_port' in args:
        instance, port = int(args['instance']), int(args['vite_port'])
        command = shlex.join(['incus', '--project', 'orbit-instances', 'exec', f'instance-{instance}', '--',
                              'sh', '-ec', 'systemctl is-active --quiet t3 && exec curl "$@"', 'sh',
                              '--noproxy', '*', '--fail', '--silent', '--show-error', '--max-time', '2', '--retry', '5',
                              '--retry-connrefused', '--retry-max-time', '15', '--output', '/dev/null',
                              f'http://127.0.0.1:{port}/@vite/client'])
        ready = run.fleet.sh(node, command, timeout=30)
        if ready.returncode:
            raise Infra(f'executor power: T3 or Vite is not ready in Instance {instance}: {ready.stderr.strip()[-200:]}')
    answer = executor_guest(run, {'mode': 'power', 'node': run.fleet.nodes[node]['node_id'],
                                 'instance': args['instance'], 'action': action})
    line = answer.get('line') or {}
    operation = answer['operation']
    failures = []
    if answer.get('status') != 'done' or answer.get('operation_status') != 'succeeded' or line.get('status') != 'done' or answer.get('recorded') != line:
        failures.append(f'executor {node}: power Operation {operation} did not complete and record its result')
    if line.get('action') != action or line.get('target') != str(answer['instance']):
        failures.append(f'executor {node}: power result has the wrong action or Instance')
    if executor_runs(run, node, operation) != 1:
        failures.append(f'executor {node}: power action must have exactly one done journal record')
    instance = int(answer['instance'])
    base = f'/var/lib/orbit/executor/power/{instance}'
    if action == 'sleep':
        read = run.fleet.sh(node, f'cat {base}/receipt.json')
        if read.returncode:
            reason = line.get('code') or answer.get('status')
            raise Infra(f'executor power: no readable sleep receipt for Operation {operation} ({reason})')
        receipt = json.loads(read.stdout)
        answer['receipt'] = receipt
        if receipt.get('sleep') != 'frozen' or receipt.get('plan') != 'ready' or receipt.get('residual_anon_bytes', 1 << 63) > 32 << 20:
            failures.append(f'executor {node}: clone did not hibernate with a complete plan within the residual policy')
        if answer.get('instance_name') == 'default':
            failures.append('executor power: a default Instance does not establish the real-clone proof')
        check = run.fleet.sh(node, f'test -s {base}/plan.json && test -s {base}/limits.json && test -f /data/caddy/orbit/hibernation/app-instance-{instance}.asleep')
        if check.returncode:
            failures.append('executor power: committed plan, limits record or asleep marker missing')
    else:
        check = run.fleet.sh(node, f'test ! -e {base}/plan.json && test ! -e {base}/limits.json')
        if check.returncode:
            failures.append('executor power: discard left a plan or limits record')
    run.evidence_text(f'executor-power-{args["operation"]}.json', json.dumps(answer, indent=2) + '\n')
    return failures


@registry.step('executor_lost_result', ('act', 'expect'), {'on', 'operation'}, set())
def executor_lost_result(run, args):
    """A lost result recovered by a repeat (ADR 0266 slice 3). The proof support runs one `executor.proof` order, drops its hand-off
    from Valkey, and shows that a new waiting request then times out. It then signs a new order, with a new nonce, for the same
    Operation. The executor must answer `repeat` with the first result, the waiter must get it, the Operation must keep the first
    result, and the executor's journal must show one run."""
    node = nodes_of(run, 'executor_lost_result', args['on'])[0]
    answer = executor_guest(run, {'mode': 'lost_result', 'node': run.fleet.nodes[node]['node_id']})
    run.evidence_text(f'executor-lost-result-{args["operation"]}.json', json.dumps(answer, indent=2) + '\n')
    operation, recorded, recovered = answer['operation'], answer['recorded'] or {}, answer['recovered']
    checks = [
        (answer['dropped']['status'] == 'done' and recorded.get('status') == 'done' and recorded.get('repeat') is False,
         f'the first order: waited {answer["dropped"]["status"]}, recorded {recorded}'),
        (answer['lost']['status'] == 'timeout', f'the waiter after the dropped hand-off got {answer["lost"]["status"]}, not timeout'),
        (answer['repeat_nonce'] != answer['first_nonce'], 'the repeat reused the first nonce'),
        (recovered['status'] == 'done' and (recovered['line'] or {}).get('repeat') is True,
         f'the repeat: waited {recovered["status"]}, line {recovered["line"]}'),
        (first_result(recovered['line']) == first_result(recorded), f'the repeat {recovered["line"]} is not the first result {recorded}'),
        (answer['status'] == 'succeeded', f'the Operation ended {answer["status"]}'),
    ]
    failures = [f'executor {node}: Operation {operation}: {message}' for passed, message in checks if not passed]
    runs = executor_runs(run, node, operation)
    return failures + ([] if runs == 1 else [f'executor {node}: Operation {operation} ran {runs} times, not once'])


@registry.step('executor_order', ('act', 'expect'), {'on', 'operation', 'expect'}, {'as', 'nonce', 'save'})
def executor_order(run, args):
    """Sign one proof.noop order for the Node and hand it to the executor as one caller. `expect` names the result line's fields, or
    `refused_caller` with the executor's logged refusal code (an empty reply), or `connect: denied` for a user the socket's mode
    refuses."""
    node = nodes_of(run, 'executor_order', args['on'])[0]
    caller = args.get('as', 'relay')
    expect = args['expect']
    if caller == 'other_user' and expect == {'connect': 'denied'}:
        done = run.fleet.sh(node, EXECUTOR_SOCKET_PROBE)
        run.evidence_text(f'executor-{caller}-{args["operation"]}.txt', done.stdout + done.stderr)
        if done.returncode == 0 and done.stdout.strip() == str(errno.EACCES):
            return []
        return [f'executor {node} {caller}: expected connect EACCES, got exit {done.returncode}, errno {done.stdout.strip()!r}']
    if caller not in EXECUTOR_CALLERS:
        raise Infra(f'executor_order: unknown caller or expectation for {caller}')
    node_id = run.fleet.nodes[node]['node_id']
    payload = {'mode': 'order', 'node': node_id, 'operation': args['operation']}
    if 'nonce' in args:
        payload['nonce'] = run.names[args['nonce']]
    signed = executor_guest(run, payload)
    if 'save' in args:
        run.names[args['save']] = signed['nonce']
    since = run.fleet.sh(node, 'date -u +%Y-%m-%dT%H:%M:%S').stdout.strip()
    done = run.fleet.sh(node, EXECUTOR_CALLERS[caller], stdin_text=signed['order'])
    run.evidence_text(f'executor-{caller}-{args["operation"]}.txt', done.stdout + done.stderr)
    if 'refused_caller' in expect:
        failures = [] if done.stdout.strip() == '' else [f'executor {node} {caller}: a refused caller got a reply: {done.stdout[-200:]}']
        log = run.fleet.sh(node, shlex.join(['journalctl', '-u', 'orbit-executor.service', '--since', since, '--no-pager', '-o', 'cat']))
        if expect['refused_caller'] not in log.stdout:
            failures.append(f'executor {node} {caller}: no {expect["refused_caller"]} in the executor log')
        return failures
    lines = [line for line in done.stdout.splitlines() if line.strip()]
    if done.returncode or len(lines) != 2:
        return [f'executor {node} {caller}: exit {done.returncode}, {len(lines)} lines: {(done.stdout + done.stderr)[-300:]}']
    accepted, result = (json.loads(line) for line in lines)
    failures = [] if accepted == {'status': 'accepted'} else [f'executor {node}: first line {accepted}']
    failures += [f'executor {node} {key}: {result.get(key)!r}, expected {value!r}' for key, value in expect.items() if result.get(key) != value]
    return failures


@registry.step('node_fixture', ('setup',), {'kind', 'as'}, {'consumer', 'serving', 'rule'}, lock='global')
def node_fixture(run, args):
    if args['kind'] == 'retained' and not all(key in args for key in ('consumer', 'serving')):
        raise Infra('a retained Node fixture needs consumer and serving Nodes')
    if 'rule' in args and (args['kind'] != 'managed' or not isinstance(args['rule'], dict)):
        raise Infra('a Node fixture rule needs the managed kind and the rule\'s port, protocol, source and action')
    payload = {'mode': 'fixture', **{key: value for key, value in args.items() if key != 'as'}}
    for key in ('consumer', 'serving'):
        if key in payload:
            payload[key] = run.fleet.nodes[payload[key]]['node_id']
    value = recorded_guest(run, payload)
    run.names.update({f"{args['as']}.{key}": item for key, item in value.items()})
    return []


@registry.step('recorded_request', ('act',), {'node', 'caller', 'expect'}, {'agent', 'age'}, lock='global')
def recorded_request(run, args):
    """An audited HTTP-kernel request, with optional request-local agent view and clock for exact boundaries."""
    payload = {'mode': 'request', **{key: value for key, value in args.items() if key != 'expect'}}
    payload['caller'] = run.fleet.nodes[args['caller']]['node_id']
    document = recorded_guest(run, payload)
    run.evidence_text('recorded-request.json', json.dumps(document, indent=2))
    return check_json(document, args['expect'])


def unchanged_providers(step_args, file_baseline):
    names = step_args.get('what') or [name for name in file_baseline if name != 'operations']
    unknown = [name for name in names if name not in BASELINE_PROVIDERS]
    if unknown:
        raise Infra(f'unknown baseline provider {unknown}')
    return list(names)


def snapshot(run, provider):
    """The state of one provider as a value that compares equal when nothing changed, with the port of each entry for `except`."""
    node = run.target
    if provider == 'ufw':
        return [(row['to'], row['action'], row['from'], row['comment']) for row in ufw_rows(run, node)[1]]
    if provider == 'rules':
        return [(row['to'], row['action'], row['from'], row['comment']) for row in node_rows(run, node)[1]]
    if provider == 'firewall_records':
        return [json.dumps(row, sort_keys=True) for row in record_rows(run, 'firewall:list', node)]
    if provider == 'listeners':
        return [line.split()[-2] for line in run.fleet.sh(node, 'ss -Htlun').stdout.splitlines() if len(line.split()) > 3]
    if provider == 'node_records':
        return [json.dumps(recorded_guest(run, {'mode': 'snapshot'}), sort_keys=True)]
    # Operations are append-only. The newest matching ID detects additions even when older rows leave the newest page.
    return [str(max(operation_ids(run), default=0))]


def without_port(provider, entries, port):
    if port is None:
        return sorted(entries)
    if provider in ('ufw', 'rules'):
        return sorted(entry for entry in entries if not re.match(rf'{port}(/|:|$)', entry[0]))
    if provider == 'firewall_records':
        return sorted(entry for entry in entries if str(json.loads(entry).get('port')) != str(port))
    if provider == 'listeners':
        return sorted(entry for entry in entries if not entry.endswith(f':{port}'))
    return sorted(entries)


@registry.step('unchanged', ('expect',), {'since'}, {'except', 'what', 'request'}, lock='read')
def unchanged(run, args):
    if args['since'] != 'act':
        raise NotBuilt('unchanged supports since: act only')
    port = (args.get('except') or {}).get('port')
    failures = []
    for provider in unchanged_providers(args, run.spec.baseline):
        before = without_port(provider, run.baseline[provider], port)
        after = without_port(provider, snapshot(run, provider), port)
        if before != after:
            added = [str(item) for item in after if item not in before]
            removed = [str(item) for item in before if item not in after]
            failures.append(f'unchanged {provider}: added {added[:3]}, removed {removed[:3]}')
    return failures


def take_baseline(run, steps):
    """Record the providers that the case's `unchanged` steps compare, at the start of `act`."""
    run.baseline = {}
    for step in steps:
        if step.name == 'unchanged':
            for provider in unchanged_providers(step.args, run.spec.baseline):
                if provider not in run.baseline:
                    run.baseline[provider] = snapshot(run, provider)


@registry.step('ufw_concurrency', ('expect',), {'on'}, set(), lock='global')
def ufw_concurrency(run, args):
    root = Path(__file__).resolve().parents[3]
    guest = root / 'tools/swamp-proof-guest/ufw_concurrency.py'
    # Converge installs the proof's candidate delivery, which may be a build of the checkout.
    manifest, _, _ = fleet_module.candidate_delivery()
    digest = manifest['artifacts']['linux-x86_64']['sha256']
    done = run.fleet.sh(args['on'], f'python3 - {shlex.quote(digest)}', timeout=175, stdin_text=guest.read_text())
    run.evidence_text('ufw-concurrency.txt', done.stdout + done.stderr)
    return ['Concurrent routes failed the saved and live rule proof'] if done.returncode else []


@registry.step('ufw_delete', ('setup', 'negative'), {'on', 'to'}, {'from'}, names_node=True)
def ufw_delete(run, args):
    """Delete the rows of the target that match `to` and `from`, to break an effect on purpose."""
    node = args['on']
    wanted = {'to': args['to'], **({'from': args['from']} if 'from' in args else {})}
    found = [row['n'] for row in family_rows(ufw_rows(run, node)[1], 4) if matches(row, wanted)]
    if not found:
        raise Infra(f'ufw_delete: no row matches {wanted}')
    for number in sorted(found, reverse=True):
        deleted = run.fleet.sh(node, f'ufw --force delete {number}')
        if deleted.returncode:
            raise Infra(f'ufw_delete: ufw failed: {deleted.stderr.strip()[-200:]}')
    return []


@registry.step('ipv6_addresses', ('setup',), {'nodes'}, set(), lock='global')
def ipv6_addresses(run, args):
    """Give each Node an IPv6 address on the interface of its bridge address, then check that the Nodes reach each other."""
    nodes = args['nodes']
    unknown = [node for node in nodes if node not in run.fleet.nodes]
    if unknown:
        raise Infra(f'ipv6_addresses: unknown Nodes {unknown}')
    for node in nodes:
        bridge = run.fleet.nodes[node]['bridge']
        address = IPV6_PREFIX + bridge.rsplit('.', 1)[1]
        added = run.fleet.sh(node, f"ip -6 addr replace {address}/64 dev $(ip -4 -o addr show | awk '/ {bridge}\\//{{print $2}}') nodad")
        if added.returncode:
            return [f'ipv6_addresses {node}: {added.stderr.strip()[-200:]}']
        run.fleet.nodes[node]['bridge6'] = address
        # The IPv4 allowance for the proof network has no IPv6 twin: the default policy would block the control port.
        allowed = run.fleet.sh(node, f"ufw allow from {IPV6_PREFIX}/64 comment 'proof-network'")
        if allowed.returncode:
            return [f'ipv6_addresses {node}: ufw: {(allowed.stdout + allowed.stderr).strip()[-200:]}']
    failures = []
    for node in nodes:
        for other in nodes:
            if other != node and run.fleet.sh(node, f"ping -6 -c 1 -W 3 {run.fleet.nodes[other]['bridge6']}").returncode:
                failures.append(f'ipv6_addresses: {node} does not reach {other} over IPv6')
    return failures


def install_shim(run, node):
    """Put the ufw shim in place on the Node, once. The real program is kept as ufw.real."""
    if node in run.shimmed:
        return
    done = run.fleet.sh(node, f'mkdir -p {SHIM_DIR} && [ -e /usr/sbin/ufw.real ] || mv /usr/sbin/ufw /usr/sbin/ufw.real; cat > /usr/sbin/ufw && chmod 755 /usr/sbin/ufw',
                        stdin_text=UFW_SHIM)
    if done.returncode:
        raise Infra(f'the ufw shim could not be installed on {node}: {done.stderr.strip()[-200:]}')
    run.shimmed.add(node)


def release_lock(run, node):
    """End the lock that `busy_node` holds (its holder leads its own process group): the stalled writes go on."""
    run.fleet.sh(node, f'kill -- -$(cat {SHIM_DIR}/holder.pid) 2>/dev/null; '
                       # On an nft Node the holder paused the executor: resume it even if the holder is gone.
                       'p=$(systemctl show -p MainPID --value orbit-executor 2>/dev/null); [ "${p:-0}" -gt 0 ] && kill -CONT "$p"; true')


def remove_shim(run, node):
    """Release the lock, drop the state and put the real ufw back."""
    release_lock(run, node)
    run.fleet.sh(node, f'rm -rf {SHIM_DIR}; [ -e /usr/sbin/ufw.real ] && mv -f /usr/sbin/ufw.real /usr/sbin/ufw; true')
    run.shimmed.discard(node)


def role_firewall_fault(run, node, *, clear=False):
    """Fault the database add's firewall input on the disposable Gateway, after admission builds the intent."""
    node_id = int(run.fleet.nodes[node]['node_id'])
    trigger = f'orbit_proof_role_firewall_{node_id}'
    if clear:
        sql = f'DROP TRIGGER {trigger}'
    else:
        sql = f"""CREATE TRIGGER {trigger} AFTER UPDATE OF input ON operations
            WHEN NEW.kind = 'node.role_add' AND NEW.node_id = {node_id}
                AND json_extract(NEW.input, '$.native_role.role') = 'database'
                AND json_type(OLD.input, '$.native_role') IS NULL
                AND json_type(NEW.input, '$.native_role.firewall.desired') = 'array'
            BEGIN
                UPDATE operations SET input = json_insert(NEW.input, '$.native_role.firewall.desired[#]',
                    json_array('ufw', 'allow', '65536/tcp')) WHERE id = NEW.id;
            END"""
    done = run.fleet.incus_exec('gateway', ['sqlite3', '-bail', '-cmd', '.timeout 3000',
                                            '/home/orbit/.orbit/gateway.sqlite', sql])
    if done.returncode:
        raise Infra(f'role firewall fault on {node}: {done.stderr.strip()[-200:]}')
    if clear:
        run.role_firewall_faults.remove(node)
    else:
        run.role_firewall_faults.add(node)


@registry.step('fault', ('setup', 'act'), set(), {'on', 'command', 'fail_after', 'phase', 'clear'}, names_node=True)
def fault(run, args):
    if args.get('clear'):
        if set(args) != {'clear'}:
            raise Infra('fault clear takes no other key')
        for node in sorted(run.role_firewall_faults):
            role_firewall_fault(run, node, clear=True)
        for node in sorted(run.shimmed):
            remove_shim(run, node)
        return []
    if 'phase' in args:
        if set(args) != {'phase', 'on'} or args['phase'] != 'role-firewall':
            raise Infra('a role firewall fault needs phase: role-firewall and on: NODE')
        role_firewall_fault(run, args['on'])
        return []
    missing = {'on', 'command', 'fail_after'} - set(args)
    if missing:
        raise Infra(f'fault lacks {sorted(missing)}')
    if args['command'] != 'ufw':
        raise NotBuilt(f"fault of {args['command']} is not built: only ufw")
    after = args['fail_after']
    word, count = str(after.get('match', '')), int(after.get('count', 0))
    if not re.fullmatch(r'[a-z-]+', word) or count < 0:
        raise Infra('fault fail_after needs a match of lower-case letters and a count of 0 or more (0: every write fails)')
    install_shim(run, args['on'])
    run.fleet.sh(args['on'], f"printf 'WORD=%s\\nAFTER=%s\\nSEEN=0\\n' {word} {count} > {SHIM_DIR}/fault")
    return []


@registry.step('busy_node', ('setup',), {'on'}, {'command', 'seconds'}, names_node=True)
def busy_node(run, args):
    """Hold one firewall write on the Node: the shim stalls its ufw writes behind a lock, and a real `firewall:allow` of a spare port
    starts and waits there. The Gateway holds the Node's firewall target for that Operation until `cleanup` releases the lock."""
    node, command = args['on'], args.get('command', 'firewall:allow')
    if command not in ('firewall:allow', 'firewall:deny'):
        raise NotBuilt(f'busy_node of {command} is not built')
    seconds = int(args.get('seconds', BUSY_SECONDS))
    install_shim(run, node)
    if node_backend(run, node) == 'nft':
        # Orbit's nftables table runs no ufw program to stall: pause the executor instead, so the order stays in flight and the
        # Operation holds the Node. The holder resumes it when it ends, at the timeout or when the case's cleanup ends it.
        # By the unit's main PID: a `pkill -f` pattern would match this holder's own command line and stop it too.
        script = (f'p=$(systemctl show -p MainPID --value orbit-executor); [ "$p" -gt 0 ] || exit 1; '
                  f'kill -STOP "$p"; trap \'kill -CONT "$p"\' EXIT TERM; sleep {seconds}')
        holder = f'setsid nohup sh -c {shlex.quote(script)} >/dev/null 2>&1 </dev/null & echo $! > {SHIM_DIR}/holder.pid'
    else:
        holder = f'setsid nohup flock -x {SHIM_DIR}/stall sleep {seconds} >/dev/null 2>&1 </dev/null & echo $! > {SHIM_DIR}/holder.pid'
    run.fleet.sh(node, f'touch {SHIM_DIR}/stall; {holder}')
    port = free_run(run.fleet.sh(node, 'ss -Htlun').stdout, {int(value) for value in run.names.values() if str(value).isdigit()}, 1)
    process = run.fleet.cli_background([command, str(port), '--node=' + str(run.fleet.nodes[node]['node_id']), '--protocol=tcp', '--label=proof-busy'])
    run.background.append(process)
    if not process.started(30):
        return [f'busy_node: the {command} did not start in 30 s']
    return []


def clone_fixture(run, args, lane='CloneLane', module='clone_lifecycle', anonymous=False):
    import importlib

    from clone_lifecycle import ProofFailure

    run.clone_lane = getattr(importlib.import_module(module), lane)(run, fleet_module)
    run.clone_lane.anonymous_source = anonymous
    try:
        run.clone_lane.setup(**args)
    except ProofFailure as error:
        return [str(error)]
    return []


@registry.step('route_fixture', ('setup',), {'repository', 'branch'}, {'project_type', 'root'}, lock='global')
def route_fixture(run, args):
    from clone_lifecycle import ProofFailure
    from route_lifecycle import RouteLane

    run.clone_lane = RouteLane(run, fleet_module)
    run.clone_lane.anonymous_source = True
    try:
        run.clone_lane.setup(**args)
    except ProofFailure as error:
        return [str(error)]
    return []


# conn:environment:renew: a clone whose create registered its server (names `env`, `instance`), and the facts a renewal changes.
@registry.step('renew_fixture', ('setup',), {'repository', 'branch'}, {'sibling'}, lock='global')
def renew_fixture(run, args):
    """conn:environment:renew's fixture (tools/swamp-proof-guest/conn_renew.py): a clone whose create registered its container server
    with the Gateway, and the names `env` (its environment id) and `instance`."""
    import conn_renew

    return conn_renew.setup(run, fleet_module, args)


@registry.step('renew_facts', ('setup', 'expect'), set(), {'expect', 'after', 'cleanup_seconds', 'save'})
def renew_facts(run, args):
    """What a renewal changes, with no session in it: the Gateway's row of the fixture's server, whether its stored session works at
    the server, the sessions the server lists, and the exec output files the Node's Incus keeps for the container. `after` adds
    `ends_later`; `cleanup_seconds` first waits for the cleanup a renewal admits; `save` keeps fact paths as names."""
    from clone_lifecycle import ProofFailure, ProofInfrastructure

    lane = getattr(run, 'clone_lane', None)
    if not hasattr(lane, 'facts'):
        raise Infra('renew_facts needs renew_fixture first')
    try:
        facts = lane.facts(after=args.get('after'), cleanup_seconds=args.get('cleanup_seconds', 0))
    except ProofInfrastructure as error:
        raise Infra(str(error)) from None
    except ProofFailure as error:
        raise Failed(str(error)) from None
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(facts, path)
    return [f'renew_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


@registry.step('conn_restart_history', ('setup',), set(), set())
def conn_restart_history(run, args):
    """Case input: a completed restart from before the routes were retired."""
    run.names['historical_restart'] = run.clone_lane.plant_restart_history()
    return []


@registry.step('conn_restart_facts', ('setup', 'expect'), set(), {'expect', 'save'})
def conn_restart_facts(run, args):
    """The registered fixture server's live invocation and the restart Operations and orders on its Node."""
    facts = run.clone_lane.restart_facts()
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(facts, path)
    return [f'conn_restart_facts: {failure}' for failure in check_json(facts, args.get('expect') or [])]


def clone_step(method):
    def step(run, args):
        from clone_lifecycle import ProofFailure, ProofInfrastructure

        try:
            getattr(run.clone_lane, method)(**args)
        except ProofInfrastructure as error:
            raise Infra(str(error)) from None
        except ProofFailure as error:
            raise Failed(str(error)) from None
        return []
    return step


# The project:maintenance:inspect proof (swamp/proof/project/maintenance-inspect.cases.yaml): a stub forge and registry inside the nested
# Gateway, the fixture Project of the checked-in policy, and the facts an inspection leaves.
DETECT_PROJECT = 900001
DETECT_REPOSITORY = 'https://github.com/orbit--proof/detect-fixture.git'
DETECT_STATE = '/run/orbit-forge-stub'
DETECT_FACTS = 'tools/swamp-proof-guest/detect-facts.php'
DETECT_ORIGINS = ('--github-api=http://127.0.0.1:18080', '--packagist=http://127.0.0.1:18081', '--npm-registry=http://127.0.0.1:18082')


def detect_helper(run, request, what):
    """One call of tools/swamp-proof-guest/detect-facts.php in the nested Gateway, as its managed user: its JSON answer."""
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               f'php {fleet_module.NODE_CHECKOUT}/{DETECT_FACTS}')
    done = run.fleet.sh('gateway', command, timeout=120, stdin_text=json.dumps(request))
    lines = done.stdout.strip().splitlines()
    if done.returncode or not lines:
        raise Infra(f'{what}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    try:
        return json.loads(lines[-1])
    except json.JSONDecodeError:
        raise Infra(f'{what}: not a JSON answer: {done.stdout.strip()[-300:]}') from None


def detect_artisan(run, words, what):
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', 'artisan', '--no-ansi', '--no-interaction', *words]))
    done = run.fleet.sh('gateway', command, timeout=120)
    run.calls += 1
    run.evidence_text(f'artisan-{run.calls}.txt', f'$ php artisan {shlex.join(words)}\nexit {done.returncode}\n{done.stdout}{done.stderr}')
    if done.returncode:
        raise Infra(f'{what}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    return done.stdout


def detect_stub(run, head, releases, reset_log):
    """Start the stub forge once (case input, an outside service) and set the head and release set it serves."""
    checkout = fleet_module.NODE_CHECKOUT
    state = json.dumps({'head': head, 'releases': releases})
    command = f"""set -eu
install -d -o orbit -g orbit -m 0755 {DETECT_STATE}
install -d -m 0755 /var/lib/orbit-proof
install -d -o orbit -g orbit -m 0700 /var/lib/orbit-proof/detect
printf '%s' {shlex.quote(state)} > {DETECT_STATE}/state.json
{'rm -f ' + DETECT_STATE + '/requests.log' if reset_log else ':'}
touch {DETECT_STATE}/requests.log
if ! ss -ltn | grep -q '127.0.0.1:18080 '; then
  nohup python3 {checkout}/swamp/proof/runner/forge_stub.py {checkout}/swamp/proof/project/detect {DETECT_STATE} > {DETECT_STATE}/stub.out 2>&1 &
  for i in $(seq 1 50); do ss -ltn | grep -q '127.0.0.1:18080 ' && exit 0; sleep 0.1; done
  echo 'the stub forge did not start'; cat {DETECT_STATE}/stub.out; exit 1
fi"""
    done = run.fleet.sh('gateway', command, timeout=60)
    if done.returncode:
        raise Infra(f'detect_fixture stub: {(done.stdout + done.stderr).strip()[-300:]}')


@registry.step('detect_fixture', ('setup',), set(), {'head', 'releases', 'reset_log', 'credentials'}, lock='global')
def detect_fixture(run, args):
    """Setup for the inspection cases. Product paths: the `project` family and the project.detect engine kind on the nested Gateway
    (base selection, as metrics_fixture selects its family), the forge origins through `php artisan gateway:forges`, and maintenance
    turned on through POST projects/{id}/maintenance/enable. Case inputs (labelled in the cases file) include the planted tasks extension switch, and (labelled in the cases file): the stub forge and registry
    (`head`, `releases`), Orbit's GitHub App as the stub knows it (unless `credentials: false`), and the fixture Project row of the
    checked-in policy (ID 900001, a repository no real Project can match). Saves `project`."""
    changed = fleet_module.database_environment(('project',))
    changed = fleet_module.engine_kinds_environment(('project.detect',)) or changed
    if changed:
        fleet_module.restart_rust_gateway('selecting the project family and project.detect')
    detect_stub(run, args.get('head', 'a'), args.get('releases', 'p2'), args.get('reset_log', True))
    if args.get('credentials', True):
        detect_helper(run, {'app': {'plant': f'{DETECT_STATE}/app.pem'}}, 'detect_fixture app')
        run.detect_app = True
    if not getattr(run, 'detect_forges', False):
        detect_artisan(run, ['gateway:forges', *DETECT_ORIGINS], 'detect_fixture gateway:forges')
        run.detect_forges = True
    detect_helper(run, {'project': {'id': DETECT_PROJECT, 'repository': DETECT_REPOSITORY, 'branch': 'main', 'check': 'composer check'}},
                  'detect_fixture project')
    # Case input: an open inspection creates task groups, which the tasks extension must allow. The proof fleet has no AI router,
    # which the extension's enable hook requires, so the helper plants the switch (labelled in the cases file).
    if not getattr(run, 'detect_tasks', False):
        detect_helper(run, {'tasks_extension': True}, 'detect_fixture tasks extension')
        run.detect_tasks = True
    answer = run.fleet.api({'method': 'POST', 'path': f'/api/v1/projects/{DETECT_PROJECT}/maintenance/enable', 'body': None,
                            'headers': {}, 'follow': None, 'seconds': 30})
    if answer.get('status') != 200:
        raise Infra(f"detect_fixture: maintenance enable answered {answer.get('status')}")
    run.names['project'] = DETECT_PROJECT
    return []


DETECT_SHAPES = ('fixed', 'edited', 'completed', 'unfinished')
DETECT_BATCH_REQUEST = 'swamp/proof/project/detect/batch-request.ts'
DETECT_CANCEL_SECONDS = 600


def detect_group_args(group):
    """The `group` input of detect_plant, checked: `{clear: true}`, or `{shape, refused?, count?, as?}`."""
    if not isinstance(group, dict):
        raise Infra('detect_plant group must be a mapping')
    if group.get('clear') is True:
        if set(group) != {'clear'}:
            raise Infra('detect_plant group clear takes no other key')
        return {'clear': True}
    unknown = set(group) - {'shape', 'refused', 'count', 'as'}
    if unknown:
        raise Infra(f'detect_plant group: unknown keys {sorted(unknown)}')
    shape, refused, count = group.get('shape'), group.get('refused', False), group.get('count', 1)
    if shape not in DETECT_SHAPES:
        raise Infra(f'detect_plant group shape must be one of {DETECT_SHAPES}')
    if not isinstance(refused, bool) or (refused and shape != 'fixed'):
        raise Infra('detect_plant group refused is a boolean of the fixed shape')
    if isinstance(count, bool) or not isinstance(count, int) or not 1 <= count <= 3:
        raise Infra('detect_plant group count is 1 to 3')
    if 'as' in group and not (isinstance(group['as'], str) and group['as']):
        raise Infra('detect_plant group as names a binding')
    return {'shape': shape, 'refused': refused, 'count': count, 'as': group.get('as')}


def detect_batch_request(inspection, project=None, deno='deno'):
    """Orbit's package request for an inspection (its source_commit and targets), exactly as the removed Swamp `updates` built it:
    swamp/proof/project/detect/batch-request.ts runs the kept TypeScript library on the runner side."""
    if not isinstance(inspection, dict) or not inspection.get('targets'):
        raise Infra('detect_plant group: the fixture Project has no inspection with targets; run an inspection first')
    snapshot = project or {'id': DETECT_PROJECT, 'repository': DETECT_REPOSITORY, 'default_branch': 'main', 'check': 'composer check'}
    stdin = json.dumps({'project': snapshot, 'source_commit': inspection['source_commit'], 'targets': inspection['targets']})
    try:
        done = subprocess.run([deno, 'run', '--quiet', '--no-prompt', str(fleet_module.CHECKOUT / DETECT_BATCH_REQUEST)], input=stdin,
                              capture_output=True, text=True, timeout=120, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise Infra(f'detect_plant group batch request: {error}') from None
    lines = done.stdout.strip().splitlines()
    if done.returncode or not lines:
        raise Infra(f'detect_plant group batch request: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    try:
        request = json.loads(lines[-1])
    except json.JSONDecodeError:
        raise Infra(f'detect_plant group batch request: not JSON: {lines[-1][-300:]}') from None
    if not isinstance(request, dict) or not str(request.get('key', '')).startswith('batch-'):
        raise Infra('detect_plant group batch request: no package request')
    return request


def detect_clear_groups(run):
    """Remove the fixture Project's top-level groups. One with a copy or a running provision is cancelled through the public API
    first (discarding its copy), followed to its end, and then removed."""
    cleared = detect_helper(run, {'group': {'project': DETECT_PROJECT, 'clear': True}}, 'detect_plant group clear')
    for group_id in cleared.get('busy') or []:
        answer = run.fleet.api({'method': 'POST', 'path': f'/api/v1/tasks/{group_id}/cancel', 'body': {'discard': True}, 'headers': {},
                                'follow': 'data.id', 'seconds': DETECT_CANCEL_SECONDS}, timeout=DETECT_CANCEL_SECONDS + 60)
        run.calls += 1
        run.evidence_text(f'detect-cancel-{run.calls}.json', json.dumps(answer, indent=2))
        if answer.get('status') != 202 or (answer.get('operation') or {}).get('status') != 'succeeded':
            raise Infra(f"detect_plant group clear: cancel of group {group_id} answered {answer.get('status')}, "
                        f"Operation {(answer.get('operation') or {}).get('status')}")
    if cleared.get('busy'):
        again = detect_helper(run, {'group': {'project': DETECT_PROJECT, 'clear': True}}, 'detect_plant group clear')
        if again.get('busy'):
            raise Infra(f"detect_plant group clear: groups {again['busy']} still hold a copy or a provision")


def detect_plant_group(run, group):
    group = detect_group_args(group)
    if group.get('clear'):
        detect_clear_groups(run)
        return
    facts = detect_helper(run, {'read': {'project': DETECT_PROJECT}}, 'detect_plant group read')
    request = detect_batch_request(facts.get('inspection'))
    run.evidence_text(f'detect-batch-request-{run.calls}.json', json.dumps(request, indent=2))
    plant = {'shape': group['shape'], 'count': group['count'], **({'refused': True} if group['refused'] else {})}
    planted = detect_helper(run, {'group': {'project': DETECT_PROJECT, 'plant': plant, 'request': request}}, 'detect_plant group')
    ids = planted.get('ids') or []
    if len(ids) != group['count']:
        raise Infra(f'detect_plant group: planted {ids}, wanted {group["count"]}')
    if group['as']:
        run.names[group['as']] = ids[0]
        run.names[group['as'] + '_ids'] = ids
    run.names['batch_key'] = request['key']


@registry.step('detect_plant', ('setup',), set(), {'age', 'app', 'project', 'group'}, lock='global')
def detect_plant(run, args):
    """Case inputs, labelled in the cases file: `age` makes the inspection's registry check and some cached facts that many days old
    (historical: a day passed); `app: clear` removes the App credentials (a Gateway whose App was removed); `project` plants another
    Project row with that ID and turns its maintenance on through the API (a Project the checked-in policy does not name); `group`
    plants top-level groups of the fixture Project for Orbit's package request of its current inspection (`shape` fixed, edited,
    completed or unfinished, `refused`, `count`; `as` binds the first id and `<as>_ids` all of them, and `batch_key` the request's
    key), or with `clear: true` removes the groups of the fixture Project, which only this helper and Orbit's admission make."""
    if 'group' in args:
        detect_plant_group(run, args['group'])
    if 'age' in args:
        detect_helper(run, {'age': {'project': DETECT_PROJECT, **args['age']}}, 'detect_plant age')
    if args.get('app') == 'clear':
        detect_helper(run, {'app': {'clear': True}}, 'detect_plant app')
        run.detect_app = True
    if 'project' in args:
        project_id = int(args['project'])
        detect_helper(run, {'project': {'id': project_id, 'repository': f'https://github.com/orbit--proof/unlisted-{project_id}.git',
                                        'branch': 'main', 'check': 'composer check'}}, 'detect_plant project')
        answer = run.fleet.api({'method': 'POST', 'path': f'/api/v1/projects/{project_id}/maintenance/enable', 'body': None,
                                'headers': {}, 'follow': None, 'seconds': 30})
        if answer.get('status') != 200:
            raise Infra(f"detect_plant: maintenance enable answered {answer.get('status')}")
    return []


def detect_requests(run):
    """The stub's request log since the fixture reset it, as counts and names a case can assert."""
    done = run.fleet.sh('gateway', f'cat {DETECT_STATE}/requests.log 2>/dev/null || :', timeout=30)
    rows = [json.loads(line) for line in done.stdout.splitlines() if line.strip()]
    # Other Gateway clients (the minute CI runner collector) also read GitHub through the App, with their own tokens and App
    # (JWT) calls: count only the inspection's GitHub requests, those of its `contents` token and any unauthenticated read.
    rows = [row for row in rows if row['service'] != 'github' or row.get('scope') == 'contents' or row['credential'] in ('none', 'invalid')]
    paths = [(row['service'], row['method'], row['path'].split('?')[0], row['credential']) for row in rows]
    packagist = sorted(path[len('/p2/'):-len('.json')] for service, method, path, _ in paths if service == 'packagist' and path.startswith('/p2/'))
    return {
        'count': len(rows),
        'token_mints': sum(1 for service, method, path, _ in paths if path.endswith('/access_tokens')),
        'commit_reads': sum(1 for _, _, path, _ in paths if '/commits/' in path),
        'tree_reads': sum(1 for _, _, path, _ in paths if '/git/trees/' in path),
        'blob_reads': sum(1 for _, _, path, _ in paths if '/git/blobs/' in path),
        'packagist_packages': packagist,
        'advisory_reads': sum(1 for service, _, path, _ in paths if service == 'packagist' and path == '/api/security-advisories/'),
        'npm_reads': sum(1 for service, _, _, _ in paths if service == 'npm'),
        'unauthenticated_repository_reads': sum(1 for service, _, path, credential in paths
                                                if service == 'github' and path.startswith('/repos/') and not path.endswith('/installation')
                                                and credential != 'token'),
    }


@registry.step('detect_facts', ('setup', 'expect'), set(), {'project', 'expect', 'save', 'settle_seconds'}, lock='read')
def detect_facts(run, args):
    """What an inspection left: the fixture Project's `project_inspections` row (commit, sources, targets, blocked, times), the
    registry facts cache, its top-level groups (`groups`, `group_count`), and the stub's requests since the fixture reset its log.
    With `settle_seconds`, the guest helper first waits up to that long for the minute sweep to take every admitted group still
    pending. `expect` checks paths; `save` binds them."""
    project = args.get('project', DETECT_PROJECT)
    settle = int(args.get('settle_seconds', 0))
    if settle:
        settled = detect_helper(run, {'settle': {'project': project, 'seconds': settle}}, 'detect_facts settle')
        run.evidence_text(f'detect-settle-{run.calls}.json', json.dumps(settled))
    facts = detect_helper(run, {'read': {'project': project}}, 'detect_facts')
    facts['requests'] = detect_requests(run)
    run.calls += 1
    run.evidence_text(f'detect-facts-{run.calls}.json', json.dumps(facts, indent=2))
    for path, saved in (args.get('save') or {}).items():
        run.names[saved] = json_value(facts, path)
    return check_json(facts, args.get('expect') or [])


def restore_detect(run):
    if getattr(run, 'detect_forges', False):
        detect_artisan(run, ['gateway:forges', '--reset'], 'detect cleanup gateway:forges --reset')
        run.detect_forges = False
    if getattr(run, 'detect_app', False):
        detect_helper(run, {'app': {'restore': True}}, 'detect cleanup app')
        run.detect_app = False


def cleanup(run):
    """End what a case started on its own. The held write goes on when its lock ends, and the next case must not meet its Operation:
    wait for the CLI of the held write to end, then put the real ufw back. A failed case also gets a restore of `base`."""
    for node in sorted(run.role_firewall_faults):
        role_firewall_fault(run, node, clear=True)
    for node in sorted(getattr(run, 'caddy_faults', ())):
        restore_caddy(run, node)
    for node in sorted(getattr(run, 'nft_apply_faults', ())):
        from step_ops.firewall_nftables import restore_nft_fault
        restore_nft_fault(run, node)
    for node in sorted(getattr(run, 'dnsmasq_faults', ())):
        restore_dnsmasq(run, node)
    for node in sorted(getattr(run, 'dns_listener_faults', ())):
        restore_dns_listener(run, node)
    restore_executor_families(run)
    restore_database_recipients(run)
    restore_detect(run)
    restore_agent_verifiers(run)
    restart_grafana(run)
    restart_prometheus(run)
    for node in sorted(run.shimmed):
        release_lock(run, node)
    for process in run.background:
        process.finish(CLEANUP_SECONDS)
    run.background.clear()
    for node, name in getattr(run, 'paused_services', ()):
        run.fleet.sh(node, shlex.join(['systemctl', 'kill', '--signal=SIGCONT', name]))
    run.__dict__.pop('paused_services', None)
    for node, name in getattr(run, 'stopped_services', ()):
        run.fleet.sh(node, shlex.join(['systemctl', 'start', name]))
    run.__dict__.pop('stopped_services', None)
    for node in sorted(run.shimmed):
        remove_shim(run, node)
    if lane := getattr(run, 'clone_lane', None):
        lane.cleanup()


API_EXPECT = {'status', 'code', 'json', 'operation', 'request', 'request_id'}
# The bound of an Operation an `api` or `mcp` step follows to its end: an executor order's budget (120 s) and the start around it.
API_OPERATION_SECONDS = 150
EVENT_SECONDS = 20
EXECUTOR_REPORT_SECONDS = 60
CAPTURE = '/run/orbit-proof-events'


FIREWALL_PATH = re.compile(r'^/api/v1/nodes/(\d+)/firewall-rules/')


def newest_operation(run, node_id=None):
    """The newest Operation id on the nested Gateway, read over its API: a request that must start none leaves it unchanged. With `node_id`
    only that Node's firewall Operations count, so cases that run at the same time on other Nodes do not count."""
    result = run.fleet.operations(None, 'node_firewall', node_id) if node_id is not None else run.fleet.operations()
    document = result['json']
    if result['rc'] or not isinstance(document, dict) or not isinstance(document.get('data'), list):
        raise Infra('operation:list failed or returned no Operations list')
    return max((row['id'] for row in document['data'] if isinstance(row, dict) and type(row.get('id')) is int), default=0)


def check_reply(run, label, args, answer, document):
    """The assertions of `api` and `mcp` on the reply `document` (the API's JSON body), and on the Operation it started."""
    expect = args.get('expect') or {}
    failures = []
    if 'status' in expect and answer['status'] != expect['status']:
        failures.append(f"{label}: HTTP {answer['status']}, expected {expect['status']}")
    if expect.get('request_id') and not answer.get('request_id'):
        failures.append(f'{label}: the X-Orbit-Request-Id header is missing')
    if 'code' in expect:
        error = document.get('error') if isinstance(document, dict) else None
        code = error.get('code') if isinstance(error, dict) else None
        if code != expect['code']:
            failures.append(f"{label}: code {code}, expected {expect['code']}")
    failures += [f'{label}: {failure}' for failure in check_json(document if isinstance(document, dict) else {}, expect.get('json') or [])]
    if 'operation' in expect:
        if answer.get('operation_error'):
            failures.append(f"{label}: {answer['operation_error']}")
        else:
            failures += [f'{label} Operation: {failure}' for failure in check_json(answer.get('operation') or {}, expect['operation'])]
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(document if isinstance(document, dict) else {}, path)
    return operation_failures(failures, answer.get('operation') or {})


def reply_call(run, label, args, request, node_id=None, follow='data.id'):
    expect = args.get('expect') or {}
    unknown = set(expect) - API_EXPECT
    if unknown:
        raise Infra(f'{label} expect {sorted(unknown)} is unknown')
    if expect.get('request', 'none') != 'none':
        raise Infra(f'{label} expect request is none')
    before = newest_operation(run, node_id) if 'request' in expect else None
    request = {**request, 'follow': follow if 'operation' in expect else None, 'seconds': API_OPERATION_SECONDS}
    try:
        answer = api_from(run, args['as'], request) if args.get('as') else run.fleet.api(request)
    except fleet_module.FleetError as error:
        raise Infra(str(error)) from error
    run.calls += 1
    run.evidence_text(f'api-{run.calls}.json', json.dumps({'request': redacted(request), 'answer': answer}, indent=2))
    return answer, before


# Request fields the evidence never keeps: the Vault fixture account's credentials a case sends in a body.
SECRET_FIELDS = frozenset({'client_secret', 'environment', 'master_password'})


# Names the receipt never keeps: the secrets `vault_credentials` binds.
SECRET_NAMES = frozenset({'vault_client_secret', 'vault_master_password'})


def redacted_names(names):
    return {name: '[REDACTED]' if name in SECRET_NAMES else value for name, value in names.items()}


def redacted(value):
    if isinstance(value, dict):
        return {key: '[REDACTED]' if key in SECRET_FIELDS else redacted(item) for key, item in value.items()}
    if isinstance(value, list):
        return [redacted(item) for item in value]
    return value


def api_from(run, node, request):
    """Send from the named Node's WireGuard link and trust the proof fleet's pinned Gateway CA."""
    name = nodes_of(run, 'api as', node)[0]
    source = fleet_module.CHECKOUT / 'tools/swamp-proof-guest/api_call.py'
    try:
        # App-prod does not hold the candidate checkout or necessarily trust its CA system-wide.
        helper = source.read_text()
        ca = Path(fleet_module.outer_ca()).read_text()
    except OSError as error:
        raise fleet_module.FleetError(f'api as {name}: cannot read the proof helper or nested CA: {error}') from error
    payload = {**request, 'url': f'https://{fleet_module.NESTED_GATEWAY}', 'ca_pem': ca}
    done = run.fleet.sh(name, shlex.join(['python3', '-I', '-c', helper]),
                        timeout=API_OPERATION_SECONDS + 30, stdin_text=json.dumps(payload))
    if done.returncode:
        raise fleet_module.FleetError(f"{request['method']} {request['path']} as {name}: {(done.stderr or done.stdout).strip()[-300:]}")
    try:
        return json.loads(done.stdout)
    except ValueError as error:
        raise fleet_module.FleetError(f"{request['method']} {request['path']} as {name}: no JSON") from error


@registry.step('api', ('setup', 'act', 'expect'), {'method', 'path'}, {'body', 'key', 'expect', 'save', 'as', 'client'})
def api(run, args):
    """One public HTTP request as the operator: its status, error code and body, and with `operation` the Operation it started, followed
    to its end. `save` binds values of the body. `request: none` requires that it started no Operation."""
    method = str(args['method']).upper()
    path = '/api/v1/' + str(args['path']).lstrip('/')
    label = f'api {method} {path}'
    headers = {'Idempotency-Key': str(args['key'])} if args.get('key') is not None else {}
    if 'client' in args:
        headers['X-Orbit-Client'] = str(args['client'])
    found = FIREWALL_PATH.match(path)
    node_id = int(found[1]) if found else None
    answer, before = reply_call(run, label, args, {'method': method, 'path': path, 'body': args.get('body'), 'headers': headers}, node_id)
    failures = check_reply(run, label, args, answer, answer.get('body'))
    if before is not None and newest_operation(run, node_id) > before:
        failures.append(f'{label}: started an Operation, expected no request')
    return failures


@registry.step('mcp', ('act',), {'tool'}, {'arguments', 'expect', 'save', 'is_error', 'rpc_error'})
def mcp(run, args):
    """One MCP tools/call as the operator. The assertions read the document the tool answered with (an Operation start answers
    {operation, poll}); `is_error` checks the tool's isError. `rpc_error` asserts a JSON-RPC error before tool execution."""
    label = f"mcp {args['tool']}"
    node = (args.get('arguments') or {}).get('node')
    node_id = node if type(node) is int and 'rpc_error' not in args else None
    body = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {'name': str(args['tool']), 'arguments': args.get('arguments') or {}}}
    answer, before = reply_call(run, label, args, {'method': 'POST', 'path': '/mcp', 'body': body, 'headers': {}}, node_id, 'operation.id')
    reply = answer.get('body') if isinstance(answer.get('body'), dict) else {}
    failures = []
    if 'rpc_error' in args:
        status = (args.get('expect') or {}).get('status', 400)
        if answer['status'] != status or 'error' not in reply or 'result' in reply:
            failures.append(f"{label}: HTTP {answer['status']}, expected a JSON-RPC error with HTTP {status}")
        failures += [f'{label}: {failure}' for failure in check_json(reply.get('error') or {}, args['rpc_error'])]
    else:
        if answer['status'] != 200 or 'result' not in reply:
            failures.append(f"{label}: HTTP {answer['status']}, expected a JSON-RPC result")
        if 'is_error' in args and bool((reply.get('result') or {}).get('isError')) != bool(args['is_error']):
            failures.append(f"{label}: isError {(reply.get('result') or {}).get('isError')!r}, expected {args['is_error']!r}")
        # A tool result carries its own API status. The transport status was checked above.
        tool_args = {**args, 'expect': {key: value for key, value in (args.get('expect') or {}).items() if key != 'status'}}
        failures += check_reply(run, label, tool_args, answer, answer.get('tool'))
    if before is not None and newest_operation(run, node_id) > before:
        failures.append(f'{label}: started an Operation, expected no request')
    return failures


@registry.step('mcp_list', ('act',), {'has', 'none'}, set())
def mcp_list(run, args):
    """List the Gateway's MCP catalogue and check present and absent tool names."""
    body = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list'}
    answer, _ = reply_call(run, 'mcp tools/list', {}, {'method': 'POST', 'path': '/mcp', 'body': body, 'headers': {}})
    result = (answer.get('body') or {}).get('result') or {}
    tools = result.get('tools')
    if answer['status'] != 200 or not isinstance(tools, list) or result.get('nextCursor'):
        return ['mcp tools/list: expected the complete tool catalogue']
    names = {tool['name'] for tool in tools}
    return ([f'mcp tools/list: {name} is missing' for name in args['has'] if name not in names]
            + [f'mcp tools/list: {name} is still listed' for name in args['none'] if name in names])


@registry.step('events_listen', ('setup',), set(), {'operation_kind'})
def events_listen(run, args):
    """Join the nested fleet's Reverb as the Gateway's own Node and keep every private-orbit event from here to the case's `events` steps
    (tools/swamp-proof-guest/reverb-capture.php, in the background on the nested Gateway until the case ends)."""
    return subscribe_events(run, 'private-orbit', args.get('operation_kind'))


def subscribe_events(run, channel, operation_kind=None):
    capture = f'{CAPTURE}/{run.evidence.name}-{int(time.time() * 1000)}.jsonl'
    peer = fleet_module.NESTED_GATEWAY
    argv = ['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/reverb-capture.php', capture, f'https://{peer}', peer, peer,
            fleet_module.NODE_HOME + '/.orbit/ca/root.pem', operation_kind or '', channel]
    command = (f'mkdir -p {CAPTURE} && chown orbit {CAPTURE} && cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(argv))
    listener = run.fleet.background('gateway', command, f'pkill -f {shlex.quote(capture)}; rm -f {shlex.quote(capture)}.ready {shlex.quote(capture)}.closed')
    run.background.append(listener)
    run.event_listener = listener
    ready = run.fleet.sh('gateway', f'timeout {EVENT_SECONDS} sh -c "until [ -e {capture}.ready ]; do sleep 0.2; done"', timeout=EVENT_SECONDS + 10)
    if ready.returncode:
        raise Infra('events_listen: the Reverb subscription did not hold')
    run.event_capture = capture
    return []


def listener_alive(run, capture):
    """Raise Infra when the Reverb listener of `events_listen` has ended: its process exited, or reverb-capture.php wrote why it stopped
    to <capture>.closed. Its events after that point are missing, so the case cannot judge the product's events."""
    listener = getattr(run, 'event_listener', None)
    output = listener.ended() if listener is not None else None
    closed = run.fleet.sh('gateway', f'cat {shlex.quote(capture)}.closed 2>/dev/null').stdout.strip()
    if output is not None or closed:
        raise Infra(f"events: the Reverb listener ended: {closed or output or 'no output'}"[:500])


def event_matches(frame, wanted):
    if frame.get('event') != wanted['event']:
        return False
    return not check_json({'data': frame.get('data'), 'channel': frame.get('channel')}, wanted.get('where') or [])


# The guest-side wait of `events`: exit 0 once every wanted entry matches a kept event (the event name and each `where` path's
# `equals`). Only a wait; `events` checks the same entries with `event_matches` after it.
EVENT_MATCH = r"""
import json, sys
try:
    frames = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
except (OSError, ValueError):
    sys.exit(1)
def value(document, path):
    for part in path.split('.'):
        if not isinstance(document, dict) or part not in document:
            return None, False
        document = document[part]
    return document, True
def matches(frame, item):
    if frame.get('event') != item['event']:
        return False
    document = {'data': frame.get('data'), 'channel': frame.get('channel')}
    return all(value(document, rule['path']) == (rule['equals'], True) for rule in item.get('where') or [] if 'equals' in rule)
sys.exit(0 if all(any(matches(frame, item) for frame in frames) for item in json.loads(sys.argv[2])) else 1)
"""


@registry.step('events', ('expect',), {'has'}, {'none', 'seconds'})
def events(run, args):
    """The events `events_listen` kept: each `has` entry must match at least one event (its name, and `where` on `data`), within `seconds`;
    each `none` entry must match none. Matching the case's own ids keeps cases that run at the same time apart."""
    capture = getattr(run, 'event_capture', None)
    if capture is None:
        raise Infra('events needs events_listen in the setup')
    seconds = int(args.get('seconds', EVENT_SECONDS))
    wanted = args['has']
    listener_alive(run, capture)
    # Wait on the Node until every wanted entry matches (its name and its `where` values), not only its name: a name can arrive
    # before the matching event, such as a running update before the terminal one. The final check below decides.
    script = 'until python3 -I -c "$1" "$2" "$3"; do sleep 0.5; done'
    run.fleet.sh('gateway', f'timeout {seconds} sh -c {shlex.quote(script)} sh {shlex.quote(EVENT_MATCH)} {capture} '
                 + shlex.quote(json.dumps(wanted)), timeout=seconds + 10)
    text = run.fleet.sh('gateway', f'cat {capture}').stdout
    frames = [json_line(line) for line in text.splitlines() if line.strip()]
    if any(not any(event_matches(frame, item) for frame in frames) for item in wanted):
        # A listener that died during the wait kept nothing more: that is the fleet's failure, not a missing event.
        listener_alive(run, capture)
    run.evidence_text(f'events-{run.calls}.jsonl', text)
    failures = [f"events: no {item['event']} matching {item.get('where') or []}" for item in wanted if not any(event_matches(frame, item) for frame in frames)]
    failures += [f"events: an unexpected {item['event']} matching {item.get('where') or []}" for item in args.get('none') or []
                 if any(event_matches(frame, item) for frame in frames)]
    return failures


def capabilities_wait(run, node, has, action=None):
    found = executor_guest(run, {'mode': 'capabilities', 'node': run.fleet.nodes[node]['node_id'], 'action': action or ACTION, 'has': has,
                                 'seconds': EXECUTOR_REPORT_SECONDS})
    return found['matched']


ACTION = 'ufw.ensure_rule'
# The action whose report a family's removal must take away, so the Gateway refuses before it records anything.
FAMILY_ACTION = {'firewall': ACTION, 'host': 'database.owner.read', 'docker': 'docker.container.oneshot', 'git': 'git.worktree.read'}


# A systemd unit on a Node as process:create leaves it: its loaded, active and boot state, User=, and its file with Orbit's
# X-Orbit-Process-ID marker; `unit_plant` is an outside change to that file (a labelled case input).
@registry.step('unit_facts', ('setup', 'expect'), {'on', 'unit'}, {'expect', 'marker'})
def unit_facts(run, args):
    """One unit on a Node: `load_state`, `active_state`, `sub_state`, `unit_file_state` and `user` as systemd reports them, and its
    file under /etc/systemd/system: `file` (present or absent), its `mode` and `owner`, and `marker`, whether it holds the line
    `marker` names (Orbit's X-Orbit-Process-ID=<id>) as one whole line. `expect` checks paths of those facts."""
    node = nodes_of(run, 'unit_facts', args['on'])[0]
    unit = str(args['unit'])
    if not re.fullmatch(r'[A-Za-z0-9@._-]{1,200}\.service', unit):
        raise Infra(f'unit_facts: not a service unit name: {unit}')
    path = '/etc/systemd/system/' + unit
    marker = str(args.get('marker') or '')
    script = ('systemctl show -p LoadState -p ActiveState -p SubState -p UnitFileState -p User -- "$1"; '
              'if [ -f "$2" ]; then echo "File=present"; stat -c "Mode=%a" "$2"; stat -c "Owner=%U:%G" "$2"; '
              'if [ -n "$3" ] && grep -qxF -- "$3" "$2"; then echo "Marker=true"; else echo "Marker=false"; fi; '
              'else echo "File=absent"; fi')
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', unit, path, marker]))
    if done.returncode:
        raise Infra(f'unit_facts {node} {unit}: {done.stderr.strip()[-200:]}')
    raw = dict(line.split('=', 1) for line in done.stdout.splitlines() if '=' in line)
    facts = {'load_state': raw.get('LoadState'), 'active_state': raw.get('ActiveState'), 'sub_state': raw.get('SubState'),
             'unit_file_state': raw.get('UnitFileState'), 'user': raw.get('User'), 'file': raw.get('File'),
             'mode': raw.get('Mode'), 'owner': raw.get('Owner'), 'marker': raw.get('Marker') == 'true'}
    run.evidence_text(f'unit-{unit}.json', json.dumps(facts, indent=2))
    return [f'unit_facts {unit}: {failure}' for failure in check_json(facts, args.get('expect') or [])]


@registry.step('unit_plant', ('setup', 'act'), {'on', 'unit', 'kind'}, set())
def unit_plant(run, args):
    """An outside change to a unit's file on a Node, a case input no product path makes: `kind: strip_marker` removes Orbit's
    X-Orbit-Process-ID line, and `kind: remove` removes the file and reloads the manager."""
    node = nodes_of(run, 'unit_plant', args['on'])[0]
    unit = str(args['unit'])
    edits = {'strip_marker': 'sed -i "/^X-Orbit-Process-ID=/d" "$1"', 'remove': 'rm -- "$1"'}
    edit = edits.get(args['kind'])
    if edit is None or not re.fullmatch(r'[A-Za-z0-9@._-]{1,200}\.service', unit):
        raise Infra('unit_plant: use kind strip_marker or remove on a service unit')
    path = '/etc/systemd/system/' + unit
    done = run.fleet.sh(node, shlex.join(['sh', '-c', f'test -f "$1" && {edit} && systemctl daemon-reload', 'sh', path]))
    return [] if done.returncode == 0 else [f'unit_plant {node} {unit}: {done.stderr.strip()[-200:]}']

# process:create's Process containers: `container_facts` reads one by name (labels and environment names only, never a value);
# `container_plant` replaces it with an unlabelled one (a labelled case input). `path_facts` reads one path's type, mode and owner.
@registry.step('container_facts', ('setup', 'act', 'expect'), {'on', 'name'}, {'expect', 'env_name', 'spec', 'save'})
def container_facts(run, args):
    """One Docker container on a Node, by its exact name: `container` (present or absent), and when present its `status`, the
    `id`, `image` it was made from, `pinned` (that image is `repository@sha256:`), `restart_policy`, `restarts`, Orbit's labels under
    `labels` (`managed`, `kind`, `process_id`, `spec_set`), and `env_has`: whether its environment names `env_name`. Only names
    are read from the environment, never a value. `spec_matches` compares the label with `spec` when given.
    `expect` checks facts and `save` binds them."""
    node = nodes_of(run, 'container_facts', args['on'])[0]
    name = str(args['name'])
    if not re.fullmatch(r'[a-z0-9][a-z0-9_.-]{0,200}', name):
        raise Infra(f'container_facts: not a container name: {name}')
    template = ('Id={{.Id}}\nStatus={{.State.Status}}\nImage={{.Config.Image}}\nRestarts={{.RestartCount}}\n'
                'RestartPolicy={{.HostConfig.RestartPolicy.Name}}\nManaged={{index .Config.Labels "orbit.managed"}}\n'
                'Kind={{index .Config.Labels "orbit.container.kind"}}\nProcessId={{index .Config.Labels "orbit.process.id"}}\n'
                'Spec={{index .Config.Labels "orbit.process.spec"}}')
    script = ('if docker inspect -- "$1" >/dev/null 2>&1; then echo Container=present; docker inspect -f "$2" -- "$1"; '
              'docker inspect -f "{{range .Config.Env}}{{println .}}{{end}}" -- "$1" | cut -d= -f1 | sed "s/^/EnvName=/"; '
              'else echo Container=absent; fi')
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', name, template]))
    if done.returncode:
        raise Infra(f'container_facts {node} {name}: {done.stderr.strip()[-200:]}')
    lines = done.stdout.splitlines()
    raw = dict(line.split('=', 1) for line in lines if '=' in line and not line.startswith('EnvName='))
    names = [line.split('=', 1)[1] for line in lines if line.startswith('EnvName=')]

    def label(key):
        return '' if raw.get(key) in (None, '<no value>') else raw.get(key)

    facts = {'container': raw.get('Container')}
    if facts['container'] == 'present':
        image = raw.get('Image') or ''
        facts.update({'id': raw.get('Id'), 'status': raw.get('Status'), 'image': image, 'pinned': re.fullmatch(r'[^@\s]+@sha256:[0-9a-f]{64}', image) is not None,
                      'restart_policy': raw.get('RestartPolicy'), 'restarts': int(raw.get('Restarts') or 0),
                      # A Process id label compares as the number a saved `${pid}` is.
                      'labels': {'managed': label('Managed'), 'kind': label('Kind'),
                                 'process_id': int(label('ProcessId')) if label('ProcessId').isdigit() else label('ProcessId'),
                                 'spec_set': label('Spec') != ''},
                      'env_has': str(args.get('env_name') or '') in names})
        if 'spec' in args:
            facts['spec_matches'] = label('Spec') == args['spec']
    for key, binding in (args.get('save') or {}).items():
        run.names[binding] = json_value(facts, key)
    evidence = f'container-{name}-{len(run.log)}.json' if 'spec' in args else f'container-{name}.json'
    run.evidence_text(evidence, json.dumps(facts, indent=2))
    return [f'container_facts {name}: {failure}' for failure in check_json(facts, args.get('expect') or [])]


@registry.step('container_plant', ('setup', 'act'), {'on', 'name', 'kind'}, set())
def container_plant(run, args):
    """An outside change to a Process container on a Node, a case input no product path makes: `kind: foreign` replaces it with a
    container of the same name and image that carries none of Orbit's labels, so it is no longer the Process's own."""
    node = nodes_of(run, 'container_plant', args['on'])[0]
    name = str(args['name'])
    if args['kind'] != 'foreign' or not re.fullmatch(r'[a-z0-9][a-z0-9_.-]{0,200}', name):
        raise Infra('container_plant: kind foreign on a container name')
    script = ('image=$(docker inspect -f "{{.Config.Image}}" -- "$1") && docker rm -f -- "$1" >/dev/null && '
              'docker run -d --name "$1" --entrypoint sleep "$image" infinity >/dev/null')
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', name]), timeout=120)
    return [] if done.returncode == 0 else [f'container_plant {node} {name}: {done.stderr.strip()[-200:]}']


@registry.step('historical_process_plant', ('setup',), {'process', 'save'}, set())
def historical_process_plant(run, args):
    """Historical case input: replace the proof's stopped app-dev container with its pre-HMAC definition and bind its spec."""
    process = str(args['process'])
    if not re.fullmatch(r'[1-9][0-9]*', process):
        raise Infra('historical_process_plant needs the proof Process ID')
    checkout = fleet_module.NODE_CHECKOUT
    command = (f'cd {checkout}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', f'{checkout}/tools/swamp-proof-guest/historical-process-spec.php', process]))
    digest = run.fleet.sh('gateway', command)
    spec = digest.stdout.strip()
    if digest.returncode or not re.fullmatch(r'[0-9a-f]{64}', spec):
        raise Infra('historical_process_plant could not render the fixture label')

    name = f'orbit-process-{process}-pc-docker-historical'
    script = (
        'set -eu; '
        'test "$(docker container inspect -f "$4" -- "$1")" = "$2"; '
        'test "$(docker container inspect -f "{{.State.Status}}" -- "$1")" = exited; '
        'image=$(docker container inspect -f "{{.Config.Image}}" -- "$1"); '
        'docker rm -- "$1" >/dev/null; '
        'export PC_PROOF_VALUE=historical-fixture; '
        'docker run --detach --name "$1" --restart unless-stopped --env PC_PROOF_VALUE '
        '--label orbit.managed=true --label orbit.container.kind=process '
        '--label "orbit.process.id=$2" --label "orbit.process.spec=$3" "$image" sleep infinity >/dev/null; '
        'docker stop --time 1 "$1" >/dev/null'
    )
    owner = '{{index .Config.Labels "orbit.process.id"}}'
    done = run.fleet.sh('app-dev', shlex.join(['sh', '-c', script, 'sh', name, process, spec, owner]))
    if done.returncode:
        raise Infra('historical_process_plant could not replace the stopped fixture container')
    run.names[args['save']['spec']] = spec
    run.evidence_text('historical-process-input.json', json.dumps({'process': int(process), 'digest': 'sha256'}))
    return []


@registry.step('path_facts', ('setup', 'expect'), {'on', 'path'}, {'expect', 'save'})
def path_facts(run, args):
    """One path on a Node: `type` (file, directory or absent), and when present its octal `mode` and `owner` (user:group).
    For a file, `fingerprint` includes the digest, inode and modification time. `save` binds selected facts."""
    node = nodes_of(run, 'path_facts', args['on'])[0]
    path = str(args['path'])
    if not path.startswith('/') or '..' in path.split('/'):
        raise Infra(f'path_facts: not an absolute path: {path}')
    expect = args.get('expect') or []
    save = args.get('save') or {}
    fingerprint = 'fingerprint' in save or any(check.get('path') == 'fingerprint' for check in expect)
    script = ('if [ -d "$1" ]; then echo Type=directory; elif [ -f "$1" ]; then echo Type=file; else echo Type=absent; exit 0; fi; '
              'stat -c "Mode=%a" -- "$1"; stat -c "Owner=%U:%G" -- "$1"; '
              'if [ "$2" = yes ] && [ -f "$1" ]; then digest=$(sha256sum < "$1") && file=$(stat -Lc "%i:%y" -- "$1") '
              '&& printf "Fingerprint=%s:%s\\n" "${digest%% *}" "$file"; fi')
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', path, 'yes' if fingerprint else 'no']))
    if done.returncode:
        raise Infra(f'path_facts {node} {path}: {done.stderr.strip()[-200:]}')
    raw = dict(line.split('=', 1) for line in done.stdout.splitlines() if '=' in line)
    facts = {'type': raw.get('Type'), 'mode': raw.get('Mode'), 'owner': raw.get('Owner'), 'fingerprint': raw.get('Fingerprint')}
    for key, name in save.items():
        run.names[name] = json_value(facts, key)
    run.evidence_text('path-' + re.sub(r'[^A-Za-z0-9._-]', '_', path) + f'-{run.calls}.json', json.dumps(facts, indent=2))
    return [f'path_facts {path}: {failure}' for failure in check_json(facts, expect)]


@registry.step('executor_families', ('setup',), {'on', 'without'}, set(), names_node=True)
def executor_families(run, args):
    """Restart a Node's executor without some of its families, and wait until the Gateway reads its report without ufw.ensure_rule
    (`firewall`). The case's cleanup puts the families back and waits for the report with it again."""
    node = nodes_of(run, 'executor_families', args['on'])[0]
    path = '/etc/orbit/executor/enabled'
    current = run.fleet.sh(node, f'cat {path}')
    if current.returncode:
        raise Infra(f'executor_families {node}: no executor families file')
    run.executor_families.setdefault(node, current.stdout)
    kept = [line for line in current.stdout.splitlines() if line.strip() and line.strip() not in set(args['without'])]
    if not kept:
        raise Infra(f'executor_families {node}: the executor needs at least one family')
    body = ''.join(f'{line}\n' for line in kept)
    done = run.fleet.sh(node, f'cat > {path} && systemctl restart orbit-executor', stdin_text=body)
    if done.returncode:
        raise Infra(f'executor_families {node}: {done.stderr.strip()[-200:]}')
    for family in args['without']:
        action = FAMILY_ACTION.get(family)
        if action and not capabilities_wait(run, node, has=False, action=action):
            raise Infra(f'executor_families {node}: the Gateway still reads {action}')
    return []


def restore_executor_families(run):
    for node, body in sorted(run.executor_families.items()):
        done = run.fleet.sh(node, 'cat > /etc/orbit/executor/enabled && systemctl restart orbit-executor', stdin_text=body)
        wanted = [action for family, action in FAMILY_ACTION.items() if family in body.split()]
        if done.returncode or not all(capabilities_wait(run, node, has=True, action=action) for action in wanted):
            raise Infra(f'executor_families cleanup {node}: the executor did not report {", ".join(wanted)} again')
    run.executor_families.clear()


@registry.step('database_facts', ('setup', 'expect'), set(), {'slug', 'server', 'names', 'role_login', 'tables', 'operation', 'absent', 'transient_recipient', 'expect'}, lock='read')
def database_facts(run, args):
    """What a managed database server really holds, read over its WireGuard endpoint with the credentials the Gateway stores
    (tools/swamp-proof-guest/database-facts.php on the nested Gateway): with `slug`, the connection's owner, databases, grants and
    the owner's own password login; with `server` and `names`, whether a database or owner of each name exists. `expect` checks paths
    of those facts. No credential leaves the guest."""
    if 'operation' in args:
        request = {'operation': args['operation'], **({'absent': str(args['absent'])} if 'absent' in args else {})}
    elif 'absent' in args:
        raise Infra('database_facts takes absent only with operation')
    elif 'transient_recipient' in args:
        request = {'transient_recipient': nodes_of(run, 'database_facts', args['transient_recipient'])[0]}
    elif 'tables' in args:
        request = {'tables': args['tables']}
    elif 'role_login' in args:
        request = {'server': args['server'], 'role_login': args['role_login']}
    elif ('slug' in args) == ('server' in args) or ('server' in args) != ('names' in args):
        raise Infra('database_facts needs slug, server and names, or server and role_login')
    else:
        request = {'slug': args['slug']} if 'slug' in args else {'server': args['server'], 'names': args['names']}
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/database-facts.php']))
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps(request))
    lines = done.stdout.strip().splitlines()
    facts = json_line(lines[-1]) if lines else {}
    run.calls += 1
    run.evidence_text(f'database-facts-{run.calls}.json', json.dumps({'request': request, 'facts': facts}, indent=2))
    if done.returncode or not facts:
        raise Infra(f'database_facts: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    return check_json(facts, args.get('expect') or [])


@registry.step('vault_fixture', ('setup',), set(), set())
def vault_fixture(run, args):
    """Batch setup of the `vault` batch (fleet.py `vault_fixture`): the vault family on the Rust Gateway, the extension, the planted
    Vaultwarden and its private Route, and the seeded account."""
    try:
        fleet_module.vault_fixture(run.fleet)
    except fleet_module.FleetError as error:
        raise Infra(f'vault_fixture: {error}') from error
    return []


@registry.step('vault_credentials', ('setup',), set(), set())
def vault_credentials(run, args):
    """Binds the fixture account for the case's requests: ${vault_url}, ${vault_client_id}, ${vault_client_secret},
    ${vault_master_password}, ${vault_organization} and ${vault_collection}. The api evidence redacts the two secrets."""
    done = run.fleet.sh('gateway', f'cat {fleet_module.VAULT_CREDENTIALS}')
    try:
        found = json.loads(done.stdout)
    except ValueError:
        found = None
    keys = ('url', 'client_id', 'client_secret', 'master_password', 'organization', 'collection')
    if done.returncode or not isinstance(found, dict) or not all(isinstance(found.get(key), str) and found[key] for key in keys):
        raise Infra('vault_credentials: the Vault fixture has no account; the batch needs vault_fixture')
    run.names.update({f'vault_{key}': found[key] for key in keys})
    return []


# The guest-side scan of `vault_facts`, as root on the nested Gateway: whether a fixture secret or a `wrong` text appears in the
# journal, the kept Reverb events or the Gateway's application logs. It reads the secrets there and prints only booleans.
VAULT_LEAKS = r"""
import json, pathlib, subprocess, sys
fixture = json.load(open(sys.argv[1]))
secrets = [value for value in [fixture.get('client_secret'), fixture.get('master_password'), *json.loads(sys.argv[2])]
           if isinstance(value, str) and len(value) >= 8]
def holds(text):
    return any(secret in text for secret in secrets)
journal = subprocess.run(['journalctl', '--no-pager', '-o', 'cat'], capture_output=True, text=True, errors='replace').stdout
def scan(folder, pattern):
    return any(holds(path.read_text(errors='replace')) for path in pathlib.Path(folder).glob(pattern) if path.is_file())
print(json.dumps({'journal': holds(journal), 'events': scan(sys.argv[3], '*.jsonl'), 'logs': scan(sys.argv[4], '*.log')}))
"""


@registry.step('vault_facts', ('setup', 'expect'), set(), {'operation', 'activity', 'wrong', 'expect'})
def vault_facts(run, args):
    """What vault:setup left (tools/swamp-proof-guest/vault-facts.php on the nested Gateway): the stored configuration, the verification
    time, the last error, the sealed snapshots, with `operation` an Operation's owner and status, with `activity: latest` the newest
    vault:setup Activity row, and `leaks`: where a fixture secret or a `wrong` text appears in the Gateway's tables, journal, kept
    Reverb events or logs. `vault_items` counts the ciphers the fixture account's organization holds in Vaultwarden, live or trashed,
    and `vault_devices` the devices it logged in from, read from its own store on app-dev. `expect` checks paths of those facts. No secret leaves the guests."""
    wrong = [str(text) for text in args.get('wrong') or []]
    request = {'wrong': wrong, **{key: args[key] for key in ('operation', 'activity') if key in args}}
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/vault-facts.php']))
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps(request))
    lines = done.stdout.strip().splitlines()
    facts = json_line(lines[-1]) if lines else {}
    if done.returncode or not facts:
        raise Infra(f'vault_facts: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    scan = run.fleet.sh('gateway', shlex.join(['python3', '-I', '-c', VAULT_LEAKS, fleet_module.VAULT_CREDENTIALS, json.dumps(wrong), CAPTURE,
                                                fleet_module.NODE_CHECKOUT + '/apps/gateway/storage/logs']), timeout=90)
    found = json_line(scan.stdout.strip().splitlines()[-1]) if scan.stdout.strip() else {}
    if scan.returncode or not found:
        raise Infra(f'vault_facts: the leak scan failed: exit {scan.returncode}, {(scan.stderr or scan.stdout).strip()[-300:]}')
    facts['leaks'] = {'tables': facts.get('leaks'), **found}
    store = run.fleet.sh(fleet_module.VAULT_NODE, shlex.join(['python3', '-I', '-c', VAULT_ITEMS, fleet_module.VAULT_DATA + '/db.sqlite3']), timeout=60)
    counts = json_line(store.stdout.strip()) if store.returncode == 0 and store.stdout.strip() else {}
    facts['vault_items'], facts['vault_devices'] = counts.get('items'), counts.get('devices')
    run.calls += 1
    run.evidence_text(f'vault-facts-{run.calls}.json', json.dumps({'request': request, 'facts': facts}, indent=2))
    return check_json(facts, args.get('expect') or [])


# From the planted Vaultwarden's own SQLite store: the ciphers of every organization, live and trashed (the fixture account has one
# organization and Orbit's setup probe is its only writer, so a setup that cleans up leaves none), and the devices the account
# logged in from (the seed's, and Orbit's one stored device however often it logs in).
VAULT_ITEMS = r"""
import json, sqlite3, sys
database = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True)
print(json.dumps({'items': database.execute('SELECT count(*) FROM ciphers WHERE organization_uuid IS NOT NULL').fetchone()[0],
                  'devices': database.execute('SELECT count(*) FROM devices').fetchone()[0]}))
"""


@registry.step('websocket_facts', ('setup', 'expect'), set(), {'registry', 'app', 'operation', 'serving', 'seconds', 'reverb', 'reverb_key', 'held', 'env', 'within', 'since', 'expect', 'save'}, lock='read')
def websocket_facts(run, args):
    """What the WebSocket registry holds and whether the nested Reverb serves an app (tools/swamp-proof-guest/websocket-facts.php on
    the nested Gateway): `registry` (the revision, the app names, the create and destroy Operations), `app` (one app's stored shape,
    its public app ID and key), `operation` (kind, status, error code and engine owner), `serving` with `seconds` (waits for the
    no-runtime rule to answer that value), `reverb` (joins Reverb with the app's key and subscribes to a private channel signed with
    its stored secret), `reverb_key` (joins with a bare key: accepted, or the pusher:error code) or `held` with `seconds` (what
    became of a `websocket_hold` socket: open, or closed with its close code, and after a 4201 close whether Reverb refused a
    subscription signed with the secret from before the rotation) or `env` with `instance` and `app` (whether the Instance's
    stored REVERB_* values match the app; booleans only). `expect` checks paths of the facts; `save` binds values of them. No
    secret leaves the guest."""
    modes = [key for key in ('registry', 'app', 'operation', 'serving', 'reverb', 'reverb_key', 'held', 'env') if key in args]
    if len(modes) != 1:
        raise Infra('websocket_facts needs one of registry, app, operation, serving, reverb, reverb_key, held or env')
    if modes[0] == 'held':
        facts = held_socket(run, args['held'], int(args.get('seconds', 0)))
    else:
        request = {modes[0]: args[modes[0]], **{key: args[key] for key in ('seconds', 'within', 'since') if key in args}}
        if modes[0] in ('reverb', 'reverb_key'):
            request.update(reverb_endpoint())
        done = run.fleet.sh('gateway', websocket_facts_command(), timeout=int(args.get('seconds', 0)) + 60, stdin_text=json.dumps(request))
        lines = done.stdout.strip().splitlines()
        facts = json_line(lines[-1]) if lines else {}
        if done.returncode or not facts:
            raise Infra(f'websocket_facts: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    run.calls += 1
    run.evidence_text(f'websocket-facts-{run.calls}.json', json.dumps({'args': args, 'facts': facts}, indent=2))
    for path, name in (args.get('save') or {}).items():
        # The runner resolves step values, not keys: a source in the path is resolved here.
        run.names[name] = json_value(facts, run.resolve(path))
    return check_json(facts, args.get('expect') or [])


def websocket_facts_command():
    return (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
            + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/websocket-facts.php']))


def reverb_endpoint():
    """How the nested Gateway reaches the nested fleet's Reverb: as its own Node, at the hub address, trusting Orbit's CA."""
    peer = fleet_module.NESTED_GATEWAY
    return {'gateway': f'https://{peer}', 'peer': peer, 'reverb_address': peer, 'ca': fleet_module.NODE_HOME + '/.orbit/ca/root.pem'}


HOLDS = '/run/orbit-proof-holds'


@registry.step('websocket_hold', ('setup',), {'app', 'as'}, set())
def websocket_hold(run, args):
    """Hold a Reverb socket of app `app`, subscribed to a private channel signed with its stored secret, from here to the case's end
    (websocket-facts.php `hold`, in the background on the nested Gateway; the case's cleanup ends it). `websocket_facts` with
    `held: <as>` reads whether Reverb closed it and with which close code."""
    name = str(args['as'])
    file = f'{HOLDS}/{run.evidence.name}-{name}-{int(time.time() * 1000)}.jsonl'
    request = json.dumps({'hold': args['app'], 'file': file, **reverb_endpoint()})
    # The stop removes the files first: its own shell carries the path too, so pkill -f ends that shell as well.
    # The file path also rides as an argument the program ignores, so the cleanup's pkill finds the PHP process itself.
    command = (f'mkdir -p {HOLDS} && chown orbit {HOLDS} && printf %s {shlex.quote(request)} | ('
               + websocket_facts_command().replace('exec ', '', 1) + f' {shlex.quote(file)})')
    run.background.append(run.fleet.background('gateway', command, f'rm -f {shlex.quote(file)} {shlex.quote(file)}.ready; pkill -f {shlex.quote(file)}'))
    ready = run.fleet.sh('gateway', f'timeout {EVENT_SECONDS} sh -c "until [ -e {file}.ready ]; do sleep 0.2; done"', timeout=EVENT_SECONDS + 10)
    if ready.returncode:
        raise Infra(f'websocket_hold {name}: the socket did not subscribe')
    run.__dict__.setdefault('holds', {})[name] = file
    return []


def held_socket(run, name, seconds):
    """What became of the socket `websocket_hold` named `name`: waits up to `seconds` for it to end, then {open, closed, code}."""
    file = getattr(run, 'holds', {}).get(name)
    if file is None:
        raise Infra(f'websocket_facts held: no websocket_hold named {name} in the setup')
    script = 'until grep -q -e closed -e ended "$1"; do sleep 0.2; done'
    run.fleet.sh('gateway', f'timeout {seconds} sh -c {shlex.quote(script)} sh {shlex.quote(file)}', timeout=seconds + 10)
    lines = [json_line(line) for line in run.fleet.sh('gateway', f'cat {shlex.quote(file)}').stdout.splitlines() if line.strip()]
    end = next((line for line in lines if line.get('event') in ('closed', 'ended')), None)
    old = next((line for line in lines if line.get('event') == 'old_secret'), None)
    return {'subscribed': any(line.get('event') == 'subscribed' for line in lines), 'open': end is None,
            'closed': bool(end and end['event'] == 'closed'), 'code': (end or {}).get('code'),
            'old_secret_refused': old.get('refused') if old else None}


@registry.step('dump_file', ('setup',), {'path'}, {'on', 'content', 'gzip', 'owner', 'kind', 'target', 'save'})
def dump_file(run, args):
    """Setup only, caller input: the dump a caller copies to the server's Node before database:import (as `scp` would), at `path` on `on`
    (default app-dev). `content` is written as the Node's SSH user (the `user` the Node record shows), compressed with `gzip: true`.
    `owner: root` writes it as root instead (another user's file). `kind: symlink` makes `path` a symbolic link to `target`, and
    `kind: directory` a directory, both as the SSH user. `save` binds the file's size in bytes. No product state is written."""
    name = nodes_of(run, 'dump_file', args.get('on', 'app-dev'))[0]
    shown = run.fleet.api({'method': 'GET', 'path': f"/api/v1/nodes/{run.fleet.nodes[name]['node_id']}", 'body': None, 'headers': {},
                           'follow': None, 'seconds': 30})
    user = ((shown.get('body') or {}).get('data') or {}).get('user')
    if shown.get('status') != 200 or not isinstance(user, str) or not re.fullmatch(r'[a-z_][a-z0-9_-]{0,31}', user):
        raise Infra(f'dump_file {name}: the Node record shows no SSH user')
    path = str(args['path'])
    kind = args.get('kind', 'file')
    as_user = ['runuser', '-u', 'root' if args.get('owner') == 'root' else user, '--']
    if kind == 'symlink':
        script, stdin = 'mkdir -p "$(dirname "$1")" && ln -sfn "$2" "$1"', None
    elif kind == 'directory':
        script, stdin = 'mkdir -p "$1"', None
    elif kind == 'file':
        script = 'mkdir -p "$(dirname "$1")" && ' + ('gzip -c > "$1"' if args.get('gzip') else 'cat > "$1"') + ' && stat -c %s "$1"'
        stdin = str(args.get('content', ''))
    else:
        raise Infra(f'dump_file: unknown kind {kind}')
    command = shlex.join([*as_user, 'sh', '-c', script, 'sh', path, str(args.get('target', ''))])
    done = run.fleet.sh(name, command, stdin_text=stdin)
    if done.returncode:
        raise Infra(f'dump_file {path}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    if args.get('save'):
        run.names[args['save']] = int(done.stdout.strip().splitlines()[-1])
    return []


@registry.step('database_plant', ('setup',), set(), {'server', 'database', 'record', 'legacy', 'role', 'alter', 'grant', 'revoke', 'user', 'valkey', 'external', 'save'}, lock='global')
def database_plant(run, args):
    """Setup only, case inputs Orbit did not make through its current path: someone else's database on a fixture server (`server`,
    `database`), a Database server record on app-dev with no Process (`record`: slug, driver, status), a PostgreSQL connection as the
    Swamp path recorded it (`legacy`), someone else's role (`role`, a MySQL `host` on request), an outside change to a role (`alter`),
    a CONNECT grant on someone else's database and its revoke (`grant`, `revoke`), an extra user as the Swamp path made it (`user`),
    a Valkey connection record (`valkey`) and someone else's database outside Orbit (`external`: server, name, password), through the
    same guest program as database_facts. `save` binds facts of the answer, such as the external database's host and port."""
    kinds = [kind for kind in ('legacy', 'role', 'alter', 'grant', 'revoke', 'user', 'valkey', 'external') if kind in args]
    if len(kinds) > 1:
        raise Infra(f'database_plant takes one kind, not {", ".join(kinds)}')
    if kinds:
        request = {'plant': {kinds[0]: args[kinds[0]]}}
    elif ('record' in args) == ('database' in args) or ('database' in args) != ('server' in args):
        raise Infra('database_plant needs server and database, record, legacy, role, alter, grant, revoke, user or valkey')
    else:
        request = {'plant': {'record': args['record']} if 'record' in args else {'server': args['server'], 'database': args['database']}}
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/database-facts.php']))
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps(request))
    lines = done.stdout.strip().splitlines()
    planted = json_line(lines[-1]) if lines else {}
    if done.returncode or not planted.get('planted'):
        raise Infra(f'database_plant: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    for path, name in (args.get('save') or {}).items():
        run.names[name] = json_value(planted, path)
    return []


def database_recipient_call(run, request, what):
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/database-facts.php']))
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps({'recipient': request}))
    lines = done.stdout.strip().splitlines()
    if done.returncode or not lines:
        raise Infra(f'{what}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    return json_line(lines[-1]).get('recipient')


@registry.step('database_recipient_clear', ('setup',), {'on'}, set(), lock='global')
def database_recipient_clear(run, args):
    """Setup only: the nested Gateway forgets the executor database recipient it records on a Node, as on a Node no converge enrolled
    (docs/reference/executor.md#the-database-recipient-key). The key on the Node stays. The case's cleanup puts the record back."""
    node = nodes_of(run, 'database_recipient_clear', args['on'])[0]
    held = database_recipient_call(run, {'node': node, 'set': None}, f'database_recipient_clear {node}')
    if not held:
        raise Infra(f'database_recipient_clear {node}: the Gateway records no database recipient to take away')
    run.database_recipients.setdefault(node, held)
    return []


def restore_database_recipients(run):
    for node, key in sorted(run.database_recipients.items()):
        database_recipient_call(run, {'node': node, 'set': key}, f'database_recipient_clear cleanup {node}')
    run.database_recipients.clear()


@registry.step('metrics_fixture', ('setup',), {'on'}, {'enabled', 'converge'}, lock='global')
def metrics_fixture(run, args):
    """Batch setup only: the Metrics fixture through Orbit's own paths (fleet.metrics_fixture). `enabled: false` stops after the family
    selection and the recipient enrollment, for the cases of a Gateway without a Metrics role. `converge` lists exporter members that
    then get a base converge (fleet.base_converge)."""
    node = nodes_of(run, 'metrics_fixture', args['on'])[0]
    enabled = args.get('enabled', True)
    if type(enabled) is not bool:
        raise Infra('metrics_fixture enabled is true or false')
    members = nodes_of(run, 'metrics_fixture', args.get('converge', []))
    try:
        fleet_module.metrics_fixture(run.fleet, node, enabled)
        # The members' host family arrives only with a base converge; in the same step, so the batch setup deadline spans both.
        for member in members:
            fleet_module.base_converge(run.fleet, member)
    except fleet_module.FleetError as error:
        raise Infra(f'metrics_fixture {node}: {error}') from None
    return []


def grafana_password(run):
    """The active Grafana password the Gateway stores, read through GET /api/v1/metrics/credentials. Never written to the evidence."""
    done = run.fleet.api({'method': 'GET', 'path': '/api/v1/metrics/credentials', 'body': None, 'headers': {}, 'follow': None, 'seconds': 30})
    data = (done.get('body') or {}).get('data') if done.get('status') == 200 else None
    password = data.get('password') if isinstance(data, dict) else None
    if not isinstance(password, str) or not password:
        raise Infra(f"cannot read the stored Grafana credential: HTTP {done.get('status')}")
    return password


@registry.step('grafana_credential', ('setup',), {'save'}, set())
def grafana_credential(run, args):
    """Setup: keep the active Grafana password under a name, for a later grafana_login. It stays in memory, never in the evidence."""
    name = args['save']
    if not isinstance(name, str) or not name.isidentifier() or name == 'current':
        raise Infra('grafana_credential save is a name other than current')
    run.__dict__.setdefault('grafana_passwords', {})[name] = grafana_password(run)
    return []


@registry.step('grafana_login', ('setup', 'expect'), {'on', 'password', 'expect'}, set())
def grafana_login(run, args):
    """Log in to the Metrics Node's Grafana from the Gateway Node (the only source its firewall admits) with a kept password or the
    `current` stored one: `admin` expects HTTP 200 for the administrator, `refused` expects HTTP 401. The password reaches curl on
    stdin, never its argv, and no password is in the evidence."""
    node = nodes_of(run, 'grafana_login', args['on'])[0]
    if args['expect'] not in ('admin', 'refused'):
        raise Infra('grafana_login expect is admin or refused')
    name = args['password']
    password = grafana_password(run) if name == 'current' else run.__dict__.get('grafana_passwords', {}).get(name)
    if password is None:
        raise Infra(f'grafana_login: no kept password {name}; save it with grafana_credential first')
    listed = run.fleet.api({'method': 'GET', 'path': f"/api/v1/nodes/{run.fleet.nodes[node]['node_id']}", 'body': None, 'headers': {},
                            'follow': None, 'seconds': 30})
    address = ((listed.get('body') or {}).get('data') or {}).get('wireguard_ip') if listed.get('status') == 200 else None
    if not isinstance(address, str) or not re.fullmatch(r'[0-9.]+', address):
        raise Infra(f"grafana_login: cannot read {node}'s WireGuard address: HTTP {listed.get('status')}")
    if any(character in password for character in '"\\\n'):
        raise Infra('grafana_login: the stored password holds a character the curl configuration cannot carry')
    marker = '--proof-status--'
    command = shlex.join(['curl', '--silent', '--noproxy', '*', '--max-time', '10', '--config', '-', '--write-out', '\n' + marker + '%{http_code}',
                          '--url', f'http://{address}:3000/api/user'])
    done = run.fleet.sh('gateway', command, timeout=20, stdin_text=f'user = "admin:{password}"\n')
    body, _, status = done.stdout.rpartition('\n' + marker)
    observed = 'unreachable'
    if status == '401':
        observed = 'refused'
    elif status == '200':
        try:
            user = json.loads(body)
        except ValueError:
            user = None
        observed = 'admin' if isinstance(user, dict) and user.get('login') == 'admin' and user.get('isGrafanaAdmin') is True else 'not-admin'
    elif status:
        observed = f'HTTP {status}'
    run.evidence_text(f'grafana-login-{name}.txt', f'{name}: {observed}\n')
    return [] if observed == args['expect'] else [f"grafana_login {name}: {observed}, expected {args['expect']}"]


GRAFANA_CONTAINER = 'orbit-metrics-grafana'


@registry.step('grafana_down', ('setup',), {'on'}, set(), lock='global')
def grafana_down(run, args):
    """Case input, an outside fault: stop the Metrics Node's Grafana container, as an outage would. The case's cleanup starts it again."""
    node = nodes_of(run, 'grafana_down', args['on'])[0]
    done = run.fleet.sh(node, shlex.join(['docker', 'stop', '--time', '5', GRAFANA_CONTAINER]), timeout=60)
    if done.returncode:
        raise Infra(f'grafana_down {node}: {(done.stderr or done.stdout).strip()[-200:]}')
    run.__dict__.setdefault('grafana_stopped', set()).add(node)
    return []


@registry.step('grafana_up', ('act',), {'on'}, set())
def grafana_up(run, args):
    """Start the Metrics Node's Grafana container again after grafana_down, and wait until it answers its health check."""
    node = nodes_of(run, 'grafana_up', args['on'])[0]
    start_grafana(run, node)
    return []


def start_grafana(run, node):
    done = run.fleet.sh(node, shlex.join(['docker', 'start', GRAFANA_CONTAINER]), timeout=60)
    if done.returncode:
        raise Infra(f'cannot start Grafana on {node} again: {(done.stderr or done.stdout).strip()[-200:]}')
    run.__dict__.get('grafana_stopped', set()).discard(node)
    # Grafana answers once its port listens and its health check, when it has one, says healthy.
    wait = ('until [ "$(docker inspect --format \'{{if .State.Health}}{{.State.Health.Status}}{{else}}healthy{{end}}\' "$1")" = healthy ] '
            '&& ss -ltn | grep -q ":3000 "; do sleep 2; done')
    ready = run.fleet.sh(node, f'timeout 120 sh -c {shlex.quote(wait)} sh {GRAFANA_CONTAINER}', timeout=130)
    if ready.returncode:
        raise Infra(f'Grafana on {node} did not come back after grafana_up')


def restart_grafana(run):
    for node in sorted(run.__dict__.get('grafana_stopped', set())):
        start_grafana(run, node)


PROMETHEUS_CONTAINER = 'orbit-metrics-prometheus'
SCRAPE_SECONDS = 120


# The facts metrics_scrape waits for, checked on the Metrics Node: argv[1] is {"started", "up", "absent", "others_up"}.
SCRAPE_CHECK = r"""
import json, subprocess, sys, urllib.request
wanted = json.loads(sys.argv[1])
started = subprocess.run(['docker', 'inspect', '--format', '{{.State.StartedAt}}', 'orbit-metrics-prometheus'], capture_output=True, text=True).stdout.strip()
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
targets = json.load(opener.open('http://127.0.0.1:9090/api/v1/targets?state=active', timeout=10))['data']['activeTargets']
health = {(t.get('labels') or {}).get('instance'): t.get('health') for t in targets}
ok = (wanted['started'] in (None, started) and all(health.get(t) == 'up' for t in wanted['up'])
      and not any(t in health for t in wanted['absent'])
      and (not wanted['others_up'] or all(h == 'up' for t, h in health.items() if t not in wanted['up'])))
sys.exit(0 if ok else 1)
"""
SCRAPE_WAIT = 'until python3 -c "$2" "$1" 2>/dev/null; do sleep 5; done'


@registry.step('prometheus_down', ('setup', 'act'), {'on'}, set(), lock='global')
def prometheus_down(run, args):
    """Case input, an outside fault: stop the Metrics Node's Prometheus container. The case's cleanup starts it again."""
    node = nodes_of(run, 'prometheus_down', args['on'])[0]
    done = run.fleet.sh(node, shlex.join(['docker', 'stop', '--time', '5', PROMETHEUS_CONTAINER]), timeout=60)
    if done.returncode:
        raise Infra(f'prometheus_down {node}: {(done.stderr or done.stdout).strip()[-200:]}')
    run.__dict__.setdefault('prometheus_stopped', set()).add(node)
    return []


@registry.step('prometheus_up', ('act',), {'on'}, set())
def prometheus_up(run, args):
    """Start the Metrics Node's Prometheus container again after prometheus_down, and wait until it answers its readiness check."""
    start_prometheus(run, nodes_of(run, 'prometheus_up', args['on'])[0])
    return []


def start_prometheus(run, node):
    done = run.fleet.sh(node, shlex.join(['docker', 'start', PROMETHEUS_CONTAINER]), timeout=60)
    if done.returncode:
        raise Infra(f'cannot start Prometheus on {node} again: {(done.stderr or done.stdout).strip()[-200:]}')
    run.__dict__.get('prometheus_stopped', set()).discard(node)
    ready = run.fleet.sh(node, 'timeout 120 sh -c "until curl -fsS --noproxy \\* --max-time 5 http://127.0.0.1:9090/-/ready >/dev/null; do sleep 2; done"', timeout=130)
    if ready.returncode:
        raise Infra(f'Prometheus on {node} did not come back after prometheus_up')


def restart_prometheus(run):
    for node in sorted(run.__dict__.get('prometheus_stopped', set())):
        start_prometheus(run, node)


def node_address(run, node):
    listed = run.fleet.api({'method': 'GET', 'path': f"/api/v1/nodes/{run.fleet.nodes[node]['node_id']}", 'body': None, 'headers': {},
                            'follow': None, 'seconds': 30})
    address = ((listed.get('body') or {}).get('data') or {}).get('wireguard_ip') if listed.get('status') == 200 else None
    if not isinstance(address, str) or not re.fullmatch(r'[0-9.]+', address):
        raise Infra(f"cannot read {node}'s WireGuard address: HTTP {listed.get('status')}")
    return address


def prometheus_facts(run, node):
    """The Prometheus container's StartedAt and its active targets as {"<host>:<port>": health}, read on the Metrics Node."""
    started = run.fleet.sh(node, shlex.join(['docker', 'inspect', '--format', '{{.State.StartedAt}}', PROMETHEUS_CONTAINER]), timeout=30)
    if started.returncode or not started.stdout.strip():
        raise Infra(f'metrics_scrape {node}: cannot inspect {PROMETHEUS_CONTAINER}: {started.stderr.strip()[-200:]}')
    listed = run.fleet.sh(node, "curl -fsS --noproxy '*' --max-time 10 'http://127.0.0.1:9090/api/v1/targets?state=active'", timeout=20)
    try:
        targets = json.loads(listed.stdout)['data']['activeTargets'] if listed.returncode == 0 else None
    except (ValueError, KeyError, TypeError):
        targets = None
    if not isinstance(targets, list):
        raise Infra(f'metrics_scrape {node}: Prometheus answered no target list')
    health = {}
    for target in targets:
        instance = (target.get('labels') or {}).get('instance') or (target.get('discoveredLabels') or {}).get('__address__')
        if isinstance(instance, str):
            health[instance] = target.get('health')
    return {'started': started.stdout.strip(), 'targets': health}


@registry.step('metrics_scrape', ('setup', 'act', 'expect'), {'on'}, {'save', 'expect'})
def metrics_scrape(run, args):
    """Prometheus on the Metrics Node `on`. `save: NAME` keeps its container's StartedAt and targets. `expect` waits up to
    SCRAPE_SECONDS for: `started: NAME`, the same StartedAt as saved (no restart); `up: {node: [ports]}`, each target healthy;
    `absent: {node: [ports]}`, no such target; `others_up: true`, every other target healthy."""
    node = nodes_of(run, 'metrics_scrape', args['on'])[0]
    if 'save' in args:
        name = args['save']
        if not isinstance(name, str) or not name.isidentifier():
            raise Infra('metrics_scrape save is a name')
        facts = prometheus_facts(run, node)
        run.__dict__.setdefault('prometheus_saved', {})[name] = facts
        run.evidence_text(f'prometheus-{name}.json', json.dumps(facts, indent=2, sort_keys=True))
        return []
    expect = args.get('expect')
    if not isinstance(expect, dict) or not expect or set(expect) - {'started', 'up', 'absent', 'others_up'}:
        raise Infra('metrics_scrape needs save, or expect with started, up, absent or others_up')
    saved = None
    if 'started' in expect:
        saved = run.__dict__.get('prometheus_saved', {}).get(expect['started'])
        if saved is None:
            raise Infra(f"metrics_scrape: nothing saved as {expect['started']}")
    named = {}
    for key in ('up', 'absent'):
        for member, ports in (expect.get(key) or {}).items():
            address = node_address(run, nodes_of(run, 'metrics_scrape', member)[0])
            named.setdefault(key, []).extend(f'{address}:{int(port)}' for port in ports)

    def failures(facts):
        found = []
        if saved is not None and facts['started'] != saved['started']:
            found.append(f"Prometheus restarted: StartedAt {saved['started']} -> {facts['started']}")
        found += [f'{target} is {facts["targets"].get(target, "not a target")}, expected up' for target in named.get('up', [])
                  if facts['targets'].get(target) != 'up']
        found += [f'{target} is still a target' for target in named.get('absent', []) if target in facts['targets']]
        if expect.get('others_up') is True:
            found += [f'{target} is {health}' for target, health in sorted(facts['targets'].items())
                      if target not in named.get('up', []) and health != 'up']
        return found

    # Wait on the Metrics Node, in one bounded shell loop, until the facts hold; then read them once more for the verdict.
    wanted = {'started': saved['started'] if saved is not None else None, 'up': named.get('up', []), 'absent': named.get('absent', []),
              'others_up': expect.get('others_up') is True}
    run.fleet.sh(node, f'timeout {SCRAPE_SECONDS} sh -c {shlex.quote(SCRAPE_WAIT)} sh {shlex.quote(json.dumps(wanted))} {shlex.quote(SCRAPE_CHECK)}',
                 timeout=SCRAPE_SECONDS + 15)
    facts = prometheus_facts(run, node)
    run.evidence_text(f'prometheus-{int(time.time())}.json', json.dumps(facts, indent=2, sort_keys=True))
    return [f'metrics_scrape {node}: {line}' for line in failures(facts)]


ANALYTICS_STORAGE_PASSWORD = 'proof-analytics-clickhouse'


def analytics_api(run, method, path, body=None, follow=None, seconds=60):
    answer = run.fleet.api({'method': method, 'path': '/api/v1/' + path, 'body': body, 'headers': {}, 'follow': follow, 'seconds': seconds},
                           timeout=seconds + 60)
    return answer.get('status'), answer.get('body') or {}, answer.get('operation') or {}


def analytics_roles(run, node_id):
    status, body, _ = analytics_api(run, 'GET', f'nodes/{node_id}/roles')
    if status != 200:
        raise Infra(f'analytics_fixture: GET roles answered {status}')
    return {row.get('role'): row.get('status') for row in body.get('data') or [] if isinstance(row, dict)}


def analytics_processes(run, node_name):
    status, body, _ = analytics_api(run, 'GET', f'processes?node={node_name}')
    if status != 200:
        raise Infra(f'analytics_fixture: GET processes answered {status}')
    return {row.get('name'): row for row in body.get('data') or [] if isinstance(row, dict)}


def analytics_role_call(run, node_id, body, label):
    """One POST of the analytics role, followed to its Operation's end; whether the role is active after it."""
    status, answer, operation = analytics_api(run, 'POST', f'nodes/{node_id}/roles', body, 'data.id', 1500)
    run.evidence_text(f'analytics-fixture-{label}.json', json.dumps({'status': status, 'body': answer, 'operation': operation}, indent=2)[:20000])
    return analytics_roles(run, node_id).get('analytics') == 'active'


@registry.step('analytics_fixture', ('setup',), {'on'}, set(), lock='global')
def analytics_fixture(run, args):
    """Setup only, through product APIs: the analytics role on a Node, as an operator assigns it (docs/reference/analytics.md). The
    Node gets the `database` role, a canonical `plausible-db` owner connection on the managed fixture server proof-pgsql (database.create
    on the executor), a ClickHouse Docker Process on its WireGuard address and then the analytics role, which runs Plausible at the
    pinned default version. A role whose first convergence fails (a slow first start of Plausible on a loaded host) is converged
    again, at most twice. Saves `plausible` (the Process ID), `analytics_node` (the Node ID) and `analytics_health`. A repeat finds the
    role active and only saves the names."""
    name = nodes_of(run, 'analytics_fixture', args['on'])[0]
    node_id = run.fleet.nodes[name]['node_id']
    roles = analytics_roles(run, node_id)
    if roles.get('analytics') != 'active':
        if roles.get('database') != 'active':
            status, body, operation = analytics_api(run, 'POST', f'nodes/{node_id}/roles', {'role': 'database'}, 'data.id', 1200)
            if status != 202 or operation.get('status') != 'succeeded':
                raise Infra(f'analytics_fixture: database role {status} {operation.get("status")} {operation.get("failed_step")}')
        status, _, _ = analytics_api(run, 'GET', 'database-connections/plausible-db')
        if status == 404:
            status, body, operation = analytics_api(run, 'POST', 'database-connections', {'slug': 'plausible-db', 'server': 'proof-pgsql'},
                                                    'data.id', 300)
            if status != 202 or operation.get('status') != 'succeeded':
                raise Infra(f'analytics_fixture: plausible-db {status} {operation.get("status")} {operation.get("error_code")}')
        _, shown, _ = analytics_api(run, 'GET', f'nodes/{node_id}')
        address = (shown.get('data') or {}).get('wireguard_ip')
        processes = analytics_processes(run, name)
        if 'plausible-clickhouse' not in processes:
            status, body, operation = analytics_api(run, 'POST', 'processes', {
                'target_type': 'node', 'target_id': node_id, 'name': 'plausible-clickhouse', 'runtime': 'docker',
                'image': 'clickhouse/clickhouse-server:24.12-alpine', 'command': ['/entrypoint.sh'],
                'environment': {'CLICKHOUSE_USER': 'plausible', 'CLICKHOUSE_PASSWORD': ANALYTICS_STORAGE_PASSWORD,
                                'CLICKHOUSE_DB': 'plausible_events_db'},
                'ports': [f'{address}:8123:8123/tcp'], 'restart_policy': 'unless-stopped', 'start': True}, 'data.id', 900)
            if status != 202 or operation.get('status') != 'succeeded':
                raise Infra(f'analytics_fixture: ClickHouse Process {status} {operation.get("status")} {operation.get("failed_step")}')
            processes = analytics_processes(run, name)
        _, servers, _ = analytics_api(run, 'GET', 'database-servers')
        postgres = next((row.get('process_id') for row in (servers.get('data') or []) if row.get('slug') == 'proof-pgsql'), None)
        storage = {'postgres_process_id': postgres, 'clickhouse_process_id': processes['plausible-clickhouse']['id']}
        # One assignment; a first convergence that ends failed (Plausible's first start can outlast its 60 s wait on a loaded
        # host) is converged once more, as an operator would, through the same endpoint.
        assigned = analytics_role_call(run, node_id, {'role': 'analytics', **storage,
                                                      **({'converge_existing': True} if roles.get('analytics') else {})}, 'assign')
        if not assigned:
            assigned = analytics_role_call(run, node_id, {'role': 'analytics', 'converge_existing': True, **storage}, 'converge')
        if not assigned:
            raise Infra('analytics_fixture: the analytics role did not converge')
    plausible = analytics_processes(run, name).get('plausible')
    _, shown, _ = analytics_api(run, 'GET', f'nodes/{node_id}')
    address = (shown.get('data') or {}).get('wireguard_ip')
    if not plausible or not address:
        raise Infra('analytics_fixture: no plausible Process or WireGuard address after the role')
    run.names['plausible'] = plausible['id']
    run.names['analytics_node'] = node_id
    run.names['analytics_health'] = f'http://{address}:8000/api/health'
    return []


PLAUSIBLE_FACTS = r"""
import json, subprocess, sys, urllib.request
process, health = sys.argv[1], sys.argv[2]
def inspect(name):
    done = subprocess.run(['docker', 'inspect', name], capture_output=True, text=True)
    if done.returncode:
        return None
    found = json.loads(done.stdout)[0]
    labels = found['Config'].get('Labels') or {}
    return {'id': found['Id'], 'image': found['Config']['Image'], 'status': found['State']['Status'],
            'started_at': found['State']['StartedAt'], 'spec': labels.get('orbit.process.spec'), 'managed': labels.get('orbit.managed')}
main = f'orbit-process-{process}-plausible'
oneshots = subprocess.run(['docker', 'ps', '-a', '--filter', 'label=orbit.analytics.operation', '--format', '{{.Names}}'],
                          capture_output=True, text=True).stdout.split()
try:
    # Direct, as Orbit's own health checks read it: never through the Node's egress proxy.
    code = urllib.request.build_opener(urllib.request.ProxyHandler({})).open(health, timeout=10).status
except Exception as error:
    code = getattr(error, 'code', 0)
print(json.dumps({'main': inspect(main), 'previous': inspect(main + '-previous'), 'oneshots': sorted(oneshots), 'health': code}))
"""


@registry.step('plausible_facts', ('setup', 'expect'), {'on'}, {'expect', 'save'}, lock='read')
def plausible_facts(run, args):
    """What the analytics Node really runs (read with `docker inspect` there, and one GET of the health URL): the Process's
    `plausible` container (`main`: id, image, status, spec label), the `-previous` container an update parks, the one-shot
    containers any update left, and the health status. `save` binds paths of those facts; `expect` checks them. No environment value
    is read."""
    name = nodes_of(run, 'plausible_facts', args['on'])[0]
    command = shlex.join(['python3', '-c', PLAUSIBLE_FACTS, str(run.names['plausible']), str(run.names['analytics_health'])])
    done = run.fleet.sh(name, command, timeout=60)
    lines = done.stdout.strip().splitlines()
    facts = json_line(lines[-1]) if lines else {}
    run.calls += 1
    run.evidence_text(f'plausible-facts-{run.calls}.json', json.dumps(facts, indent=2))
    if done.returncode or not facts:
        raise Infra(f'plausible_facts: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    for path, saved in (args.get('save') or {}).items():
        run.names[saved] = json_value(facts, path)
    return check_json(facts, args.get('expect') or [])


@registry.step('plausible_fault', ('setup', 'act', 'expect'), {'on', 'do'}, set(), lock='global')
def plausible_fault(run, args):
    """Case inputs on the analytics Node, labelled as such in the cases file, never product setup: `park_main` leaves the state an
    interrupted earlier update left (its stop-aside done, its create never run: the `plausible` container stopped and renamed
    `-previous`); `stop_clickhouse` makes Plausible's health fail while its container keeps running; `start_clickhouse` undoes that;
    `plant_migrate` leaves a `migrate` one-shot of another Operation still running (historical: Operation 999999's migrate past its
    budget), and `remove_planted` removes it."""
    name = nodes_of(run, 'plausible_fault', args['on'])[0]
    main = f"orbit-process-{run.names['plausible']}-plausible"
    commands = {
        'park_main': f'docker stop -t 30 {main} >/dev/null && docker rename {main} {main}-previous',
        'stop_clickhouse': 'docker stop -t 30 $(docker ps -q --filter name=plausible-clickhouse) >/dev/null',
        'start_clickhouse': ('docker start $(docker ps -aq --filter name=plausible-clickhouse) >/dev/null && '
                             'curl -fs -m 180 --retry 80 --retry-all-errors --retry-delay 2 -o /dev/null '
                             + shlex.quote(str(run.names['analytics_health']))),
        'plant_migrate': ('docker run -d --name orbit-analytics-999999-migrate --label orbit.analytics.operation=999999 '
                          '--entrypoint sleep ghcr.io/plausible/community-edition:v3.2.1 900 >/dev/null'),
        'remove_planted': 'docker rm -f orbit-analytics-999999-migrate >/dev/null',
    }
    if args['do'] not in commands:
        raise Infra(f"plausible_fault: unknown {args['do']}")
    done = run.fleet.sh(name, commands[args['do']], timeout=300)
    if done.returncode:
        raise Infra(f"plausible_fault {args['do']}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}")
    return []


ARTISAN_OPERATION = re.compile(r'Operation #([0-9]+)')


@registry.step('artisan', ('setup', 'act'), {'run'}, {'expect', 'save'})
def artisan(run, args):
    """The product's Artisan command on the nested Gateway, as its managed user: the entry point of an operator-only command such
    as orbit:node-agent-rekey. `expect` checks `exit`, text the output must hold (`output`), `request: none` (no new Operation) and,
    with `operation`, the Operation the output names (`Operation #<id>`), followed to its end over the public API. `save` binds
    `operation` to that id."""
    expect = args.get('expect') or {}
    unknown = set(expect) - {'exit', 'output', 'operation', 'request'}
    if unknown:
        raise Infra(f'artisan expect {sorted(unknown)} is unknown')
    words = [str(word) for word in args['run']]
    if not words or not re.fullmatch(r'orbit:[a-z][a-z0-9:-]*', words[0]):
        raise Infra('artisan runs one orbit: command')
    before = newest_operation(run) if 'request' in expect else None
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', 'artisan', '--no-ansi', '--no-interaction', *words]))
    done = run.fleet.sh('gateway', command, timeout=120)
    output = done.stdout + done.stderr
    run.calls += 1
    run.evidence_text(f'artisan-{run.calls}.txt', f'$ php artisan {shlex.join(words)}\nexit {done.returncode}\n{output}')
    label = f'artisan {words[0]}'
    failures = []
    if 'exit' in expect and done.returncode != expect['exit']:
        failures.append(f"{label}: exit {done.returncode}, expected {expect['exit']}")
    for text in ([expect['output']] if isinstance(expect.get('output'), str) else expect.get('output') or []):
        if text not in output:
            failures.append(f'{label}: output lacks {text!r}')
    found = ARTISAN_OPERATION.search(output)
    operation = int(found[1]) if found else None
    for name in (args.get('save') or {}).values():
        if operation is None:
            failures.append(f'{label}: no Operation to save')
        else:
            run.names[name] = operation
    if 'operation' in expect:
        if operation is None:
            failures.append(f'{label}: names no Operation')
        else:
            failures += api(run, {'method': 'GET', 'path': f'operations/{operation}', 'expect': {'status': 200, 'operation': expect['operation']}})
    if before is not None and newest_operation(run) > before:
        failures.append(f'{label}: started an Operation, expected no request')
    return failures


# One read of the agent key on a Node, as root: its digest, owner and mode, the agent unit, the WireGuard public key, the digest of
# the executor's pinned Gateway keys and how often the key itself appears in the agent's and the executor's journal. The key is a
# pattern file for grep, never an argument.
AGENT_KEY_READ = r"""
f=/etc/orbit/agent/secret
if [ -f "$f" ]; then sha256sum < "$f" | cut -d' ' -f1; stat -c '%U:%G %a' "$f"; else echo -; echo -; fi
systemctl is-active orbit-agent.service || true
wg show all public-key 2>/dev/null | awk 'NR==1 {print $2}' | grep . || echo -
if [ -f /etc/orbit/executor/gateway.pub ]; then sha256sum < /etc/orbit/executor/gateway.pub | cut -d' ' -f1; else echo -; fi
if [ -s "$f" ]; then journalctl -u orbit-agent.service -u orbit-executor.service --no-pager -o cat 2>/dev/null | grep -cF -f "$f" || true; else echo 0; fi
"""


@registry.step('agent_key', ('setup', 'expect'), {'on'}, {'expect', 'save', 'seconds'}, lock='read', names_node=True)
def agent_key(run, args):
    """The agent key of one Node against the Gateway's record (tools/swamp-proof-guest/agent-key-facts.php): `disk` is current, pending,
    other or missing; `pending` and `transfer` whether a pending key and its sealed transfer are recorded; `mode` the file's owner and
    mode; `agent` the unit's state; `wireguard_public_key` and `gateway_pub_sha256` the Node's other identities; `leaked` whether the
    key appears in the Node's agent or executor journal, in an Operation of the Node or in the Gateway's logs. With `seconds`, the guest
    program first waits up to that long for a pending key to settle. The digest and the key pass from the Node to the guest program
    on stdin only; no verifier or key reaches the evidence."""
    node = nodes_of(run, 'agent_key', args['on'])[0]
    guest = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
             + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/agent-key-facts.php']))
    settle = int(args.get('seconds', 0))
    if settle:
        run.fleet.sh('gateway', guest, timeout=settle + 60, stdin_text=json.dumps({'node': run.fleet.nodes[node]['node_id'], 'settle_seconds': settle}))
    read = run.fleet.sh(node, AGENT_KEY_READ, timeout=60)
    lines = read.stdout.strip().splitlines()
    if read.returncode or len(lines) != 6:
        raise Infra(f'agent_key {node}: could not read the agent key ({read.stderr.strip()[-200:]})')
    digest, mode, unit, wireguard, gateway_pub, journal = lines
    secret = run.fleet.sh(node, 'cat /etc/orbit/agent/secret 2>/dev/null || true').stdout.strip() if digest != '-' else ''
    request = {'node': run.fleet.nodes[node]['node_id'], 'disk_sha256': None if digest == '-' else digest, 'secret': secret or None}
    done = run.fleet.sh('gateway', guest, timeout=90, stdin_text=json.dumps(request))
    secret = request = None
    out = done.stdout.strip().splitlines()
    recorded = json_line(out[-1]) if out else {}
    if done.returncode or not recorded:
        raise Infra(f'agent_key {node}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    facts = {'disk': recorded['disk'], 'pending': recorded['pending'], 'pending_tag': recorded['pending_tag'], 'transfer': recorded['transfer'],
             'mode': None if mode == '-' else mode, 'agent': unit, 'wireguard_public_key': None if wireguard == '-' else wireguard,
             'gateway_pub_sha256': None if gateway_pub == '-' else gateway_pub,
             'leaked': bool(recorded['leaked_gateway']) or int(journal or 0) > 0}
    run.calls += 1
    run.evidence_text(f'agent-key-{run.calls}.json', json.dumps({'node': node, 'facts': facts}, indent=2))
    for path, name in (args.get('save') or {}).items():
        # The runner resolves step values, not keys: a source in the path is resolved here.
        run.names[name] = json_value(facts, run.resolve(path))
    return check_json(facts, args.get('expect') or [])


# Case inputs no product path makes, labelled in the cases file: an outside change to the agent unit, and someone else's key.
AGENT_PLANTS = {
    # Every start of the unit fails from the next start on: a failing ExecStartPre fails the start job itself. The running agent
    # keeps running; a converge writes the unit again.
    'broken_unit': "sed -i '/^\\[Service\\]$/a ExecStartPre=/bin/false' /etc/systemd/system/orbit-agent.service "
                   "&& grep -qx 'ExecStartPre=/bin/false' /etc/systemd/system/orbit-agent.service && systemctl daemon-reload",
    # The agent starts, runs 3 s and exits, and systemd restarts it 1 s later, from the next start on: a crash loop that reads
    # `active` right after a restart. The running agent keeps running; a converge writes the unit again.
    'crash_loop': "sed -i -e 's|^ExecStart=.*|ExecStart=/bin/sh -c \"sleep 3; exit 1\"|' -e '/^Restart=/d' -e '/^RestartSec=/d' "
                  "-e '/^\\[Service\\]$/a Restart=always\\nRestartSec=1' "
                  "/etc/systemd/system/orbit-agent.service "
                  "&& grep -qx 'Restart=always' /etc/systemd/system/orbit-agent.service && systemctl daemon-reload",
    # A key neither recorded verifier matches, root 0600, written through a rename. The running agent keeps its key in memory.
    'foreign_key': 'umask 077 && head -c 32 /dev/urandom | od -An -tx1 | tr -d " \n" > /etc/orbit/agent/.secret.proof '
                   '&& mv /etc/orbit/agent/.secret.proof /etc/orbit/agent/secret',
}


@registry.step('agent_plant', ('setup',), {'on', 'kind'}, set(), names_node=True)
def agent_plant(run, args):
    """Setup only, a case input: `broken_unit` (an outside change that makes orbit-agent.service fail at its next start),
    `crash_loop` (an outside change that makes the agent exit 3 s after each start while systemd restarts it) or
    `foreign_key` (someone else's key in /etc/orbit/agent/secret) on `on`. Batches restore `base` afterwards."""
    node = nodes_of(run, 'agent_plant', args['on'])[0]
    script = AGENT_PLANTS.get(args['kind'])
    if script is None:
        raise Infra(f"agent_plant: unknown kind {args['kind']}")
    done = run.fleet.sh(node, script)
    if done.returncode:
        raise Infra(f"agent_plant {args['kind']} {node}: {done.stderr.strip()[-200:]}")
    return []


ENV_GUEST = 'tools/swamp-proof-guest/env-import-facts.php'


def env_guest(run, request, what):
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/' + ENV_GUEST]))
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps(request))
    lines = done.stdout.strip().splitlines()
    if done.returncode or not lines:
        raise Infra(f'{what}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-300:]}')
    return json_line(lines[-1])


@registry.step('env_host_fixture', ('setup',), {'name', 'save'}, {'env', 'owner', 'laravel'}, lock='global')
def env_host_fixture(run, args):
    """Setup only. Case input, historical: a host checkout not yet migrated by instance:migrate. Orbit makes no new host
    (non-container) Instance, so the row stands for one an older Orbit made (tools/swamp-proof-guest/env-import-facts.php); its
    Project comes from the public API and its folder is made on app-dev as the Node user. `env` is the `.env` it holds (none
    without it), owned by `owner` (default the Node user; `root` for someone else's file). Saves the Instance ID as `save`."""
    node = 'app-dev'
    node_id = run.fleet.nodes[node]['node_id']
    if getattr(run, 'env_project', None) is None:
        # One Project for every case: a repository belongs to one Project, so a later case reuses the first case's.
        listed = run.fleet.api({'method': 'GET', 'path': '/api/v1/projects', 'body': None, 'headers': {}, 'follow': None, 'seconds': 60})
        rows = (listed.get('body') or {}).get('data') or []
        run.env_project = next((int(row['id']) for row in rows if str(row.get('slug', '')).startswith('proof-env-')), None)
    if run.env_project is None:
        slug = 'proof-env-' + os.urandom(4).hex()
        answer = run.fleet.api({'method': 'POST', 'path': '/api/v1/projects', 'headers': {}, 'follow': None, 'seconds': 60,
                                'body': {'slug': slug, 'type': 'laravel-package', 'repository_url': 'https://github.com/laravel/prompts.git',
                                         'default_branch': 'main', 'root': '.'}})
        if answer.get('status') != 201:
            raise Infra(f"env_host_fixture: project admission answered {answer.get('status')}")
        run.env_project = int(answer['body']['data']['id'])
    name = 'proof-env-' + os.urandom(4).hex() + '-' + str(args['name'])
    path = '/home/orbit/' + name
    owner = args.get('owner', 'orbit')
    script = 'install -d -o orbit -g orbit -m 755 "$1"'
    if 'env' in args:
        # Not `install /dev/stdin`: under incus exec the stdin pipe cannot be reopened.
        script += ' && (umask 077 && cat > "$1/.env") && chown "$2:$2" "$1/.env"'
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', path, owner]), stdin_text=str(args.get('env', '')))
    if done.returncode:
        raise Infra(f'env_host_fixture: {done.stderr.strip()[-200:]}')
    planted = env_guest(run, {'plant': {'project': run.env_project, 'node': node_id, 'name': name, 'laravel': bool(args.get('laravel', False))}},
                        'env_host_fixture')
    run.names[args['save']] = int(planted['instance'])
    run.names[args['save'] + '.path'] = path
    run.evidence_text(f"env-fixture-{args['name']}.json", json.dumps({'instance': planted['instance'], 'checkout': path, 'owner': owner}))
    return []


@registry.step('env_prod_fixture', ('setup',), {'save'}, set(), lock='global')
def env_prod_fixture(run, args):
    """Setup only, product path: the production clone of app-dev's default Instance onto app-prod (the public instance:clone),
    with no deploy. The clone makes the production account, its home and that home's `.env` from the candidate's stored values;
    no release serves it, so an import reads the production home on the Node. Saves the new Instance ID as `save`."""
    rows = cli_document(run, ['instance:list'], 'instance:list').get('instances') or []
    candidate = default_candidate(rows, run.fleet.nodes['app-dev']['node_id'])
    name = 'proof-env-' + os.urandom(3).hex()
    cloned = cli_document(run, ['instance:clone', candidate, run.fleet.nodes['app-prod']['node_id'], name, f'--preview-name={name}-preview'],
                          'instance:clone', operation=True)
    instance = (cloned.get('result') or {}).get('instance_id')
    if not isinstance(instance, int):
        raise Failed(f'instance:clone: the Operation names no Instance: {cloned.get("result")}')
    home = cli_document(run, ['instance:show', instance], 'instance:show').get('production_home')
    run.evidence_text('env-prod-fixture.json', json.dumps({'candidate': candidate, 'instance': instance, 'operation': cloned.get('id'), 'home': home}))
    run.names[args['save']] = instance
    run.names[args['save'] + '.home'] = home
    return []


@registry.step('env_file', ('expect',), {'path'}, {'on', 'expect'}, lock='read', names_node=True)
def env_file(run, args):
    """What a Node holds at one file, never its values: its owner, group and mode, the SHA-256 of its bytes and its dotenv key
    names, sorted, and as `has.<KEY>`. A missing file answers `{"state": "absent"}`. `on` is the Node (default app-dev)."""
    node = args.get('on', 'app-dev')
    script = ('[ -e "$1" ] || { echo absent; exit 0; }; stat -c "%U %G %a %F" -- "$1"; sha256sum -- "$1" | cut -d" " -f1; '
              'sed -n "s/^[[:space:]]*\\(export[[:space:]]\\+\\)\\?\\([A-Za-z_][A-Za-z0-9_]*\\)[[:space:]]*=.*/\\2/p" -- "$1" | sort')
    done = run.fleet.sh(node, shlex.join(['sh', '-c', script, 'sh', str(args['path'])]))
    lines = done.stdout.splitlines()
    if done.returncode or not lines:
        raise Infra(f'env_file {node}: {done.stderr.strip()[-200:]}')
    if lines[0] == 'absent':
        facts = {'state': 'absent'}
    else:
        owner, group, mode, kind = lines[0].split(' ', 3)
        facts = {'state': 'present', 'type': kind, 'owner': owner, 'group': group, 'mode': mode.zfill(4), 'sha256': lines[1], 'keys': lines[2:], 'has': {key: True for key in lines[2:]}}
    run.calls += 1
    run.evidence_text(f'env-file-{run.calls}.json', json.dumps(facts, indent=2))
    return check_json(facts, args.get('expect') or [])


def release_container(run, label):
    """The Incus container that serves the production Instance `production_release` bound as `label`, and its `.env`."""
    instance, commit = run.names.get(f'{label}.instance'), run.names.get(f'{label}.commit')
    if not isinstance(instance, int) or not isinstance(commit, str) or not re.fullmatch(r'[0-9a-f]{40}', commit):
        raise Infra(f'release_env: no production_release bound {label}')
    return f'instance-{instance}-{commit[:12]}', '/srv/workspace/current/.env'


@registry.step('release_env_plant', ('setup',), {'release', 'line'}, set(), lock='global')
def release_env_plant(run, args):
    """Setup only. Case input: an operator's hand edit of the serving release's `.env`, one `line` appended inside the
    container as its `orbit` account. No product path writes a key Orbit does not manage."""
    name, path = release_container(run, args['release'])
    line = str(args['line'])
    if not re.fullmatch(r'[A-Z_][A-Z0-9_]*=[A-Za-z0-9_.-]*', line):
        raise Infra('release_env_plant: one plain KEY=value line')
    script = 'printf "%s\\n" "$1" >> "$2"'
    done = run.fleet.sh('app-prod', shlex.join(['incus', 'exec', '--project', 'orbit-releases', name, '--', 'runuser', '-u', 'orbit', '--',
                                                'sh', '-c', script, 'sh', line, path]))
    if done.returncode:
        raise Infra(f'release_env_plant: {done.stderr.strip()[-200:]}')
    return []


@registry.step('release_env_facts', ('expect',), {'release'}, {'expect'}, lock='read')
def release_env_facts(run, args):
    """What the serving release's `.env` holds, never a value: its owner and mode, its SHA-256, and its key names, sorted
    and as `has.<KEY>`."""
    name, path = release_container(run, args['release'])
    script = ('stat -c "%U %a" -- "$1"; sha256sum -- "$1" | cut -d" " -f1; '
              'sed -n "s/^[[:space:]]*\\(export[[:space:]]\\+\\)\\?\\([A-Za-z_][A-Za-z0-9_]*\\)[[:space:]]*=.*/\\2/p" -- "$1" | sort -u')
    done = run.fleet.sh('app-prod', shlex.join(['incus', 'exec', '--project', 'orbit-releases', name, '--', 'sh', '-c', script, 'sh', path]))
    lines = done.stdout.splitlines()
    if done.returncode or len(lines) < 2:
        raise Infra(f'release_env_facts: {done.stderr.strip()[-200:]}')
    owner, mode = lines[0].split(' ', 1)
    facts = {'owner': owner, 'mode': mode.zfill(4), 'sha256': lines[1], 'keys': lines[2:], 'has': {key: True for key in lines[2:]}}
    run.calls += 1
    run.evidence_text(f'release-env-{run.calls}.json', json.dumps(facts, indent=2))
    return check_json(facts, args.get('expect') or [])


@registry.step('env_values', ('expect',), {'instance'}, {'expect'}, lock='read')
def env_values(run, args):
    """What the Gateway stores for an Instance after an import: its keys, and each value's SHA-256 (never the value)."""
    facts = env_guest(run, {'values': int(args['instance'])}, 'env_values')
    run.calls += 1
    run.evidence_text(f'env-values-{run.calls}.json', json.dumps(facts, indent=2))
    return check_json(facts, args.get('expect') or [])


# What a Laravel candidate needs before its release serves: Orbit copies no dependencies into a clone, and its production deploy
# runs only the steps the Instance records (docs/reference/instance-cloning#next-steps). Without them the release has no
# vendor/, the candidate answers HTTP 500 on /up and the deploy fails at `Check the Instance candidate` with deployment.not_ready.
PRODUCTION_STEPS = ({'name': 'composer', 'command': 'composer install --no-dev --no-interaction --prefer-dist --no-progress --optimize-autoloader',
                     'timeout': 600},)
# The Nodes that resolve an app-prod Route in the nested fleet: their private DNS routes the Node TLDs. The nested Gateway's own
# resolver routes only the VPN domain (GatewayPrivateDnsResolver), so it never reads an app Route.
ROUTE_READERS = ('app-prod', 'app-dev')
ROUTE_SECONDS = 10


def cli_document(run, argv, what, operation=False):
    """One JSON CLI call that must succeed: its document. A refusal fails the step with its code, and so does an Operation
    (`operation`) that did not succeed. A record's own `status` (an Instance's `active`) is no Operation status."""
    result = run.cli([str(item) for item in argv])
    document = result['json'] if isinstance(result['json'], dict) else {}
    if result['rc'] != 0 or (operation and document.get('status') != 'succeeded'):
        run.failed_calls.append(failed_call(argv, result))
        detail = document.get('failed_step') or ' '.join(terminal.plain(result.get('stderr') or '').split())[-STDERR_TAIL:]
        raise Failed(f"{what}: exit {result['rc']}, status {document.get('status')}, code {error_code(document)} ({detail})")
    return document


def default_candidate(rows, app_dev):
    """The fleet's one active default Instance on app-dev: the candidate a production clone starts from."""
    found = [row['id'] for row in rows if row.get('name') == 'default' and row.get('node_id') == app_dev and row.get('status') == 'active']
    if len(found) != 1:
        raise Infra(f'production_release: the fleet needs one active default Instance on app-dev, found {found}')
    return found[0]


def serving_release(run, instance):
    """The release and commit of an Instance's newest succeeded deploy or rollback, from the Gateway's deployment history."""
    rows = cli_document(run, ['instance:deployment:list', instance], 'instance:deployment:list').get('deployments') or []
    done = next((row for row in rows if row.get('status') == 'succeeded'), None)   # newest first
    release = done and (done.get('selected_release') or done.get('release'))
    if not release:
        raise Failed(f'production_release: production Instance {instance} on app-prod exists but serves no release; '
                     'an earlier production_release in this batch did not finish')
    return release, done.get('commit')


def route_pages(run, domain, health):
    """The HTTP status of `https://<domain><health>` from each Route reader, without a proxy: the Route Caddy serves on app-prod."""
    url = shlex.quote(f'https://{domain}{health}')
    pages = {}
    for node in ROUTE_READERS:
        done = run.fleet.sh(node, f"curl -sS --noproxy '*' --max-time {ROUTE_SECONDS} -o /dev/null -w '%{{http_code}}' {url}",
                            timeout=ROUTE_SECONDS + 20)
        pages[node] = done.stdout.strip() if done.returncode == 0 else f'curl exit {done.returncode}: {done.stderr.strip()[-120:]}'
    return pages


@registry.step('production_release', ('setup', 'act'), {'as'}, {'candidate', 'name', 'preview', 'steps', 'health'}, lock='global')
def production_release(run, args):
    """Setup or act: a production Instance on app-prod that serves a release, made through the public CLI only. It clones the candidate
    (`candidate`, or the fleet's default Instance) to app-prod as `name` with the preview `preview`, records each deploy step
    (`steps`, or composer install), deploys, and requires the Instance's Route to answer 200 on `health` from app-prod and app-dev.
    It binds `<as>.instance`, `<as>.domain`, `<as>.release`, `<as>.commit` and `<as>.home`. Batches restore `base` afterwards."""
    label = args['as']
    name, preview, health = args.get('name', 'production'), args.get('preview', 'preview'), args.get('health', '/up')
    node = run.fleet.nodes['app-prod']['node_id']
    rows = cli_document(run, ['instance:list'], 'instance:list').get('instances') or []
    candidate = args.get('candidate') or default_candidate(rows, run.fleet.nodes['app-dev']['node_id'])
    project = next((row.get('project_id') for row in rows if row.get('id') == candidate), None)
    # One production Instance per Project and Node: a second use in the batch binds the first one's release instead of cloning,
    # recording its steps and deploying again (a deploy never overwrites the serving commit).
    placed = [row for row in rows if row.get('node_id') == node and row.get('project_id') == project and row.get('name') != 'default']
    existing = next((row for row in placed if row.get('name') == name), None)
    if placed and existing is None:
        raise Failed(f"production_release: app-prod already holds this Project's production Instance {placed[0].get('name')!r}, not {name!r}")
    facts = {'candidate': candidate, 'bound': existing is not None}
    if existing:
        instance = existing['id']
        if existing.get('status') != 'active':
            raise Failed(f"production_release: production Instance {instance} is {existing.get('status')}, not active")
        release, commit = serving_release(run, instance)
    else:
        cloned = cli_document(run, ['instance:clone', candidate, node, name, f'--preview-name={preview}'], 'instance:clone', operation=True)
        instance = (cloned.get('result') or {}).get('instance_id')
        if not isinstance(instance, int):
            raise Failed(f'instance:clone: the Operation names no Instance: {cloned.get("result")}')
        recorded = []
        for step in args.get('steps') or PRODUCTION_STEPS:
            argv = ['instance:deploy-step:create', instance, step['name'], f"--command={step['command']}", f"--timeout={step.get('timeout', 300)}"]
            if step.get('phase'):
                argv.append(f"--phase={step['phase']}")
            recorded.append(cli_document(run, argv, f"instance:deploy-step:create {step['name']}").get('name'))
        deployed = cli_document(run, ['instance:deploy', instance], 'instance:deploy', operation=True)
        release, commit = (deployed.get('result') or {}).get('release'), (deployed.get('result') or {}).get('commit')
        if not release:
            raise Failed(f'instance:deploy: no serving release: {deployed.get("result")}')
        facts.update(steps=recorded, clone_operation=cloned.get('id'), deploy_operation=deployed.get('id'))
    shown = cli_document(run, ['instance:show', instance], 'instance:show')
    pages = route_pages(run, shown['domain'], health)
    run.evidence_text(f'production-release-{label}.json', json.dumps(
        {**facts, 'instance': instance, 'release': release, 'commit': commit, 'domain': shown['domain'], 'home': shown.get('production_home'),
         'health': health, 'pages': pages}, indent=2))
    run.names.update({f'{label}.instance': instance, f'{label}.domain': shown['domain'], f'{label}.release': release,
                      f'{label}.commit': commit, f'{label}.home': shown.get('production_home')})
    return [f'production_release {label}: {shown["domain"]}{health} from {reader} answered {code}, not 200'
            for reader, code in pages.items() if code != '200']


@registry.step('production_route', ('act', 'expect'), {'release'}, {'health'}, lock='read')
def production_route(run, args):
    """The production Instance `production_release` made as `release` still serves its Route: 200 on `health` from app-prod and
    app-dev."""
    label, health = args['release'], args.get('health', '/up')
    domain = run.names.get(f'{label}.domain')
    if not domain:
        raise Infra(f'production_route: no production_release bound {label}')
    pages = route_pages(run, domain, health)
    run.evidence_text(f'production-route-{label}-{run.calls}.json', json.dumps({'domain': domain, 'health': health, 'pages': pages}, indent=2))
    return [f'production_route {label}: {domain}{health} from {reader} answered {code}, not 200' for reader, code in pages.items() if code != '200']


@registry.step('agent_verifier_plant', ('setup',), {'on'}, set(), names_node=True)
def agent_verifier_plant(run, args):
    """Setup only, a case input: the Gateway's record as a rekey leaves it before its key settles. The digest of the key on
    the Node becomes the pending verifier and a planted random verifier the current one (tools/swamp-proof-guest/
    agent-key-facts.php). Stop the agent first, or its next login promotes the pending key. The case's cleanup puts the
    record back. The digest passes on stdin only."""
    node = nodes_of(run, 'agent_verifier_plant', args['on'])[0]
    read = run.fleet.sh(node, 'sha256sum < /etc/orbit/agent/secret | cut -d" " -f1')
    digest = read.stdout.strip()
    if read.returncode or not re.fullmatch(r'[0-9a-f]{64}', digest):
        raise Infra(f'agent_verifier_plant {node}: cannot read the agent key digest')
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/agent-key-facts.php']))
    node_id = run.fleet.nodes[node]['node_id']
    done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps({'node': node_id, 'plant_pending': digest}))
    lines = done.stdout.strip().splitlines()
    answer = json_line(lines[-1]) if lines else {}
    if done.returncode or not answer.get('planted'):
        raise Infra(f'agent_verifier_plant {node}: exit {done.returncode}, {(done.stderr or done.stdout).strip()[-200:]}')
    run.agent_verifiers.setdefault(node_id, answer['held'])
    return []


def restore_agent_verifiers(run):
    command = (f'cd {fleet_module.NODE_CHECKOUT}/apps/gateway && exec runuser -u orbit -- env HOME={fleet_module.NODE_HOME} '
               + shlex.join(['php', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/agent-key-facts.php']))
    for node_id, held in sorted(run.agent_verifiers.items()):
        done = run.fleet.sh('gateway', command, timeout=90, stdin_text=json.dumps({'node': node_id, 'restore': held}))
        if done.returncode:
            raise Infra(f'agent_verifier_plant cleanup {node_id}: {(done.stderr or done.stdout).strip()[-200:]}')
    run.agent_verifiers.clear()


CADDY_FAULT = """#!/bin/sh
# proof: caddy_validate_fault. Validation fails; every other command runs the real Caddy.
if [ "$1" = validate ]; then
  echo 'proof: caddy validate refused by caddy_validate_fault' >&2
  exit 1
fi
exec /usr/bin/caddy.proof-real "$@"
"""


@registry.step('caddy_validate_fault', ('setup', 'act'), {'on'}, {'clear'}, names_node=True)
def caddy_validate_fault(run, args):
    """Make `caddy validate` fail on the Node `on`, so a `config.apply` of the Caddyfile fails at its validator, puts the old file
    back and leaves the running Caddy as it was. Every other Caddy command runs the real binary. `clear: true` puts the real
    binary back; the case's cleanup does too."""
    node = nodes_of(run, 'caddy_validate_fault', args['on'])[0]
    faulted = run.__dict__.setdefault('caddy_faults', set())
    if args.get('clear'):
        restore_caddy(run, node)
        return []
    done = run.fleet.sh(node, '[ -e /usr/bin/caddy.proof-real ] || mv /usr/bin/caddy /usr/bin/caddy.proof-real; '
                              'cat > /usr/bin/caddy && chmod 755 /usr/bin/caddy', stdin_text=CADDY_FAULT)
    if done.returncode:
        raise Infra(f'caddy_validate_fault {node}: {done.stderr.strip()[-200:]}')
    faulted.add(node)
    return []


def restore_caddy(run, node):
    done = run.fleet.sh(node, '[ ! -e /usr/bin/caddy.proof-real ] || mv -f /usr/bin/caddy.proof-real /usr/bin/caddy')
    if done.returncode:
        raise Infra(f'caddy_validate_fault cleanup {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('caddy_faults', set()).discard(node)


@registry.step('file_text', ('setup', 'expect'), {'on', 'path'}, {'has', 'lacks', 'absent'}, lock='read', names_node=True)
def file_text(run, args):
    """Text a file on the Node `on` holds (`has`) or does not hold (`lacks`), as plain substrings. A missing file fails `has`
    and passes `lacks`. `absent: true` checks that nothing is at the path."""
    node = nodes_of(run, 'file_text', args['on'])[0]
    path = str(args['path'])
    if not path.startswith('/'):
        raise Infra('file_text path is absolute')
    done = run.fleet.sh(node, shlex.join(['cat', '--', path]))
    run.evidence_text('file-' + path.strip('/').replace('/', '_') + '.txt', done.stdout)
    text = done.stdout if done.returncode == 0 else ''
    if args.get('absent') is True:
        exists = run.fleet.sh(node, shlex.join(['test', '-e', path]))
        return [f'file_text {node} {path}: present'] if exists.returncode == 0 else []
    failures = [f'file_text {node} {path}: lacks {needle!r}' for needle in args.get('has') or [] if needle not in text]
    failures += [f'file_text {node} {path}: holds {needle!r}' for needle in args.get('lacks') or [] if needle in text]
    return failures


DNSMASQ_FAULT = """#!/bin/sh
# proof: dnsmasq_test_fault. The configuration test fails; every other command runs the real dnsmasq.
for argument in "$@"; do
  if [ "$argument" = --test ]; then
    echo 'proof: dnsmasq --test refused by dnsmasq_test_fault' >&2
    exit 1
  fi
done
exec /usr/sbin/dnsmasq.proof-real "$@"
"""


@registry.step('dnsmasq_test_fault', ('setup', 'act'), {'on'}, {'clear'}, names_node=True)
def dnsmasq_test_fault(run, args):
    """Make `dnsmasq --test` fail on the Node `on`, so a `config.apply` of the private DNS records fails at its validator and
    puts the old files back; the running dnsmasq keeps serving them. `clear: true` puts the real binary back; so does the
    case's cleanup."""
    node = nodes_of(run, 'dnsmasq_test_fault', args['on'])[0]
    if args.get('clear'):
        restore_dnsmasq(run, node)
        return []
    done = run.fleet.sh(node, '[ -e /usr/sbin/dnsmasq.proof-real ] || mv /usr/sbin/dnsmasq /usr/sbin/dnsmasq.proof-real; '
                              'cat > /usr/sbin/dnsmasq && chmod 755 /usr/sbin/dnsmasq', stdin_text=DNSMASQ_FAULT)
    if done.returncode:
        raise Infra(f'dnsmasq_test_fault {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('dnsmasq_faults', set()).add(node)
    return []


def restore_dnsmasq(run, node):
    done = run.fleet.sh(node, '[ ! -e /usr/sbin/dnsmasq.proof-real ] || mv -f /usr/sbin/dnsmasq.proof-real /usr/sbin/dnsmasq')
    if done.returncode:
        raise Infra(f'dnsmasq_test_fault cleanup {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('dnsmasq_faults', set()).discard(node)


DNS_SOCKET = 'orbit-private-dns.socket'
SOCKETS_WANTS = '/etc/systemd/system/sockets.target.wants'


@registry.step('dns_listener_enable_fault', ('setup', 'act'), {'on'}, {'clear'}, names_node=True)
def dns_listener_enable_fault(run, args):
    """Make enabling the private DNS socket fail on the Node `on`, while it keeps serving: the socket is disabled but stays
    active, and a regular file takes the place of `sockets.target.wants`, so `systemctl enable` cannot link it. A private DNS
    publication still lands; the step that enables the listener after it fails. `clear: true` puts the folder back and
    enables the socket; so does the case's cleanup."""
    node = nodes_of(run, 'dns_listener_enable_fault', args['on'])[0]
    if args.get('clear'):
        restore_dns_listener(run, node)
        return []
    wants, aside = shlex.quote(SOCKETS_WANTS), shlex.quote(SOCKETS_WANTS + '.proof-real')
    done = run.fleet.sh(node, f'set -e; systemctl is-active --quiet {DNS_SOCKET}; systemctl disable --quiet {DNS_SOCKET}; '
                              f'if [ -d {wants} ] && [ ! -e {aside} ]; then mv {wants} {aside}; fi; '
                              f'[ -f {wants} ] || {{ rm -rf {wants}; echo proof > {wants}; }}; systemctl is-active --quiet {DNS_SOCKET}')
    if done.returncode:
        raise Infra(f'dns_listener_enable_fault {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('dns_listener_faults', set()).add(node)
    return []


def restore_dns_listener(run, node):
    wants, aside = shlex.quote(SOCKETS_WANTS), shlex.quote(SOCKETS_WANTS + '.proof-real')
    done = run.fleet.sh(node, f'set -e; if [ -f {wants} ]; then rm -f {wants}; fi; '
                              f'if [ -d {aside} ]; then mv {aside} {wants}; fi; systemctl enable --quiet {DNS_SOCKET}')
    if done.returncode:
        raise Infra(f'dns_listener_enable_fault cleanup {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('dns_listener_faults', set()).discard(node)


AUTHORIZED_KEYS = '/home/orbit/.ssh/authorized_keys'


@registry.step('authorized_keys_plant', ('setup',), {'on'}, names_node=True)
def authorized_keys_plant(run, args):
    """Setup, a case input: two more lines in the orbit user's `authorized_keys` on the Node `on`. One is a copy of the
    Gateway's key (comment `orbit-gateway`) behind an options prefix, comment `orbit-gateway-copy`; the other an unrelated
    Ed25519 key, comment `proof-unrelated`. A removal must take the copy and keep the unrelated line byte for byte."""
    node = nodes_of(run, 'authorized_keys_plant', args['on'])[0]
    done = run.fleet.sh(node, shlex.join(['cat', '--', AUTHORIZED_KEYS]))
    gateway = next((line.split() for line in done.stdout.splitlines() if line.endswith(' orbit-gateway')), None)
    if done.returncode or gateway is None or len(gateway) < 2:
        raise Infra(f'authorized_keys_plant {node}: no orbit-gateway key to copy')
    blob = b'\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20' + os.urandom(32)
    lines = f'from="10.0.0.0/8",no-pty {gateway[0]} {gateway[1]} orbit-gateway-copy\n' \
            f'ssh-ed25519 {base64.b64encode(blob).decode()} proof-unrelated\n'
    appended = run.fleet.sh(node, shlex.join(['tee', '-a', AUTHORIZED_KEYS]), stdin_text=lines)
    if appended.returncode:
        raise Infra(f'authorized_keys_plant {node}: {appended.stderr.strip()[-200:]}')
    return []


def unbuilt(name):
    def step(run, args):
        raise NotBuilt(f'step {name} is not built')
    return step


# Steps whose function a factory makes, or that are declared but not built yet (None).
registry.register('clone_fixture', lambda run, args: clone_fixture(run, args, anonymous=True), ('setup',), {'repository', 'branch'}, set(), lock='global')
registry.register('clone_create', clone_step('create'), ('act',), {'name', 'via'}, set())
registry.register('clone_create_failed', clone_step('create_failed'), ('act',), {'name'}, set())
registry.register('clone_destroy', clone_step('destroy'), ('act',), {'name', 'via', 'sibling'}, {'fault'})
registry.register('clone_compare', clone_step('compare'), ('expect',), {'engine', 'swamp'}, set())
registry.register('clone_work', clone_step('work'), ('act',), {'name', 'quiet'}, set())
registry.register('clone_work_compose', clone_step('work_compose'), ('act',), {'name', 'sibling'}, set())
registry.register('clone_shape', clone_step('shape'), ('act',), {'name', 'shape'}, set())
registry.register('clone_database', clone_step('own_database'), ('act',), {'name'}, set())
registry.register('clone_work_shapes', clone_step('work_shapes'), ('act',), {'names'}, set())
registry.register('clone_conn_destroy', clone_step('conn_destroy'), ('act',), {'name', 'sibling'}, {'reader'})
registry.register('clone_hooks_unrun', clone_step('hooks_unrun'), ('act', 'expect'), {'name'}, set())
# instance.fleet on a clone of a nested-fleet default; not built yet: its fixture needs such a default in the proof fleet.
registry.register('clone_fleet', None, ('act',), {'name', 'sibling', 'answer'}, {'stopped', 'tunnel', 'started'})
registry.register('clone_cleanup', clone_step('cleanup'), ('expect',), set(), set())
registry.register('route_create', clone_step('route_create'), ('act',), {'name', 'clone'}, {'web_root'})
registry.register('route_swamp_merge', clone_step('route_swamp_merge'), ('act',), {'name'}, set())
registry.register('route_destroy', clone_step('route_destroy'), ('act',), {'name', 'via', 'sibling'}, {'fault'})
registry.register('route_main_serves', clone_step('route_main_serves'), ('act',), {'clone'}, set())
registry.register('route_clone_destroy', clone_step('route_clone_destroy'), ('act',), {'name', 'via', 'sibling', 'route'}, {'fault', 'kept'})
registry.register('route_compare', clone_step('route_compare'), ('expect',), {'engine', 'swamp'}, {'kind'})
registry.register('access_fixture', lambda run, args: clone_fixture(run, args, 'AccessLane', 'route_access'), ('setup',), {'repository', 'branch', 'laravel_branch'}, set(), lock='global')
# The production clone fixture (tools/swamp-proof-guest/production_clone.py): instance:clone on the signed plan.
registry.register('prod_clone_fixture', lambda run, args: clone_fixture(run, args, 'ProductionCloneLane', 'production_clone'), ('setup',), {'repository', 'branch'}, {'project_type', 'root'}, lock='global')
registry.register('prod_clone', clone_step('clone_run'), ('act',), {'name'}, {'candidate', 'branch', 'local_branch', 'fault', 'expect', 'code'})
registry.register('prod_clone_refused', clone_step('clone_refused'), ('act',), {'name', 'family'}, set())
registry.register('prod_preview_withdraw', clone_step('preview_withdraw'), ('act',), {'name'}, set())
registry.register('prod_foreign_account', clone_step('foreign_account'), ('act',), set(), set())
registry.register('prod_foreign_untouched', clone_step('foreign_untouched'), ('expect',), {'name'}, set())
registry.register('prod_failed_site_recorded', clone_step('failed_site_recorded'), ('act', 'expect'), {'name'}, set())
registry.register('prod_clone_cleanup', clone_step('cleanup'), ('expect',), set(), set())
registry.register('host_route', clone_step('host_route'), ('act',), {'name', 'via', 'sibling'}, set())
registry.register('access_compare', clone_step('access_compare'), ('expect',), {'engine', 'swamp'}, set())
registry.register('host_refused_site', clone_step('host_refused_site'), ('act',), {'name', 'host', 'web_root'}, set())
registry.register('host_swamp_site', clone_step('host_swamp_site'), ('act',), {'name', 'host', 'web_root'}, set())
registry.register('update_fixture', lambda run, args: clone_fixture(run, args, 'UpdateLane', 'route_update'), ('setup',), {'repository', 'branch'}, set())
registry.register('route_create_tld', clone_step('route_create_tld'), ('act',), {'name', 'clone'}, set())
registry.register('route_update', clone_step('route_update'), ('act',), {'name', 'to', 'via', 'sibling'}, {'fault', 'dns'})
registry.register('update_compare', clone_step('update_compare'), ('expect',), {'engine', 'swamp'}, set())
registry.register('sync_fixture', lambda run, args: clone_fixture(run, args, 'SyncLane'), ('setup',), {'repository', 'branch'}, set(), lock='global')
registry.register('sync_copy', clone_step('copy'), ('act',), {'name', 'sibling'}, set())
registry.register('task_sync', clone_step('sync'), ('act',), {'name', 'via', 'sibling'}, {'fault', 'key', 'work'})
registry.register('sync_compare', clone_step('sync_compare'), ('expect',), {'engine', 'swamp'}, set())
registry.register('cancel_fixture', lambda run, args: clone_fixture(run, args, 'CancelLane'), ('setup',), {'repository', 'branch'}, set(), lock='global')
registry.register('cancel_copy', clone_step('start_copy'), ('act',), {'name'}, set())
registry.register('task_cancel', clone_step('cancel'), ('act',), {'name', 'fault'}, set())
registry.register('stale_fixture', lambda run, args: clone_fixture(run, args, 'StaleRunLane', 'stale_run'), ('setup',), {'repository', 'branch'}, set(), lock='global')
registry.register('stale_copy', clone_step('start_copy'), ('act',), {'name'}, set())
registry.register('cancelled_turn', clone_step('cancelled_turn'), ('act',), {'name'}, set())
registry.register('stale_run', clone_step('stale_run'), ('act',), {'name', 'run'}, set())
registry.register('stale_converge', clone_step('stale_converge'), ('act',), {'name', 'expect'}, set())
registry.register('process_fixture', lambda run, args: clone_fixture(run, args, 'ProcessLane', 'process_control'), ('setup',), set(), set(), lock='global')
registry.register('host_instance', clone_step('host_instance'), ('act',), {'name'}, set())
registry.register('process_create', clone_step('process'), ('act',), {'name'}, {'runtime', 'start', 'instance', 'node'})
registry.register('schedule_create', clone_step('schedule'), ('act',), {'name', 'calendar'}, {'retained', 'instance'})
registry.register('process_control', clone_step('start_stop'), ('act',), {'name', 'via'}, {'sibling', 'on_demand', 'peer'})
registry.register('process_replay', clone_step('replay'), ('act',), {'name'}, {'parent', 'verb'})
registry.register('process_mismatch', clone_step('mismatch'), ('act',), {'name'}, set())
registry.register('process_retry', clone_step('retry'), ('act',), {'name'}, set())
registry.register('schedule_enable', clone_step('enable'), ('act',), {'name', 'via'}, {'fault', 'peer'})
registry.register('process_refused', clone_step('refused'), ('act',), {'name', 'kind'}, set())
registry.register('process_compare', clone_step('compare'), ('expect',), set(), set())
registry.register('process_cleanup', clone_step('cleanup'), ('expect',), set(), set())
registry.register('production_fixture', lambda run, args: clone_fixture(run, args, 'ProductionLane', 'process_control'), ('setup',), set(), set(), lock='global')
registry.register('prod_executor', clone_step('prod_executor'), ('act',), set(), set())
registry.register('prod_refused', clone_step('prod_refused'), ('act',), {'name'}, set())
registry.register('restart_fixture', lambda run, args: clone_fixture(run, args, 'RestartLane', 'process_restart'), ('setup',), set(), set(), lock='global')
registry.register('process_restart', clone_step('restart'), ('act',), {'name', 'via'}, {'sibling', 'on_demand', 'key'})
registry.register('restart_replay', clone_step('replay'), ('act',), {'name'}, {'sibling'})
registry.register('restart_retry', clone_step('retry'), ('act',), {'name'}, set())
registry.register('restart_lost_read', clone_step('read_replay'), ('act',), {'name'}, {'sibling'})
registry.register('restart_refused', clone_step('refused'), ('act',), {'name'}, set())

# ---------------------------------------------------------------------------------------------------------------------
# Orbit's nftables table (docs/reference/firewall-nftables.md). A migrated Node's rules come from the Gateway alone, so a fixture
# makes a rule through the product API (`rule`), the assertions read the table as rows of the shape `ufw` uses (`rules`), and a
# negative removes one rule by hand from the table (`rule_delete`). On a ufw Node the same steps read and change ufw. The steps
# live in step_ops/firewall_nftables.py; these helpers serve them and the shared steps (busy_node, the `rules` baseline).

NFT_TABLE = 'orbit_firewall'
# The executor refreshes its status file every 5 s; a hand edit waits for one refresh before the agent reports it.
NFT_STATUS_SECONDS = 6


def node_backend(run, node):
    """`nft` once `firewall:migrate` moved the Node, else `ufw` (the flag the migration writes last)."""
    return run.fleet.sh(node, 'cat /etc/orbit/firewall-backend 2>/dev/null').stdout.strip() or 'ufw'


def nft_rows(run, node):
    """The input hook of Orbit's table, in order, as rows: `to` (port/protocol), `action` (ALLOW or DENY), `from` (address, CIDR or
    Anywhere), `comment`, `family` (4, 6 or None for both) and `handle`. A rule without a TCP or UDP port is not a row."""
    done = run.fleet.sh(node, f'nft -j list table inet {NFT_TABLE}')
    if done.returncode:
        raise Infra(f'nft on {node}: {done.stderr.strip()[-200:]}')
    try:
        document = json.loads(done.stdout)
    except ValueError as error:
        raise Infra(f'nft on {node}: no JSON') from error
    rows = []
    for item in document.get('nftables', []):
        rule = item.get('rule') if isinstance(item, dict) else None
        if not rule or rule.get('chain') != 'input':
            continue
        source, family, proto, port, verdict = None, None, None, None, None
        for expr in rule.get('expr', []):
            match = expr.get('match') if isinstance(expr, dict) else None
            if match:
                left, right = match.get('left') or {}, match.get('right')
                payload = left.get('payload') if isinstance(left, dict) else None
                meta = left.get('meta') if isinstance(left, dict) else None
                if payload and payload.get('field') == 'saddr' and payload.get('protocol') in ('ip', 'ip6'):
                    family = 6 if payload['protocol'] == 'ip6' else 4
                    source = (f"{right['prefix']['addr']}/{right['prefix']['len']}" if isinstance(right, dict) and 'prefix' in right
                              else str(right))
                elif payload and payload.get('field') == 'dport' and payload.get('protocol') in ('tcp', 'udp'):
                    proto = payload['protocol']
                    port = (f"{right['range'][0]}:{right['range'][1]}" if isinstance(right, dict) and 'range' in right else str(right))
                elif meta and meta.get('key') == 'nfproto':
                    family = 6 if right == 'ipv6' else 4
            elif isinstance(expr, dict) and 'accept' in expr:
                verdict = 'ALLOW'
            elif isinstance(expr, dict) and 'drop' in expr:
                verdict = 'DENY'
        if proto is None or verdict is None:
            continue
        rows.append({'n': len(rows) + 1, 'to': f'{port}/{proto}', 'action': verdict, 'from': source or 'Anywhere',
                     'comment': rule.get('comment', ''), 'family': family, 'handle': rule.get('handle')})
    return done.stdout, rows


def node_rows(run, node):
    """The Node's rules as rows, from its table: Orbit's nftables table on an `nft` Node, ufw elsewhere."""
    return nft_rows(run, node) if node_backend(run, node) == 'nft' else ufw_rows(run, node)


def rows_of(rows, family):
    """The rows of one family. An nftables row names its family, or none for both; ufw rows go through family_rows."""
    if family is None:
        return rows
    if rows and 'family' in rows[0]:
        kept = [row for row in rows if row['family'] in (None, int(family))]
        if int(family) != 6:
            return kept
        # ufw spells the IPv6 twin of a rule from anywhere `<port>/<proto> (v6)` from `Anywhere (v6)`; an inet rule without an
        # address is both twins at once.
        return [{**row, 'to': row['to'] + ' (v6)', 'from': 'Anywhere (v6)'} if row['from'] == 'Anywhere' else row for row in kept]
    return family_rows(rows, family)


# Each operation's own steps live in step_ops/<family>_<command>.py and declare themselves on import.
for _module in sorted(Path(__file__).resolve().parent.glob('step_ops/*.py')):
    if _module.stem != '__init__':
        importlib.import_module(f'step_ops.{_module.stem}')


class Functions(dict):
    """The function of each step by name, read from the registry when first asked, so a step declared after this module
    loaded is still found. Tests replace entries with patch.dict."""

    def __missing__(self, name):
        item = registry.STEPS.get(name)
        if item is None:
            raise KeyError(name)
        return item.function or unbuilt(name)


FUNCTIONS = Functions()

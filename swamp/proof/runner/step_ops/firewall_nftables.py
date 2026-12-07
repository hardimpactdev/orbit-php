"""Steps of Orbit's nftables firewall (docs/reference/firewall-nftables.md), for the firewall cases on the `nft-*` batches.

`rule` makes a rule through the product API and binds it for `rules` (the `ufw` assertion for either backend) and
`rule_delete`; `rule_add` adds an operator's hand-made rule; `firewall_migrate` moves the batch's Nodes through
`firewall:migrate`. The table helpers they share with the core steps live in `steps`.
"""
import ipaddress
import json
import shlex
import time

import fleet as fleet_module
import registry
from steps import (
    API_OPERATION_SECONDS,
    NFT_STATUS_SECONDS,
    NFT_TABLE,
    Infra,
    matches,
    nft_rows,
    node_backend,
    node_rows,
    nodes_of,
    protocols,
    rows_of,
    ufw_delete,
)


@registry.step('rules', ('expect',), {'on', 'rows'}, {'family', 'absent'}, lock='read')
def rules(run, args):
    """The Node's rules hold `rows` in this order, each once, and none of `absent` (the `ufw` assertion, for either backend)."""
    node = args['on']
    text, rows = node_rows(run, node)
    rows = rows_of(rows, args.get('family'))
    run.evidence_text(f'rules-{node}-{int(time.time())}.txt', text)

    def wanted(item):
        if 'ref' in item:
            bindings = run.rules.get(item['ref'])
            if bindings is None:
                raise Infra(f"rules ref {item['ref']} was not bound by a rule fixture")
            reference = bindings[next(reversed(bindings))]
            return {key: reference[key] for key in ('to', 'action', 'from', 'comment')}
        return {key: item[key] for key in ('to', 'action', 'from', 'comment') if key in item}

    failures, last = [], 0
    for item in args['rows']:
        found = [row for row in rows if matches(row, wanted(item))]
        label = item.get('ref') or wanted(item)
        if len(found) != 1:
            failures.append(f'rules {node}: {label} appears {len(found)} times, expected 1')
        elif found[0]['n'] < last:
            failures.append(f'rules {node}: {label} is out of order (row {found[0]["n"]})')
        else:
            last = found[0]['n']
    for item in args.get('absent') or []:
        if any(matches(row, wanted(item)) for row in rows):
            failures.append(f'rules {node}: {item.get("ref") or wanted(item)} is present, expected absent')
    return failures


def narrowest_network(addresses):
    """The smallest network that holds every address."""
    networks = [ipaddress.ip_network(address) for address in addresses]
    prefix = networks[0].max_prefixlen
    while prefix > 0:
        candidate = ipaddress.ip_network(f'{networks[0].network_address}/{prefix}', strict=False)
        if all(network.subnet_of(candidate) for network in networks):
            return candidate
        prefix -= 1
    raise Infra(f'no network holds {addresses}')


@registry.step('rule', ('setup',), {'on', 'action', 'proto', 'port'}, {'as', 'from', 'sources', 'family'})
def rule(run, args):
    """A firewall rule made through the product API (`firewall:allow` or `firewall:deny`), bound under `as` for `rules` and `rule_delete`.
    `sources` names Nodes: the rule's source is then the smallest network that holds their addresses (their IPv6 ones with
    `family: 6`), which sits above the proof network's broader allowance and below a rule for one of them."""
    node, port, action = args['on'], str(args['port']), args['action']
    protos = protocols(args)
    name = args.get('as') or 'rule'
    if args.get('sources'):
        sources = nodes_of(run, 'rule sources', args['sources'])
        key = 'src6' if str(args.get('family', 4)) == '6' else 'src'
        network = narrowest_network([run.value(f'{source}.{key}') for source in sources])
        source = str(network.network_address) if network.prefixlen == network.max_prefixlen else str(network)
    else:
        source = args.get('from', 'any')
    # Both protocols: the API takes no `protocol` at all (it records `any`).
    body = {'port': port, **({'protocol': protos[0]} if len(protos) == 1 else {})}
    if source != 'any':
        body['source'] = source
    node_id = run.value(f'{node}.id')
    request = {'method': 'POST', 'path': f'/api/v1/nodes/{node_id}/firewall-rules/{action}', 'body': body, 'headers': {},
               'follow': 'data.id', 'seconds': API_OPERATION_SECONDS}
    try:
        answer = run.fleet.api(request)
    except fleet_module.FleetError as error:
        raise Infra(str(error)) from error
    run.evidence_text(f'rule-{name}.json', json.dumps({'request': request, 'answer': answer}, indent=2))
    operation = answer.get('operation') or {}
    rule_id = ((answer.get('body') or {}).get('data') or {}).get('input', {}).get('rule_id')
    if answer.get('status') != 202 or operation.get('status') != 'succeeded' or type(rule_id) is not int:
        return [f"rule {name}: HTTP {answer.get('status')}, Operation {operation.get('status')}, {operation.get('error_code')}"]
    for proto in protos:
        run.rules.setdefault(name, {})[proto] = {'to': f'{port}/{proto}', 'action': action.upper(),
                                                 'from': 'Anywhere' if source == 'any' else source, 'comment': f'orbit:rule-{rule_id}'}
    run.names[f'{name}.source'] = source
    return []


@registry.step('rule_delete', ('setup', 'negative'), {'on', 'to'}, {'from', 'as'})
def rule_delete(run, args):
    """Remove the Node's rules that match `to` and `from` by hand, to break an effect on purpose: from Orbit's table on an `nft` Node
    (its input hook, by handle), from ufw elsewhere."""
    node = args['on']
    if node_backend(run, node) != 'nft':
        return ufw_delete(run, args)
    wanted = {'to': args['to'], **({'from': args['from']} if 'from' in args else {})}
    found = [row for row in nft_rows(run, node)[1] if matches(row, wanted)]
    if not found:
        raise Infra(f'rule_delete: no rule matches {wanted}')
    for row in found:
        deleted = run.fleet.sh(node, f"nft delete rule inet {NFT_TABLE} input handle {int(row['handle'])}")
        if deleted.returncode:
            raise Infra(f'rule_delete: nft failed: {deleted.stderr.strip()[-200:]}')
    if args.get('as'):
        run.names[f"{args['as']}.comment"] = found[0]['comment']
    run.sleep(NFT_STATUS_SECONDS)
    return []


@registry.step('rule_add', ('setup',), {'on', 'action', 'proto', 'port', 'comment'}, {'from'})
def rule_add(run, args):
    """Add one rule to the end of the input hook of Orbit's table by hand, as an operator might: what the live view must call
    unmanaged, or drift when it carries a recorded rule's name. Only on an `nft` Node."""
    node, action, proto, port = args['on'], args['action'], protocols(args)[0], str(args['port'])
    if node_backend(run, node) != 'nft':
        raise Infra('rule_add: the Node is not on nft')
    comment = str(args['comment'])
    if '"' in comment or '\\' in comment:
        raise Infra('rule_add: the comment holds no quote')
    source = args.get('from', 'any')
    match = '' if source == 'any' else f"{'ip6' if ':' in source else 'ip'} saddr {source} "
    verdict = 'accept' if action == 'allow' else 'drop'
    # One argument, so nft itself sees the quotes around the comment.
    command = f'add rule inet {NFT_TABLE} input {match}{proto} dport {port} counter {verdict} comment "{comment}"'
    added = run.fleet.sh(node, f'nft {shlex.quote(command)}')
    if added.returncode:
        raise Infra(f'rule_add: nft failed: {added.stderr.strip()[-200:]}')
    run.sleep(NFT_STATUS_SECONDS)
    return []


@registry.step('firewall_migrate', ('setup',), {'nodes'}, {'soak_seconds'}, lock='global')
def firewall_migrate(run, args):
    """Move each Node to Orbit's nftables table through the product API (`firewall:migrate`), with a short soak, and require success.
    A batch's fleet reset puts every Node back on ufw, so no other family ever sees a migrated Node."""
    failures = []
    for node in nodes_of(run, 'firewall_migrate', args['nodes']):
        node_id = run.fleet.nodes[node]['node_id']
        request = {'method': 'POST', 'path': f'/api/v1/nodes/{node_id}/firewall/migrate',
                   'body': {'soak_seconds': int(args.get('soak_seconds', 5))}, 'headers': {}, 'follow': 'data.id', 'seconds': 300}
        try:
            answer = run.fleet.api(request)
        except fleet_module.FleetError as error:
            raise Infra(str(error)) from error
        run.evidence_text(f'firewall-migrate-{node}.json', json.dumps({'request': request, 'answer': answer}, indent=2))
        operation = answer.get('operation') or {}
        if answer.get('status') != 202 or operation.get('status') != 'succeeded':
            failures.append(f"firewall_migrate {node}: HTTP {answer.get('status')}, Operation {operation.get('status')}, "
                            f"{operation.get('error_code')} at {operation.get('failed_step')}")
    return failures


NFT_APPLIED_STATE = '/var/lib/orbit/executor/firewall/applied.json'
NFT_APPLIED_BACKUP = '/var/lib/orbit/executor/firewall/applied.json.proof-real'


@registry.step('nft_apply_fault', ('setup', 'act'), {'on'}, {'clear'}, names_node=True)
def nft_apply_fault(run, args):
    """Raise the stored generation in `/var/lib/orbit/executor/firewall/applied.json` on an `nft` Node so the next
    `firewall.policy.apply` fails cleanly with `firewall.generation_stale` without touching the kernel table.
    `clear: true` (and case teardown) puts the backed-up file back."""
    node = nodes_of(run, 'nft_apply_fault', args['on'])[0]
    if args.get('clear'):
        restore_nft_fault(run, node)
        return []
    script = (
        f'set -e; [ -f {NFT_APPLIED_STATE} ]; '
        f'[ -e {NFT_APPLIED_BACKUP} ] || cp -a {NFT_APPLIED_STATE} {NFT_APPLIED_BACKUP}; '
        f'python3 -c \'import json; p = "{NFT_APPLIED_STATE}"; d = json.load(open(p)); '
        f'd["policy"]["generation"] = int(d["policy"]["generation"]) + 100000; '
        f'open(p, "w").write(json.dumps(d))\''
    )
    done = run.fleet.sh(node, script)
    if done.returncode:
        raise Infra(f'nft_apply_fault {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('nft_apply_faults', set()).add(node)
    return []


def restore_nft_fault(run, node):
    done = run.fleet.sh(node, f'[ ! -e {NFT_APPLIED_BACKUP} ] || mv -f {NFT_APPLIED_BACKUP} {NFT_APPLIED_STATE}')
    if done.returncode:
        raise Infra(f'nft_apply_fault cleanup {node}: {done.stderr.strip()[-200:]}')
    run.__dict__.setdefault('nft_apply_faults', set()).discard(node)

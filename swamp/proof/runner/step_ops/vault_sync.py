"""vault:sync's own case steps: what the fixture collection holds after a sync, and a person's changes on the other side of Orbit.

Both run the test-only checker tools/swamp-proof-guest/vault-items.py on the nested Gateway, logged in as the fixture account that
`vault_credentials` bound. The account goes on stdin, never on a command line, and no field value leaves the guest.
Format: docs/reference/verification-cases.
"""
import json
import shlex

import fleet as fleet_module
import registry
import steps


def vault_account(run):
    """The fixture account `vault_credentials` bound, for the test-only checker: passed on stdin, never on a command line."""
    keys = ('url', 'client_id', 'client_secret', 'master_password', 'organization', 'collection')
    if not all(f'vault_{key}' in run.names for key in keys):
        raise steps.Infra('vault_items and vault_plant need vault_credentials in the setup')
    return {key: run.names[f'vault_{key}'] for key in keys}


def vault_checker(run, label, request):
    done = run.fleet.sh('gateway', shlex.join(['python3', '-I', fleet_module.NODE_CHECKOUT + '/tools/swamp-proof-guest/vault-items.py']),
                        timeout=180, stdin_text=json.dumps({'account': vault_account(run), **request}))
    lines = done.stdout.strip().splitlines()
    facts = steps.json_line(lines[-1]) if lines else {}
    run.calls += 1
    run.evidence_text(f'{label}-{run.calls}.json', json.dumps({'request': steps.redacted(request), 'facts': facts}, indent=2))
    if done.returncode or not facts or 'error' in facts:
        raise steps.Infra(f"{label}: {facts.get('error') or (done.stderr or done.stdout).strip()[-300:]}")
    return facts


@registry.step('vault_items', ('setup', 'expect'), set(), {'passwords', 'expect', 'save'})
def vault_items(run, args):
    """What the fixture collection holds after a sync, read as the account's owner: each item's source, ID, revision, collections,
    trash state, installation mark, and whether its password is the one `passwords` expects for its source. `expect` checks paths
    of those facts."""
    facts = vault_checker(run, 'vault-items', {'read': {'passwords': args.get('passwords') or {}}})
    for path, name in (args.get('save') or {}).items():
        # The runner resolves step values, not keys: a source in the path is resolved here.
        run.names[name] = steps.json_value(facts, run.resolve(path))
    return steps.check_json(facts, args.get('expect') or [])


@registry.step('vault_plant', ('setup', 'act'), set(), {'collection', 'item', 'share', 'edit', 'trash'})
def vault_plant(run, args):
    """Case input, done by the person on the other side of Orbit: a second collection, their own item or a marked copy, an item
    shared into another collection, a manual edit, or an item they put in the trash."""
    kinds = [key for key in ('collection', 'item', 'share', 'edit', 'trash') if key in args]
    if len(kinds) != 1:
        raise steps.Infra('vault_plant takes one of collection, item, share, edit or trash')
    vault_checker(run, 'vault-plant', {'plant': {kinds[0]: args[kinds[0]]}})
    return []

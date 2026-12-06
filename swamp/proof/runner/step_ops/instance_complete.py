"""Completion link readback and the historical source-resolved retry fixture."""
import re
import time

import registry
from steps import Infra, check_json, json_value

from step_ops.process_destroy import gateway_rows, process_id


@registry.step('instance_completion_facts', ('setup', 'expect'), {'instance'}, {'expect', 'save', 'wait'}, lock='read')
def instance_completion_facts(run, args):
    """Read linked create, finalize, completion and fleet IDs without Operation input or result payloads."""
    instance = process_id(args['instance'])
    wait = args.get('wait', 0)
    if type(wait) is not int or not 0 <= wait <= 120:
        raise Infra('instance_completion_facts: wait must be an integer from 0 to 120')
    end = time.monotonic() + wait
    while True:
        rows = gateway_rows(run, f"""
            SELECT o.id, substr(o.kind, 10) AS kind, o.status, o.error_code,
                   json_extract(o.state,'$.engine.owner') AS engine_owner
            FROM operations o
            WHERE o.target_type='instance' AND o.target_id={instance}
            AND o.kind IN ('instance.create','instance.finalize','instance.complete','instance.fleet')
            ORDER BY o.id
        """)
        facts = {row['kind']: row for row in rows}
        failures = check_json(facts, args.get('expect') or [])
        if not failures or time.monotonic() >= end:
            break
        run.sleep(0.5)
    if not failures:
        for path, variable in (args.get('save') or {}).items():
            run.names[variable] = json_value(facts, path)
    return [f'instance_completion_facts: {failure}' for failure in failures]


@registry.step('instance_completion_retry_fixture', ('setup',), {'instance'}, {'registration'}, lock='global')
def instance_completion_retry_fixture(run, args):
    """Labelled history: retain an ended create and registered clone at source_resolved."""
    instance = process_id(args['instance'])
    registration = args.get('registration', 'keep')
    if registration not in ('keep', 'missing'):
        raise Infra('instance_completion_retry_fixture: registration must be keep or missing')
    rows = gateway_rows(run, f"""
        UPDATE instances SET status='source_resolved'
        WHERE id={instance} AND name!='default' AND status='active' AND starting_commit IS NOT NULL
        AND EXISTS (SELECT 1 FROM instance_runtimes r WHERE r.instance_id={instance} AND r.clone_source_instance_id IS NOT NULL)
        AND EXISTS (SELECT 1 FROM operations o WHERE o.target_type='instance' AND o.target_id={instance}
                    AND o.kind='instance.create' AND o.status='succeeded')
        AND NOT EXISTS (SELECT 1 FROM operations o WHERE o.target_type='instance' AND o.target_id={instance}
                        AND o.status IN ('queued','running'))
        RETURNING id
    """)
    if rows != [{'id': instance}]:
        raise Infra('instance_completion_retry_fixture: expected an idle active product clone with its ended create')
    return []

    if registration == 'missing':
        gone = gateway_rows(run, f'DELETE FROM conn_environments WHERE instance_id={instance} RETURNING instance_id')
        if gone != [{'instance_id': instance}]:
            raise Infra('instance_completion_retry_fixture: the product clone had no unique Conn registration')


@registry.step('conn_reservation_ready_fixture', ('setup',), {'reservation'}, {'seconds'}, lock='global')
def conn_reservation_ready_fixture(run, args):
    """Wait for the product reservation without consuming or recording its pairing output."""
    reservation = args['reservation']
    if not isinstance(reservation, str) or not re.fullmatch(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', reservation):
        raise Infra('conn_reservation_ready_fixture: expected a reservation UUID')
    seconds = args.get('seconds', 120)
    if type(seconds) is not int or not 1 <= seconds <= 600:
        raise Infra('conn_reservation_ready_fixture: expected seconds from 1 to 600')
    end = time.monotonic() + seconds
    while True:
        rows = gateway_rows(run, f"SELECT state FROM conn_reservations WHERE id='{reservation}'")
        state = rows[0]['state'] if rows else None
        if state == 'ready':
            return []
        if state != 'preparing' or time.monotonic() >= end:
            return [f'Conn reservation expected ready, got {state!r}']
        run.sleep(1)

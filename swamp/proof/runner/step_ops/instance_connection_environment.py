"""Labelled drift in the name of a pending environment key after admission."""
import registry
from steps import Infra

from step_ops.process_destroy import gateway_rows, process_id


@registry.step('instance_env_key_drift', ('setup', 'act'), {'instance', 'operation'}, lock='global')
def instance_env_key_drift(run, args):
    """Model an outside writer changing one fixture key. Its encrypted value never leaves the row."""
    instance, operation = process_id(args['instance']), process_id(args['operation'])
    rows = gateway_rows(run, f"""
        UPDATE instance_environment_values SET env_key='PROOF_DRIFT'
        WHERE instance_id={instance} AND env_key='PROOF_PENDING'
        AND EXISTS (SELECT 1 FROM operations o
                    WHERE id={operation} AND target_id={instance} AND target_type='instance'
                    AND kind='instance.connection_environment' AND status IN ('queued','running'))
        RETURNING env_key
    """)
    if rows != [{'env_key': 'PROOF_DRIFT'}]:
        raise Infra('instance_env_key_drift: expected the admitted fixture Operation and its product-created key')
    return []

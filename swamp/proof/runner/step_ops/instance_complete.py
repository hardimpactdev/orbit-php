"""Completion link readback and the historical source-resolved retry fixture."""
import re
import shlex
import time

import registry
from steps import Infra, check_json, fleet_module, json_value

from step_ops.process_destroy import gateway_rows, process_id

ALLOW_NESTED_PROJECT = r"""
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$project = App\Models\Project::query()->findOrFail((int) $argv[1]);
if (! preg_match('/\Aproof-clones-[0-9a-f]{8}\z/', $project->slug)) {
    exit(1);
}
// Labelled case input: the operator allow-list entry in this PHP process only.
config(['instances.nested_fleet_projects' => [$project->id]]);
$updated = app(App\Actions\Projects\UpdateProjectAction::class)->execute(
    $project,
    new App\Data\Projects\UpdateProjectData(
        typeProvided: false, type: null, slugProvided: false, slug: null, repositoryUrlProvided: false,
        repositoryUrl: null, defaultBranchProvided: false, defaultBranch: null, rootProvided: false, root: null,
        nestedFleetProvided: true, nestedFleet: true,
    ),
);
exit($updated->nested_fleet ? 0 : 1);
"""


@registry.step('nested_completion_fixture', ('setup',), {'save'}, lock='global')
def nested_completion_fixture(run, args):
    """Create a fresh trial Project, converge its host, and create its nested default and clone."""
    from clone_lifecycle import anonymous_origin, require
    from conn_renew import RenewLane

    save = args['save']
    if not isinstance(save, dict) or set(save) != {'instance'} or not isinstance(save['instance'], str):
        raise Infra('nested_completion_fixture: save maps instance to a variable')
    lane = RenewLane(run, fleet_module)
    run.clone_lane = lane
    lane.enable_conn()
    code, project, _ = lane.api('POST', 'projects', {
        'slug': lane.prefix, 'type': 'laravel-package', 'root': '.',
        'repository_url': anonymous_origin('https://github.com/laravel/serializable-closure.git'),
        'default_branch': '2.x',
    })
    require(code == 201, f'nested completion fixture Project admission returned HTTP {code}')
    lane.project = process_id(project['id'])
    # Apply the product action with the trial input, on a fresh Project with no Instances.
    command = ['php', '-d', 'display_errors=0', '-r', ALLOW_NESTED_PROJECT, str(lane.project)]
    call = f'cd {shlex.quote(lane.gateway_app)} && exec runuser -u orbit -- {shlex.join(command)}'
    enabled = run.fleet.sh('gateway', call, timeout=30)
    require(enabled.returncode == 0, 'nested completion fixture Project enablement failed')
    code, _, _ = lane.api('PATCH', f'nodes/{lane.node_id}', {'nested_fleet': True})
    require(code == 200, f'nested completion fixture host setting returned HTTP {code}')
    converge = lane.admitted('POST', f'nodes/{lane.node_id}/converge', {'full': True}, 'nested-completion-host')
    lane.terminal(process_id(converge['id']), seconds=600)
    lane.default = lane.instance('default', seed=True)
    instance = lane.instance('proof-complete-fleet')
    run.names[save['instance']] = instance
    return []


@registry.step('instance_completion_facts', ('setup', 'expect'), {'instance'}, {'expect', 'save', 'wait'}, lock='read')
def instance_completion_facts(run, args):
    """Read linked create, finalize, completion and fleet IDs without Operation input or result payloads."""
    instance = process_id(args['instance'])
    wait = args.get('wait', 0)
    if type(wait) is not int or not 0 <= wait <= 120:
        raise Infra('instance_completion_facts: wait must be an integer from 0 to 120')
    end = time.monotonic() + wait

    def read_facts():
        rows = gateway_rows(run, f"""
            SELECT o.id, substr(o.kind, 10) AS kind, o.status, o.error_code,
                   json_extract(o.state,'$.engine.owner') AS engine_owner
            FROM operations o
            WHERE o.target_type='instance' AND o.target_id={instance}
            AND o.kind IN ('instance.create','instance.finalize','instance.complete','instance.fleet')
            ORDER BY o.id
        """)
        return {row['kind']: row for row in rows}

    facts = read_facts()
    failures = check_json(facts, args.get('expect') or [])
    while failures and time.monotonic() < end:
        run.sleep(0.5)
        facts = read_facts()
        failures = check_json(facts, args.get('expect') or [])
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

    if registration == 'missing':
        gone = gateway_rows(run, f'DELETE FROM conn_environments WHERE instance_id={instance} RETURNING instance_id')
        if gone != [{'instance_id': instance}]:
            raise Infra('instance_completion_retry_fixture: the product clone had no unique Conn registration')
    return []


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
    state = None
    status = None
    while time.monotonic() < end:
        # The API's ready state comes from the create Operation. The row stays open.
        rows = gateway_rows(run, f"""
            SELECT r.state, o.status AS create_status
            FROM conn_reservations r
            LEFT JOIN operations o ON o.id=r.create_operation_id
            WHERE r.id='{reservation}' AND datetime(r.expires_at) > CURRENT_TIMESTAMP
        """)
        state = rows[0]['state'] if rows else None
        status = rows[0]['create_status'] if rows else None
        if state != 'open':
            break
        if status == 'succeeded':
            return []
        if status in ('failed', 'cancelled', 'interrupted'):
            break
        run.sleep(1)
    return [f'Conn reservation expected ready, got state={state!r} create={status!r}']

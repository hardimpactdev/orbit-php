# Private project configuration

`extensions/behaviors/operations/project-maintenance/projects.json` holds the
repository identity, maintenance paths, package managers, check, branch and
release-age policy of every maintained Project, one entry each. The
`project-maintenance-input` extension is its only reader: it imports the file and
validates an entry against `_lib/dependency_project_schema.ts` when a run names a
Project. A Project without an entry is refused with
`project.maintenance_not_configured`. To maintain a new Project, add its entry.
Shared ecosystem policy belongs in the Composer and JavaScript extensions.
[Recorded project configuration](maintained-project-extensions.md) and its
fixtures preserve the selected paths and existing release-age policy; they do
not authorize a live run.

Execution follows the binding [Swamp shape guide](swamp-shape.md). Supply full
non-secret intent as workflow inputs and secret references as vault names and
keys. Do not copy the retired Gateway-client task driver or an existing
grandfathered workflow as a template. The native pilot settles the remaining
dispatch and terminal-output details.

Keep operational control flow in native workflow steps. Preserve private
distribution and the project's approval settings. A configuration change grants
no new credential, worker or production authority.

The retained shared native launcher uses Node 209's monorepo Swamp repository,
`/home/orbit/apps/orbit-monorepo-staging/checkout/swamp`. The shared
`SWAMP_REPOSITORY` constant supplies the working directory, launcher script,
local CLI repository argument and group discovery path. Retained worker-model callers use that repository. Project maintenance uses native workflow steps instead. The frozen `orbit-swamp`
checkout is not a fallback.

The Project routine entrypoint `project-routine` takes the full Gateway-selected Project snapshot as run inputs and runs on
Node209. Project inspection (`project.detect`) no longer runs on Swamp: the Gateway's Rust plan reads GitHub and the registries
itself ([Projects: Maintenance](../../docs/reference/projects.md#maintenance)). The configuration file holds data only; it does not publish a pair of workflows or a baked-in Project schedule. Producers
supply the Project and group state when they admit a run.

The native-host dispatcher's `project_scan` and `project_routine` actions are
removed. The `package_admit`, `project_work` and dependency scan dispatcher branches are also removed.

## Gateway inputs and native project results

Project maintenance admits the Project repository, default branch, check, current groups and public operation evidence as run inputs. `projects.json` keeps the maintenance paths and release policy. A step never fetches Project or Task state from the Gateway. Git acquisition is one placed native Git command, followed by the dependency scan and canonical native result publication. Repository credentials use the admitted Operation and the existing scoped GitHub App authority; the scanner has no project-token callback.

Routine and batch selection produce typed requests in the terminal result. The Gateway applies those requests through its normal group and Operation admissions. Swamp does not create groups, post task Operations or start nested CLI processes. Native failures keep their original status; they do not fabricate a successful downstream admission.

The frozen Orbit rule accepts vault values in command environments, so acquisition uses a fixed native `command/shell` Git invocation with its authorization header in the Git environment. The Gateway derives that header from the same scoped token before writing its execution copy. Native PR reads receive the token through a separate execution copy. This adds no Git transport or credential helper.

## Scheduled producer boundary

Scheduled maintenance carries no Project or task group data in its trigger. The native schedule only ticks: its step lists the configured Projects with the request keys of the fire, and the Projects family selects the work from its own tables when it projects the fire, then uses normal guarded admission. Steps never POST downstream admissions to the Gateway. The existing shared schedule subscriber activates the publication of the fixed trigger, which is sent once, and delivers native terminal results. Only this declared producer requests exact workflow-write authority for its native trigger.

Project maintenance admits its groups and their task copies. No maintenance run follows: the task VM run and its workspace child are removed with the Pi task loop. See [old paths](../../docs/reference/old-paths.md#the-pi-task-loop) and [the maintained contract](../../docs/reference/instance-dependency-contracts.md).

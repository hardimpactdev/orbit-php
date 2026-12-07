<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `detect_*` steps of
// the project:maintenance:inspect proof). One JSON document on stdin, one JSON line on stdout. No key or token is printed.
//
// Case inputs (labelled in the cases file, never product setup):
//   {"app": {"plant": "<public key path>"}}   Orbit's GitHub App as the stub forge knows it: App 4242 with a key pair made here; the
//                                             private key goes into the Gateway's own GitHubAppStore, the public half to the path for
//                                             the stub. The App settings held before are kept aside (0600) for `restore`.
//   {"app": {"clear": true}}                  no App credentials at all (a Gateway whose App was removed)
//   {"app": {"restore": true}}                puts the App settings held before the first plant back
//   {"project": {"id", "repository", "branch", "check"}}
//                                             the fixture Project as a row with that ID (the checked-in policy names it), maintenance
//                                             off: the case turns it on through the product API
//   {"age": {"project", "registry_days", "facts": [{"ecosystem", "name", "days"}]}}
//                                             an inspection whose registry check and some package facts are that many days old
//                                             (historical data, as a day passing leaves it)
//   {"group": {"project", "plant": {"shape", "refused"?, "count"?}, "request": {...}}}
//                                             top-level task groups of the fixture Project for Orbit's package request of its current
//                                             inspection (`request`, built by swamp/proof/project/detect/batch-request.ts), made with
//                                             CreateTaskGroupAction as admission makes them: `fixed` (backlog, external, the request's
//                                             title, brief and one work row with its deliverables, no maintenance; `refused` adds the
//                                             earlier backlog refusal ProjectMaintenanceProjection::admit() records), `edited` (fixed with
//                                             a person's edit to the brief that keeps its `Swamp schedule:` line), `completed` (a released
//                                             ended group of the batch), `unfinished` (another todo group of the Project); `count` plants
//                                             that many. Answers the planted ids.
//   {"group": {"project", "clear": true}}    removes every top-level group of the fixture Project (only the helper and Orbit's
//                                             admission make them: no real Project matches it). A group with a copy or an unended
//                                             provision Operation is left alone and answered in `busy`; the runner cancels it through
//                                             the API first.
// Reads:
//   {"read": {"project": <id>}}              the Project's inspection row, the registry facts cache and its top-level groups
//   {"settle": {"project", "seconds"}}       waits, up to that long, until no todo maintenance group of the Project is still pending
//                                             admission with no capacity wait and no assistance (the minute sweep took it)
use App\Actions\Tasks\CreateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupGuard;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

// The runner's detect_stub makes this directory, owned by the managed user this helper runs as.
const HELD = '/var/lib/orbit-proof/detect/app-held.json';

// ProjectMaintenanceProjection::BacklogRefusal, the reason prefix of the one assistance request a maintenance run replaces or clears.
const BACKLOG_REFUSAL = 'Maintenance task refused in backlog: ';

// A person's edit of a planted brief: one more guardrail; the `Swamp schedule:` line stays.
const EDIT = "- Keep the PHP floor at 8.3 (a person's edit).";

/** @return list<array<string, mixed>> */
function appRows(): array
{
    return DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'like', 'github.app%')
        ->get()->map(static fn (object $row): array => (array) $row)->all();
}

function appCredentials(array $request): array
{
    if (isset($request['plant'])) {
        if (! is_file(HELD)) {
            file_put_contents(HELD, json_encode(appRows(), JSON_THROW_ON_ERROR));
            chmod(HELD, 0600);
        }
        $key = openssl_pkey_new(['private_key_bits' => 2048, 'private_key_type' => OPENSSL_KEYTYPE_RSA]);
        openssl_pkey_export($key, $pem);
        $public = openssl_pkey_get_details($key)['key'];
        file_put_contents($request['plant'], $public);
        chmod($request['plant'], 0644);
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'orbit-proof', 'Orbit proof', 'orbit--proof', 'organization',
            'https://github.com/apps/orbit-proof', $pem));

        return ['app_id' => 4242];
    }
    if (($request['clear'] ?? false) === true) {
        app(GitHubAppStore::class)->delete();

        return ['cleared' => true];
    }
    if (($request['restore'] ?? false) === true) {
        if (! is_file(HELD)) {
            return ['restored' => false];
        }
        $rows = json_decode((string) file_get_contents(HELD), true, flags: JSON_THROW_ON_ERROR);
        DB::transaction(static function () use ($rows): void {
            DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'like', 'github.app%')->delete();
            foreach ($rows as $row) {
                DB::table('settings')->insert($row);
            }
        });
        unlink(HELD);

        return ['restored' => true, 'rows' => count($rows)];
    }
    throw new InvalidArgumentException('unknown app request');
}

function project(array $request): array
{
    $project = Project::query()->find($request['id']);
    if ($project === null) {
        $project = new Project(['name' => 'detect-fixture', 'slug' => 'detect-fixture-'.$request['id'], 'repository_url' => $request['repository'],
            'default_branch' => $request['branch'], 'root' => '.', 'source_access' => 'github_app', 'task_check' => $request['check'], 'maintenance' => false]);
        $project->forceFill(['id' => $request['id']])->save();
    }

    return ['id' => $project->id, 'maintenance' => (bool) $project->maintenance];
}

function age(array $request): array
{
    $at = static fn (int $days): string => now()->utc()->subDays($days)->format('Y-m-d H:i:s');
    DB::table('project_inspections')->where('project_id', $request['project'])->update(['registry_checked_at' => $at($request['registry_days'])]);
    foreach ($request['facts'] ?? [] as $fact) {
        $row = DB::table('project_registry_facts')->where('ecosystem', $fact['ecosystem'])->where('name', $fact['name'])->first();
        if ($row === null) {
            throw new RuntimeException("no cached facts for {$fact['ecosystem']}:{$fact['name']}");
        }
        $facts = json_decode($row->facts, true, flags: JSON_THROW_ON_ERROR);
        $facts['fetchedAt'] = now()->utc()->subDays($fact['days'])->format('Y-m-d\TH:i:s.v\Z');
        DB::table('project_registry_facts')->where('id', $row->id)->update(['facts' => json_encode($facts, JSON_UNESCAPED_SLASHES), 'fetched_at' => $at($fact['days'])]);
    }

    return ['aged' => true];
}

/** @param array<string, mixed> $request Orbit's package request (action, project_id, key, input, maintenance) */
function plantGroup(int $projectId, array $plant, array $request): array
{
    $input = $request['input'] ?? null;
    if (! is_array($input) || ($request['project_id'] ?? null) !== $projectId || ! is_string($request['key'] ?? null)
        || ! in_array('Swamp schedule: '.$request['key'], preg_split('/\r?\n/', (string) ($input['brief'] ?? '')), true)) {
        throw new InvalidArgumentException('the request is not a package request of this Project');
    }
    $shape = $plant['shape'] ?? null;
    $count = (int) ($plant['count'] ?? 1);
    if (! in_array($shape, ['fixed', 'edited', 'completed', 'unfinished'], true) || $count < 1 || $count > 3
        || (($plant['refused'] ?? false) === true && $shape !== 'fixed')) {
        throw new InvalidArgumentException('unknown group plant');
    }
    $ids = [];
    for ($index = 0; $index < $count; $index++) {
        $ids[] = plantOne($projectId, $shape, ($plant['refused'] ?? false) === true, $input)->id;
    }

    return ['ids' => $ids, 'key' => $request['key']];
}

function plantOne(int $projectId, string $shape, bool $refused, array $input): Task
{
    $brief = (string) $input['brief'];
    $title = (string) $input['title'];
    $deliverables = array_values($input['deliverables']);
    $mode = TaskMode::Automatic;
    if ($shape === 'edited') {
        $brief = str_replace("**Guardrails:**\n", "**Guardrails:**\n".EDIT."\n", $brief);
    }
    if ($shape === 'unfinished') {
        // Unrelated work of the Project: manual, so no task job starts it while it waits in todo.
        $title = 'Proof: unrelated work of the fixture Project';
        $brief = "**Problem:**\n- Unrelated work.\n\n**Expected outcome:**\n- It stays unfinished.\n\n**Guardrails:**\n- Out of scope: maintenance.";
        $deliverables = [['id' => 'check', 'type' => 'command', 'description' => 'Pass the check.', 'command' => 'composer check', 'directory' => '.']];
        $mode = TaskMode::Manual;
    }
    $group = app(CreateTaskGroupAction::class)->execute(new CreateTaskGroupData(
        projectId: $projectId, title: $title, brief: $brief, status: TaskGroupStatus::Backlog, tasks: [], deliverables: $deliverables, mode: $mode,
    ));
    if ($refused) {
        // As admit() records a refusal of an earlier run: BacklogRefusal, the refusal's code, '. ', its message.
        $refusal = TaskGroupGuard::ownDeliverablesMissing();
        TaskAssistance::apply($group, AssistanceKind::Failure, reason: BACKLOG_REFUSAL.$refusal->errorCode.'. '.$refusal->getMessage());
    }
    $now = now()->utc()->format('Y-m-d H:i:s');
    if ($shape === 'completed') {
        // Released: completed, no copy, no assistance, no PR, and its work row completed.
        DB::table('tasks')->where('parent_id', $group->id)->update(['status' => 'completed', 'ended_at' => $now, 'updated_at' => $now]);
        DB::table('tasks')->where('id', $group->id)->update(['status' => 'completed', 'ended_at' => $now, 'updated_at' => $now]);
    }
    if ($shape === 'unfinished') {
        DB::table('tasks')->where('id', $group->id)->update(['status' => 'todo', 'auto_queued_at' => null, 'updated_at' => $now]);
    }

    return $group;
}

/** The Operations that provisioned the group: the one its maintenance names, and any tasks.provision Operation of it. */
function provisionOperations(object $group, ?array $maintenance): array
{
    $ids = is_int($maintenance['operation_id'] ?? null) ? [$maintenance['operation_id']] : [];

    return Operation::query()->where(static fn ($query) => $query->whereIn('id', $ids)
        ->orWhere(static fn ($query) => $query->where('kind', 'tasks.provision')->where('target_type', (new Task)->getMorphClass())->where('target_id', $group->id)))
        ->orderBy('id')->get()->map(static fn (Operation $operation): array => [
            'id' => $operation->id, 'kind' => $operation->kind, 'status' => $operation->status instanceof BackedEnum ? $operation->status->value : $operation->status])->all();
}

function scheduleKey(string $brief): ?string
{
    foreach (preg_split('/\r?\n/', $brief) ?: [] as $line) {
        if (str_starts_with($line, 'Swamp schedule: ')) {
            return substr($line, strlen('Swamp schedule: '));
        }
    }

    return null;
}

function groups(int $projectId): array
{
    return DB::table('tasks')->whereNull('parent_id')->where('project_id', $projectId)->orderBy('id')->get()->map(static function (object $group): array {
        $maintenance = $group->maintenance === null ? null : json_decode($group->maintenance, true);
        $children = DB::table('tasks')->where('parent_id', $group->id)->orderBy('position')->get();
        $work = $children->firstWhere('type', 'work');
        $provision = provisionOperations($group, $maintenance);
        $started = is_int($maintenance['operation_id'] ?? null) && ($maintenance['admission_pending'] ?? null) === false;

        return [
            'id' => $group->id, 'status' => $group->status, 'orchestration' => $group->orchestration, 'mode' => $group->mode, 'title' => $group->title,
            'schedule_key' => scheduleKey((string) $group->brief), 'brief_sha256' => hash('sha256', (string) $group->brief),
            'maintenance' => $maintenance === null ? null : [
                'mode' => $maintenance['mode'] ?? null, 'stage' => $maintenance['stage'] ?? null,
                'admission_pending' => $maintenance['admission_pending'] ?? null, 'operation_id' => $maintenance['operation_id'] ?? null,
                'source_commit' => $maintenance['source_commit'] ?? null, 'targets' => count($maintenance['targets'] ?? []),
                'project_id' => $maintenance['project']['projectId'] ?? null,
            ],
            'assistance_requested' => (bool) $group->assistance_requested, 'assistance_kind' => $group->assistance_kind,
            'assistance_reason' => $group->assistance_reason, 'capacity_wait_reason' => $group->capacity_wait_reason,
            'copy' => $group->taskable_id !== null,
            'subtask_count' => $children->where('type', '!=', 'work')->count(),
            'work' => $work === null ? null : ['status' => $work->status,
                'deliverable_ids' => array_column(json_decode((string) $work->deliverables, true) ?: [], 'id')],
            'provision' => $provision,
            // The minute sweep took the admitted group: exactly one of provision started (its Operation named, no longer pending),
            // a capacity wait recorded with its reason (still pending), or the provision refusal's assistance.
            'provision_outcomes' => $outcomes = array_keys(array_filter([
                'started' => $started,
                'capacity' => ($group->capacity_wait_reason ?? '') !== '' && ($maintenance['admission_pending'] ?? null) === true,
                'refused' => str_starts_with((string) $group->assistance_reason, 'Maintenance provision admission refused: '),
            ])),
            'provision_taken' => count($outcomes) === 1,
            'updated_at' => $group->updated_at,
        ];
    })->all();
}

function clearGroups(int $projectId): array
{
    $busy = [];
    $removed = [];
    foreach (groups($projectId) as $group) {
        $running = array_filter($group['provision'], static fn (array $operation): bool => ! in_array($operation['status'], OperationStatus::terminalValues(), true));
        if ($group['copy'] || $running !== [] || $group['status'] === 'running') {
            $busy[] = $group['id'];

            continue;
        }
        DB::transaction(static function () use ($group): void {
            DB::table('tasks')->where('parent_id', $group['id'])->delete();
            DB::table('tasks')->where('id', $group['id'])->delete();
        });
        $removed[] = $group['id'];
    }

    return ['removed' => $removed, 'busy' => $busy];
}

function group(array $request): array
{
    $projectId = (int) $request['project'];
    if (($request['clear'] ?? false) === true) {
        return clearGroups($projectId);
    }

    return plantGroup($projectId, $request['plant'] ?? [], $request['request'] ?? []);
}

/** Waits until no admitted group is still pending with nothing recorded about why: the sweep's wait, outside the runner's step code. */
function settle(array $request): array
{
    $deadline = microtime(true) + max(0, min(600, (int) ($request['seconds'] ?? 0)));
    do {
        $pending = array_values(array_filter(groups((int) $request['project']), static fn (array $group): bool => $group['status'] === 'todo'
            && ($group['maintenance']['admission_pending'] ?? false) === true && ! $group['provision_taken'] && ! $group['assistance_requested']));
        if ($pending === []) {
            return ['settled' => true];
        }
        usleep(1_000_000);
    } while (microtime(true) < $deadline);

    return ['settled' => false, 'pending' => array_column($pending, 'id')];
}

function read(array $request): array
{
    $row = DB::table('project_inspections')->where('project_id', $request['project'])->first();
    $inspection = $row === null ? null : [
        'source_commit' => $row->source_commit,
        'manifests' => json_decode($row->manifests, true),
        'sources' => json_decode($row->sources, true),
        'targets' => json_decode($row->targets, true),
        'blocked' => json_decode($row->blocked, true),
        'inspected_at' => $row->inspected_at,
        'registry_checked_at' => $row->registry_checked_at,
    ];
    if ($inspection !== null) {
        $inspection['source_count'] = count($inspection['sources'] ?? []);
        $inspection['package_names'] = array_values(array_unique(array_merge(...array_map(
            static fn (array $source): array => array_column($source['packages'] ?? [], 'name'), $inspection['sources'] ?? [[]]))));
        sort($inspection['package_names']);
    }
    $facts = DB::table('project_registry_facts')->orderBy('ecosystem')->orderBy('name')->get()->map(static function (object $row): array {
        $facts = json_decode($row->facts, true);

        return ['key' => $row->ecosystem.':'.$row->name, 'fetched_at' => $row->fetched_at, 'versions' => array_column($facts['releases'] ?? [], 'version'),
            'advisories' => array_column($facts['advisories'] ?? [], 'id')];
    })->all();

    $groups = groups((int) $request['project']);

    return ['inspection' => $inspection, 'facts' => $facts, 'fact_keys' => array_column($facts, 'key'), 'groups' => $groups, 'group_count' => count($groups)];
}

// A failed request exits 1 with its error on stderr, so the runner never reads an error page as the answer.
try {
    $result = match (true) {
        isset($input['app']) => appCredentials($input['app']),
        isset($input['project']) => project($input['project']),
        isset($input['age']) => age($input['age']),
        isset($input['group']) => group($input['group']),
        isset($input['read']) => read($input['read']),
        isset($input['settle']) => settle($input['settle']),
        // Case input: a Gateway whose tasks extension is on. The proof fleet has no AI router, which the extension's enable hook
        // requires, so the switch is planted as stored state, not enabled through the API.
        isset($input['tasks_extension']) => (static function (): array {
            if (! app(TaskExtensionState::class)->enabled()) {
                app(TaskExtensionState::class)->enable();
            }

            return ['tasks_extension' => true];
        })(),
        default => throw new InvalidArgumentException('unknown request'),
    };
} catch (Throwable $error) {
    fwrite(STDERR, $error::class.': '.$error->getMessage()."\n");
    exit(1);
}
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), "\n";

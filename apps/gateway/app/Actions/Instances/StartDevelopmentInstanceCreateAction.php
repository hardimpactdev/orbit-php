<?php

declare(strict_types=1);

namespace App\Actions\Instances;

use App\Actions\DatabaseConnections\CreateServerDatabaseAction;
use App\Actions\Operations\StartOperationAction;
use App\Actions\Projects\CaptureProjectSourceFactsAction;
use App\Actions\Routes\CreateRouteAction;
use App\Data\Instances\CreateInstanceData;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Instances\DatabaseClone\InstanceDatabaseClonePlan;
use App\Domain\Instances\DatabaseClone\InstanceDatabaseClonePlanner;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\Deployment\DevelopmentDeploySteps;
use App\Domain\Instances\DevelopmentInstanceBranchAdmission;
use App\Domain\Instances\DevelopmentInstanceCreateAdmission;
use App\Domain\Instances\Environment\DevelopmentCreateEnvironment;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceModelRoute;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceSourceLayout;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\NativeInstanceProvisioningIntent;
use App\Domain\Instances\OwnedDatabaseSlug;
use App\Domain\Instances\PhpSymbolIndex;
use App\Domain\Instances\RustDevelopmentInstanceCreate;
use App\Domain\Nodes\Storage\NodeSettingsNormalizer;
use App\Domain\Nodes\Storage\StoragePath;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStore;
use App\Domain\Processes\ProcessInstanceOperation;
use App\Domain\Projects\LifecyclePhase;
use App\Domain\Projects\LifecycleStep;
use App\Domain\Projects\ProjectLifecycleStepStore;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Proof\ProofCopyHosts;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\ProjectRoot;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/** Validates development placement and records intent. Does no Node mutation. */
final readonly class StartDevelopmentInstanceCreateAction
{
    public function __construct(
        private StartOperationAction $operations,
        private OperationIdempotency $idempotency,
        private NodeSettingsNormalizer $nodeSettings,
        private InstanceDatabaseClonePlanner $databases,
        private DevelopmentInstanceCreateAdmission $admission,
    ) {}

    /**
     * `$taskOwner` is the task group whose copy this new clone is (TaskStart): the group becomes the clone's owner when its row is
     * written, as the database allows an owner only then. Every other create passes none.
     */
    /**
     * `$proofPlace`: the copy takes a CI place on its Node (the CI-places layer of ADR 0260, which ADR 0277 leaves to a later removal), so its create holds that place
     * first.
     *
     * A Conn launch wraps only the admission in its fence, after source and branch preflight.
     *
     * `$agent`: the digest of the Project's agent instructions as they render now, which a caller in its own transaction read before
     * it (TaskStart::read); null reads it here, before the admission transaction. A clone is admitted only from a seed that holds it.
     *
     * @param  (Closure(Closure(): Operation): Operation)|null  $within
     * @param  array{digest: string|null}|null  $agent
     */
    public function execute(CreateInstanceData $data, ?string $caller, ?string $requestId, ?Task $taskOwner = null,
        bool $proofPlace = false, ?int $connLaunchId = null, ?Closure $within = null, ?array $agent = null): Operation
    {
        if (($replay = $this->idempotency->replay('instance.create')) !== null) {
            return $replay;
        }

        // Projects added before source facts existed capture them once, outside the admission transaction.
        $project = Project::query()->findOrFail($data->projectId);
        InstancePlacement::assert($project, Node::query()->find($data->nodeId), $taskOwner !== null);
        if ($project->source_facts_captured_at === null && $project->source_access !== ProjectSourceAccess::GhCli) {
            app(CaptureProjectSourceFactsAction::class)->execute($project);
        }

        $observed = $project;
        // The agent instructions a clone's seed must hold, read outside the transaction (docs/reference/development-containers.md#agent-instructions).
        // A default's own first create places the agent folder and its links before its first seed instead (seedAgentFolder).
        $ownDefault = DefaultInstanceName::resolve($project, $data->name) === DefaultInstanceName::Name;
        $agentDigest = $ownDefault ? null : ($agent ?? ['digest' => RefreshDefaultAgentInstructions::wanted($project)])['digest'];
        $agentFolder = $ownDefault ? app(InstanceContainer::class)->seedAgentFolder($project) : null;
        $selection = $data->branchSelection === null ? null
            : app(DevelopmentInstanceBranchAdmission::class)->prepare($project, $data->name, $data->branchSelection, $caller);

        $record = fn (): Operation => DB::transaction(function () use ($data, $caller, $requestId, $selection, $observed, $taskOwner, $proofPlace, $connLaunchId, $agentDigest, $agentFolder): Operation {
            $project = Project::query()->findOrFail($data->projectId);
            $this->admission->assertSourceAccess($project);
            $node = Node::query()->findOrFail($data->nodeId);
            $this->admission->assertProject($project, $node, $taskOwner !== null);
            $root = $data->root === null ? null : ProjectRoot::validate($data->root, $project->type);
            $name = DefaultInstanceName::resolve($project, $data->name);
            $instance = Instance::query()->where('project_id', $project->id)->where('name', $name)->lockForUpdate()->first();
            $selection = $selection === null ? null
                : app(DevelopmentInstanceBranchAdmission::class)->reserve($project, $observed, $selection, $instance, $caller);
            $created = ! $instance instanceof Instance;
            // A container Instance is the Project's default, or a clone of that default ($source).
            [$container, $source] = $this->container($project, $node, $name, $instance, $data, $agentDigest);
            InstancePlacement::place($project, $node, $container);
            if ($taskOwner instanceof Task && ($instance instanceof Instance || ! $source instanceof Instance)) {
                throw new ResourceOperationException('tasks.copy_name_taken', "A task copy is a new clone of the default; Instance [{$name}] cannot be one.", 409);
            }

            if ($instance instanceof Instance) {
                $this->assertRetry($instance, $node, $root, $data->branch);
                if ($data->databaseServer !== null && $instance->status === InstanceState::Active && ! $instance->first_setup_pending
                    && ! DatabaseConnection::query()->where('owner_instance_id', $instance->id)
                        ->whereHas('server', static fn ($query) => $query->where('slug', $data->databaseServer))->exists()) {
                    throw new ResourceOperationException('instance.database_server_existing',
                        "Instance [{$instance->name}] finished its first setup. Create its database with `orbit database:create --server={$data->databaseServer} --instance={$instance->id}`, then run `orbit instance:setup {$instance->id}`.", 409);
                }
            }
            $clone = ($container && ! $source instanceof Instance) || $instance instanceof Instance && ! $instance->first_setup_pending
                ? null : $this->databases->plan($project, $name, $container);
            if ($source instanceof Instance) {
                $clone = $this->containerDatabase($clone, $data->databaseServer);
            }
            $sourceRoot = $this->nodeSettings->fromStored($node->settings)?->appsPath();
            if (! $container && (! is_string($sourceRoot) || StoragePath::tryParse($sourceRoot) === null)) {
                throw new ResourceOperationException('operation.kind_unavailable', 'Native creation requires an explicit apps.path.', 503);
            }
            if ($data->domain !== null && ! $project->type->isWebServing()) {
                throw new ResourceOperationException('instance.route_unserved', 'A Project that serves no web pages takes no domain.', 422);
            }
            if ($instance instanceof Instance && $instance->status === InstanceState::Active
                && ($instance->failed_step === 'setup' || $instance->first_setup_pending)
            ) {
                throw new ResourceOperationException('instance.setup_step_failed', 'Setup is incomplete. Run instance:setup before using this Instance.', 409);
            }
            if (! $instance instanceof Instance) {
                $instance = Instance::query()->create([
                    'project_id' => $project->id, 'node_id' => $node->id, 'name' => $name,
                    'source_layout' => InstanceSourceLayout::Checkout, 'checkout_path' => '/var/lib/orbit/instance-reservations/'.Str::uuid(),
                    'source_prepare_id' => (string) Str::uuid(), 'root' => $root, 'branch_override' => $data->branch,
                    'status' => InstanceState::Reserved, 'first_setup_pending' => true,
                    ...($taskOwner instanceof Task ? ['task_workspace_owner_id' => $taskOwner->id] : []),
                ]);
                // The runtime row first: it makes the Process records target the container, and it records the Incus project.
                app(InstanceContainer::class)->reserve($instance, $node, $source);
                // The checkout path names the workspace inside the container, which the Instance's id and recorded project name.
                $instance->update(['checkout_path' => InstanceContainer::workspaceOnNode($instance)]);
            } elseif ($container) {
                app(InstanceContainer::class)->reserve($instance, $node, $source);
            }

            if (! $container) {
                $instance = app(SelectInstanceSeedAction::class)->execute($instance);
            }
            $lists = app(StartInstanceStepListAction::class);
            $digest = static fn (LifecyclePhase $phase): string => $lists->configurationDigest($project, $phase);

            $input = [
                'instance_id' => $instance->id, 'project_id' => $project->id, 'created' => $created,
                ...($connLaunchId === null ? [] : ['conn_launch_operation_id' => $connLaunchId]),
                ...($data->completionDeferred ? ['completion_deferred' => true] : []),
                'name' => $name, 'name_converted_from' => DefaultInstanceName::convertedFrom($project, $data->name),
                'root' => $root, 'domain' => $data->domain, 'branch_override' => $data->branch,
                'checkout' => $instance->checkout_path, 'prepare_id' => $instance->source_prepare_id,
                'repository' => $project->repositoryUrl(), 'repository_identity' => $project->repository_identity,
                'default_branch' => $project->default_branch,
                'task_vm' => false,
                'node_id' => $node->id, 'initial_status' => $instance->status->value, 'first_setup_pending' => $instance->first_setup_pending,
                'user' => $node->user, 'source_root' => $container ? InstanceContainer::workspaceOnNode($instance) : $sourceRoot,
                'participant_node_ids' => [$node->id],
                'seed_repository' => $instance->seed_repository, 'seed_commit' => $instance->seed_commit, 'seed_path' => $instance->seed_path,
                'source_layout' => $instance->source_layout,
                'route_id' => null, 'route_domain' => null,
                'setup_digest' => $digest(LifecyclePhase::Setup), 'teardown_digest' => $digest(LifecyclePhase::Teardown),
                'php_version' => $project->php_version, 'laravel' => $project->is_laravel === true,
            ];
            if ($selection !== null) {
                $input['branch_selection'] = $selection->toArray();
            }
            $input['ssh_execution'] = app(SwampSshExecutionInput::class)->forNode($node);
            // A web-serving Project gets its Route, the derived <name>.<project-slug>.<tld> or --domain. It is reserved
            // before the environment and the Processes are captured, because its domain changes both.
            // An already active Instance runs no phase, so it reserves no Route either.
            $alreadyActive = $instance->status === InstanceState::Active && ! $instance->first_setup_pending;
            $route = null;
            if (! $alreadyActive) {
                // Admitted Project facts; the Route site and the Process units render from them before the run.
                $instance->update(['selected_php_version' => $project->php_version, 'source_is_laravel' => $project->is_laravel === true]);
                if ($instance->requiresRoute()) {
                    $route = app(CreateRouteAction::class)->ensureForInstance($instance, $data->domain);
                    $this->admission->assertRouteDomain($route->domain);
                    $input = [...$input, 'route_id' => $route->id, 'route_domain' => $route->domain];
                }
            }
            $provisioning = app(NativeInstanceProvisioningIntent::class)->create($instance, $input);
            // An already active Instance runs no phase, so admission records no environment or Process for it.
            $input['environment_keys'] = $input['mail_keys_set'] = $input['members'] = [];
            $database = $copy = $server = $valkey = null;
            if ($provisioning['already_active'] !== true) {
                // The Instance's own database is attached under DB before .env renders, so .env already names it: a
                // database on --database-server or on the default Instance's MySQL server, else a copy of its SQLite file.
                $serverSlug = $data->databaseServer ?? $clone?->server?->slug;
                $server = $serverSlug === null ? null : $this->serverDatabase($instance, $serverSlug, $clone);
                $copy = $server === null && $clone !== null ? $this->sqliteCopy($instance, $node, $clone) : null;
                $database = $copy['intent'] ?? null;
                // A clone of a default with a Valkey target gets its own Valkey user under the same prefix, before .env renders.
                $valkey = $source instanceof Instance ? $this->valkey($instance, $source) : null;
                if ($source instanceof Instance) {
                    $this->sharedTargets($instance, $source);
                }
                app(InstantiateProjectRuntimeDefinitionsAction::class)->captureForDevelopment($instance);
                $input['environment_keys'] = app(DevelopmentCreateEnvironment::class)->admit($instance, $project, $copy['connection'] ?? $server['connection'] ?? null, $source, $valkey['target'] ?? null);
                $input['mail_keys_set'] = app(DevelopmentCreateEnvironment::class)->mailKeys($instance);
                if ($container && $instance->runtime()->whereNotNull('t3_port')->exists()) {
                    // An Instance with T3 keeps the .env its container already holds, a clone its default's from the seed copy,
                    // except these keys (names only).
                    $input['environment_clone'] = app(DevelopmentCreateEnvironment::class)->cloneKeys($instance, $source, $copy['connection'] ?? $server['connection'] ?? null, $valkey['target'] ?? null);
                }
                // A rerun after a failed create checks the Processes its first run already started.
                $input['members'] = $container ? [] : app(ProcessInstanceOperation::class)->capture($instance, 'process.install_instance_definitions', includeActive: true)['members'];
            }
            if ($route !== null) {
                // The Route publishes the Instance awake only when this run starts every one of its Processes.
                $capture = app(NativeRouteAdmission::class)->capture('route.create', $route, ['mode' => 'converge'], $node->id,
                    preserveEnvironment: true, preparedWorkloads: true,
                    wakePreparedWorkloads: ! $container && ! $instance->processes()->whereNotIn('id', array_column($input['members'], 'id'))->exists());
                // A clone's create publishes its Route beside the copy only when its admission takes the free Route Nodes; with one held it
                // drops the capture and its completion publishes (RoutePublicationHolds::admit, ClonePublication).
                $input = [...$input, ...$capture];
            }
            // A clone runs no deploy steps: the default ran them before its seed snapshot.
            $steps = $container && $provisioning['already_active'] !== true
                ? ($source instanceof Instance ? [] : app(DevelopmentDeploySteps::class)->capture($project)) : null;
            $containerIntent = $steps === null ? null : $this->containerIntent($instance, $node, $steps, $source, $server['connection'] ?? null,
                ValidatedData::string(ValidatedData::object($provisioning['resolve'])['branch']), $route?->domain, $agentFolder);
            if ($selection !== null && $containerIntent !== null) {
                $containerIntent['branch_selection'] = $selection->toArray();
            }
            // A proof copy holds its CI place before it starts: the create stops the Node's idle runners down to the places left to
            // runners (docs/reference/node-provisioning.md#proof-places-on-a-ci-node). Its destroy releases the hold. The intent names the
            // Node, so the refusal of a Node without the hold script names it.
            if ($proofPlace && is_array($containerIntent['clone'] ?? null)) {
                $containerIntent['clone']['ci_hold'] = ['places' => ProofCopyHosts::places($node), 'node' => $node->name];
            }
            if ($container && $instance->runtime()->whereNotNull('t3_port')->exists()) {
                $input['model_route'] = app(InstanceModelRoute::class)->status();
            }
            $input['direct_provisioning'] = [...$provisioning, 'route' => $input['route_create'] ?? null, 'database' => $database,
                'server_database' => $server['input'] ?? null, 'server_valkey' => $valkey['input'] ?? null, 'container' => $containerIntent];
            if ($steps !== null) {
                // F8: no container create has run yet, so the run starts at 30 minutes, plus the deploy step timeouts and a default's
                // own database. A clone runs no deploy step and no database step: its completion copies the database. Its Route runs
                // beside the copy, within the same 30 minutes.
                $input['run_budget_seconds'] = 1800 + array_sum(array_column($steps, 'timeout_seconds')) + ($server === null || $source instanceof Instance ? 0 : 180)
                    + PhpSymbolIndex::runSeconds($containerIntent);

                if ($source instanceof Instance) {
                    $rust = app(RustDevelopmentInstanceCreate::class);
                    if (($bound = $rust->capture($instance, $source, $input)) !== null) {
                        $operation = $this->operations->execute('instance.create', 'instance', $instance->id, $node->id, $bound['input'], $caller, $requestId,
                            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
                        if ($operation->wasRecentlyCreated) {
                            $rust->bind($operation, $bound['steps']);
                        }

                        return $operation;
                    }
                }

                return $this->operations->execute('instance.create', 'instance', $instance->id, $node->id, $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id));
            }
            // F8: 60 s for the create phases, the admitted setup timeouts (the setup phase runs within 540 s),
            // 30 s for the Process phase, 180 s for the Route child (CSR, signing, install, publication and its TLS probe; 117 s measured cold),
            // 60 s more for the withdrawal of a Route when the create fails (20 s measured),
            // and 180 s for the database copy or the owned server database (its create, owner check and fill).
            $input['run_budget_seconds'] = 60 + min(LifecycleStep::MaxTotalTimeoutSeconds, array_sum(array_map(
                static fn (LifecycleStep $step): int => $step->timeoutSeconds, app(ProjectLifecycleStepStore::class)->ordered($project, LifecyclePhase::Setup)))) + 30
                + (isset($input['route_create']) ? 240 : 0) + ($database === null && $server === null ? 0 : 180);

            return $this->operations->execute('instance.create', 'instance', $instance->id, $node->id, $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id));
        });

        return $within === null ? $record() : $within($record);
    }

    /**
     * The owner, database and test databases on a Database server, recorded as `database:create --instance` records
     * them and created by the run's `operation-database-create` child. A source on that server is the default Instance's
     * database, which the run then copies in: a MySQL dump (ADR 0191), or a PostgreSQL template copy for a container clone.
     *
     * @return array{connection:DatabaseConnection,input:array<string,mixed>}
     */
    private function serverDatabase(Instance $instance, string $serverSlug, ?InstanceDatabaseClonePlan $clone): array
    {
        $prepared = app(CreateServerDatabaseAction::class)->prepareForInstance($serverSlug, $instance);
        $connection = DatabaseConnection::query()->findOrFail(ValidatedData::integer($prepared->input['connection_id']));
        DatabaseConnectionTarget::query()->updateOrCreate(['instance_id' => $instance->id, 'prefix' => 'DB'],
            ['database_connection_id' => $connection->id, 'network' => 'wireguard']);
        $same = $clone?->server !== null && $clone->server->id === $connection->database_server_id;

        return ['connection' => $connection, 'input' => ['intent_id' => ValidatedData::integer($prepared->input['intent_id']),
            'connection_id' => $connection->id, 'server_id' => $prepared->targetId, 'node_id' => $prepared->nodeId,
            'source' => $same ? $clone->connection->database : null, 'source_owner' => $same ? $clone->connection->username : null]];
    }

    /**
     * The default's Valkey target becomes the clone's own Valkey user on the same server, attached under the same prefix, so .env
     * and the container's firewall rule name it (docs/reference/development-containers.md#clone-the-database). It never takes the
     * default's user. A default with more than one Valkey target is not built.
     *
     * @return array{target:DatabaseConnectionTarget,input:array<string,mixed>}|null
     */
    private function valkey(Instance $instance, Instance $source): ?array
    {
        $targets = DatabaseConnectionTarget::query()->with('databaseConnection.server')->where('instance_id', $source->id)
            ->whereHas('databaseConnection', static fn ($query) => $query->where('driver', DatabaseDriver::Redis->value))->orderBy('id')->get();
        if ($targets->isEmpty()) {
            return null;
        }
        if ($targets->count() > 1) {
            throw new ResourceOperationException('instance.database_clone_unsupported', 'The default Instance has more than one Valkey connection; a clone takes one.', 422);
        }
        $default = $targets->sole();
        $prepared = app(CreateServerDatabaseAction::class)->prepareValkeyForInstance($instance, $default->databaseConnection);
        $connection = DatabaseConnection::query()->findOrFail(ValidatedData::integer($prepared->input['connection_id']));
        $target = DatabaseConnectionTarget::query()->updateOrCreate(['instance_id' => $instance->id, 'prefix' => $default->prefix],
            ['database_connection_id' => $connection->id, 'network' => 'wireguard']);

        return ['target' => $target, 'input' => ['intent_id' => ValidatedData::integer($prepared->input['intent_id']),
            'connection_id' => $connection->id, 'server_id' => $prepared->targetId, 'node_id' => $prepared->nodeId]];
    }

    /**
     * Each attachment of the default marked shared is attached to the clone as it is: the same connection under the same prefix and
     * network, still shared (docs/reference/database-connections.md#share-a-connection-with-clones). It is attached before .env
     * renders and before the container intent, so .env holds its keys and the container gets its network path.
     */
    private function sharedTargets(Instance $instance, Instance $source): void
    {
        foreach (DatabaseConnectionTarget::query()->where('instance_id', $source->id)->where('shared', true)->orderBy('id')->get() as $target) {
            DatabaseConnectionTarget::query()->updateOrCreate(['instance_id' => $instance->id, 'prefix' => $target->prefix],
                ['database_connection_id' => $target->database_connection_id, 'network' => $target->network, 'shared' => true]);
        }
    }

    /**
     * The default Instance's SQLite file becomes this Instance's own database at the same relative path in its checkout
     * (ADR 0191), copied with SQLite's backup API by the run before setup.
     *
     * @return array{connection:DatabaseConnection,intent:array<string,mixed>}
     */
    private function sqliteCopy(Instance $instance, Node $node, InstanceDatabaseClonePlan $clone): array
    {
        $relative = ValidatedData::string($clone->relativePath);
        $target = rtrim($instance->checkout_path, '/').'/'.$relative;
        $slug = OwnedDatabaseSlug::for($instance);
        $connection = DatabaseConnection::query()->firstOrCreate(['slug' => $slug],
            ['driver' => DatabaseDriver::Sqlite->value, 'node_id' => $instance->node_id, 'owner_instance_id' => $instance->id, 'path' => $target]);
        if ($connection->owner_instance_id !== $instance->id || $connection->path !== $target) {
            throw new ResourceOperationException('instance.database_slug_taken', 'The database connection slug for this Instance belongs to another owner.', 409);
        }
        DatabaseConnectionTarget::query()->updateOrCreate(['instance_id' => $instance->id, 'prefix' => 'DB'],
            ['database_connection_id' => $connection->id, 'network' => 'wireguard']);
        $source = $clone->source;

        return ['connection' => $connection, 'intent' => ['candidate' => ['ssh_execution' => app(SwampSshExecutionInput::class)->forNode($source->node)],
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($node), 'user' => $node->user,
            'sqlite' => ['source' => rtrim($source->checkout_path, '/').'/'.$relative, 'user' => $source->node->user,
                'snapshot' => '/tmp/orbit-create-sqlite-'.$instance->id.'.sqlite', 'target' => $target]]];
    }

    /**
     * Whether this create makes a container Instance, and of which default (docs/reference/development-containers.md#lifecycle). The
     * Project's one new `default` is a container, and every new non-default clones it on its Node or on another Node holding the
     * default's current proof seed. An existing checkout keeps its retry path until it migrates; no new checkout is reserved here.
     *
     * @return array{0: bool, 1: Instance|null} Whether it is a container, and the default it clones
     */
    private function container(Project $project, Node $node, string $name, ?Instance $instance, CreateInstanceData $data, ?string $agentDigest = null): array
    {
        if ($instance instanceof Instance) {
            $runtime = $instance->runtime()->first();
            $source = $runtime?->clone_source_instance_id === null ? null : Instance::query()->findOrFail($runtime->clone_source_instance_id);
            if ($runtime !== null && $source instanceof Instance && $instance->status !== InstanceState::Active) {
                $this->admission->readyDefault($project, $source, $agentDigest);
            }

            return [$runtime !== null, $source];
        }
        $default = $name === 'default' ? null : Instance::query()->where('project_id', $project->id)->where('name', 'default')->first();
        if ($default instanceof Instance && $default->runtime()->exists()) {
            // A clone is made on its default's Node, or on another Node that holds the default's current seed
            // (TaskStart::seed); the database keeps the same rule. CI-only Nodes stay gated in InstancePlacement::assert().
            $seeds = app(ProofSeeds::class);
            if ($default->node_id !== $node->id && ! ($seeds->source()?->instance_id === $default->id && $seeds->holder($node) !== null)) {
                throw new ResourceOperationException('instance.default_missing',
                    "The Project's default Instance runs on Node [{$default->node_id}]. Create its other Instances there.", 409);
            }
            $this->admission->readyDefault($project, $default, $agentDigest);
            $this->assertContainerProject($project);
            $this->admission->assertRuntime();

            return [true, $default];
        }
        if ($name !== 'default') {
            if (! $default instanceof Instance) {
                throw new ResourceOperationException('instance.default_missing', 'Create the Project\'s default Instance on this Node first.', 409);
            }

            throw new ResourceOperationException('instance.container_required',
                "The Project's default Instance is a host checkout. Run instance:migrate {$default->id} before creating another Instance.", 409);
        }
        $this->assertContainerProject($project);

        return [true, null];
    }

    private function assertContainerProject(Project $project): void
    {
        app(InstanceContainer::class)->assertPhp($project);
    }

    /**
     * A clone's database: the default's database on a Database server is cloned on that same server. A dump to another server is a later
     * part of the runtime. A database in the workspace, such as SQLite, comes with the ZFS clone, so it needs no copy.
     */
    private function containerDatabase(?InstanceDatabaseClonePlan $clone, ?string $databaseServer): ?InstanceDatabaseClonePlan
    {
        if ($clone?->server === null) {
            if ($databaseServer !== null) {
                throw new ResourceOperationException('instance.database_clone_unsupported', 'The default Instance has no database on a Database server to clone.', 422);
            }

            return null;
        }
        if ($databaseServer !== null && $databaseServer !== $clone->server->slug) {
            throw new ResourceOperationException('instance.database_clone_unsupported',
                "A clone's database is cloned on the default's server [{$clone->server->slug}]; a copy to another server is not available yet.", 422);
        }

        return $clone;
    }

    /**
     * The container, its runtime row and, for the Project's default, its development deploy steps, which the run copies to the vault.
     *
     * @param  list<array{name:string,phase:string,required:bool,timeout_seconds:int,command_digest:string,inputs:list<string>}>  $steps
     * @param  list<array<string, mixed>>|null  $agentFolder  The default's agent folder item, read before the transaction (seedAgentFolder)
     * @return array<string,mixed>
     */
    private function containerIntent(Instance $instance, Node $node, array $steps, ?Instance $source, ?DatabaseConnection $database, string $branch, ?string $domain, ?array $agentFolder = null): array
    {
        $containers = app(InstanceContainer::class);
        $runtime = $containers->reserve($instance, $node, $source);

        // The default stays on the Project's default branch, which its deployments follow; a clone takes its own branch.
        $intent = [...$containers->intent($instance, $runtime, $database, $source instanceof Instance ? $branch : '',
            $domain === null ? null : 'https://'.$domain), 'steps' => $steps];
        // A default's first seed already holds the clone files, the agent folder, its skills and its four links among them
        // (docs/reference/development-containers.md#agent-instructions).
        if (! $source instanceof Instance && $instance->name === DefaultInstanceName::Name) {
            $intent['seed_files'] = $containers->seedFiles($instance, $runtime, $agentFolder);
        }
        // A Laravel default on an app-dev Node prepares its PHP symbol index before its first seed (PhpSymbolIndex).
        if (! $source instanceof Instance && ($index = PhpSymbolIndex::intent($instance)) !== null) {
            $intent['php_index'] = $index;
        }

        return $intent;
    }

    private function assertRetry(Instance $instance, Node $node, ?string $root, ?string $branch): void
    {
        if ($instance->status === InstanceState::Removing) {
            throw new ResourceOperationException('instance.removal_conflict', "Instance [{$instance->name}] is being removed.", 409);
        }
        if ($instance->node_id !== $node->id || $instance->root !== $root || $instance->branch_override !== $branch
            || ! ($instance->source_layout === InstanceSourceLayout::Checkout->value
                || $instance->source_layout === InstanceSourceLayout::Worktree->value && $instance->seed_repository !== null)) {
            throw new ResourceOperationException('instance.placement_conflict', 'Instance placement is immutable.', 409);
        }
    }
}

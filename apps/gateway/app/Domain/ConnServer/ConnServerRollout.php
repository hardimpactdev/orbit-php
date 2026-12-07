<?php

declare(strict_types=1);

namespace App\Domain\ConnServer;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Fleet\FleetServingRelease;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ActiveToolPolicy;
use App\Domain\Tools\ToolConvergeIntent;
use App\Domain\Tools\ToolDefinitionResolver;
use App\Domain\Tools\ToolManagerName;
use App\Domain\Tools\ToolPolicy;
use App\Infrastructure\MachineSoftware\ConnServerRelease;
use App\Infrastructure\MachineSoftware\ConnServerReleases;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\ConnServerNode;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use InvalidArgumentException;

/**
 * @phpstan-type ConnServerNodeIntent array{
 *     node_id: int,
 *     ssh: array<string, mixed>,
 *     tool_id?: int,
 *     server: array{platform: string, path: string, service: string, port: int, user: string, canary: bool, notify_before_restart: bool}
 * }
 */
final readonly class ConnServerRollout
{
    public const string Kind = 'fleet.conn_server_rollout';

    public const array Scopes = ['canary', 'fleet', 'nodes'];

    private const string Lock = self::Kind;

    public function __construct(
        private StartOperationAction $start,
        private ConnServerReleases $releases,
        private SwampSshExecutionInput $ssh,
        private OperationIdempotency $idempotency,
        private FleetServingRelease $serving,
        private ToolConvergeIntent $tools,
        private ToolPolicy $policy,
        private ToolDefinitionResolver $definitions,
        private ConnServerToolManager $manager,
    ) {}

    private function receipt(string $pin, string $stage): ?Operation
    {
        return Operation::query()->where('kind', self::Kind)->where('input->release_pin', $pin)
            ->where('input->release_stage', $stage)->latest('id')->first();
    }

    private function pinIdentity(ConnServerRelease $pin): string
    {
        return hash('sha256', json_encode([$pin->version, $pin->linux, $pin->mac], JSON_THROW_ON_ERROR));
    }

    private function fingerprint(ConnServerRelease $pin, ConnServerNode $canary): string
    {
        return hash('sha256', json_encode([$this->pinIdentity($pin), $this->nodeIntent($canary)], JSON_THROW_ON_ERROR));
    }

    private function passed(?Operation $receipt, ConnServerRelease $pin, ConnServerNode $canary, bool $dryRun): bool
    {
        return $receipt?->status === OperationStatus::Succeeded
            && data_get($receipt->result, 'version') === $pin->version
            && data_get($receipt->result, 'dry_run') === $dryRun
            && data_get($receipt->result, 'nodes.0.node_id') === $canary->node_id
            && data_get($receipt->result, 'nodes.0.outcome') === ($dryRun ? 'checked' : 'updated')
            && ($dryRun || (data_get($receipt->result, 'nodes.0.thread_read') === true && $this->noObservedVersionDrift($canary, $pin->version)));
    }

    /** A canary apply proves the release only after the latest canary check passed, with no failed canary observation since. */
    private function proven(?Operation $probe, ?Operation $check, ConnServerRelease $pin, ConnServerNode $canary, string $key): bool
    {
        return $probe !== null && $check !== null && $probe->id > $check->id
            && $this->passed($check, $pin, $canary, true) && $this->passed($probe, $pin, $canary, false)
            && $this->failedObservation($canary, $key, $check->id) === null;
    }

    /**
     * The canary check that decides the next stage: the keyed check, or a later finished run of any scope or stage that
     * reached the canary's Node and did not pass there, such as a failed `nodes` or fleet dry run.
     */
    private function latestCheck(?Operation $check, ConnServerNode $canary, string $key): ?Operation
    {
        return $check === null ? null : ($this->failedObservation($canary, $key, $check->id) ?? $check);
    }

    /**
     * The latest finished run after `$after` whose evidence about the canary is a failure: its own outcome there, not the run's status
     * or another Node's. A run that never reached the canary (`not_reached`, or cancelled before it ran) proves nothing; an update run
     * that may have reached it without reporting it leaves its state unknown. This pin's own canary applies retry on their own.
     */
    private function failedObservation(ConnServerNode $canary, string $key, int $after): ?Operation
    {
        $runs = Operation::query()->where('kind', self::Kind)->where('id', '>', $after)->orderByDesc('id')->get();
        foreach ($runs as $run) {
            $targeted = in_array($canary->node_id, array_column((array) data_get($run->input, 'intent.nodes', []), 'node_id'), true);
            $ownApply = data_get($run->input, 'release_pin') === $key && data_get($run->input, 'release_stage') === 'canary';
            if (! $run->status->terminal() || ! $targeted || $ownApply) {
                continue;
            }
            $outcome = data_get(collect((array) ($run->result['nodes'] ?? []))->firstWhere('node_id', $canary->node_id), 'outcome');
            $ran = isset($run->state['swamp_run_id']) || $run->attempts > 0;
            $unknown = $outcome === null && $ran && data_get($run->input, 'intent.dry_run') === false;
            if ($unknown || ($outcome !== null && ! in_array($outcome, ['checked', 'updated', 'not_reached'], true))) {
                return $run;
            }
        }

        return null;
    }

    /** A canary apply admitted before a newer check proves nothing, so the next apply is keyed after that check. */
    private function staleProbe(?Operation $probe, ?Operation $check): bool
    {
        return $probe !== null && $check !== null && $probe->id < $check->id;
    }

    public function releasePin(?string $version = null): ConnServerRelease
    {
        try {
            return $this->releases->find($version)
                ?? throw new ResourceOperationException('conn_server.pin_unavailable', 'The requested Conn Server host release is not in the release catalog.', 409);
        } catch (InvalidArgumentException $failure) {
            throw $this->catalogUnavailable($failure);
        }
    }

    /** The release pass holds the release lock and database writer. It resumes from durable Operations. */
    public function releaseGate(?ConnServerRelease $pin): ?Operation
    {
        if (! $pin?->releaseCanary) {
            return null;
        }
        // Without one designated, enrolled canary, the automatic pass leaves every Conn service alone and reads no Tool policy.
        $configured = $this->servers();
        $designated = $configured->where('canary', true);
        $designee = $designated->first();
        if ($designated->count() !== 1 || $designee === null || $designee->tool_withdrawn || $designee->managedTool === null) {
            return null;
        }
        $servers = $this->reviewedTargets($configured, $this->policy->active(), $pin);
        $canary = $servers->firstWhere('canary', true);
        if ($canary === null) {
            return null;
        }
        $key = $this->fingerprint($pin, $canary);
        $onlyCanary = $servers->take(1);
        $check = $this->receipt($key, 'check') ?? $this->releaseOperation($pin, $key, 'check', $onlyCanary, 'gateway-release');
        $latest = $this->latestCheck($check, $canary, $key);
        if (! $this->passed($latest, $pin, $canary, true)) {
            return $latest;
        }
        $probe = $this->receipt($key, 'canary');
        if ($probe === null || $this->staleProbe($probe, $check)) {
            $probe = $this->releaseOperation($pin, $key, 'canary', $onlyCanary, 'gateway-release', after: $probe === null ? null : $check->id);
        }
        if (! $this->proven($probe, $check, $pin, $canary, $key)) {
            return $probe;
        }
        $rest = $servers->skip(1);
        if ($rest->isNotEmpty() && $this->receipt($key, 'preflight') === null) {
            $this->preflight($pin, $key, $rest, 'gateway-release');
        }

        return null;
    }

    /** @param list<int>|null $nodeIds the Nodes of scope `nodes`, in visiting order */
    public function admit(bool $dryRun, string $scope, ?array $nodeIds = null, ?string $triggeredBy = null, ?string $requestId = null, ?string $version = null, bool $withdraw = false, ?int $canaryOperationId = null, ?int $retryOperationId = null): Operation
    {
        if (($existing = $this->idempotency->replay(self::Kind)) !== null) {
            return $existing;
        }

        $preflight = $this->preflightNodesDryRun($dryRun, $scope, $nodeIds, $version, $withdraw, $canaryOperationId, $retryOperationId);

        return DB::transaction(fn (): Operation => $this->idempotency->replay(self::Kind) ?? $this->idempotency->bind(
            $this->admitCurrent($dryRun, $scope, $nodeIds, $triggeredBy, $requestId, $version, $withdraw, $canaryOperationId, $retryOperationId, $preflight),
        ));
    }

    /**
     * @param  list<int>|null  $nodeIds
     * @param  array{revision: array<string, mixed>, read: bool, steps: array<string, array<string, mixed>>|null}|null  $preflight
     */
    private function admitCurrent(bool $dryRun, string $scope, ?array $nodeIds, ?string $triggeredBy, ?string $requestId, ?string $version, bool $withdraw, ?int $canaryOperationId, ?int $retryOperationId, ?array $preflight = null): Operation
    {
        $servers = $this->servers();
        if ($withdraw) {
            if ($scope !== 'nodes' || count($nodeIds ?? []) !== 1 || $version !== null || $canaryOperationId !== null || $retryOperationId !== null) {
                throw new ResourceOperationException('conn_server.withdraw_scope_invalid', 'Withdrawal requires one explicit Node and no release override or promotion receipt.', 422);
            }
            $target = $servers->firstWhere('node_id', $nodeIds[0]);
            if ($target === null || ! $target->tool_withdrawn || $target->platform !== 'linux' || ! $this->manager->supportsNode($target->node)) {
                throw new ResourceOperationException('conn_server.withdraw_unsupported', 'Service withdrawal requires a configured Linux x64 Node with a withdrawn Tool membership.', 409);
            }

            return $this->run(null, collect([$target]), $dryRun, false, $triggeredBy, $requestId);
        }
        if ($dryRun && $canaryOperationId !== null) {
            throw new ResourceOperationException('conn_server.promotion_input_invalid', 'The canary receipt is only used to promote a release, not in a dry run.', 422);
        }
        $eligible = $servers->where('tool_withdrawn', false);
        if ($scope !== 'nodes') {
            $this->requireCanary($eligible);
        }
        $selected = match ($scope) {
            'canary' => $eligible->take(1),
            'nodes' => collect($nodeIds)->mapWithKeys(fn (int $id): array => [$id => $eligible->firstWhere('node_id', $id)
                ?? throw new ResourceOperationException('conn_server.membership_withdrawn', 'A selected Node is not enrolled for Conn Server rollout.', 409)]),
            default => $eligible,
        };
        $active = $this->policy->active();
        $anchor = $selected->firstOrFail();
        $desired = $this->desired($active, $anchor->managedTool, $version);
        $pin = $this->releasePin($desired);
        if ($version !== null && $version !== $pin->version) {
            $this->releaseConflict();
        }
        if ($scope !== 'fleet' || ! $pin->releaseCanary) {
            foreach ($selected as $server) {
                if ($this->desired($active, $server->managedTool, $version) !== $pin->version) {
                    $this->releaseConflict();
                }
            }
        }
        if (! $pin->releaseCanary && ($canaryOperationId !== null || $retryOperationId !== null)) {
            throw new ResourceOperationException('conn_server.pin_changed', 'The serving pin has no managed canary receipt.', 409);
        }
        if (! $pin->releaseCanary || ($dryRun && $scope === 'nodes')) {
            return $this->run($pin, $selected, $dryRun, false, $triggeredBy, $requestId, explicitNodes: $scope === 'nodes', preflight: $preflight);
        }
        if ($this->serving->supersedes() || $this->serving->read()['state'] === FleetServingRelease::Unreadable) {
            throw new ResourceOperationException('conn_server.pin_changed', 'The serving Gateway release changed. Read its current canary receipt.', 409);
        }

        if ($scope === 'nodes') {
            throw new ResourceOperationException('conn_server.canary_required', 'Start the reviewed release on its enrolled canary, then promote it with scope fleet.', 409);
        }
        $reviewed = $this->reviewedTargets($eligible, $active, $pin);
        $canary = $reviewed->firstWhere('canary', true);
        if ($canary === null) {
            throw new ResourceOperationException('conn_server.canary_required', 'Enroll the designated canary at the reviewed release before running it or promoting it.', 409);
        }
        $rest = $reviewed->skip(1);

        $key = $this->fingerprint($pin, $canary);
        // A retry ID names one finished attempt. Its retry, once created, is the answer to every repeat, whatever the followers or the
        // canary's settings are now; otherwise the stage below retries only that stage's latest finished attempt, or refuses it as stale.
        $stages = match (true) {
            $scope === 'canary' => $dryRun ? ['check'] : ['check', 'canary'],
            $dryRun => ['check', 'preflight'],
            default => ['promotion'],
        };
        if ($retryOperationId !== null && ($replay = $this->retried($retryOperationId, $stages)) !== null) {
            return $replay;
        }
        $check = $this->receipt($key, 'check');
        $latest = $this->latestCheck($check, $canary, $key);
        if ($scope === 'canary' && $dryRun) {
            return $this->retry($pin, $key, 'check', $selected, $latest, $triggeredBy, $requestId, $retryOperationId);
        }
        if ($dryRun) {
            if ($rest->isEmpty()) {
                // With no follower, the fleet dry run is the canary check, with its receipt and retry identity.
                return $this->retry($pin, $key, 'check', $reviewed, $latest, $triggeredBy, $requestId, $retryOperationId);
            }
            $preflight = $this->receipt($key, 'preflight');

            return $this->retry($pin, $key, 'preflight', $rest, $preflight, $triggeredBy, $requestId, $retryOperationId);
        }
        $probe = $this->receipt($key, 'canary');
        if ($scope === 'canary') {
            // A retry ID names one attempt: it retries the stage that attempt belongs to, or is stale. It never returns another receipt.
            if ($retryOperationId === null && $probe !== null && $this->proven($probe, $check, $pin, $canary, $key)) {
                return $probe;
            }
            if (! $this->passed($latest, $pin, $canary, true)) {
                return $this->retry($pin, $key, 'check', $selected, $latest, $triggeredBy, $requestId, $retryOperationId);
            }
            if ($retryOperationId === null && $this->staleProbe($probe, $check)) {
                return $this->releaseOperation($pin, $key, 'canary', $selected, $triggeredBy, $requestId, after: $check?->id);
            }

            return $this->retry($pin, $key, 'canary', $selected, $probe, $triggeredBy, $requestId, $retryOperationId);
        }

        if ($scope !== 'fleet' || $canaryOperationId === null || $probe?->id !== $canaryOperationId
            || ! $this->proven($probe, $check, $pin, $canary, $key)) {
            throw new ResourceOperationException('conn_server.canary_required', 'Promote the serving pin with scope fleet and its successful canary_operation_id.', 409);
        }
        $pinIdentity = $this->pinIdentity($pin);
        $promotion = $this->receipt($pinIdentity, 'promotion');
        if ($retryOperationId !== null && ($promotion?->id !== $retryOperationId || ! $promotion->status->terminal()
            || $promotion->status === OperationStatus::Succeeded)) {
            // A queued, running or successful promotion has nothing to retry; a new follower needs a promotion without a retry ID.
            throw new ResourceOperationException('conn_server.retry_stale', 'Retry the latest finished, unsuccessful promotion for this pin.', 409);
        }
        $pending = $rest;
        if ($promotion !== null) {
            if (! $promotion->status->terminal() || ($promotion->status !== OperationStatus::Succeeded && $retryOperationId === null)) {
                return $promotion;
            }
            if ($promotion->status === OperationStatus::Succeeded) {
                $pending = $this->remainingPromotionNodes($pin, $pinIdentity, $rest);
                if ($pending->isEmpty()) {
                    return $promotion;
                }
            }
        }
        if ($rest->isEmpty()) {
            throw new ResourceOperationException('conn_server.no_promotion_targets', 'There are no remaining standalone Conn Server Nodes.', 409);
        }
        $preflight = $this->receipt($key, 'preflight');
        if (data_get($preflight?->result, 'error_code') === 'conn_server.preflight_blocked') {
            throw new ResourceOperationException('conn_server.preflight_required', 'Review the held Nodes in the fleet dry run.', 409);
        }
        $targets = $rest->map($this->nodeIntent(...))->values()->all();
        $results = (array) ($preflight?->result['nodes'] ?? []);
        if ($preflight?->status !== OperationStatus::Succeeded || data_get($preflight->result, 'version') !== $pin->version
            || data_get($preflight->input, 'intent.nodes') !== $targets
            || data_get($preflight->result, 'dry_run') !== true
            || array_column($results, 'node_id') !== array_column($targets, 'node_id')
            || array_unique(array_column($results, 'outcome')) !== ['checked']) {
            throw new ResourceOperationException('conn_server.preflight_required', 'Repeat the fleet dry run until every remaining Node reports checked.', 409);
        }

        if ($retryOperationId !== null) {
            $pending = $this->remainingPromotionNodes($pin, $pinIdentity, $rest);
        }

        return $this->releaseOperation($pin, $pinIdentity, 'promotion', $pending, $triggeredBy, $requestId,
            retry: $retryOperationId, proof: $probe->id, after: $promotion?->status === OperationStatus::Succeeded ? $promotion->id : null);
    }

    /**
     * @param  Collection<int, ConnServerNode>  $servers
     * @return Collection<int, ConnServerNode>
     */
    private function remainingPromotionNodes(ConnServerRelease $pin, string $key, Collection $servers): Collection
    {
        $completed = [];
        foreach (Operation::query()->where('kind', self::Kind)->where('input->release_pin', $key)
            ->where('input->release_stage', 'promotion')->get() as $attempt) {
            $results = (array) ($attempt->result['nodes'] ?? []);
            $targets = (array) data_get($attempt->input, 'intent.nodes', []);
            if (array_column($results, 'node_id') !== array_column($targets, 'node_id')) {
                throw new ResourceOperationException('conn_server.promotion_outcome_unknown', 'Confirm which Nodes changed before another promotion can run.', 409);
            }
            foreach ($results as $index => $result) {
                if (! is_array($result)) {
                    throw new ResourceOperationException('conn_server.promotion_outcome_unknown', 'Confirm which Nodes changed before another promotion can run.', 409);
                }
                if (($result['outcome'] ?? null) === 'updated') {
                    $completed[] = $this->installationIdentity($targets[$index]);
                }
                if (($result['outcome'] ?? null) === 'failed' && ($result['rolled_back'] ?? false) === false
                    && ($result['changed'] ?? true) === true) {
                    throw new ResourceOperationException('conn_server.promotion_outcome_unknown', 'Confirm the failed Node recovered before retrying.', 409);
                }
            }
        }

        return $servers->reject(fn (ConnServerNode $server): bool => $this->noObservedVersionDrift($server, $pin->version)
            && in_array($this->installationIdentity($this->nodeIntent($server)), $completed, true));
    }

    private function noObservedVersionDrift(ConnServerNode $server, string $version): bool
    {
        $observed = $server->managedTool?->installed_version;

        return $observed === null || $observed === $version;
    }

    /** @return array{mixed, mixed, mixed, mixed, mixed} */
    private function installationIdentity(mixed $target): array
    {
        return [data_get($target, 'node_id'), data_get($target, 'tool_id'), data_get($target, 'server.platform'),
            data_get($target, 'server.service'), data_get($target, 'server.path')];
    }

    /** Stage keys use a separator that the HTTP Idempotency-Key cannot contain. */
    private function stageKey(string $pin, string $stage, ?int $retry): string
    {
        return "conn-release/{$pin}:{$stage}:".($retry ?? 'first');
    }

    /** @param Collection<int, ConnServerNode> $servers */
    private function preflight(ConnServerRelease $pin, string $key, Collection $servers, ?string $by, ?string $requestId = null, ?int $retry = null): Operation
    {
        $blockers = [];
        foreach ($servers as $server) {
            try {
                $this->nodeIntent($server);
            } catch (ResourceOperationException $problem) {
                $blockers[$server->node_id] = $problem->errorCode;
            }
        }
        if ($blockers === []) {
            return $this->releaseOperation($pin, $key, 'preflight', $servers, $by, $requestId, $retry);
        }
        $this->assertNoActiveRollout();
        $identity = $this->stageKey($key, 'preflight', $retry);
        $nodes = $servers->map(static fn (ConnServerNode $server): array => isset($blockers[$server->node_id])
            ? ['node_id' => $server->node_id, 'outcome' => 'held', 'reason' => $blockers[$server->node_id]]
            : ['node_id' => $server->node_id, 'outcome' => 'not_reached'])->values()->all();

        return $this->idempotency->under(self::Kind, $identity, $identity, fn (): Operation => $this->start->record(
            self::Kind, 'fleet', SwampNode::id(), SwampNode::id(), ['release_pin' => $key, 'release_stage' => 'preflight',
                ...($retry === null ? [] : ['retry_operation_id' => $retry])],
            ['version' => $pin->version, 'dry_run' => true, 'nodes' => $nodes, 'error_code' => 'conn_server.preflight_blocked'],
            $by, $requestId, lockKey: self::Lock,
        ));
    }

    private function desired(ActiveToolPolicy $active, ?Tool $member, ?string $version = null): ?string
    {
        $legacyOverride = $active->mode === 'database' && $member === null ? $version : null;

        try {
            return $this->definitions->resolve('update', $this->manager, ConnServerToolManager::Package, $member, $legacyOverride, null, null, $active)->version;
        } catch (InvalidArgumentException $failure) {
            throw $this->catalogUnavailable($failure);
        }
    }

    private function catalogUnavailable(InvalidArgumentException $failure): ResourceOperationException
    {
        return new ResourceOperationException('conn_server.release_catalog_unavailable', 'The serving Conn Server host release catalog is missing, unreadable, or invalid.', 409, $failure);
    }

    private function releaseConflict(): never
    {
        throw new ResourceOperationException('conn_server.release_conflict', 'Selected Nodes must desire the requested release. Use an explicit Node scope, or update the Tool memberships.', 409);
    }

    /**
     * @param  Collection<int, ConnServerNode>  $servers
     * @return Collection<int, ConnServerNode>
     */
    private function reviewedTargets(Collection $servers, ActiveToolPolicy $active, ConnServerRelease $pin): Collection
    {
        $fileVersion = $active->mode === 'file' ? $active->definition(ToolManagerName::ConnServer->value, ConnServerToolManager::Package)?->version : null;

        return $servers->filter(fn (ConnServerNode $server): bool => ! $server->tool_withdrawn && $server->managedTool !== null
            && ($active->mode === 'file' ? $fileVersion : $server->managedTool->desired_version) === $pin->version
            && $this->desired($active, $server->managedTool) === $pin->version);
    }

    /** @return Collection<int, ConnServerNode> */
    private function servers(bool $lock = true): Collection
    {
        $ids = ConnServerNode::query()->pluck('node_id');
        if ($lock) {
            Node::query()->whereIn('id', [...$ids, SwampNode::id()])->orderBy('id')->lockForUpdate()->get(['id']);
        }

        return ConnServerNode::query()->with('node', 'managedTool.aptRepository')->whereIn('node_id', $ids)->orderByDesc('canary')->orderBy('node_id')->get();
    }

    /** @param Collection<int, ConnServerNode> $servers */
    private function requireCanary(Collection $servers): void
    {
        if ($servers->where('canary', true)->count() !== 1) {
            throw new ResourceOperationException('conn_server.canary_unset', 'Exactly one Conn Server Node must be the canary.', 409);
        }
    }

    /** @return ConnServerNodeIntent */
    private function nodeIntent(ConnServerNode $server): array
    {
        return ['node_id' => $server->node_id, 'ssh' => $this->ssh->forNode($server->node),
            ...($server->managedTool === null ? [] : ['tool_id' => $server->managedTool->id]),
            'server' => ['platform' => $server->platform, 'path' => $server->path, 'service' => $server->service, 'port' => $server->port,
                'user' => $server->user, 'canary' => $server->canary, 'notify_before_restart' => $server->notify_before_restart]];
    }

    /**
     * The retry already made for one attempt. Attempt IDs are unique, so it does not depend on the release key.
     *
     * @param  list<string>  $stages
     */
    private function retried(int $retryId, array $stages): ?Operation
    {
        return Operation::query()->where('kind', self::Kind)->whereIn('input->release_stage', $stages)
            ->where('input->retry_operation_id', $retryId)->first();
    }

    /** @param Collection<int, ConnServerNode> $servers */
    private function retry(ConnServerRelease $pin, string $key, string $stage, Collection $servers, ?Operation $previous, ?string $by, ?string $requestId, ?int $retryId): Operation
    {
        if ($retryId === null && $previous !== null) {
            return $previous;
        }
        if ($retryId !== null && ($previous?->id !== $retryId || ! $previous->status->terminal())) {
            $existing = Operation::query()->where('kind', self::Kind)->where('input->release_pin', $key)
                ->where('input->release_stage', $stage)->where('input->retry_operation_id', $retryId)->first();
            if ($existing !== null) {
                return $existing;
            }

            throw new ResourceOperationException('conn_server.retry_stale', 'Retry the latest finished check for this pin.', 409);
        }

        return $stage === 'preflight'
            ? $this->preflight($pin, $key, $servers, $by, $requestId, $retryId)
            : $this->releaseOperation($pin, $key, $stage, $servers, $by, $requestId, $retryId);
    }

    /** @param Collection<int, ConnServerNode> $servers */
    private function releaseOperation(ConnServerRelease $pin, string $key, string $stage, Collection $servers, ?string $by, ?string $requestId = null, ?int $retry = null, ?int $proof = null, ?int $after = null): Operation
    {
        // Failed attempts remain as evidence. An explicit retry is keyed by the exact failed attempt it replaces.
        $identity = $this->stageKey($key, $stage, $retry).($after === null ? '' : ":after-{$after}");

        $receipt = ['release_pin' => $key, 'release_stage' => $stage,
            ...($retry === null ? [] : ['retry_operation_id' => $retry]),
            ...($proof === null ? [] : ['canary_operation_id' => $proof])];

        return $this->idempotency->under(self::Kind, $identity, $identity, function () use ($pin, $stage, $servers, $by, $requestId, $receipt): Operation {
            if ($stage === 'promotion' && $servers->isEmpty()) {
                return $this->start->record(self::Kind, 'fleet', SwampNode::id(), SwampNode::id(),
                    [...$receipt, 'intent' => ['nodes' => []]],
                    ['version' => $pin->version, 'dry_run' => false, 'nodes' => [], 'error_code' => null],
                    $by, $requestId, lockKey: self::Lock);
            }

            return $this->run($pin, $servers, in_array($stage, ['check', 'preflight'], true), $stage === 'canary', $by, $requestId, $receipt);
        });
    }

    /**
     * Runs the read-only preflight and Rust worker capability checks for an explicit-Nodes dry run before taking the writer lock.
     *
     * @param  list<int>|null  $nodeIds
     * @return array{revision: array<string, mixed>, read: bool, steps: array<string, array<string, mixed>>|null}|null
     */
    private function preflightNodesDryRun(bool $dryRun, string $scope, ?array $nodeIds, ?string $version, bool $withdraw, ?int $canaryOperationId, ?int $retryOperationId): ?array
    {
        if (! $dryRun || $scope !== 'nodes' || $withdraw) {
            return null;
        }
        if ($canaryOperationId !== null) {
            throw new ResourceOperationException('conn_server.promotion_input_invalid', 'The canary receipt is only used to promote a release, not in a dry run.', 422);
        }
        $eligible = $this->servers(lock: false)->where('tool_withdrawn', false);
        $selected = collect($nodeIds)->mapWithKeys(static fn (int $id): array => [$id => $eligible->firstWhere('node_id', $id)
            ?? throw new ResourceOperationException('conn_server.membership_withdrawn', 'A selected Node is not enrolled for Conn Server rollout.', 409)]);
        $active = $this->policy->active();
        $anchor = $selected->firstOrFail();
        $desired = $this->desired($active, $anchor->managedTool, $version);
        $pin = $this->releasePin($desired);
        if ($version !== null && $version !== $pin->version) {
            $this->releaseConflict();
        }
        foreach ($selected as $server) {
            if ($this->desired($active, $server->managedTool, $version) !== $pin->version) {
                $this->releaseConflict();
            }
        }
        if (! $pin->releaseCanary && $retryOperationId !== null) {
            throw new ResourceOperationException('conn_server.pin_changed', 'The serving pin has no managed canary receipt.', 409);
        }
        $this->assertNoActiveRollout();
        foreach ($selected as $server) {
            $this->tools->assertIdle($server->node_id, [ToolManagerName::ConnServer->value]);
        }
        $nodes = $selected->map($this->nodeIntent(...))->values()->all();
        $revision = $this->rolloutRevision($pin, $selected, $nodes);
        $read = $this->qualifiesForRustPlan($pin, $selected, $nodes);
        $steps = $read ? app(RustConnServerRollout::class)->plan($pin, $nodes) : null;

        return ['revision' => $revision, 'read' => $read, 'steps' => $steps];
    }

    /**
     * @param  Collection<int, ConnServerNode>  $servers
     * @param  array<int, ConnServerNodeIntent>  $nodes
     */
    private function qualifiesForRustPlan(ConnServerRelease $pin, Collection $servers, array $nodes): bool
    {
        return $servers->every(
            static fn (ConnServerNode $server): bool => ! $server->tool_withdrawn
                && $server->node->platform === 'linux' && $server->node->architecture === 'x86_64',
        ) && RustConnServerRollout::eligible($pin, $nodes);
    }

    /**
     * @param  Collection<int, ConnServerNode>  $servers
     * @param  array<int, ConnServerNodeIntent>  $nodes
     * @return array<string, mixed>
     */
    private function rolloutRevision(ConnServerRelease $pin, Collection $servers, array $nodes): array
    {
        return [
            'pin' => [
                'version' => $pin->version,
                'release_canary' => $pin->releaseCanary,
                'linux' => ['location' => $pin->linux->location, 'digest' => $pin->linux->digest],
                'mac' => ['location' => $pin->mac->artifact->location, 'digest' => $pin->mac->artifact->digest, 'bundle_id' => $pin->mac->bundleId, 'team_id' => $pin->mac->teamId],
            ],
            'nodes' => $nodes,
            'servers' => $servers->map(static fn (ConnServerNode $server): array => [
                'id' => $server->id,
                'node_id' => $server->node_id,
                'platform' => $server->platform,
                'path' => $server->path,
                'service' => $server->service,
                'port' => $server->port,
                'user' => $server->user,
                'canary' => $server->canary,
                'notify_before_restart' => $server->notify_before_restart,
                'tool_withdrawn' => $server->tool_withdrawn,
                'updated_at' => $server->getRawOriginal('updated_at'),
                'node' => [
                    'platform' => $server->node->platform,
                    'architecture' => $server->node->architecture,
                    'status' => $server->node->status->value,
                    'updated_at' => $server->node->getRawOriginal('updated_at'),
                ],
                'tool' => $server->managedTool === null ? null : [
                    'id' => $server->managedTool->id,
                    'status' => $server->managedTool->status->value,
                    'desired_version' => $server->managedTool->desired_version,
                    'version_constraint' => $server->managedTool->version_constraint,
                    'installed_version' => $server->managedTool->installed_version,
                    'owned' => $server->managedTool->owned,
                    'receipts' => $server->managedTool->receipts,
                    'updated_at' => $server->managedTool->getRawOriginal('updated_at'),
                ],
            ])->values()->all(),
        ];
    }

    /**
     * @param  Collection<int, ConnServerNode>  $servers
     * @param  array<string, int|string>  $release
     * @param  array{revision: array<string, mixed>, read: bool, steps: array<string, array<string, mixed>>|null}|null  $preflight
     */
    private function run(?ConnServerRelease $pin, Collection $servers, bool $dryRun, bool $probe, ?string $by, ?string $requestId, array $release = [], bool $explicitNodes = false, ?array $preflight = null): Operation
    {
        $this->assertNoActiveRollout();
        foreach ($servers as $server) {
            $this->tools->assertIdle($server->node_id, [ToolManagerName::ConnServer->value]);
        }
        $notice = Config::array('orbit.conn.server_rollout_notice');

        $intent = [
            'probe_thread' => $probe,
            'stop_on_hold' => ($release['release_stage'] ?? null) === 'promotion',
            'dry_run' => $dryRun,
            ...($pin === null ? ['withdraw' => true] : [
                'version' => $pin->version,
                'mac' => ['url' => $pin->mac->artifact->location, 'sha256' => $pin->mac->artifact->digest, 'bundle_id' => $pin->mac->bundleId, 'team_id' => $pin->mac->teamId],
                'linux' => ['url' => $pin->linux->location, 'sha256' => $pin->linux->digest],
            ]),
            'notice' => ['url' => $notice['url'] ?? null, 'command' => $notice['command'] ?? null],
            'nodes' => $servers->map($this->nodeIntent(...))->values()->all(),
        ];
        $worker = app(RustConnServerRollout::class);
        $needsRead = $explicitNodes && $dryRun && $pin !== null && $this->qualifiesForRustPlan($pin, $servers, $intent['nodes']);
        $steps = null;
        if ($preflight === null) {
            if ($needsRead) {
                throw new ResourceOperationException('conn_server.release_conflict', 'A selected Conn Server Node changed during rollout admission.', 409);
            }
        } else {
            $currentRevision = $pin === null ? null : $this->rolloutRevision($pin, $servers, $intent['nodes']);
            if ($preflight['read'] !== $needsRead || (($preflight['read'] || $needsRead) && $currentRevision !== $preflight['revision'])) {
                if ($currentRevision !== null && $currentRevision['pin'] !== $preflight['revision']['pin']) {
                    throw new ResourceOperationException('conn_server.pin_changed', 'The Conn Server release pin changed during rollout admission.', 409);
                }

                throw new ResourceOperationException('conn_server.release_conflict', 'A selected Conn Server Node changed during rollout admission.', 409);
            }
            $steps = $preflight['steps'];
        }
        $operation = $this->start->execute(self::Kind, 'fleet', SwampNode::id(), SwampNode::id(), [...$release, 'intent' => $intent],
            $by, $requestId, lockKey: self::Lock, start: $steps === null, workerPublication: $steps !== null);
        if ($steps !== null) {
            $worker->bind($operation, $steps);
        }

        return $operation;
    }

    private function assertNoActiveRollout(): void
    {
        if (ToolConvergeIntent::hasWriters(static fn (Builder $query): Builder => $query->where('kind', self::Kind))) {
            throw new ResourceOperationException('operation.target_busy', 'Another Conn Server rollout holds the rollout lock.', 409);
        }
    }
}

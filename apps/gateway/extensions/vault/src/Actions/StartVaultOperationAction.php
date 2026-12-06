<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Actions;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Integrations\IntegrationAvailability;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;
use Orbit\Extensions\Vault\Domain\VaultException;
use Orbit\Extensions\Vault\Domain\VaultOperationCompletion;
use Orbit\Extensions\Vault\Domain\VaultOperationSecrets;
use SensitiveParameter;

/** Records public intent and the shared native credential descriptor. */
final readonly class StartVaultOperationAction
{
    public function __construct(private StartOperationAction $operations, private VaultOperationSecrets $secrets, private NodeAccessAuthorizer $nodes) {}

    public function supportsLocal(string $action): bool
    {
        $kind = 'vault.'.$action;
        $cli = Config::string('orbit.rust_vault_cli');

        return in_array($kind, RustLocalOperation::VaultKinds, true) && str_starts_with($cli, '/') && is_executable($cli)
            && app(OperationIdempotency::class)->parent($kind) === null && OperationVersions::admit($kind) === 1
            && app(RustEngineWorker::class)->supportsLocalPlan($kind.'.r1');
    }

    /** @param array<string, mixed> $configuration */
    public function execute(string $action, #[SensitiveParameter] array $configuration, string $trigger = 'operator', bool $local = false): Operation
    {
        $nodeId = $this->nodes->activeGatewayId() ?? throw new VaultException('vault.gateway_missing', 'Vault needs one active Gateway Node.', 409);

        IntegrationAvailability::assertKind('vault.'.$action);

        if ($action === 'setup' && ! $local) {
            throw new VaultException('vault.executor_unavailable', 'The Gateway executor cannot set up Vault.', 409);
        }

        try {
            return DB::transaction(function () use ($nodeId, $action, $configuration, $trigger, $local): Operation {
                if ($action === 'teardown' && ($configuration['keep_items'] ?? false) === true) {
                    $result = ['outcome' => 'succeeded', 'data' => ['backend' => 'absent']];
                    $operation = $this->operations->record('vault.teardown', 'vault', $nodeId, $nodeId,
                        ['intent' => ['keep_items' => true]], $result, $trigger, null, OperationStore::lockKey('vault', $nodeId));
                    if ($operation->wasRecentlyCreated) {
                        app(VaultOperationCompletion::class)->complete($operation, OperationOutcome::succeeded($result));
                    }

                    return $operation;
                }
                $kind = 'vault.'.$action;
                $lock = OperationStore::lockKey('vault', $nodeId);
                if ($action === 'setup') {
                    return $this->admitLocal($kind, $nodeId, $lock, $this->setupIntent($configuration), $configuration, $trigger);
                }

                $input = match ($action) {
                    'sync' => $this->syncInput($configuration),
                    'teardown' => $this->teardownInput($configuration),
                    default => throw new VaultException('vault.action_invalid', 'Unknown Vault action.', 422),
                };
                if ($local && in_array($kind, RustLocalOperation::VaultKinds, true)) {
                    return $this->admitLocal($kind, $nodeId, $lock, $input['intent'], $configuration, $trigger);
                }
                $operation = $this->operations->execute($kind, 'vault', $nodeId, $nodeId, $input, $trigger, null, lockKey: $lock);
                if ($operation->wasRecentlyCreated) {
                    $reference = ValidatedData::object(ValidatedData::object($operation->input['execution_secrets'])['configuration']);
                    app(SwampCommandStep::class)->executionCopy(ValidatedData::string($reference['vault']),
                        ValidatedData::string($reference['key']), json_encode($configuration, JSON_THROW_ON_ERROR));
                }

                return $operation;
            });
        } catch (ResourceOperationException $exception) {
            if ($exception->errorCode !== 'operation.target_busy') {
                throw $exception;
            }
            throw new VaultException('vault.sync_busy', 'Another setup, sync or teardown is running.', 409);
        }
    }

    /** @param array<string,mixed> $intent
     * @param  array<string,mixed>  $configuration
     */
    private function admitLocal(string $kind, int $nodeId, string $lock, array $intent, #[SensitiveParameter] array $configuration, string $trigger): Operation
    {
        $operation = app(RustLocalOperation::class)->admit($kind, 'vault', $nodeId, $nodeId,
            ['intent' => Arr::except($intent, ['ca_file'])], null, $kind.'.r1', ['receipt_plan' => ['kind' => $kind, 'fence' => $lock]],
            lockKey: $lock, trigger: $trigger);
        if ($operation->wasRecentlyCreated) {
            $digest = $this->secrets->store($operation, [...$configuration, 'ca_file' => rtrim(Config::string('orbit.home'), '/').'/ca/root.pem']);
            $state = $operation->state;
            $engine = ValidatedData::object($state['engine'] ?? []);
            $state['engine'] = [...$engine, 'vault_snapshot' => $digest];
            $operation->update(['state' => $state]);
        }

        return $operation;
    }

    /** @param array<string,mixed> $configuration
     * @return array<string,mixed>
     */
    private function setupIntent(#[SensitiveParameter] array $configuration): array
    {
        $intent = Arr::only($configuration, ['url', 'client_id', 'organization', 'collection', 'published']);
        if (is_array($configuration['previous'] ?? null)) {
            $intent['previous'] = $configuration['previous'];
        }

        return $intent;
    }

    /** @param array<string,mixed> $configuration
     * @return array{intent: array<string,mixed>, execution_secrets: array{configuration: array{vault: string, key: string}}}
     */
    private function syncInput(#[SensitiveParameter] array $configuration): array
    {
        $intent = Arr::only($configuration, ['url', 'client_id', 'organization_id', 'collection_id', 'ledger', 'confirm_deletes', 'confirmed_removals']);
        $intent['ca_file'] = '/usr/local/share/ca-certificates/orbit-root.crt';
        $intent['wanted'] = array_map(static fn (mixed $row): array => Arr::only(ValidatedData::object($row), ['source', 'fingerprint']),
            is_array($configuration['wanted'] ?? null) ? $configuration['wanted'] : []);

        return ['intent' => $intent, 'execution_secrets' => ['configuration' => ['vault' => 'orbit-control-inputs', 'key' => 'vault-sync-'.Str::uuid()]]];
    }

    /** @param array<string,mixed> $configuration
     * @return array{intent: array<string,mixed>, execution_secrets: array{configuration: array{vault: string, key: string}}}
     */
    private function teardownInput(#[SensitiveParameter] array $configuration): array
    {
        $input = $this->syncInput([...$configuration, 'wanted' => []]);
        $input['execution_secrets']['configuration']['key'] = 'vault-teardown-'.Str::uuid();

        return $input;
    }
}

<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Actions;

use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Operation;
use Carbon\CarbonImmutable;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Vault\Domain\DatabaseCredentialCatalog;
use Orbit\Extensions\Vault\Domain\VaultException;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Models\VaultItem;

/** Records a collection reconciliation; it never contacts Vaultwarden. */
final readonly class SyncVaultAction
{
    public const int VerifyEveryMinutes = 60;

    public function __construct(private VaultSettings $settings, private DatabaseCredentialCatalog $catalog, private StartVaultOperationAction $operations, private NodeAccessAuthorizer $nodes) {}

    /** The PHP route's sync, used only while the vault family is not routed to the Rust Gateway. The Rust plan is admitted there. */
    public function execute(string $trigger = 'operator', bool $confirmDeletes = false): Operation
    {
        return DB::transaction(fn (): Operation => $this->admit($trigger, $confirmDeletes));
    }

    private function admit(string $trigger, bool $confirmDeletes): Operation
    {
        $configuration = $this->settings->configuration() ?? throw new VaultException('vault.not_configured', 'Vaultwarden is not set up. Run vault:setup first.', 409);
        $wanted = [];
        foreach ($this->catalog->build()['items'] as $item) {
            $wanted[] = ['source' => $item->source, 'fingerprint' => $item->fingerprint($configuration->organizationId, $configuration->collectionId, Config::string('app.key')),
                'cipher' => ['name' => $item->cipher->name, 'notes' => $item->cipher->notes, 'fields' => $item->cipher->fields]];
        }

        $ledger = VaultItem::query()->orderBy('id')->get(['source', 'cipher_id', 'revision_date', 'fingerprint'])
            ->map(static fn (VaultItem $item): array => ['source' => $item->source, 'cipher_id' => $item->cipher_id,
                'revision_date' => $item->revision_date, 'fingerprint' => $item->fingerprint])->all();

        // A confirmation applies only the removals the last sync held and listed, as on the Rust path.
        $confirm = $confirmDeletes ? ['confirm_deletes' => true, 'confirmed_removals' => $this->settings->skippedSources('vault.mass_delete_held')] : [];

        return $this->operations->execute('sync', [
            ...$configuration->toStoredArray(), 'wanted' => $wanted,
            'ledger' => $ledger, ...$confirm,
        ], $trigger, false);
    }

    /** A tick records at most one intent and skips an unchanged collection between hourly checks. */
    public function scheduled(): ?Operation
    {
        $unfinished = Operation::query()->where('target_type', 'vault')
            ->whereNotIn('status', [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Cancelled->value])
            ->oldest('id')->first();
        if ($unfinished instanceof Operation) {
            return null;
        }
        $configuration = $this->settings->configuration();
        if ($configuration === null) {
            return null;
        }
        $now = CarbonImmutable::now();
        $verified = $this->settings->lastVerifiedAt();
        if (app(ShowVaultStatusAction::class)->execute()->pending === 0 && $verified !== null && $verified->addMinutes(self::VerifyEveryMinutes)->greaterThan($now)) {
            return null;
        }

        // The Rust worker admits and runs the scheduled sync, as it does the public one; there is no Swamp path. A Gateway whose
        // worker cannot run it records why once in the last error and starts nothing.
        $gateway = $this->nodes->activeGatewayId();
        if ($gateway === null) {
            return null;
        }
        $answer = app(RustEngineWorker::class)->admitScheduledVaultSync($gateway);
        if ($answer['status'] === 202 && $answer['id'] !== null) {
            return Operation::query()->find($answer['id']);
        }
        if ($answer['status'] === 0 || $answer['code'] === 'vault.worker_unavailable') {
            $reason = $answer['reason'] ?? 'plan_unavailable';
            $this->settings->recordErrorOnce('vault.worker_unavailable', "The scheduled sync was skipped: the Gateway's Vault worker is unavailable ({$reason}).");
        }

        return null;
    }
}

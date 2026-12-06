<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

/**
 * @param  array<string, mixed>  $payload
 * @return array<string, mixed>
 */
function jetstream(string $subject, array $payload): array
{
    $reply = app(EngineBus::class)->client()->dispatch($subject, $payload);

    return json_decode((string) $reply, true, flags: JSON_THROW_ON_ERROR);
}

/** @return array<string, mixed>|null */
function dropReceipt(int $node, int $operation, string $step, string $target): ?array
{
    $subject = "orbit.receipts.{$node}";
    $reply = jetstream('$JS.API.STREAM.MSG.GET.RECEIPTS', ['last_by_subj' => $subject]);
    $message = $reply['message'] ?? null;
    if ($message === null) {
        if (isset($reply['error']) && ($reply['error']['code'] ?? null) !== 404) {
            throw new RuntimeException('JetStream refused the fixture receipt lookup.');
        }

        return null;
    }
    if ($message['subject'] !== $subject || ! is_int($message['seq'])) {
        throw new RuntimeException('JetStream returned the wrong fixture receipt.');
    }
    $bytes = base64_decode($message['data'], true);
    if (! is_string($bytes)) {
        throw new RuntimeException('The fixture receipt data is invalid.');
    }
    $receipt = json_decode($bytes, true, flags: JSON_THROW_ON_ERROR);
    $line = $receipt['line'] ?? [];
    if (($receipt['node'] ?? null) !== (string) $node || ($line['operation'] ?? null) !== "{$operation}:{$step}"
        || ($line['action'] ?? null) !== 'config.apply' || ($line['target'] ?? null) !== $target) {
        return null;
    }
    $kept = ($line['status'] ?? null) !== 'applied';
    if (! $kept && (jetstream('$JS.API.STREAM.MSG.DELETE.RECEIPTS', ['seq' => $message['seq']])['success'] ?? false) !== true) {
        throw new RuntimeException('JetStream did not delete the fixture receipt.');
    }

    return ['sequence' => $message['seq'], 'kept' => $kept, 'status' => $line['status'] ?? null];
}

/** @return array<string, mixed>|null */
function caseInput(string $mode, int $node, int $id): ?array
{
    $operation = Operation::query()->findOrFail($id);
    $step = "caddy-{$node}-apply";
    $target = DB::table('operation_engine_steps')->where('operation_id', $id)->where('name', $step)
        ->where('node_id', $node)->where('action', 'config.apply')->value('target');
    if ($operation->kind !== 'analytics.disable' || data_get($operation->state, 'engine.owner') !== 'rust' || ! is_string($target)) {
        throw new RuntimeException('The operation has no matching Analytics Caddy write.');
    }
    if ($mode === 'drop') {
        return dropReceipt($node, $id, $step, $target);
    }
    $pause = match ($mode) {
        'pause' => true,
        'resume' => false,
        default => throw new RuntimeException('Unknown Analytics receipt fault.'),
    };
    $reply = jetstream('$JS.API.CONSUMER.PAUSE.RECEIPTS.gateway-receipts', [
        'pause_until' => gmdate(DATE_ATOM, time() + ($pause ? 180 : -5)),
    ]);
    if (isset($reply['error']) || ($reply['paused'] ?? false) !== $pause) {
        throw new RuntimeException('JetStream did not change fixture receipt delivery.');
    }

    return ['paused' => $pause];
}

try {
    chdir(__DIR__.'/../../apps/gateway');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
    if (gethostname() !== 'nested-gateway' || GatewayBus::address() !== '10.45.0.1'
        || $argc !== 4 || ! ctype_digit($argv[2]) || ! ctype_digit($argv[3])) {
        throw new RuntimeException('The Analytics receipt fault requires the isolated proof Gateway.');
    }
    $data = caseInput($argv[1], (int) $argv[2], (int) $argv[3]);
    echo json_encode(['ok' => true, 'data' => $data], JSON_THROW_ON_ERROR), "\n";
} catch (Throwable $error) {
    // Keep connection errors and credentials out of the proof receipt.
    echo json_encode(['ok' => false, 'error' => get_debug_type($error).' at '.basename($error->getFile()).':'.$error->getLine()], JSON_THROW_ON_ERROR), "\n";
    exit(1);
}

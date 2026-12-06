<?php

declare(strict_types=1);

namespace App\Infrastructure\Executor;

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Support\ValidatedData;
use RuntimeException;

/** Reads the owning Node's evidence for one published receipt step. */
final readonly class SignedExecutorJournal
{
    private const string Action = 'executor.journal.read';

    public function __construct(private NodeReadBus $bus) {}

    /** @return array<string, mixed>|'open'|'absent'|'unknown' */
    public function find(int $node, string $identity, string $action, string $target, int $signed, int $expiry): array|string
    {
        $deadline = hrtime(true) / 1e9 + 4;
        $input = ['operation' => $identity, 'action' => $action, 'target' => $target,
            'signed_ms' => $signed, 'expires_ms' => $expiry];
        for ($attempt = 0; $attempt < 2; $attempt++) {
            $now = hrtime(true) / 1e9;
            if ($now >= $deadline) {
                break;
            }
            try {
                $order = ExecutorOrderSigner::fromConfig()->signRead($node, self::Action, (string) $node, $input);
                $line = $this->bus->read($node, $order, min($deadline, $now + 2));
            } catch (RuntimeException) {
                continue;
            }
            if (($line['status'] ?? null) !== 'output' || ($line['action'] ?? null) !== self::Action
                || ($line['operation'] ?? null) !== $order->operation || ($line['target'] ?? null) !== (string) $node
                || ! is_string($line['stdout'] ?? null)) {
                continue;
            }
            $answer = json_decode($line['stdout'], true);
            if (! is_array($answer)) {
                continue;
            }
            $state = $answer['state'] ?? null;
            if ($state === 'open' || $state === 'absent') {
                return $state;
            }
            $receipt = $answer['line'] ?? null;
            if ($state === 'receipt' && is_array($receipt) && ($receipt['operation'] ?? null) === $identity
                && ($receipt['action'] ?? null) === $action && ($receipt['target'] ?? null) === $target) {
                return ValidatedData::object($receipt);
            }
        }

        return 'unknown';
    }
}

<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use Throwable;

/**
 * The bytes of a Node's Caddyfile, read by ranges as signed `file.read` orders with `content` (feature `file.read_content`,
 * docs/reference/executor.md#signed-reads): a reply holds at most 64 KiB, and a live Caddyfile can hold more. Every range must
 * report the digest of one whole file, and the joined bytes must hold it. A range from another file (a writer replaced it between
 * two ranges) reads the file again from its start, until `$deadline`; a lost reply sends its range again.
 */
final readonly class CaddyfileContentRead
{
    public const string Feature = 'file.read_content';

    /** The largest range one read answers, so its base64 fits a reply. */
    public const int RangeBytes = 32_768;

    /** One read's budget on the bus. */
    private const float SendSeconds = 4.0;

    /** The pause before the executor's report is asked again. */
    private const int ReportPauseMicroseconds = 500_000;

    public function __construct(private NodeReadBus $reads) {}

    /**
     * Whether the Node's executor reads a file's content, by its report read on a connection of its own. A report the bus does not
     * answer, or none under five minutes old, is asked again until `$deadline`: it says nothing about the feature, so it never
     * stands for a Node without it. Still unreadable then, it refuses as an unread Caddyfile does (`route.withdraw_failed`).
     */
    public function available(int $node, float $deadline): bool
    {
        $now = static fn (): float => hrtime(true) / 1e9;
        while (true) {
            $features = $this->reads->features($node, min($deadline, $now() + self::SendSeconds));
            if ($features !== null) {
                return in_array(self::Feature, $features, true);
            }
            if ($now() + self::ReportPauseMicroseconds / 1e6 >= $deadline) {
                throw new EngineStepRefusal('route.withdraw_failed', "The executor report of Node {$node} could not be read.");
            }
            usleep(self::ReportPauseMicroseconds);
        }
    }

    /**
     * The Caddyfile's whole bytes and their digest, or `absent` when nothing is at the path. The executor answers content only of
     * a plain file: a link, folder or any other kind in its place fails `file.read_failed`, which refuses as main's withdrawal
     * failed to read the site (`route.withdraw_failed`), as does a refused order (`host.input_invalid`) or an answer in another
     * shape.
     *
     * @return array{kind: string, sha256: ?string, content: ?string}
     */
    public function read(int $node, float $deadline, string $path = RouteWithdrawalSteps::Caddyfile): array
    {
        $now = static fn (): float => hrtime(true) / 1e9;
        $signer = ExecutorOrderSigner::fromConfig();
        $content = '';
        $digest = null;
        while ($now() < $deadline) {
            $offset = strlen($content);
            // Each range is its own request: its order lives as long as its own send, never the whole read's budget.
            $budget = min(self::SendSeconds, $deadline - $now());
            try {
                $order = $signer->signRead($node, 'file.read', (string) $node, ['path' => $path,
                    'content' => ['offset' => $offset, 'length' => self::RangeBytes]], (int) ceil($budget * 1000));
                $line = $this->reads->read($node, $order, $now() + $budget);
            } catch (Throwable) {
                continue; // A lost connection is a lost reply: the range goes again.
            }
            if ($line === null) {
                continue;
            }
            if (($line['status'] ?? null) !== 'output') {
                $code = is_string($line['code'] ?? null) ? $line['code'] : (is_string($line['reason'] ?? null) ? $line['reason'] : 'no answer');
                throw new EngineStepRefusal('route.withdraw_failed', "The Caddyfile on Node {$node} could not be read.", "The Caddyfile on Node {$node} could not be read: {$code}.");
            }
            $read = is_string($line['stdout'] ?? null) ? json_decode($line['stdout'], true) : null;
            if (is_array($read) && ($read['state'] ?? null) === 'absent') {
                return ['kind' => 'absent', 'sha256' => null, 'content' => null];
            }
            $range = is_array($read) && is_array($read['content'] ?? null) ? $read['content'] : [];
            $bytes = is_string($range['base64'] ?? null) ? base64_decode($range['base64'], true) : false;
            if (! is_array($read) || ($read['state'] ?? null) !== 'present' || ($read['type'] ?? null) !== 'file' || ! is_string($read['sha256'] ?? null)
                || ! is_int($read['size'] ?? null) || $bytes === false || ($range['offset'] ?? null) !== $offset || ($range['length'] ?? null) !== strlen($bytes)) {
                break;
            }
            if ($digest !== null && $read['sha256'] !== $digest) {
                // Another writer replaced the file since the first range: read the new one from its start.
                [$content, $digest] = ['', null];

                continue;
            }
            $digest = $read['sha256'];
            $content .= $bytes;
            if (strlen($content) >= $read['size'] || $bytes === '') {
                if (strlen($content) === $read['size'] && hash('sha256', $content) === $digest) {
                    return ['kind' => 'file', 'sha256' => $digest, 'content' => $content];
                }
                [$content, $digest] = ['', null];
            }
        }

        throw new EngineStepRefusal('route.withdraw_failed', "The Caddyfile on Node {$node} could not be read whole.");
    }
}

<?php

declare(strict_types=1);

namespace App\Infrastructure\Caddy\Build;

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Sleep;

/**
 * Builds and pushes one Node's whole Caddyfile (ADR 0141). A caller commits its state change first
 * and never calls this inside a database transaction, so a concurrent build on the same Node reads
 * the change and a rollback never leaves a pushed site without a record.
 *
 * The push is one `route.caddy_converge` Operation ({@see NodeCaddyPublicationAdmission}): the Rust plan on the
 * executor (`config.apply` with its staged Caddy publication) where the Route family runs in Rust, else the native Route
 * publication. Both render this same file, validate it and replace it only when it is valid; the build waits for that
 * Operation. The frozen agent has no publish command. A refused admission or a failed Operation is a build failure that changed nothing on the Node; an Operation
 * still running when the wait ends is {@see NodeCaddyBuildPending}.
 */
final readonly class NodeCaddyBuilder implements NodeCaddyBuilds
{
    /** How long a build waits for its publication: the Operation's own publish budget and a margin. */
    public const int WaitSeconds = 240;

    private const int PollMilliseconds = 500;

    public function __construct(
        private NodeCaddyfileRenderer $renderer,
        private NodeCaddyBuildLock $lock,
        private NodeCaddyTransport $transport,
        private NodeCaddyPublicationAdmission $publication,
    ) {}

    public function build(Node $node): NodeCaddyBuildResult
    {
        return $this->lock->run($node->id, $node->name, function () use ($node): NodeCaddyBuildResult {
            // Stored state is read only once the lock is held, so the last build reflects the last commit.
            $current = Node::query()->find($node->id);

            if (! $current instanceof Node) {
                throw new NodeCaddyBuildException($node->name, 'render', 'The Node no longer exists.');
            }

            $caddyfile = $this->renderer->render($current);

            if (! $caddyfile->buildable()) {
                throw new NodeCaddyBuildException($current->name, 'render', implode(' ', $caddyfile->problems));
            }

            $deadline = app(CommandDeadline::class);
            if ($deadline->isBounded() && $this->liveRevision($current, $caddyfile)) {
                return NodeCaddyBuildResult::Unchanged;
            }

            try {
                $id = $this->publication->admit($current, 'Node Caddy build', 'gateway');
            } catch (ResourceOperationException $exception) {
                if ($deadline->isBounded() && $deadline->causedTimeout($exception)) {
                    throw $exception;
                }

                throw new NodeCaddyBuildException($current->name, 'admission', $exception->errorCode.': '.$exception->getMessage());
            }

            return $this->outcome($current, $id);
        });
    }

    private function liveRevision(Node $node, NodeCaddyfile $caddyfile): bool
    {
        $latest = Operation::query()->where('kind', 'route.caddy_converge')->where('node_id', $node->id)->latest('id')->first();
        if (! $latest instanceof Operation) {
            return false;
        }

        if (! $latest->status->terminal()) {
            $this->outcome($node, $latest->id);
            $latest->refresh();
            $caddyfile = $this->renderer->render($node->refresh());
            if (! $caddyfile->buildable()) {
                throw new NodeCaddyBuildException($node->name, 'render', implode(' ', $caddyfile->problems));
            }
        }

        return $latest->status === OperationStatus::Succeeded
            && ($latest->result['version'] ?? null) === $caddyfile->version
            && app(NodeCaddyLiveReader::class)->read($node) === $caddyfile->content;
    }

    private function outcome(Node $node, int $id): NodeCaddyBuildResult
    {
        $deadline = now()->addSeconds(self::WaitSeconds);
        $command = app(CommandDeadline::class);
        while (true) {
            $operation = Operation::query()->find($id);
            if ($operation instanceof Operation && $operation->status->terminal()) {
                if ($operation->status !== OperationStatus::Succeeded) {
                    throw new NodeCaddyBuildException($node->name, 'publish',
                        "Caddy publication Operation [{$id}] {$operation->status->value}: ".($operation->error_code ?? 'operation.'.$operation->status->value).'.');
                }

                return ($operation->result['result'] ?? null) === 'unchanged' ? NodeCaddyBuildResult::Unchanged : NodeCaddyBuildResult::Published;
            }
            // Queued behind a Route write's hold on the Node: it renders when it starts, so the build returns now and frees its locks.
            if ($operation instanceof Operation && RoutePublicationHolds::waitsForNodes($operation)) {
                throw new NodeCaddyBuildPending($node->name, $id);
            }
            if (now()->greaterThanOrEqualTo($deadline)) {
                throw new NodeCaddyBuildPending($node->name, $id);
            }
            $poll = $command->isBounded()
                ? (int) floor($command->cap(self::PollMilliseconds / 1000) * 1000)
                : self::PollMilliseconds;
            Sleep::for($poll)->milliseconds();
        }
    }

    public function checkListenAddresses(Node $node): void
    {
        $caddyfile = $this->renderer->render($node);

        if (! $caddyfile->buildable()) {
            throw new NodeCaddyBuildException($node->name, 'render', implode(' ', $caddyfile->problems));
        }

        if ($caddyfile->listenAddresses === []) {
            return;
        }

        $this->transport->run($node, 'caddy.check-addresses', ['listen_addresses' => $caddyfile->listenAddresses]);
    }
}

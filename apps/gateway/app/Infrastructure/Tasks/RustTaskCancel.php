<?php

declare(strict_types=1);

namespace App\Infrastructure\Tasks;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskCancelIntent;
use App\Domain\Tasks\TaskExecutionLock;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Support\Facades\DB;
use PDO;

final readonly class RustTaskCancel
{
    public function __construct(
        private OperationIdempotency $keys,
        private TaskExecutionLock $execution,
        private RustTaskCancelEffects $effects,
    ) {}

    public function admit(Task $group, string $caller, ?string $requestId, ?string $peer): ?Operation
    {
        $socket = config()->string('task_cancel.rust_socket');
        if ($socket === '' || $peer === null || $requestId === null || $this->keys->kind !== 'tasks.cancel'
            || $this->keys->key === null || $this->keys->fingerprint === null || $this->keys->parent('tasks.cancel') !== null
            || ! $this->execution instanceof NativeTaskExecutionLock || ! extension_loaded('sockets')) {
            return null;
        }
        $node = TaskCancelIntent::gatewayNode();
        if ($node === null) {
            return null;
        }
        $store = $this->store();
        $qualification = file_get_contents(resource_path('tasks/cancel-qualification.sql'));
        if ($store === null || $qualification === false
            || ! in_array(DB::scalar($qualification, [$group->id, $group->project_id], false), [1, '1'], true)) {
            return null;
        }
        $version = OperationVersions::admit('tasks.cancel');
        if ($version !== 1) {
            return null;
        }

        $answer = $this->exchange($socket, $this->execution, $group->id, [
            'group_id' => $group->id, 'project_id' => $group->project_id, 'node_id' => $node, 'version' => $version,
            'caller' => $caller, 'request_id' => $requestId, 'peer' => $peer,
            'key' => $this->keys->key, 'fingerprint' => $this->keys->fingerprint, 'store' => $store,
        ]);
        // No writer answered the connect, so nothing was sent: PHP records this cancel itself.
        if ($answer === null) {
            return null;
        }
        $outcome = $answer['outcome'] ?? null;
        $id = $answer['id'] ?? null;
        if ($outcome === 'idempotency_conflict') {
            throw new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409);
        }
        if ($outcome === 'version_deprecated') {
            throw OperationVersions::deprecated();
        }
        if ($outcome === 'scope_changed') {
            throw new ResourceOperationException('operation.target_busy', 'Task cancellation admission changed.', 409);
        }
        if (! in_array($outcome, ['created', 'replay'], true) || ! is_int($id) || $store !== $this->store()) {
            throw $this->unavailable();
        }
        $receipt = $this->keys->replay('tasks.cancel');
        if ($receipt?->id !== $id) {
            throw $this->unavailable();
        }
        if ($outcome === 'created') {
            $this->effects->claim($group->id, $id);
        }

        return $receipt;
    }

    /**
     * Null when no writer accepted the connection (the worker is not serving, or the socket is gone): nothing was sent. Any failure
     * after that is unavailable, because the writer may have recorded the cancel.
     *
     * @param  array<string,mixed>  $input
     * @return array<string,mixed>|null
     */
    private function exchange(string $path, NativeTaskExecutionLock $execution, int $group, array $input): ?array
    {
        $socket = socket_create(AF_UNIX, SOCK_STREAM, 0);
        if ($socket === false) {
            return null;
        }
        try {
            $frame = json_encode($input, JSON_THROW_ON_ERROR)."\n";
            if (! socket_set_option($socket, SOL_SOCKET, SO_SNDTIMEO, ['sec' => 2, 'usec' => 0])
                || ! socket_set_option($socket, SOL_SOCKET, SO_RCVTIMEO, ['sec' => 8, 'usec' => 0])
                || ! @socket_connect($socket, $path)) {
                return null;
            }
            if (@socket_sendmsg($socket, ['iov' => ['L'], 'control' => [
                ['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$execution->share($group)]],
            ]]) !== 1 || @socket_write($socket, $frame) !== strlen($frame)) {
                throw $this->unavailable();
            }
            $reply = '';
            while (strlen($reply) < 4096 && ! str_ends_with($reply, "\n")) {
                $part = @socket_read($socket, 4096 - strlen($reply));
                if ($part === false || $part === '') {
                    throw $this->unavailable();
                }
                $reply .= $part;
            }
            $answer = json_decode($reply, true);

            if (! str_ends_with($reply, "\n") || ! is_array($answer)) {
                throw $this->unavailable();
            }

            return ['outcome' => $answer['outcome'] ?? null, 'id' => $answer['id'] ?? null];
        } finally {
            socket_close($socket);
        }
    }

    /** @return array{device:string,inode:string}|null */
    private function store(): ?array
    {
        $configured = config()->string('task_cancel.rust_store');
        $db = DB::connection();
        if ($db->getDriverName() !== 'sqlite' || $db->transactionLevel() !== 0) {
            return null;
        }
        $pdo = $db->getPdo();
        $path = $db->getDatabaseName();
        if ($pdo->inTransaction() || ! str_starts_with($path, '/') || realpath($path) !== $path || ! is_file($path)) {
            return null;
        }
        // Without a configured pin, the database file this process has open names it; every check below still holds.
        clearstatcache(true, $path);
        $current = @stat($path);
        $pin = explode(':', $configured !== '' ? $configured : ($current === false ? '' : $current['dev'].':'.$current['ino']));
        if (count($pin) !== 2) {
            return null;
        }
        $statement = $pdo->query('PRAGMA database_list');
        $main = $statement === false ? false : $statement->fetch(PDO::FETCH_ASSOC);
        if (($main['name'] ?? null) !== 'main' || ($main['file'] ?? null) !== $path) {
            return null;
        }

        $opened = false;
        foreach (glob('/proc/self/fd/*') ?: [] as $descriptor) {
            $target = @readlink($descriptor);
            if ($target === $path.' (deleted)') {
                return null;
            }
            if ($target !== $path) {
                continue;
            }
            clearstatcache(true, $descriptor);
            $stat = @stat($descriptor);
            if ($stat === false || [(string) $stat['dev'], (string) $stat['ino']] !== $pin) {
                return null;
            }
            $info = @file_get_contents('/proc/self/fdinfo/'.basename($descriptor));
            $opened = $opened || (is_string($info) && preg_match('/^flags:\s+[0-7]*2$/m', $info) === 1);
        }
        clearstatcache(true, $path);
        $stat = @stat($path);

        return $opened && $stat !== false && [(string) $stat['dev'], (string) $stat['ino']] === $pin
            ? ['device' => $pin[0], 'inode' => $pin[1]] : null;
    }

    private function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('tasks.cancel_writer_unavailable', 'Task cancellation receipt is unavailable. Retry with the same Idempotency-Key.', 503);
    }
}

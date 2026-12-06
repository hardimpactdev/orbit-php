<?php

declare(strict_types=1);

namespace App\Infrastructure\Database;

use App\Infrastructure\Processes\CommandDeadline;
use Closure;
use Illuminate\Container\Attributes\Singleton;
use Illuminate\Database\SQLiteConnection;
use Illuminate\Support\Facades\DB;
use PDO;
use WeakMap;

#[Singleton]
final class SqliteCommandDeadline
{
    /** @var WeakMap<SQLiteConnection, true> */
    private WeakMap $connections;

    /** @var WeakMap<SQLiteConnection, int> */
    private WeakMap $timeouts;

    public function __construct(private readonly CommandDeadline $deadline)
    {
        $this->connections = new WeakMap;
        $this->timeouts = new WeakMap;
    }

    /** @return Closure(): void */
    public function start(): Closure
    {
        $connection = DB::connection();
        if (! $connection instanceof SQLiteConnection) {
            return static function (): void {};
        }

        $pdo = $connection->getPdo();
        $previous = $this->timeout($pdo);
        $outer = $this->timeouts[$connection] ?? null;
        $this->timeouts[$connection] = $outer ?? $previous;
        if (! isset($this->connections[$connection])) {
            $connection->beforeStartingTransaction(fn () => $this->cap($connection));
            $connection->beforeExecuting(fn () => $this->cap($connection));
            $this->connections[$connection] = true;
        }

        return function () use ($connection, $pdo, $previous, $outer): void {
            $pdo->exec('PRAGMA busy_timeout = '.$previous);
            if ($outer === null) {
                unset($this->timeouts[$connection]);
            } else {
                $this->timeouts[$connection] = $outer;
            }
        };
    }

    private function cap(SQLiteConnection $connection): void
    {
        if (isset($this->timeouts[$connection])) {
            $ms = (int) floor($this->deadline->cap(PHP_INT_MAX) * 1000);
            $connection->getPdo()->exec('PRAGMA busy_timeout = '.min($ms, $this->timeouts[$connection]));
        }
    }

    private function timeout(PDO $pdo): int
    {
        $statement = $pdo->query('PRAGMA busy_timeout');

        return $statement === false ? 0 : (int) $statement->fetchColumn();
    }
}

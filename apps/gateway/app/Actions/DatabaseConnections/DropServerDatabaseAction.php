<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Actions\DatabaseServers\RecordDatabaseOperationAction;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseDestroySafety;
use App\Domain\DatabaseServers\DatabaseStatements;
use App\Domain\DatabaseServers\DatabaseUserPrivileges;
use App\Domain\DatabaseServers\PostgresTestDatabases;
use App\Domain\DatabaseServers\PreparedDatabaseOperation;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\DatabaseUser;
use App\Models\Node;
use App\Support\ValidatedData;

/** Admission records identities only. Swamp owns every probe, statement and effect. */
final readonly class DropServerDatabaseAction
{
    public function __construct(private RecordDatabaseOperationAction $operations, private DatabaseUserPrivileges $privileges) {}

    /** @param list<DatabaseConnection> $connections
     * @return list<PreparedDatabaseOperation>
     */
    public function prepareMany(array $connections, ?int $ownerInstanceId = null): array
    {
        $prepared = [];
        foreach ($this->snapshots($connections, $ownerInstanceId) as $snapshot) {
            app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail($snapshot['node_id']));
            // The run reads the admin password from the server's own vault key (R3), so the intent records none.
            $input = $snapshot['input'];
            $input['statements'] = app(DatabaseStatements::class)->destroy(DatabaseDriver::from(ValidatedData::string($input['driver'])),
                ValidatedData::stringList($input['databases']), ValidatedData::stringList($input['users']));
            $prepared[] = $this->operations->prepare('database.destroy', 'database_server', $snapshot['server_id'], $snapshot['node_id'],
                ['connection_ids' => $snapshot['connection_ids'], ...$input], [], ['delete_connections' => $snapshot['connection_ids']]);
        }

        return $prepared;
    }

    /** Protected snapshots also compose into an Instance's single native DAG.
     * @param  list<DatabaseConnection>  $connections
     * @param  list<int>  $ownerInstanceIds
     * @return list<array{server_id:int,node_id:int,connection_ids:list<int>,input:array<string,mixed>}>
     */
    public function snapshots(array $connections, ?int $ownerInstanceId = null, array $ownerInstanceIds = []): array
    {
        $ownerInstanceIds = $ownerInstanceIds === [] && $ownerInstanceId !== null ? [$ownerInstanceId] : $ownerInstanceIds;
        $groups = [];
        $safety = app(DatabaseDestroySafety::class);
        $ids = array_map(static fn (DatabaseConnection $connection): int => $connection->id, $connections);
        foreach ($connections as $connection) {
            $server = $connection->server;
            if (! $server instanceof DatabaseServer) {
                throw new ResourceOperationException('database.server_required', 'Only managed databases have a remote drop.', 422);
            }
            $safety->assertAcceptsRemoval($server);
            $safety->assertOwnsConnection($connection);
            if ($ownerInstanceIds !== [] && ! in_array($connection->owner_instance_id, $ownerInstanceIds, true)) {
                throw new ResourceOperationException('database.ownership_unproven', 'The connection belongs to another Instance.', 409);
            }
            if ($connection->targets()->whereNotIn('instance_id', $ownerInstanceIds)->exists()) {
                throw new ResourceOperationException('database.connection_attached', 'Detach the connection before removal.', 409);
            }
            $redis = $server->driver === DatabaseDriver::Redis;
            $names = $redis || $connection->database === null ? [] : [$connection->database];
            $prefix = ! $redis ? $connection->test_database : null;
            if (! $redis) {
                $safety->assertNames($names, $prefix === null ? [] : [$prefix]);
            }
            // The plan comes from the records: the test database and its recorded pool go by name on both SQL servers.
            if (! $redis) {
                $names = [...$names, ...app(PostgresTestDatabases::class)->recordedNames($connection)];
            }
            $safety->assertNames($names);
            $groups[$server->id] ??= ['server' => $server, 'connection_ids' => [], 'names' => [], 'users' => [], 'owners' => []];
            $group = &$groups[$server->id];
            $group['connection_ids'][] = $connection->id;
            $group['names'] = [...$group['names'], ...$names];
            foreach ($names as $name) {
                $owner = $connection->username ?? '';
                if (isset($group['owners'][$name]) && $group['owners'][$name] !== $owner) {
                    throw new ResourceOperationException('database.ownership_unproven', 'The database has conflicting recorded owners.', 409);
                }
                $group['owners'][$name] = $owner;
            }
            $group['users'] = [...$group['users'], ...$this->unsharedUsers($connection, $ids)];
            unset($group);
        }

        return array_values(array_map(static function (array $group): array {
            $server = $group['server'];

            return ['server_id' => $server->id, 'node_id' => $server->node_id, 'connection_ids' => $group['connection_ids'],
                'input' => ['driver' => $server->driver->value,
                    'container' => $server->process === null ? null : app(DockerProcessRenderer::class)->containerName($server->process),
                    'host' => $server->node->wireguard_ip, 'port' => $server->port, 'default_open' => $server->default_open,
                    'databases' => array_values(array_unique($group['names'])), 'users' => array_values(array_unique($group['users'])),
                    'owners' => (object) $group['owners']]];
        }, $groups));
    }

    /** @param list<int> $removingIds
     * @return list<string>
     */
    private function unsharedUsers(DatabaseConnection $connection, array $removingIds): array
    {
        $users = $this->usernames($connection);
        foreach (DatabaseConnection::query()->with('users')->where('database_server_id', $connection->database_server_id)->whereNotIn('id', $removingIds)->get() as $other) {
            $users = array_diff($users, $this->usernames($other));
        }

        // The server's admin login and system roles are never a connection's to drop, even when an old record names one.
        $driver = $connection->server?->driver;

        return array_values(array_filter(array_diff(array_unique($users), ['', 'default']),
            fn (string $user): bool => $driver === null || ! $this->privileges->reserved($driver, $user)));
    }

    /** @return list<string> */
    private function usernames(DatabaseConnection $connection): array
    {
        return [...($connection->username === null ? [] : [$connection->username]), ...$connection->users->map(static fn (DatabaseUser $user): string => $user->username)->values()->all()];
    }
}

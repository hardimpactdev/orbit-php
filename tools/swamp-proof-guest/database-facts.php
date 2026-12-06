<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `database_facts`).
//
// Reads what a managed PostgreSQL or MySQL server really holds, over its published WireGuard endpoint, with the credentials the
// Gateway stores. One JSON document on stdin:
//
//   {"slug": "<connection slug>"}                                   a recorded connection: its owner, databases and grants, and
//                                                                   the owner's own login with its stored credential
//   {"server": "<server slug>", "names": ["<name>", ...]}          whether a database or owner of each name exists
//   {"operation": <id>}                                             who ran one Operation: its kind, status, engine owner, the
//                                                                   actions and count of its engine steps, the engine step that
//                                                                   failed (its plan name) and its lock key, read from the
//                                                                   Gateway's own record (the API reply has no state), and the
//                                                                   name of the Node it ran on
//   {"operation": <id>, "absent": "<text>"}                         the same, and whether that text is absent from the Operation's
//                                                                   input, state and result and from its engine step rows
//   {"tables": "<connection slug>"}                                 the tables and views in the connection's database (PostgreSQL:
//                                                                   outside the system schemas, schema-qualified unless public) and the row
//                                                                   count of each table, read with the server's admin login
//   {"plant": {"server": "<slug>", "database": "<name>"}}           a database of that name owned by the admin login: someone
//                                                                   else's name on the server
//   {"plant": {"legacy": {"server", "slug", "instance_id", "database", "test_database", "test_processes", "username"}}}
//                                                                   a PostgreSQL connection as the Swamp path recorded it: an
//                                                                   untagged owner with a password, its primary database, the
//                                                                   connection and owner records, and its succeeded
//                                                                   database.create Operation in PHP's shape
//   {"plant": {"role": {"server", "name"}}}                         someone else's plain login of that name, with a password this
//                                                                   program keeps in a private temporary file
//   {"plant": {"role": {"server", "name", "host"}}}                 the same, as a MySQL account at another host than '%'
//   {"server": "<slug>", "role_login": "<name>"}                   whether that planted login still works with its own password
//   {"plant": {"alter": {"server", "role", "attribute"}}}           an outside change to a role Orbit made: PostgreSQL CREATEDB
//   {"plant": {"grant": {"server", "database", "role"}}}            someone else's database that grants CONNECT to a role: a use
//                                                                   of the role outside its own databases
//   {"plant": {"revoke": {"server", "database", "role"}}}           takes that grant back
//   {"plant": {"user": {"slug", "name", "replication",              an extra user of a recorded PostgreSQL connection as the Swamp
//                       "recorded_replication"}}}                   path made it: a login role (REPLICATION when asked) with CONNECT,
//                                                                   and its database_users row (replication as recorded)
//   {"plant": {"valkey": {"server", "slug"}}}                       a Valkey connection record on a Valkey server record, as the
//                                                                   Swamp path recorded it (no Node work)
//   {"plant": {"external": {"server", "name", "password"}}}       someone else's database outside Orbit: a login of that name with
//                                                                   the case's password, owning a database of the same name with
//                                                                   one table `items` of two rows; answers the host and port a
//                                                                   caller registers (any earlier plant of the name is replaced)
//   {"plant": {"record": {"slug", "driver", "status"}}}             a Database server record on app-dev with no Process, in the
//                                                                   given status (a refusal's target; nothing runs on it)
//   {"recipient": {"node": "<name>"}}                               the executor database recipient key recorded on that Node
//   {"recipient": {"node": "<name>", "set": <key or null>}}         replaces it (a case without the key, and its cleanup), and
//                                                                   answers the key it held before
//
// One JSON line on stdout. No password leaves this program: it prints facts only.
use App\Infrastructure\Engine\EngineBus;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

const WRONG_PASSWORD = 'orbit-proof-wrong-password';

$result = match (true) {
    isset($input['plant']) => plant($input['plant']),
    isset($input['role_login']) => roleLogin((string) $input['server'], (string) $input['role_login']),
    isset($input['recipient']) => recipient($input['recipient']),
    isset($input['transient_recipient']) => transientRecipient((string) $input['transient_recipient']),
    isset($input['operation']) => operation((int) $input['operation'], $input['absent'] ?? null),
    isset($input['tables']) => tables((string) $input['tables']),
    isset($input['slug']) => connection((string) $input['slug']),
    default => names((string) $input['server'], $input['names']),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

function plant(array $plant): array
{
    if (isset($plant['record'])) {
        $record = $plant['record'];
        if (preg_match('/\Aproof-[a-z0-9-]{1,40}\z/D', (string) $record['slug']) !== 1
            || ! in_array($record['driver'], ['pgsql', 'mysql', 'redis'], true) || ! in_array($record['status'], ['provisioning', 'failed', 'active'], true)) {
            throw new InvalidArgumentException('a planted server record is proof-<name>, a known driver, provisioning, failed or active');
        }
        $node = DB::table('nodes')->where('name', 'app-dev')->value('id');
        $id = DB::table('database_servers')->insertGetId(['slug' => $record['slug'], 'node_id' => $node, 'driver' => $record['driver'],
            'tag' => ['pgsql' => '18', 'mysql' => '8.4', 'redis' => '8.1'][$record['driver']],
            'port' => ['pgsql' => 15432, 'mysql' => 13306, 'redis' => 16379][$record['driver']],
            'root_password' => Crypt::encryptString(bin2hex(random_bytes(16))), 'status' => $record['status'],
            'created_at' => now(), 'updated_at' => now()]);

        return ['planted' => 'record', 'id' => $id];
    }
    if (isset($plant['legacy'])) {
        return legacy($plant['legacy']);
    }
    if (isset($plant['role'])) {
        return plantRole((string) $plant['role']['server'], (string) $plant['role']['name'], $plant['role']['host'] ?? null);
    }
    if (isset($plant['alter'])) {
        return alterRole($plant['alter']);
    }
    if (isset($plant['grant']) || isset($plant['revoke'])) {
        return grantConnect($plant['grant'] ?? $plant['revoke'], isset($plant['grant']));
    }
    if (isset($plant['user'])) {
        return extraUser($plant['user']);
    }
    if (isset($plant['valkey'])) {
        return valkeyConnection($plant['valkey']);
    }
    if (isset($plant['external'])) {
        return external($plant['external']);
    }
    if (preg_match('/\A[a-z0-9_]{1,63}\z/D', (string) $plant['database']) !== 1) {
        throw new InvalidArgumentException('a planted database is one lower-case identifier');
    }
    $server = server((string) $plant['server']);
    admin($server)->exec($server->driver === 'pgsql' ? "CREATE DATABASE \"{$plant['database']}\"" : "CREATE DATABASE `{$plant['database']}`");

    return ['planted' => 'database', 'database' => $plant['database']];
}

/** A pre-executor connection: Orbit's old batch made the owner without a creation attempt and only the primary database. */
function legacy(array $legacy): array
{
    foreach (['database', 'test_database', 'username'] as $key) {
        if (preg_match('/\A[a-z0-9_]{1,63}\z/D', (string) $legacy[$key]) !== 1) {
            throw new InvalidArgumentException("a legacy {$key} is one lower-case identifier");
        }
    }
    $server = server((string) $legacy['server']);
    if ($server->driver !== 'pgsql') {
        throw new InvalidArgumentException('a legacy connection is on a PostgreSQL server');
    }
    $password = bin2hex(random_bytes(20));
    $admin = admin($server);
    $admin->exec("CREATE ROLE \"{$legacy['username']}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD '{$password}'");
    $admin->exec("CREATE DATABASE \"{$legacy['database']}\" OWNER \"{$legacy['username']}\"");
    $record = DB::table('database_servers')->where('slug', $legacy['server'])->first(['id', 'node_id', 'port']);
    $host = DB::table('nodes')->where('id', $record->node_id)->value('wireguard_ip');
    $id = DB::table('database_connections')->insertGetId(['slug' => $legacy['slug'], 'driver' => 'pgsql', 'node_id' => $record->node_id,
        'database_server_id' => $record->id, 'owner_instance_id' => (int) $legacy['instance_id'], 'host' => $host, 'port' => $record->port,
        'database' => $legacy['database'], 'test_database' => $legacy['test_database'], 'test_processes' => (int) $legacy['test_processes'],
        'username' => $legacy['username'], 'password' => Crypt::encryptString($password), 'created_at' => now(), 'updated_at' => now()]);
    DB::table('database_users')->insert(['database_connection_id' => $id, 'username' => $legacy['username'],
        'privileges' => "DATA WRITE ON \"{$legacy['database']}\"", 'created_by' => 'gateway', 'created_at' => now(), 'updated_at' => now()]);
    // The create as PHP and Swamp recorded it: no creation attempt and no engine fields.
    DB::table('operations')->insert(['operation_version' => 1, 'kind' => 'database.create', 'target_type' => 'database_server',
        'target_id' => $record->id, 'node_id' => $record->node_id, 'status' => 'succeeded', 'sequence' => 1, 'attempts' => 1,
        'triggered_by' => 'operator', 'state' => '[]', 'result' => json_encode(['backend' => 'active']),
        'input' => json_encode(['connection_id' => $id, 'server_id' => $record->id, 'driver' => 'pgsql']),
        'started_at' => now(), 'finished_at' => now(), 'created_at' => now(), 'updated_at' => now()]);

    return ['planted' => 'legacy', 'id' => $id];
}

function roleFile(string $server, string $name): string
{
    if (preg_match('/\A[a-z0-9_]{1,32}\z/D', $name) !== 1 || preg_match('/\A[a-z0-9-]{1,63}\z/D', $server) !== 1) {
        throw new InvalidArgumentException('a planted role is one lower-case identifier on a known server');
    }

    return sys_get_temp_dir()."/orbit-proof-role-{$server}-{$name}";
}

/** Someone else's plain login: Orbit did not make it, so no create may take it over. MySQL takes another host on request. */
function plantRole(string $slug, string $name, ?string $host = null): array
{
    $server = server($slug);
    if ($host !== null && ($server->driver !== 'mysql' || preg_match('/\A[a-z0-9.]{1,60}\z/D', $host) !== 1 || $host === '%')) {
        throw new InvalidArgumentException('a planted role host is a plain MySQL host other than %');
    }
    $password = bin2hex(random_bytes(20));
    admin($server)->exec($server->driver === 'pgsql'
        ? "CREATE ROLE \"{$name}\" LOGIN PASSWORD '{$password}'"
        : "CREATE USER '{$name}'@'".($host ?? '%')."' IDENTIFIED BY '{$password}'");
    if ($host !== null) {
        return ['planted' => 'role', 'name' => $name, 'host' => $host];
    }
    $file = roleFile($slug, $name);
    file_put_contents($file, $password);
    chmod($file, 0600);

    return ['planted' => 'role', 'name' => $name];
}

function identifier(mixed $value, string $what): string
{
    if (! is_string($value) || preg_match('/\A[a-z0-9_]{1,63}\z/D', $value) !== 1) {
        throw new InvalidArgumentException("a planted {$what} is one lower-case identifier");
    }

    return $value;
}

/** Someone else's database that a caller registers as external: its login, database and rows, made with the admin login. */
function external(array $external): array
{
    $server = server((string) $external['server']);
    $name = identifier($external['name'] ?? null, 'external name');
    $password = $external['password'] ?? null;
    if (! is_string($password) || preg_match('/\A[A-Za-z0-9-]{12,64}\z/D', $password) !== 1) {
        throw new InvalidArgumentException('a planted external password is 12 to 64 letters, digits or dashes');
    }
    $admin = admin($server);
    if ($server->driver === 'pgsql') {
        $admin->exec("DROP DATABASE IF EXISTS \"{$name}\" WITH (FORCE)");
        $admin->exec("DROP ROLE IF EXISTS \"{$name}\"");
        $admin->exec("CREATE ROLE \"{$name}\" LOGIN PASSWORD '{$password}'");
        $admin->exec("CREATE DATABASE \"{$name}\" OWNER \"{$name}\"");
    } else {
        $admin->exec("DROP DATABASE IF EXISTS `{$name}`");
        $admin->exec("DROP USER IF EXISTS '{$name}'@'%'");
        $admin->exec("CREATE USER '{$name}'@'%' IDENTIFIED BY '{$password}'");
        $admin->exec("CREATE DATABASE `{$name}`");
        $admin->exec("GRANT ALL ON `{$name}`.* TO '{$name}'@'%'");
    }
    $inside = pdo($server, $name, $password, $name);
    $inside->exec('CREATE TABLE items (id integer PRIMARY KEY, name varchar(20) NOT NULL)');
    $inside->exec("INSERT INTO items VALUES (1, 'outside'), (2, 'é')");

    return ['planted' => 'external', 'host' => $server->wireguard_ip, 'port' => (int) $server->port];
}

/** An outside change to a role: someone gave it a right Orbit never grants. */
function alterRole(array $alter): array
{
    $server = server((string) $alter['server']);
    $role = identifier($alter['role'], 'role');
    if ($server->driver !== 'pgsql' || ! in_array($alter['attribute'], ['CREATEDB', 'REPLICATION'], true)) {
        throw new InvalidArgumentException('a planted role change is CREATEDB or REPLICATION on PostgreSQL');
    }
    admin($server)->exec("ALTER ROLE \"{$role}\" {$alter['attribute']}");

    return ['planted' => 'alter', 'role' => $role];
}

/** Someone else's database grants CONNECT to a role (or takes it back): the role is in use outside its own databases. */
function grantConnect(array $grant, bool $give): array
{
    $server = server((string) $grant['server']);
    $database = identifier($grant['database'], 'database');
    $role = identifier($grant['role'], 'role');
    if ($server->driver !== 'pgsql') {
        throw new InvalidArgumentException('a planted grant is on PostgreSQL');
    }
    admin($server)->exec($give ? "GRANT CONNECT ON DATABASE \"{$database}\" TO \"{$role}\""
        : "REVOKE CONNECT ON DATABASE \"{$database}\" FROM \"{$role}\"");

    return ['planted' => $give ? 'grant' : 'revoke', 'role' => $role];
}

/** An extra user of a recorded PostgreSQL connection, as the Swamp database_user.create made it. */
function extraUser(array $user): array
{
    $name = identifier($user['name'], 'user');
    $record = DB::table('database_connections')->where('slug', (string) $user['slug'])->first();
    if ($record === null || $record->driver !== 'pgsql') {
        throw new InvalidArgumentException('a planted extra user belongs to a recorded PostgreSQL connection');
    }
    $server = server((string) DB::table('database_servers')->where('id', $record->database_server_id)->value('slug'));
    $password = bin2hex(random_bytes(20));
    $replication = ($user['replication'] ?? false) === true ? 'REPLICATION' : 'NOREPLICATION';
    $admin = admin($server);
    $admin->exec("CREATE ROLE \"{$name}\" LOGIN {$replication} PASSWORD '{$password}'");
    $admin->exec("GRANT CONNECT ON DATABASE \"{$record->database}\" TO \"{$name}\"");
    DB::table('database_users')->insert(['database_connection_id' => $record->id, 'username' => $name,
        'password' => Crypt::encryptString($password), 'privileges' => "READ ON \"{$record->database}\"",
        'replication' => ($user['recorded_replication'] ?? $user['replication'] ?? false) === true ? 1 : 0,
        'created_by' => 'gateway', 'created_at' => now(), 'updated_at' => now()]);

    return ['planted' => 'user', 'name' => $name];
}

/** A Valkey connection as the Swamp path recorded it, on a Valkey server record. No Node work. */
function valkeyConnection(array $valkey): array
{
    $server = DB::table('database_servers')->where('slug', (string) $valkey['server'])->first(['id', 'node_id', 'driver', 'port']);
    if ($server === null || $server->driver !== 'redis' || preg_match('/\A[a-z0-9-]{1,40}\z/D', (string) $valkey['slug']) !== 1) {
        throw new InvalidArgumentException('a planted Valkey connection is a slug on a Valkey server record');
    }
    $id = DB::table('database_connections')->insertGetId(['slug' => $valkey['slug'], 'driver' => 'redis', 'node_id' => $server->node_id,
        'database_server_id' => $server->id, 'port' => $server->port, 'database' => '0', 'username' => $valkey['slug'],
        'password' => Crypt::encryptString(bin2hex(random_bytes(16))), 'created_at' => now(), 'updated_at' => now()]);

    return ['planted' => 'valkey', 'id' => $id];
}

function roleLogin(string $slug, string $name): array
{
    $server = server($slug);
    $password = (string) file_get_contents(roleFile($slug, $name));
    $database = $server->driver === 'pgsql' ? 'postgres' : '';

    return ['role_login' => login($server, $name, $password, $database)];
}

/** The public half only: the private half never leaves its Node. */
function recipient(array $request): array
{
    $node = DB::table('nodes')->where('name', (string) $request['node'])->first(['id', 'executor_database_recipient']);
    if ($node === null) {
        throw new RuntimeException("no Node {$request['node']}");
    }
    if (array_key_exists('set', $request)) {
        $set = $request['set'];
        if ($set !== null && (! is_string($set) || preg_match('/\A[A-Za-z0-9+\/]{43}=\z/D', $set) !== 1)) {
            throw new InvalidArgumentException('a recipient is a base64 X25519 public key or null');
        }
        DB::table('nodes')->where('id', $node->id)->update(['executor_database_recipient' => $set]);
    }

    return ['recipient' => $node->executor_database_recipient];
}

/**
 * Whether the Gateway records the Node's transient recipient (docs/reference/executor.md#the-transient-recipient-key), and whether the
 * Node's executor reports that recipient's digest and the Gateway's own catalogue digest. The public half only.
 */
function transientRecipient(string $name): array
{
    $node = DB::table('nodes')->where('name', $name)->first(['id', 'executor_transient_recipient']);
    if ($node === null) {
        throw new RuntimeException("no Node {$name}");
    }
    $recorded = is_string($node->executor_transient_recipient) ? base64_decode($node->executor_transient_recipient, true) : false;
    $catalogue = hash_file('sha256', base_path('resources/agent/schedule-transient-profiles.json'));
    $bus = app(EngineBus::class);
    $reports = static fn (string $feature): bool => $bus->supportsNodePlan((int) $node->id, [], [$feature]);

    return [
        'recorded' => $recorded !== false && strlen($recorded) === SODIUM_CRYPTO_BOX_PUBLICKEYBYTES,
        'reported_recipient' => $recorded !== false && $reports('systemd.transient.exec.recipient.'.hash('sha256', $recorded)),
        'reported_catalogue' => is_string($catalogue) && $reports('systemd.transient.exec.catalogue.'.$catalogue),
    ];
}

function server(string $slug): object
{
    $server = DB::table('database_servers as s')->join('nodes as n', 'n.id', '=', 's.node_id')
        ->where('s.slug', $slug)->first(['s.id', 's.driver', 's.port', 's.root_password', 'n.wireguard_ip']);
    if ($server === null) {
        throw new RuntimeException("no database server {$slug}");
    }

    return $server;
}

function pdo(object $server, string $user, string $password, string $database): PDO
{
    $dsn = $server->driver === 'pgsql'
        ? "pgsql:host={$server->wireguard_ip};port={$server->port};dbname={$database};sslmode=prefer;connect_timeout=10"
        : "mysql:host={$server->wireguard_ip};port={$server->port};dbname={$database}";
    $options = [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_TIMEOUT => 10];
    if ($server->driver === 'mysql') {
        // A first caching_sha2_password login needs TLS; the server's own certificate is not verified.
        $options += [Pdo\Mysql::ATTR_SSL_CIPHER => 'HIGH', Pdo\Mysql::ATTR_SSL_VERIFY_SERVER_CERT => false];
    }

    return new PDO($dsn, $user, $password, $options);
}

function admin(object $server, ?string $database = null): PDO
{
    [$user, $catalog] = $server->driver === 'pgsql' ? ['postgres', 'postgres'] : ['root', 'mysql'];

    return pdo($server, $user, Crypt::decryptString($server->root_password), $database ?? $catalog);
}

function one(PDO $pdo, string $sql, array $bindings = []): ?array
{
    $statement = $pdo->prepare($sql);
    $statement->execute($bindings);
    $row = $statement->fetch(PDO::FETCH_ASSOC);

    return $row === false ? null : $row;
}

function flag(mixed $value): bool
{
    return $value === true || $value === 1 || $value === '1' || $value === 't' || $value === 'Y';
}

function owner(PDO $admin, string $driver, string $name): ?array
{
    if ($driver === 'pgsql') {
        $row = one($admin, "SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication, rolbypassrls,
            rolpassword LIKE 'SCRAM-SHA-256\$%' AS scram FROM pg_authid WHERE rolname = ?", [$name]);

        return $row === null ? null : ['login' => flag($row['rolcanlogin']), 'scram' => flag($row['scram']),
            'privileged' => flag($row['rolsuper']) || flag($row['rolcreatedb']) || flag($row['rolcreaterole'])
                || flag($row['rolreplication']) || flag($row['rolbypassrls'])];
    }
    $row = one($admin, "SELECT account_locked, authentication_string <> '' AS credential, plugin,
        Super_priv = 'Y' OR Create_user_priv = 'Y' OR Grant_priv = 'Y' AS privileged FROM mysql.user WHERE User = ? AND Host = '%'", [$name]);
    $elsewhere = (int) one($admin, "SELECT COUNT(*) AS n FROM mysql.user WHERE User = ? AND Host <> '%'", [$name])['n'];

    return $row === null && $elsewhere === 0 ? null : ['login' => $row !== null && $row['account_locked'] === 'N',
        'credential' => $row !== null && flag($row['credential']), 'plugin' => $row['plugin'] ?? null,
        'privileged' => $row !== null && flag($row['privileged']), 'other_hosts' => $elsewhere];
}

function database(PDO $admin, object $server, string $name, ?string $owner): ?array
{
    if ($server->driver === 'pgsql') {
        $row = one($admin, "SELECT pg_get_userbyid(datdba) AS owner, has_database_privilege('public', datname, 'CONNECT') AS public_connect,
            pg_encoding_to_char(encoding) AS encoding, datlocprovider::text AS provider, datlocale AS locale FROM pg_database WHERE datname = ?", [$name]);
        if ($row === null) {
            return null;
        }
        $inside = admin($server, $name);
        $schema = one($inside, "SELECT has_schema_privilege('public', 'public', 'CREATE') AS public_create"
            .($owner === null ? '' : ", has_schema_privilege(?::name, 'public', 'CREATE') AS owner_create"), $owner === null ? [] : [$owner]);

        return ['owner' => $row['owner'], 'public_connect' => flag($row['public_connect']), 'encoding' => $row['encoding'],
            'provider' => $row['provider'], 'locale' => $row['locale'], 'public_schema_create' => flag($schema['public_create']),
            'owner_schema_create' => $owner === null ? null : flag($schema['owner_create'])];
    }
    if (one($admin, 'SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?', [$name]) === null) {
        return null;
    }

    // The owner's full grant on this database, as MySQL records a database grant (`_` and `%` escaped).
    $granted = $owner !== null && one($admin, "SELECT 1 FROM mysql.db WHERE User = ? AND Host = '%' AND Db = ? AND Create_priv = 'Y'",
        [$owner, addcslashes($name, '_%')]) !== null;

    return ['exists' => true, 'owner_granted' => $granted];
}

function grants(PDO $admin, string $driver, string $owner): array
{
    if ($driver !== 'mysql') {
        return [];
    }
    $rows = $admin->query("SHOW GRANTS FOR '{$owner}'@'%'")->fetchAll(PDO::FETCH_COLUMN);

    return array_values(array_map(strval(...), $rows));
}

/** The owner's login with its stored credential, and the refusal of a wrong password: the server checks passwords over TCP. */
function login(object $server, string $user, string $password, string $database): array
{
    try {
        pdo($server, $user, WRONG_PASSWORD, $database);
        $refused = false;
    } catch (PDOException) {
        $refused = true;
    }
    try {
        $session = pdo($server, $user, $password, $database);
        $row = $server->driver === 'pgsql'
            ? one($session, 'SELECT current_user::text AS who, current_database()::text AS db')
            : one($session, 'SELECT CURRENT_USER() AS who, DATABASE() AS db');

        return ['ok' => true, 'user' => $row['who'], 'database' => $row['db'], 'wrong_password_refused' => $refused];
    } catch (PDOException $error) {
        return ['ok' => false, 'error' => $error->getCode(), 'wrong_password_refused' => $refused];
    }
}

function connection(string $slug): array
{
    $record = DB::table('database_connections')->where('slug', $slug)->first();
    if ($record === null) {
        return ['recorded' => false];
    }
    $server = DB::table('database_servers')->where('id', $record->database_server_id)->value('slug');
    $server = server((string) $server);
    $admin = admin($server);
    $names = array_filter([$record->database]);
    if ($record->test_database !== null) {
        $names[] = $record->test_database;
        foreach (range(1, (int) $record->test_processes) as $token) {
            $names[] = "{$record->test_database}_test_{$token}";
        }
    }
    $databases = [];
    foreach ($names as $name) {
        $databases[$name] = database($admin, $server, $name, $record->username);
    }
    $users = DB::table('database_users')->where('database_connection_id', $record->id)->get(['username', 'privileges']);
    $password = Crypt::decryptString($record->password);

    return ['recorded' => true, 'driver' => $record->driver, 'database' => $record->database, 'username' => $record->username,
        'host' => $record->host, 'port' => (int) $record->port, 'has_password' => $record->password !== null,
        'users' => $users->map(fn (object $user): array => (array) $user)->all(),
        'owner' => owner($admin, $server->driver, (string) $record->username), 'databases' => $databases,
        'grants' => grants($admin, $server->driver, (string) $record->username),
        'login' => login($server, (string) $record->username, $password, (string) $record->database),
        'attachment' => attachment($record, $password)];
}

/** The connection's Instance attachments, and the owner Instance's stored `DB_*` keys: values, except the password, which is only compared. */
function attachment(object $record, string $password): array
{
    $targets = DB::table('database_connection_targets')->where('database_connection_id', $record->id)
        ->orderBy('instance_id')->get(['instance_id', 'prefix', 'network'])->map(fn (object $row): array => (array) $row)->all();
    $env = [];
    if ($record->owner_instance_id !== null) {
        $rows = DB::table('instance_environment_values')->where('instance_id', $record->owner_instance_id)
            ->whereIn('env_key', ['DB_CONNECTION', 'DB_HOST', 'DB_PORT', 'DB_DATABASE', 'DB_USERNAME', 'DB_PASSWORD'])->get(['env_key', 'env_value']);
        foreach ($rows as $row) {
            $value = Crypt::decryptString($row->env_value);
            $env[$row->env_key] = $row->env_key === 'DB_PASSWORD' ? ['matches' => hash_equals($password, $value)] : $value;
        }
    }

    return ['targets' => $targets, 'env' => $env];
}

function operation(int $id, ?string $absent = null): array
{
    $row = DB::table('operations')->where('id', $id)->first(['kind', 'status', 'state', 'lock_key', 'node_id', 'input', 'result']);
    if ($row === null) {
        return ['recorded' => false];
    }
    $facts = ['node' => DB::table('nodes')->where('id', $row->node_id)->value('name')];
    if ($absent !== null) {
        $stored = json_encode([$row->input, $row->state, $row->result,
            DB::table('operation_engine_steps')->where('operation_id', $id)->get()->all()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
        $facts['absent'] = $absent !== '' && ! str_contains($stored, $absent);
    }
    $state = json_decode((string) $row->state, true) ?: [];
    $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->orderBy('id')->pluck('action')->all();
    $failed = $state['engine']['receipt_outcome']['failed_step'] ?? null;
    // node.remove: every key revocation finished before the first Hub step went out, the order its plan promises.
    $rows = DB::table('operation_engine_steps')->where('operation_id', $id)->get(['name', 'status', 'done_ms', 'first_sent_ms']);
    $keys = $rows->filter(static fn ($step): bool => str_starts_with((string) $step->name, 'revoke-key-'));
    $hub = $rows->filter(static fn ($step): bool => in_array($step->name, ['read-hub-unit', 'apply-hub-peers'], true) && $step->first_sent_ms !== null);
    $keysBeforeHub = $keys->isEmpty() || $hub->isEmpty() ? null
        : $keys->every(static fn ($step): bool => $step->status === 'done' && $step->done_ms !== null && $step->done_ms <= $hub->min('first_sent_ms'));

    return ['recorded' => true, 'kind' => $row->kind, 'status' => $row->status, 'keys_before_hub' => $keysBeforeHub,
        'engine_owner' => $state['engine']['owner'] ?? null, 'swamp_run' => isset($state['swamp_run_id']) && ! str_starts_with((string) $state['swamp_run_id'], 'engine-'),
        'actions' => array_values(array_unique($steps)), 'steps' => count($steps), 'failed_step' => is_string($failed) ? $failed : null,
        'lock_key' => $row->lock_key, ...$facts];
}

function tables(string $slug): array
{
    $record = DB::table('database_connections')->where('slug', $slug)->first();
    if ($record === null) {
        return ['recorded' => false];
    }
    $server = server((string) DB::table('database_servers')->where('id', $record->database_server_id)->value('slug'));
    $inside = admin($server, (string) $record->database);
    $rows = $server->driver === 'pgsql'
        ? $inside->query("SELECT CASE WHEN n.nspname = 'public' THEN c.relname ELSE n.nspname || '.' || c.relname END AS name, c.relkind IN ('r', 'p') AS rows FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
            AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' ORDER BY 1")->fetchAll(PDO::FETCH_ASSOC)
        : array_map(fn (array $row): array => ['name' => $row['name'], 'rows' => $row['type'] === 'BASE TABLE'],
            $inside->query("SELECT TABLE_NAME AS name, TABLE_TYPE AS type FROM information_schema.TABLES
                WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1")->fetchAll(PDO::FETCH_ASSOC));
    $counts = [];
    foreach ($rows as $row) {
        if (flag($row['rows'])) {
            $quoted = $server->driver === 'pgsql'
                ? implode('.', array_map(fn (string $part): string => '"'.str_replace('"', '""', $part).'"',
                    str_contains($row['name'], '.') ? explode('.', $row['name'], 2) : ['public', $row['name']]))
                : '`'.str_replace('`', '``', $row['name']).'`';
            $counts[$row['name']] = (int) $inside->query("SELECT COUNT(*) FROM {$quoted}")->fetchColumn();
        }
    }

    return ['tables' => array_column($rows, 'name'), 'count' => count($rows), 'rows' => $counts];
}

function names(string $slug, array $names): array
{
    $server = server($slug);
    $admin = admin($server);
    $found = [];
    foreach ($names as $name) {
        $found[$name] = ['owner' => owner($admin, $server->driver, (string) $name) !== null,
            'database' => database($admin, $server, (string) $name, null) !== null];
    }

    return ['server' => $slug, 'names' => $found];
}

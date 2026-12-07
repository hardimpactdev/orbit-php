<?php

declare(strict_types=1);

use App\Domain\Engine\EngineContent;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Routes\RouteWebRootCommands;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\OperationEngineStep;

/** The Caddy access rows RouteWebRootCommands admits for one Laravel checkout on Node 3. */
function routeAccess(): array
{
    return RouteWebRootCommands::access(3, ['user' => 'orbit', 'sites' => [
        ['checkout' => '/home/orbit/apps/shop', 'relative_root' => 'public', 'application' => '/home/orbit/apps/shop'],
    ]], (new Instance)->forceFill(['source_is_laravel' => true]));
}

/** An admitted route_create plan, in the shape NativeRouteCreatePlan builds, for a dev Route on Node 3 without Caddy access rows. */
function routePlan(array $overrides = []): array
{
    return [...[
        'route_id' => 9, 'domain' => 'shop.orbit', 'lan' => [], 'ingress_ports' => [], 'acl' => [],
        'links' => [['node_id' => 3, 'path' => '/home/orbit/apps/shop/current', 'target' => 'releases/1', 'owner' => 'orbit']],
        'php_files' => [['node_id' => 3, 'path' => '/etc/php/8.4/fpm/pool.d/orbit-scopes.conf',
            'content' => "[shop]\ngroup = __ORBIT_NODE_GROUP__\nchdir = /__ORBIT_NODE_HOME__/apps/shop\n", 'owner' => 'root']],
        'php_tests' => [['node_id' => 3, 'argv' => ['/usr/sbin/php-fpm8.4', '-t']]],
        'php_reloads' => [['node_id' => 3, 'unit' => 'php8.4-fpm.service']],
        'leaves' => [['node_id' => 3, 'scope' => 'app-instance-7', 'domain' => 'shop.orbit', 'root_hash' => str_repeat('a', 64),
            'directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef',
            'current' => '/etc/caddy/orbit-certificates/app-instance-7/current', 'target' => 'versions/0123456789abcdef', 'user' => 'orbit']],
        'caddy' => [['node_id' => 3, 'content' => "shop.orbit {\n}\n"]],
        'url_lines' => [['node_id' => 3, 'path' => '/home/orbit/apps/shop/.env', 'line' => 'APP_URL=https://shop.orbit', 'owner' => 'orbit']],
        'env_files' => [], 'probes' => [['node_id' => 3, 'address' => '10.44.0.2', 'domain' => 'shop.orbit']], 'ingress' => [], 'dns' => [], 'awake' => [],
        'leaf_indexes' => [0], 'trust' => [3], 'root_certificate' => "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
        'site_nodes' => [3], 'nodes' => ['3' => ['account' => 'orbit']],
    ], ...$overrides];
}

function routeOperation(array $plan): Operation
{
    return (new Operation)->forceFill(['id' => 41, 'kind' => 'route.create', 'input' => ['route_create' => $plan]]);
}

/** An account.read answer for a present account, as the executor records it: its primary group shares its name here. */
function routeAccount(string $user, string $home): string
{
    return json_encode(['state' => 'present', 'user' => $user, 'uid' => 1000, 'gid' => 1000, 'group' => $user, 'home' => $home], JSON_THROW_ON_ERROR);
}

/** A file.read answer for a regular file with this digest, as the executor records it. */
function routeRead(string $sha256): string
{
    return json_encode(['state' => 'present', 'type' => 'file', 'sha256' => $sha256, 'uid' => 0, 'gid' => 0, 'mode' => '0644'], JSON_THROW_ON_ERROR);
}

/** The signed reply of sign-0, the leaf then the root, and the reads of the files the writes replace. */
function routeRun(array $outputs = []): EngineRun
{
    $outputs = [...['sign-0' => "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
        'site-3-account-0' => routeAccount('orbit', '/home/orbit'),
        'site-3-read-pool-0' => routeRead(str_repeat('1', 64)), 'site-3-read-caddy' => routeRead(str_repeat('c', 64)),
        'dns-0-read-records' => routeRead(str_repeat('2', 64)), 'dns-0-read-catalog' => routeRead(str_repeat('3', 64))], ...$outputs];

    return new EngineRun(41, array_map(static fn (string $name): OperationEngineStep => (new OperationEngineStep)->forceFill(['name' => $name, 'status' => 'done',
        'output' => $outputs[$name]]), array_combine(array_keys($outputs), array_keys($outputs))), 0, null);
}

it('runs a dev Route as a request, a Gateway signature, the Node\'s host steps in route.publish_site\'s order and a Gateway probe', function (): void {
    $steps = app(RouteEngineFlow::class)->steps(routeOperation(routePlan()));

    expect(array_map(static fn ($step): array => [$step->name, $step->node, $step->action, $step->after], $steps))->toBe([
        ['site-3-account-0', 3, 'account.read', []],
        ['site-3-accounts', 0, 'account.check', ['site-3-account-0']],
        ['site-3-read-trust', 3, 'file.read', []],
        ['site-3-trustcheck', 0, 'trust.check', ['site-3-read-trust']],
        ['csr-0', 3, 'tls.ensure_csr', ['site-3-accounts', 'site-3-trustcheck']],
        ['sign-0', 0, 'certificate.sign', ['csr-0']],
        ['site-3-url-0', 3, 'dotenv.ensure', ['sign-0']],
        ['site-3-link-0', 3, 'file.ensure', ['site-3-url-0']],
        ['site-3-read-pool-0', 3, 'file.read', ['site-3-link-0']],
        ['site-3-unlink-pool-0', 3, 'file.ensure', ['site-3-read-pool-0']],
        ['site-3-pools', 3, 'config.apply', ['site-3-unlink-pool-0']],
        ['site-3-unit-0', 3, 'systemd.unit.ensure', ['site-3-pools']],
        ['site-3-reload', 3, 'config.apply', ['site-3-unit-0']],
        ['site-3-cert-0', 3, 'file.ensure', ['site-3-reload']],
        ['site-3-current-0', 3, 'file.ensure', ['site-3-cert-0']],
        ['site-3-orbitdir-0', 3, 'file.ensure', ['site-3-current-0']],
        ['site-3-certdir-0', 3, 'file.ensure', ['site-3-orbitdir-0']],
        ['site-3-scopedir-0', 3, 'file.ensure', ['site-3-certdir-0']],
        ['site-3-versions-0', 3, 'file.ensure', ['site-3-scopedir-0']],
        ['site-3-folder-0', 3, 'file.ensure', ['site-3-versions-0']],
        ['site-3-key-0', 3, 'file.ensure', ['site-3-folder-0']],
        ['site-3-copy-0', 3, 'file.ensure', ['site-3-key-0']],
        ['site-3-copylink-0', 3, 'file.ensure', ['site-3-copy-0']],
        ['site-3-trust', 3, 'ca.trust.ensure', ['site-3-copylink-0']],
        ['site-3-read-caddy', 3, 'file.read', ['site-3-trust']],
        ['site-3-unlink-caddy', 3, 'file.ensure', ['site-3-read-caddy']],
        ['site-3-caddy', 3, 'config.apply', ['site-3-unlink-caddy']],
        ['probe-0', 0, 'route.probe', ['site-3-caddy']],
    ])
        ->and(array_values(array_filter(array_map(static fn ($step): ?array => $step->features === [] ? null : [$step->name, $step->features], $steps))))
        ->toBe([['csr-0', ['tls.csr_input']]]);
});

it('asks for the request with its folder owner, modes and subject, only from a Node that reports that input', function (): void {
    expect(RouteEngineFlow::csrInput(['directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef', 'domain' => 'shop.orbit']))->toBe([
        'directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef',
        'key' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef/key.pem', 'user' => 'root', 'group' => 'caddy',
        'directory_mode' => '0750', 'key_mode' => '0640', 'subject' => '/CN=Orbit', 'domain' => 'shop.orbit',
    ]);
});

it('sends APP_URL, links, the leaf, the account\'s copies and the root trust with every path, owner and mode', function (): void {
    $flow = app(RouteEngineFlow::class);
    $input = static fn (string $step): array => $flow->input(routeOperation(routePlan()), $step, routeRun());
    $versions = '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef';
    $copy = '/home/orbit/.orbit/certificates/app-instance-7';
    $leaf = ['blob' => ['content' => "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----\n"]];

    expect($input('site-3-url-0'))->toBe(['path' => '/home/orbit/apps/shop/.env', 'user' => 'orbit', 'values' => [['key' => 'APP_URL', 'value' => 'https://shop.orbit']]])
        ->and($input('site-3-link-0'))->toBe(['state' => 'link', 'path' => '/home/orbit/apps/shop/current', 'target' => 'releases/1', 'user' => 'orbit', 'group' => 'orbit'])
        ->and($input('site-3-cert-0'))->toBe(['state' => 'file', 'path' => $versions.'/cert.pem', 'content' => $leaf, 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0644']])
        ->and($input('site-3-current-0'))->toBe(['state' => 'link', 'path' => '/etc/caddy/orbit-certificates/app-instance-7/current', 'target' => 'versions/0123456789abcdef',
            'user' => 'root', 'group' => 'root'])
        ->and($input('site-3-orbitdir-0'))->toBe(['state' => 'directory', 'path' => '/home/orbit/.orbit', 'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0755']])
        ->and($input('site-3-certdir-0'))->toBe(['state' => 'directory', 'path' => '/home/orbit/.orbit/certificates', 'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0755']])
        ->and($input('site-3-scopedir-0'))->toBe(['state' => 'directory', 'path' => $copy, 'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0755']])
        ->and($input('site-3-versions-0'))->toBe(['state' => 'directory', 'path' => $copy.'/versions', 'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0700']])
        ->and($input('site-3-folder-0'))->toBe(['state' => 'directory', 'path' => $copy.'/versions/0123456789abcdef', 'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0700']])
        ->and($input('site-3-key-0'))->toBe(['state' => 'file', 'path' => $copy.'/versions/0123456789abcdef/key.pem', 'source_path' => $versions.'/key.pem',
            'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0600']])
        ->and($input('site-3-copy-0'))->toBe(['state' => 'file', 'path' => $copy.'/versions/0123456789abcdef/cert.pem', 'content' => $leaf,
            'owner' => ['user' => 'orbit', 'group' => 'orbit', 'mode' => '0600']])
        ->and($input('site-3-copylink-0'))->toBe(['state' => 'link', 'path' => $copy.'/current', 'target' => 'versions/0123456789abcdef', 'user' => 'orbit', 'group' => 'orbit'])
        ->and($input('site-3-trust'))->toBe(['state' => 'present', 'name' => 'orbit-managed-root-ca.crt', 'certificate' => ['blob' => ['content' => routePlan()['root_certificate']]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']]);
});

it('renders the pools whole under the publication lock, starts each unit, then reloads it, and applies the Caddyfile from its read digest', function (): void {
    $flow = app(RouteEngineFlow::class);
    $input = static fn (string $step): array => $flow->input(routeOperation(routePlan()), $step, routeRun());
    $pool = ['path' => '/etc/php/8.4/fpm/pool.d/orbit-scopes.conf', 'content' => ['blob' => ['content' => "[shop]\ngroup = orbit\nchdir = /home/orbit/apps/shop\n"]],
        'from_sha256' => str_repeat('1', 64), 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']];
    $base = ['lock' => '/etc/caddy/.orbit-publish.lock', 'recovery_dir' => '/var/lib/orbit/executor/config-recovery/pool-install', 'files' => [$pool],
        'validators' => [['kind' => 'php-fpm', 'version' => '8.4']]];
    // The reload's guard is the bytes the install left, so it rewrites nothing and refuses a change made since.
    $installed = [...$pool, 'from_sha256' => hash('sha256', "[shop]\ngroup = orbit\nchdir = /home/orbit/apps/shop\n")];

    expect($input('site-3-pools'))->toBe([...$base, 'units' => []])
        ->and($input('site-3-unit-0'))->toBe(['unit' => 'php8.4-fpm.service', 'enabled' => true, 'state' => 'running', 'budget_ms' => 30_000])
        ->and($input('site-3-reload'))->toBe([...$base, 'recovery_dir' => '/var/lib/orbit/executor/config-recovery/pool-reload', 'files' => [$installed],
            'units' => [['unit' => 'php8.4-fpm.service', 'load' => 'reload']]])
        ->and($input('site-3-caddy'))->toBe(['lock' => '/etc/caddy/.orbit-publish.lock', 'recovery_dir' => '/var/lib/orbit/executor/config-recovery/caddy',
            'files' => [['path' => '/etc/caddy/Caddyfile', 'content' => ['blob' => ['content' => "shop.orbit {\n}\n"]], 'from_sha256' => str_repeat('c', 64),
                'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]],
            'validators' => [['kind' => 'caddy', 'config' => '/etc/caddy/Caddyfile', 'user' => 'caddy']], 'units' => [['unit' => 'caddy.service', 'load' => 'reload']]]);
});

it('gives a production pool its own configuration and ini folders, and keeps it only when its test and unit are the derived ones', function (): void {
    $production = ['php_files' => [['node_id' => 3, 'path' => '/etc/orbit/php-fpm/shop/generated/pool.conf', 'content' => "[shop]\n", 'owner' => 'root']],
        'php_tests' => [['node_id' => 3, 'argv' => ['/usr/bin/env', 'PHP_INI_SCAN_DIR=/etc/php/8.4/fpm/conf.d:/etc/orbit/php-fpm/shop/generated',
            '/usr/sbin/php-fpm8.4', '-t', '--fpm-config', '/etc/orbit/php-fpm/shop/generated/php-fpm.conf']]],
        'php_reloads' => [['node_id' => 3, 'unit' => 'orbit-shop-php8.4-fpm.service']]];
    $input = app(RouteEngineFlow::class)->input(routeOperation(routePlan($production)), 'site-3-reload', routeRun());

    expect($input['files'])->toBe([['path' => '/etc/orbit/php-fpm/shop/generated/pool.conf', 'content' => ['blob' => ['content' => "[shop]\n"]],
        'from_sha256' => hash('sha256', "[shop]\n"), 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']]])
        ->and($input['validators'])->toBe([['kind' => 'php-fpm', 'version' => '8.4', 'fpm_config' => '/etc/orbit/php-fpm/shop/generated/php-fpm.conf',
            'ini_scan_dir' => ['/etc/php/8.4/fpm/conf.d', '/etc/orbit/php-fpm/shop/generated']]])
        ->and($input['units'])->toBe([['unit' => 'orbit-shop-php8.4-fpm.service', 'load' => 'reload']]);

    $production['php_tests'][0]['argv'][] = '--extra';
    expect(fn () => app(RouteEngineFlow::class)->steps(routeOperation(routePlan($production))))->toThrow(EngineUnsupported::class);
});

it('reads each file its write replaces, and sends the recorded live digest, or none for an absent file', function (): void {
    $flow = app(RouteEngineFlow::class);
    $absent = routeRun(['site-3-read-caddy' => '{"state":"absent"}', 'site-3-read-pool-0' => routeRead(str_repeat('e', 64))]);

    expect($flow->input(routeOperation(routePlan()), 'site-3-read-caddy', routeRun()))->toBe(['path' => '/etc/caddy/Caddyfile'])
        ->and($flow->input(routeOperation(routePlan()), 'site-3-read-pool-0', routeRun()))->toBe(['path' => '/etc/php/8.4/fpm/pool.d/orbit-scopes.conf'])
        ->and($flow->input(routeOperation(routePlan()), 'site-3-caddy', $absent)['files'][0])->not->toHaveKey('from_sha256')
        ->and($flow->input(routeOperation(routePlan()), 'site-3-pools', $absent)['files'][0]['from_sha256'])->toBe(str_repeat('e', 64))
        ->and(RouteHostSteps::digest(json_encode(['state' => 'present', 'type' => 'symlink', 'uid' => 0, 'gid' => 0, 'mode' => '0777'])))->toBeNull();
});

it('sends a retried write byte-identical input, because its reads are recorded once and config.apply\'s identity is its input', function (): void {
    $flow = app(RouteEngineFlow::class);
    // A retry runs later, against the same recorded reads: the live files may have moved on, but the recorded answers did not.
    $retry = new EngineRun(41, routeRun()->steps, 99_000, null);

    foreach (['site-3-pools', 'site-3-reload', 'site-3-caddy', 'dns-0'] as $step) {
        $plan = routePlan(['dns' => [['node_id' => 1, 'records' => "address=/.test/10.44.0.7\n", 'catalog' => "{}\n"]]]);
        expect(json_encode($flow->input(routeOperation($plan), $step, $retry)))->toBe(json_encode($flow->input(routeOperation($plan), $step, routeRun())));
    }
});

it('publishes private DNS on the VPN Node under its lock after the signature, beside the site, and probes after the site alone', function (): void {
    $plan = routePlan(['dns' => [['node_id' => 1, 'records' => "address=/.test/10.44.0.7\n", 'catalog' => "{}\n",
        'from' => ['records' => str_repeat('2', 64), 'catalog' => str_repeat('3', 64)]]]]);
    $steps = app(RouteEngineFlow::class)->steps(routeOperation($plan));

    expect(array_values(array_map(static fn ($step): array => [$step->name, $step->node, $step->action, $step->after],
        array_filter($steps, static fn ($step): bool => str_starts_with($step->name, 'dns-')))))->toBe([
            ['dns-0-read-records', 1, 'file.read', ['sign-0']],
            ['dns-0-read-catalog', 1, 'file.read', ['dns-0-read-records']],
            ['dns-0-unlink-records', 1, 'file.ensure', ['dns-0-read-catalog']],
            ['dns-0-unlink-catalog', 1, 'file.ensure', ['dns-0-unlink-records']],
            ['dns-0', 1, 'config.apply', ['dns-0-unlink-catalog']],
        ])
        ->and(app(RouteEngineFlow::class)->input(routeOperation($plan), 'dns-0-read-catalog', routeRun()))->toBe(['path' => '/var/lib/orbit/private-dns/catalog.json'])
        ->and(end($steps)->after)->toBe(['site-3-caddy'])
        ->and(app(RouteEngineFlow::class)->input(routeOperation($plan), 'dns-0', routeRun()))->toBe([
            'lock' => '/run/lock/orbit-dnsmasq.lock', 'recovery_dir' => '/var/lib/orbit/executor/config-recovery/dns', 'files' => [
                ['path' => '/etc/dnsmasq.d/orbit-records.conf', 'content' => ['blob' => ['content' => "address=/.test/10.44.0.7\n"]], 'from_sha256' => str_repeat('2', 64),
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']],
                ['path' => '/var/lib/orbit/private-dns/catalog.json', 'content' => ['blob' => ['content' => "{}\n"]], 'from_sha256' => str_repeat('3', 64),
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']],
            ],
            'validators' => [['kind' => 'dnsmasq', 'conf_file' => '/etc/dnsmasq.conf', 'conf_dir' => '/etc/dnsmasq.d', 'skip_suffixes' => ['.dpkg-dist', '.dpkg-old', '.dpkg-new']]],
            'units' => [['unit' => 'dnsmasq.service', 'load' => 'restart'], ['unit' => 'orbit-private-dns.service', 'load' => 'restart']],
        ]);
});

it('names every site step of a Node as the chart\'s iteration of its Node', function (string $step, string $chart): void {
    expect(RouteEngineFlow::chartStep($step))->toBe($chart);
})->with([
    ['site-3-cert-0', 'Install cert, publish site-3'], ['site-3-read-caddy', 'Install cert, publish site-3'], ['dns-0', 'Publish private DNS-0'],
    ['dns-0-read-catalog', 'Publish private DNS-0'], ['csr-0', 'Make a CSR on the Node-0'], ['sign-1', 'Sign the CSR-1'], ['probe-0', 'Probe the site over TLS-0'],
]);

it('sends Caddy access as one posix.acl.ensure order per row and path, each with main\'s mask, account and walk', function (): void {
    $operation = routeOperation(routePlan(['acl' => routeAccess()]));
    $steps = app(RouteEngineFlow::class)->steps($operation);
    $acl = array_values(array_filter($steps, static fn ($step): bool => preg_match('/\Asite-3-acl-\d+\z/', $step->name) === 1));
    $orders = array_map(static fn ($step): array => app(RouteEngineFlow::class)->input($operation, $step->name, routeRun()), $acl);
    // `find … -exec setfacl -m d:…` as the account: a recalculated default mask over every folder.
    $defaults = static fn (string $path, string $perms, bool $optional = false): array => ['path' => $path, 'user' => 'caddy', 'perms' => $perms,
        'default' => true, 'optional' => $optional, 'scope' => 'tree', 'mask' => 'recalculate', 'hard_links' => 'change', 'owner' => 'orbit'];
    // `setfacl -P -R -n -m` as the account: the kept access mask on every path, special files included.
    $tree = static fn (string $path, string $perms, bool $optional = false): array => ['path' => $path, 'user' => 'caddy', 'perms' => $perms,
        'default' => false, 'optional' => $optional, 'scope' => 'tree', 'mask' => 'keep', 'hard_links' => 'change', 'owner' => 'orbit',
        'walk' => ['special_files' => true]];
    // Root's `setfacl -m u:caddy:--x` on one folder: a recalculated mask, no account.
    $passage = static fn (string $path, bool $optional = false): array => ['path' => $path, 'user' => 'caddy', 'perms' => '--x', 'default' => false,
        'optional' => $optional, 'scope' => 'path', 'mask' => 'recalculate'];

    expect(array_column($acl, 'action'))->each->toBe('posix.acl.ensure')
        ->and(array_map(static fn ($step): array => $step->features, $acl))->each->toBe(['posix.acl.tree', 'posix.acl.tree_options', 'posix.acl.tree_hard_links'])
        ->and($orders)->toBe([
            // The deny over the checkout: the default entry on every folder, then the access entry on every path.
            $defaults('/home/orbit/apps/shop', '---'),
            $tree('/home/orbit/apps/shop', '---'),
            // Passage through each folder above the served roots, on that folder alone.
            $passage('/home/orbit/apps/shop'),
            $passage('/home/orbit/apps'),
            $passage('/home/orbit'),
            $passage('/home'),
            $passage('/home/orbit/apps/shop/storage/app', true),
            $passage('/home/orbit/apps/shop/storage', true),
            // The grant over the served roots, the public storage behind its link optional.
            $defaults('/home/orbit/apps/shop/public', 'r-x'),
            $defaults('/home/orbit/apps/shop/storage/app/public', 'r-x', true),
            $tree('/home/orbit/apps/shop/public', 'r-X'),
            $tree('/home/orbit/apps/shop/storage/app/public', 'r-X', true),
        ]);
});

it('checks each kind\'s tree orders on the Gateway after its last order, every tree order again after the last, and no passage order', function (): void {
    $steps = array_values(array_filter(app(RouteEngineFlow::class)->steps(routeOperation(routePlan(['acl' => routeAccess()]))),
        static fn ($step): bool => str_starts_with($step->name, 'site-3-acl')));
    $chain = array_map(static fn ($step): array => [$step->name, $step->node, $step->action, $step->after], $steps);

    expect(array_column($chain, 0))->toBe(['site-3-acl-0', 'site-3-aclcheck-0', 'site-3-acl-1', 'site-3-aclcheck-1',
        'site-3-acl-2', 'site-3-acl-3', 'site-3-acl-4', 'site-3-acl-5', 'site-3-acl-6', 'site-3-acl-7',
        'site-3-acl-8', 'site-3-acl-9', 'site-3-aclcheck-8', 'site-3-aclcheck-9',
        'site-3-acl-10', 'site-3-acl-11', 'site-3-aclcheck-10', 'site-3-aclcheck-11', 'site-3-aclcheck-all'])
        ->and($chain[1])->toBe(['site-3-aclcheck-0', 0, 'acl.check', ['site-3-acl-0']])
        ->and($chain[12])->toBe(['site-3-aclcheck-8', 0, 'acl.check', ['site-3-acl-9']])
        ->and($chain[18])->toBe(['site-3-aclcheck-all', 0, 'acl.check', ['site-3-aclcheck-11']])
        ->and(RouteEngineFlow::chartStep('site-3-aclcheck-all'))->toBe('Install cert, publish site-3');
});

/**
 * The steps that ran before `$check` refused (its transitive `after`), and the steps that wait on it.
 *
 * @return array{list<string>, list<string>}
 */
function routeAroundCheck(string $check): array
{
    $steps = [];
    foreach (app(RouteEngineFlow::class)->steps(routeOperation(routePlan(['acl' => routeAccess()]))) as $step) {
        $steps[$step->name] = $step;
    }
    $before = static function (string $name) use (&$before, $steps): array {
        $all = [];
        foreach ($steps[$name]->after as $after) {
            $all = [...$all, $after, ...$before($after)];
        }

        return array_values(array_unique($all));
    };

    return [$before($check), array_values(array_filter(array_keys($steps), static fn (string $name): bool => in_array($check, $before($name), true)))];
}

it('leaves main\'s access after a refusal on a skip main\'s command fails on: its kind and every kind before, none after', function (int $index, int $kinds): void {
    // Main's commands, one per kind (RouteWebRootCommands::access): its orders here. Main stops after the command that fails.
    $commands = [[0], [1], [2, 3, 4, 5, 6, 7], [8, 9], [10, 11]];
    [$before, $later] = routeAroundCheck("site-3-aclcheck-{$index}");
    $ran = array_values(array_filter($before, static fn (string $name): bool => preg_match('/\Asite-3-acl-\d+\z/', $name) === 1));
    $main = array_map(static fn (int $order): string => "site-3-acl-{$order}", array_merge(...array_slice($commands, 0, $kinds)));
    $flow = app(RouteEngineFlow::class);
    $operation = routeOperation(routePlan(['acl' => routeAccess()]));

    expect($ran)->toEqualCanonicalizing($main)
        // Every later access order, and nothing past the access (APP_URL, links, pools, the Caddyfile), runs only after this check.
        ->and(array_diff(array_map(static fn (int $order): string => "site-3-acl-{$order}", array_merge(...array_slice($commands, $kinds))), $later))->toBe([])
        ->and(array_filter($before, static fn (string $name): bool => preg_match('/\Asite-3-(url|link|pools|caddy|cert)/', $name) === 1))->toBe([]);
    foreach (array_keys(RouteHostSteps::MainFails) as $count) {
        expect(fn () => $flow->local($operation, "site-3-aclcheck-{$index}", routeRun(["site-3-acl-{$index}" => aclAnswer([$count => 1])])))
            ->toThrow(EngineStepRefusal::class, $count);
    }
    // What main changes and goes past refuses only at the last check.
    expect($flow->local($operation, "site-3-aclcheck-{$index}", routeRun(["site-3-acl-{$index}" => aclAnswer(['skipped_hard_links' => 1, 'skipped_mounts' => 1])])))
        ->toBe("site-3-acl-{$index} left out nothing main changes");
})->with(['the deny defaults' => [0, 1], 'the deny' => [1, 2], 'the grant defaults' => [8, 4], 'the storage grant defaults' => [9, 4],
    'the grant' => [10, 5], 'the storage grant' => [11, 5]]);

it('leaves main\'s access after a refusal on a skip main\'s command changes and goes past: every access order ran', function (int $index): void {
    [$before] = routeAroundCheck('site-3-aclcheck-all');
    $orders = array_map(static fn (int $order): string => "site-3-acl-{$order}", range(0, 11));

    expect(array_diff($orders, $before))->toBe([])
        ->and(array_filter($before, static fn (string $name): bool => preg_match('/\Asite-3-(url|link|pools|caddy|cert)/', $name) === 1))->toBe([]);
    foreach (array_keys(RouteHostSteps::MainChanges) as $count) {
        expect(fn () => app(RouteEngineFlow::class)->local(routeOperation(routePlan(['acl' => routeAccess()])), 'site-3-aclcheck-all',
            routeRun([...array_fill_keys(array_map(static fn (int $order): string => "site-3-acl-{$order}", [0, 1, 8, 9, 10, 11]), aclAnswer()),
                "site-3-acl-{$index}" => aclAnswer([$count => 1])])))
            ->toThrow(EngineStepRefusal::class, "site-3-acl-{$index}: the tree left out paths main changes: {$count}=1");
    }
})->with(['the deny defaults' => 0, 'the deny' => 1, 'the grant defaults' => 8, 'the storage grant defaults' => 9, 'the grant' => 10, 'the storage grant' => 11]);

/** A tree order's answer, as the executor records it, with the given skip counts. */
function aclAnswer(array $counts = [], array $named = []): string
{
    return json_encode([...['changes' => 14131, 'skipped_mounts' => 0, 'skipped_hard_links' => 0, 'skipped_links' => 0, 'skipped_special_files' => 0,
        'skipped_foreign_owner' => 0, 'skipped_inaccessible' => 0, 'skipped_unreachable' => 0, 'skipped' => $named], ...$counts], JSON_THROW_ON_ERROR);
}

it('refuses the Route with main\'s code when a tree order left out a path main\'s command treats', function (string $count, string $reason, string $check): void {
    $operation = routeOperation(routePlan(['acl' => routeAccess()]));
    $run = routeRun([...array_fill_keys(['site-3-acl-0', 'site-3-acl-8', 'site-3-acl-9', 'site-3-acl-10', 'site-3-acl-11'], aclAnswer()), 'site-3-acl-1' => aclAnswer([$count => 2, 'skipped_links' => 1], [['path' => '/home/orbit/apps/shop/node_modules/.bin/x', 'reason' => 'link'],
        ['path' => '/home/orbit/apps/shop/vendor/x', 'reason' => $reason]])]);

    try {
        app(RouteEngineFlow::class)->local($operation, $check, $run);
        test()->fail('The check passed.');
    } catch (EngineStepRefusal $refusal) {
        expect($refusal->errorCode)->toBe('route.publish_failed')
            ->and($refusal->getMessage())->toContain("{$count}=2", "{$reason} /home/orbit/apps/shop/vendor/x")
            // Links are main's too: the message names the refused paths alone.
            ->not->toContain('node_modules/.bin/x', 'skipped_links');
    }
})->with([
    // setfacl -R and find cross into another mount.
    'another mount' => ['skipped_mounts', 'mount', 'site-3-aclcheck-all'],
    // setfacl -R -P changes a FIFO, socket or device node of two names, which hard_links: change still leaves.
    'a special file of two names' => ['skipped_hard_links', 'hard_link', 'site-3-aclcheck-all'],
    // setfacl as the account fails on a path of another owner.
    'a foreign owner' => ['skipped_foreign_owner', 'foreign_owner', 'site-3-aclcheck-1'],
    // find and setfacl as the account fail on a folder they cannot read and search.
    'an inaccessible folder' => ['skipped_inaccessible', 'inaccessible', 'site-3-aclcheck-1'],
    // ... and on a root the account cannot reach.
    'an unreachable root' => ['skipped_unreachable', 'unreachable', 'site-3-aclcheck-1'],
]);

it('accepts a tree order that left out only what main\'s command never changes', function (array $counts): void {
    $run = routeRun(['site-3-acl-1' => aclAnswer($counts), 'site-3-acl-0' => aclAnswer(['skipped_special_files' => 3])]);
    $flow = app(RouteEngineFlow::class);
    $operation = routeOperation(routePlan(['acl' => routeAccess()]));

    expect($flow->local($operation, 'site-3-aclcheck-1', $run))->toBe('site-3-acl-1 left out nothing main changes')
        // A default order, as find -type d, applies to folders only: its special files are not main's either.
        ->and($flow->local($operation, 'site-3-aclcheck-0', $run))->toBe('site-3-acl-0 left out nothing main changes')
        // Nor does the last check, over every tree order.
        ->and($flow->local($operation, 'site-3-aclcheck-all', routeRun(array_fill_keys(array_map(static fn (int $order): string => "site-3-acl-{$order}",
            [0, 1, 8, 9, 10, 11]), aclAnswer($counts)))))->toBe('site-3-acl-0,1,8,9,10,11 left out nothing main changes');
})->with([
    'nothing' => [[]],
    // Neither setfacl -P nor find -P follows or changes a link.
    'links' => [['skipped_links' => 4]],
    // An optional root that is missing answers no change.
    'a missing optional root' => [['changes' => 0]],
]);

it('refuses a tree order whose answer has no change count', function (): void {
    app(RouteEngineFlow::class)->local(routeOperation(routePlan(['acl' => routeAccess()])), 'site-3-aclcheck-1', routeRun(['site-3-acl-1' => '{}']));
})->throws(EngineStepRefusal::class, 'no change count');

it('leaves a Route that needs a part the engine does not run to Swamp', function (string $list, array $row): void {
    app(RouteEngineFlow::class)->steps(routeOperation(routePlan([$list => [$row]])));
})->throws(EngineUnsupported::class)->with([
    'the Ingress edge' => ['ingress', ['node_id' => 6]],
    'Ingress ports' => ['ingress_ports', ['node_id' => 6, 'port' => 443, 'ensure' => 'present']],
    'a LAN rule' => ['lan', ['node_id' => 3]],
    'a production .env' => ['env_files', ['node_id' => 3]],
    'awake markers' => ['awake', ['node_id' => 3]],
    'an access command of another shape' => ['acl', ['node_id' => 3, 'argv' => ['/usr/bin/chmod', '777', '/home/orbit']]],
]);

it('puts step content into the Node\'s content keys and leaves only its hash in the order', function (): void {
    $bus = new class implements MachineBus
    {
        /** @var list<array{int, string}> */
        public array $puts = [];

        public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void {}

        public function publishStart(int $operation): void {}

        public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

        public function nudge(int $operation, string $id): void {}

        public function putContent(int $node, string $content): array
        {
            $this->puts[] = [$node, $content];

            return ['sha256' => hash('sha256', $content)];
        }

        public function nodeActions(int $node): array
        {
            return [];
        }

        public function nodeFeatures(int $node): array
        {
            return [];
        }

        public function nodeTargetActions(int $node): array
        {
            return [];
        }

        public function nodeClock(int $node): ?bool
        {
            return null;
        }
    };

    $input = EngineContent::upload($bus, 3, ['account' => 'orbit', 'caddy' => ['blob' => ['content' => 'site']], 'leaves' => [['certificate' => ['blob' => ['content' => 'pem']]]]]);

    expect($input)->toBe(['account' => 'orbit', 'caddy' => ['blob' => ['sha256' => hash('sha256', 'site')]],
        'leaves' => [['certificate' => ['blob' => ['sha256' => hash('sha256', 'pem')]]]]])
        ->and($bus->puts)->toBe([[3, 'site'], [3, 'pem']]);
});

it('leaves a Route to Swamp when a leaf or account is outside the executor\'s shape', function (array $overrides): void {
    app(RouteEngineFlow::class)->steps(routeOperation(routePlan($overrides)));
})->throws(EngineUnsupported::class)->with([
    'a domain the executor refuses' => [['leaves' => [[...routePlan()['leaves'][0], 'domain' => 'Shop Orbit']]]],
    'an account the executor refuses' => [['nodes' => ['3' => ['account' => 'Root!']]]],
    'a pool without its unit' => [['php_reloads' => []]],
]);

it('renders a shared pool with the account\'s group and home in place of the render\'s placeholders', function (): void {
    expect(RouteHostSteps::render("group = __ORBIT_NODE_GROUP__\nchdir = /__ORBIT_NODE_HOME__/app-1\n", 'orbit', '/home/orbit'))
        ->toBe("group = orbit\nchdir = /home/orbit/app-1\n");
});

it('removes a link found in place of each file it writes, without following it, then writes it with no guard', function (string $read, string $unlink, string $write, string $path): void {
    $flow = app(RouteEngineFlow::class);
    $plan = routePlan(['dns' => [['node_id' => 1, 'records' => "address=/.test/10.44.0.7\n", 'catalog' => "{}\n"]]]);
    $link = json_encode(['state' => 'present', 'type' => 'symlink', 'uid' => 0, 'gid' => 0, 'mode' => '0777']);
    $linked = routeRun([$read => $link]);
    $files = $flow->input(routeOperation($plan), $write, $linked)['files'];

    expect($flow->needed(routeOperation($plan), $unlink, $linked))->toBeTrue()
        ->and($flow->input(routeOperation($plan), $unlink, $linked))->toBe(['state' => 'absent', 'path' => $path])
        ->and(array_values(array_filter($files, static fn (array $file): bool => $file['path'] === $path))[0])->not->toHaveKey('from_sha256')
        // A plain file is never removed: its unlink step is done without an order, and its write keeps the read digest.
        ->and($flow->needed(routeOperation($plan), $unlink, routeRun()))->toBeFalse();
})->with([
    'the Caddyfile' => ['site-3-read-caddy', 'site-3-unlink-caddy', 'site-3-caddy', '/etc/caddy/Caddyfile'],
    'a pool' => ['site-3-read-pool-0', 'site-3-unlink-pool-0', 'site-3-pools', '/etc/php/8.4/fpm/pool.d/orbit-scopes.conf'],
    'the records' => ['dns-0-read-records', 'dns-0-unlink-records', 'dns-0', '/etc/dnsmasq.d/orbit-records.conf'],
    'the catalog' => ['dns-0-read-catalog', 'dns-0-unlink-catalog', 'dns-0', '/var/lib/orbit/private-dns/catalog.json'],
]);

it('gives each config.apply step its own recovery folder, so a pending record blocks only a replay of its own order', function (): void {
    $flow = app(RouteEngineFlow::class);
    $plan = routePlan(['dns' => [['node_id' => 1, 'records' => "r\n", 'catalog' => "{}\n"]]]);
    $folders = array_map(static fn (string $step): string => $flow->input(routeOperation($plan), $step, routeRun())['recovery_dir'], ['site-3-pools', 'site-3-reload', 'site-3-caddy', 'dns-0']);

    expect($folders)->toBe(['/var/lib/orbit/executor/config-recovery/pool-install', '/var/lib/orbit/executor/config-recovery/pool-reload',
        '/var/lib/orbit/executor/config-recovery/caddy', '/var/lib/orbit/executor/config-recovery/dns'])
        // An ordinary retry after a failed reload sends the reload byte for byte, so the executor replays its recorded order.
        ->and(json_encode($flow->input(routeOperation($plan), 'site-3-reload', new EngineRun(41, routeRun()->steps, 99_000, null))))
        ->toBe(json_encode($flow->input(routeOperation($plan), 'site-3-reload', routeRun())));
});

it('installs the root only under the one trust anchor main and Swamp use, so either publisher replaces it', function (string $case, string $read): void {
    $flow = app(RouteEngineFlow::class);
    $root = routePlan()['root_certificate'];
    $run = routeRun(['site-3-read-trust' => $read]);

    // The anchor already holds this root (engine→engine), or there is none yet: the check passes, and the order is
    // ca.trust.ensure present under the one fixed name, with no other trust source.
    expect($flow->local(routeOperation(routePlan()), 'site-3-trustcheck', $run))->toBeString()
        ->and($flow->input(routeOperation(routePlan()), 'site-3-read-trust', $run))->toBe(['path' => '/usr/local/share/ca-certificates/orbit-managed-root-ca.crt'])
        ->and($flow->input(routeOperation(routePlan()), 'site-3-trust', $run))->toBe(['state' => 'present', 'name' => 'orbit-managed-root-ca.crt',
            'certificate' => ['blob' => ['content' => $root]], 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']])
        ->and(array_filter(array_map(static fn ($step): string => $step->name, $flow->steps(routeOperation(routePlan()))),
            static fn (string $name): bool => str_contains($name, 'untrust') || str_contains($name, 'cafile')))->toBe([]);
})->with([
    'engine→engine with the same root' => ['same', routeRead(hash('sha256', routePlan()['root_certificate']))],
    'no anchor yet' => ['absent', '{"state":"absent"}'],
]);

it('sends after a Swamp rotation the order for the new root under the same fixed anchor, and nothing else for trust', function (): void {
    $flow = app(RouteEngineFlow::class);
    $new = "-----BEGIN CERTIFICATE-----\nTkVX\n-----END CERTIFICATE-----\n";
    $plan = routePlan(['root_certificate' => $new]);
    // Swamp rewrote the fixed file to the new root: the read finds its bytes, so the check passes. Whether ca.trust.ensure then
    // converges depends on the subject-hash link Swamp's update leaves out, hence route.create stays off until ORB-6406.
    $rotated = routeRun(['site-3-read-trust' => routeRead(hash('sha256', $new))]);
    $trust = array_values(array_filter(array_map(static fn ($step): string => $step->name, $flow->steps(routeOperation($plan))),
        static fn (string $name): bool => str_contains($name, 'trust')));

    expect($flow->local(routeOperation($plan), 'site-3-trustcheck', $rotated))->toBe('node 3 trusts the root')
        ->and($trust)->toBe(['site-3-read-trust', 'site-3-trustcheck', 'site-3-trust'])
        ->and($flow->input(routeOperation($plan), 'site-3-trust', $rotated))->toBe(['state' => 'present', 'name' => 'orbit-managed-root-ca.crt',
            'certificate' => ['blob' => ['content' => $new]], 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']]);
});

it('refuses before any request when the trust anchor holds another root, so no same-name rotation runs on the engine', function (): void {
    $flow = app(RouteEngineFlow::class);
    $old = "-----BEGIN CERTIFICATE-----\nT0xE\n-----END CERTIFICATE-----\n";
    $run = routeRun(['site-3-read-trust' => routeRead(hash('sha256', $old))]);
    $steps = array_values(array_map(static fn ($step): array => [$step->name, $step->after], $flow->steps(routeOperation(routePlan()))));
    $csr = array_values(array_filter($steps, static fn (array $step): bool => $step[0] === 'csr-0'))[0];

    try {
        $flow->local(routeOperation(routePlan()), 'site-3-trustcheck', $run);
        $this->fail('The check passed.');
    } catch (EngineStepRefusal $refusal) {
        // The check is the Node's site step, so the Route records route.publish_failed; the first request waits for it.
        expect($refusal->errorCode)->toBe('route.trust_rotation')
            ->and(RouteEngineFlow::chartStep('site-3-trustcheck'))->toBe('Install cert, publish site-3')
            ->and($csr[1])->toContain('site-3-trustcheck');
    }
});

it('guards the DNS write with the admission digests, so a payload that went stale while it waited refuses instead of erasing a sibling', function (): void {
    $flow = app(RouteEngineFlow::class);
    $before = ['records' => "address=/a.test/10.44.0.2\n", 'catalog' => '{"a.test":"10.44.0.2"}'."\n"];
    // Two creates admitted from the same sites: each renders the records and catalog with only its own name added.
    $first = routePlan(['dns' => [['node_id' => 1, 'records' => $before['records']."address=/b.test/10.44.0.3\n", 'catalog' => "{\"a.test\":\"10.44.0.2\",\"b.test\":\"10.44.0.3\"}\n",
        'from' => ['records' => hash('sha256', $before['records']), 'catalog' => hash('sha256', $before['catalog'])]]]]);
    $second = routePlan(['dns' => [['node_id' => 1, 'records' => $before['records']."address=/c.test/10.44.0.4\n", 'catalog' => "{\"a.test\":\"10.44.0.2\",\"c.test\":\"10.44.0.4\"}\n",
        'from' => ['records' => hash('sha256', $before['records']), 'catalog' => hash('sha256', $before['catalog'])]]]]);
    // The first create wrote its payload; the second one, which waited for the hold, reads the first's bytes.
    $read = routeRun(['dns-0-read-records' => routeRead(hash('sha256', $first['dns'][0]['records'])), 'dns-0-read-catalog' => routeRead(hash('sha256', $first['dns'][0]['catalog']))]);
    $files = $flow->input(routeOperation($second), 'dns-0', $read)['files'];

    // Its guard is still the admission digest, which the live files no longer hold: config.apply refuses before any write, and
    // the Route records the DNS step's code. Its payload, which lacks b.test, never replaces the first create's records.
    expect(array_column($files, 'from_sha256'))->toBe([hash('sha256', $before['records']), hash('sha256', $before['catalog'])])
        ->and(array_column($files, 'from_sha256'))->not->toContain(hash('sha256', $first['dns'][0]['records']))
        ->and(RouteEngineFlow::chartStep('dns-0'))->toBe('Publish private DNS-0');
});

it('sizes each order with real 64-hex guards: every admitted pool count fits at run time, and an order over the signer limit runs on Swamp', function (): void {
    $pools = static fn (int $count): array => ['php_files' => array_map(static fn (int $i): array => ['node_id' => 3, 'path' => "/etc/orbit/php-fpm/shop{$i}/generated/pool.conf",
        'content' => "[shop{$i}]\n", 'owner' => 'root'], range(1, $count)),
        'php_tests' => array_map(static fn (int $i): array => ['node_id' => 3, 'argv' => ['/usr/bin/env', "PHP_INI_SCAN_DIR=/etc/php/8.4/fpm/conf.d:/etc/orbit/php-fpm/shop{$i}/generated",
            '/usr/sbin/php-fpm8.4', '-t', '--fpm-config', "/etc/orbit/php-fpm/shop{$i}/generated/php-fpm.conf"]], range(1, $count)),
        'php_reloads' => array_map(static fn (int $i): array => ['node_id' => 3, 'unit' => "orbit-shop{$i}-php8.4-fpm.service"], range(1, $count))];
    $admitted = 0;
    foreach (range(1, 8) as $count) {
        try {
            app(RouteEngineFlow::class)->steps(routeOperation(routePlan($pools($count))));
        } catch (EngineUnsupported) {
            continue;
        }
        $admitted = $count;
        $reads = [];
        foreach (range(0, $count - 1) as $i) {
            $reads["site-3-read-pool-{$i}"] = routeRead(str_repeat('f', 64));
        }
        // Whatever admission lets through stays under the limit with the real guards it carries at run time.
        foreach (['site-3-pools', 'site-3-reload'] as $step) {
            RouteEngineFlow::fits(app(RouteEngineFlow::class)->input(routeOperation(routePlan($pools($count))), $step, routeRun($reads)));
        }
    }

    expect($admitted)->toBeGreaterThan(0)
        ->and(fn () => app(RouteEngineFlow::class)->steps(routeOperation(routePlan($pools(16)))))->toThrow(EngineUnsupported::class);
});

it('reads each account the Node\'s steps write for and renders home and group from its recorded answer', function (): void {
    $flow = app(RouteEngineFlow::class);
    $plan = routePlan(['links' => [['node_id' => 3, 'path' => '/srv/shop/current', 'target' => 'releases/1', 'owner' => 'shop']]]);
    // A home outside /home/<name> and a primary group with another name: both come from the Node, never from the user's name.
    $run = routeRun(['site-3-account-0' => json_encode(['state' => 'present', 'user' => 'orbit', 'uid' => 1000, 'gid' => 2000, 'group' => 'staff', 'home' => '/srv/orbit']),
        'site-3-account-1' => json_encode(['state' => 'present', 'user' => 'shopsvc', 'uid' => 1001, 'gid' => 1001, 'group' => 'shopgrp', 'home' => '/srv/shop'])]);
    $steps = array_map(static fn ($step): string => $step->name, array_filter($flow->steps(routeOperation($plan)), static fn ($step): bool => $step->action === 'account.read'));

    expect(array_values($steps))->toBe(['site-3-account-0', 'site-3-account-1'])
        ->and($flow->input(routeOperation($plan), 'site-3-account-0', $run))->toBe(['user' => 'orbit'])
        ->and($flow->input(routeOperation($plan), 'site-3-account-1', $run))->toBe(['user' => 'shop'])
        ->and($flow->input(routeOperation($plan), 'site-3-link-0', $run))->toBe(['state' => 'link', 'path' => '/srv/shop/current', 'target' => 'releases/1', 'user' => 'shopsvc', 'group' => 'shopgrp'])
        ->and($flow->input(routeOperation($plan), 'site-3-key-0', $run))->toMatchArray(['path' => '/srv/orbit/.orbit/certificates/app-instance-7/versions/0123456789abcdef/key.pem',
            'owner' => ['user' => 'orbit', 'group' => 'staff', 'mode' => '0600']])
        ->and($flow->input(routeOperation($plan), 'site-3-pools', $run)['files'][0]['content']['blob']['content'])->toBe("[shop]\ngroup = staff\nchdir = /srv/orbit/apps/shop\n")
        // A retry reads the same recorded answer, so it sends the same bytes.
        ->and(json_encode($flow->input(routeOperation($plan), 'site-3-copy-0', new EngineRun(41, $run->steps, 99_000, null))))
        ->toBe(json_encode($flow->input(routeOperation($plan), 'site-3-copy-0', $run)));
});

it('refuses in the Node\'s site step, before the first request, when an account is absent or unreadable', function (?string $answer, string $code): void {
    try {
        app(RouteEngineFlow::class)->local(routeOperation(routePlan()), 'site-3-accounts', routeRun(['site-3-account-0' => $answer]));
        $this->fail('The check passed.');
    } catch (EngineStepRefusal $refusal) {
        expect($refusal->errorCode)->toBe($code)->and(RouteEngineFlow::chartStep('site-3-accounts'))->toBe('Install cert, publish site-3');
    }
})->with([
    'an absent account' => ['{"state":"absent"}', 'route.account_missing'],
    'no recorded answer' => [null, 'route.account_missing'],
    'a relative home' => ['{"state":"present","user":"orbit","uid":1000,"gid":1000,"group":"orbit","home":"orbit"}', 'route.account_invalid'],
    'no canonical name' => ['{"state":"present","uid":1000,"gid":1000,"group":"orbit","home":"/home/orbit"}', 'route.account_invalid'],
]);

it('refuses before any request when NSS answers an owner or group name the host primitives refuse', function (string $user, string $group): void {
    $run = routeRun(['site-3-account-0' => json_encode(['state' => 'present', 'user' => $user, 'uid' => 1000, 'gid' => 2000, 'group' => $group, 'home' => '/home/orbit'])]);

    try {
        app(RouteEngineFlow::class)->local(routeOperation(routePlan()), 'site-3-accounts', $run);
        $this->fail('The check passed.');
    } catch (EngineStepRefusal $refusal) {
        expect($refusal->errorCode)->toBe('route.account_invalid');
    }
})->with([
    'a capitalised canonical name' => ['Orbit', 'orbit'],
    'a dotted group' => ['orbit', 'Dev.Team'],
]);

it('joins an account\'s home into one spelling', function (string $user, string $group, string $home, string $copies): void {
    $flow = app(RouteEngineFlow::class);
    $run = routeRun(['site-3-account-0' => json_encode(['state' => 'present', 'user' => $user, 'uid' => 1000, 'gid' => 2000, 'group' => $group, 'home' => $home])]);

    expect($flow->local(routeOperation(routePlan()), 'site-3-accounts', $run))->toBe('accounts resolved on node 3')
        ->and($flow->input(routeOperation(routePlan()), 'site-3-copy-0', $run))->toMatchArray(['path' => $copies.'app-instance-7/versions/0123456789abcdef/cert.pem',
            'owner' => ['user' => $user, 'group' => $group, 'mode' => '0600']])
        ->and($flow->input(routeOperation(routePlan()), 'site-3-copylink-0', $run)['path'])->toBe($copies.'app-instance-7/current');
})->with([
    'the root folder as home' => ['orbit', 'orbit', '/', '/.orbit/certificates/'],
    'repeated slashes' => ['orbit', 'orbit', '/srv//x', '/srv/x/.orbit/certificates/'],
]);

it('passes the check when every account resolves', function (): void {
    expect(app(RouteEngineFlow::class)->local(routeOperation(routePlan()), 'site-3-accounts', routeRun()))->toBe('accounts resolved on node 3');
});

it('leaves no more access than main\'s break_when after one failed or cancelled access order: no later order runs', function (int $order): void {
    // Main's commands, one per kind; a failed one stops the run with its own changes partly made, a cancel between two commands.
    $commands = [[0], [1], [2, 3, 4, 5, 6, 7], [8, 9], [10, 11]];
    $kind = array_key_first(array_filter($commands, static fn (array $orders): bool => in_array($order, $orders, true)));
    [$before, $later] = routeAroundCheck("site-3-acl-{$order}");
    $ran = array_values(array_filter($before, static fn (string $name): bool => preg_match('/\Asite-3-acl-\d+\z/', $name) === 1));
    // The failed order puts back each path it changed (acl.ensure_failed), so what stays is what ran before it: all of it inside
    // main's commands up to the one that failed, and nothing after it runs.
    $main = array_map(static fn (int $index): string => "site-3-acl-{$index}", array_merge(...array_slice($commands, 0, $kind + 1)));

    expect(array_diff($ran, $main))->toBe([])
        ->and(array_values(array_diff(array_map(static fn (int $index): string => "site-3-acl-{$index}", ($order < 11 ? range($order + 1, 11) : [])), $later)))->toBe([]);
})->with(['the deny defaults' => 0, 'the deny' => 1, 'a passage' => 4, 'the grant defaults' => 8, 'the grant' => 10, 'the storage grant' => 11]);

it('keeps the paths a Node\'s access order named out of the refusal\'s detail (Codex round 1)', function (): void {
    $secret = '/home/orbit/apps/shop/.env.sk_live_SYNTHETIC0123456789';
    $run = routeRun(['site-3-acl-0' => aclAnswer(['skipped_foreign_owner' => 1], [['path' => $secret, 'reason' => 'foreign_owner']])]);

    expect(fn () => app(RouteEngineFlow::class)->local(routeOperation(routePlan(['acl' => routeAccess()])), 'site-3-aclcheck-0', $run))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('route.publish_failed')
            ->and($refusal->detail)->toBe('Step [site-3-acl-0] left out paths the access command changes.')
            ->and($refusal->getMessage())->toContain($secret));
});

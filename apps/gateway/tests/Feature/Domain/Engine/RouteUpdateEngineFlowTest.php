<?php

declare(strict_types=1);

use App\Actions\Routes\AdmitRouteOperationAction;
use App\Actions\Routes\RouteMutationState;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\EngineWait;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\NativeRouteUpdateInput;
use App\Domain\Routes\NativeRouteUpdateProjection;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

/** One phase of an admitted route_update plan on Node 3, in NativeRouteTargetPlan::phase's shape. */
function updatePhase(array $lists, array $indexes): array
{
    $empty = ['acl' => [], 'links' => [], 'php_files' => [], 'php_tests' => [], 'php_reloads' => [], 'caddy' => [], 'url_lines' => [], 'env_files' => [], 'lan' => []];

    return [...$empty, ...$lists, 'leaves' => updateLeaves(), 'nodes' => ['3' => ['account' => 'orbit']], 'leaf_indexes' => $indexes, 'trust' => [],
        'root_certificate' => "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n", 'site_nodes' => [3]];
}

function updateLeaves(): array
{
    return [
        ['node_id' => 3, 'scope' => 'app-instance-7', 'domain' => 'new.orbit', 'user' => 'orbit',
            'directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef', 'target' => 'versions/0123456789abcdef', 'current' => '/etc/caddy/orbit-certificates/app-instance-7/current'],
        ['node_id' => 3, 'scope' => 'app-instance-7', 'domain' => 'new.orbit', 'user' => 'orbit',
            'directory' => '/etc/caddy/orbit-certificates/app-instance-7/versions/fedcba9876543210', 'target' => 'versions/fedcba9876543210', 'current' => '/etc/caddy/orbit-certificates/app-instance-7/current'],
    ];
}

/** A private Route 9's domain change to replacement 10, as NativeRouteUpdateInput admits it. */
function updateIntent(array $plan = [], array $intent = []): array
{
    return [...['route_id' => 9, 'result_route_id' => 10, 'mode' => 'replace_domain', 'effectful' => true, 'public_activated' => false,
        'before' => ['publication' => 'private'], 'selected' => ['publication' => 'private', 'web_root' => null],
        'plan' => [...[
            'leaves' => updateLeaves(), 'leaf_indexes' => [0, 1], 'nodes' => ['3' => ['account' => 'orbit']],
            'probes' => [['node_id' => 3, 'address' => '10.44.0.2', 'domain' => 'new.orbit']], 'dns' => [], 'ingress' => [], 'ingress_ports' => [],
            'publish' => updatePhase(['caddy' => [['node_id' => 3, 'content' => "old.orbit {\n}\nnew.orbit {\n}\n"]]], [0]),
            'app_url' => updatePhase([], []), 'retire' => updatePhase(['caddy' => [['node_id' => 3, 'content' => "new.orbit {\n}\n"]]], [1]),
            'grace' => [], 'cleanup' => [], 'lan_absent' => [], 'retire_nodes' => [3],
        ], ...$plan]], ...$intent];
}

function updateOperation(array $intent, array $state = []): Operation
{
    return Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Running, 'target_type' => 'route', 'target_id' => $intent['route_id'],
        'node_id' => null, 'input' => ['route_update' => $intent], 'state' => $state]);
}

/** @return list<array{string, int, string, list<string>}> */
function updateSteps(Operation $operation): array
{
    return array_map(static fn ($step): array => [$step->name, $step->node, $step->action, $step->after], app(RouteUpdateEngineFlow::class)->steps($operation));
}

it('publishes the new site beside the old one with host primitives, probes it, commits the cutover and only then writes the lasting Caddyfile', function (): void {
    expect(updateSteps(updateOperation(updateIntent())))->toBe([
        ['current', 0, 'route.plan_check', []],
        ['site-3-account-0', 3, 'account.read', ['current']],
        ['site-3-accounts', 0, 'account.check', ['site-3-account-0']],
        ['lasting-3-account-0', 3, 'account.read', ['current']],
        ['lasting-3-accounts', 0, 'account.check', ['lasting-3-account-0']],
        ['csr-0', 3, 'tls.ensure_csr', ['current', 'site-3-accounts', 'lasting-3-accounts']],
        ['sign-0', 0, 'certificate.sign', ['csr-0']],
        ['csr-1', 3, 'tls.ensure_csr', ['current', 'site-3-accounts', 'lasting-3-accounts']],
        ['sign-1', 0, 'certificate.sign', ['csr-1']],
        ['site-3-cert-0', 3, 'file.ensure', ['sign-0', 'sign-1']],
        ['site-3-current-0', 3, 'file.ensure', ['site-3-cert-0']],
        ['site-3-orbitdir-0', 3, 'file.ensure', ['site-3-current-0']],
        ['site-3-certdir-0', 3, 'file.ensure', ['site-3-orbitdir-0']],
        ['site-3-scopedir-0', 3, 'file.ensure', ['site-3-certdir-0']],
        ['site-3-versions-0', 3, 'file.ensure', ['site-3-scopedir-0']],
        ['site-3-folder-0', 3, 'file.ensure', ['site-3-versions-0']],
        ['site-3-key-0', 3, 'file.ensure', ['site-3-folder-0']],
        ['site-3-copy-0', 3, 'file.ensure', ['site-3-key-0']],
        ['site-3-copylink-0', 3, 'file.ensure', ['site-3-copy-0']],
        ['site-3-read-caddy', 3, 'file.read', ['site-3-copylink-0']],
        ['site-3-unlink-caddy', 3, 'file.ensure', ['site-3-read-caddy']],
        ['site-3-caddy', 3, 'config.apply', ['site-3-unlink-caddy']],
        ['probe-0', 0, 'route.probe', ['site-3-caddy']],
        ['cutover', 0, 'route.cutover', ['current', 'site-3-accounts', 'lasting-3-accounts', 'probe-0']],
        ['final-3-cert-1', 3, 'file.ensure', ['cutover']],
        ['final-3-current-1', 3, 'file.ensure', ['final-3-cert-1']],
        ['final-3-orbitdir-1', 3, 'file.ensure', ['final-3-current-1']],
        ['final-3-certdir-1', 3, 'file.ensure', ['final-3-orbitdir-1']],
        ['final-3-scopedir-1', 3, 'file.ensure', ['final-3-certdir-1']],
        ['final-3-versions-1', 3, 'file.ensure', ['final-3-scopedir-1']],
        ['final-3-folder-1', 3, 'file.ensure', ['final-3-versions-1']],
        ['final-3-key-1', 3, 'file.ensure', ['final-3-folder-1']],
        ['final-3-copy-1', 3, 'file.ensure', ['final-3-key-1']],
        ['final-3-copylink-1', 3, 'file.ensure', ['final-3-copy-1']],
        ['final-3-read-caddy', 3, 'file.read', ['final-3-copylink-1']],
        ['final-3-unlink-caddy', 3, 'file.ensure', ['final-3-read-caddy']],
        ['final-3-caddy', 3, 'config.apply', ['final-3-unlink-caddy']],
        ['sibling-3', 0, 'route.probe', ['final-3-caddy']],
    ]);
});

it('installs the early leaves with the publication and the late leaves with the lasting Caddyfile', function (): void {
    $operation = updateOperation(updateIntent());
    $flow = app(RouteUpdateEngineFlow::class);
    $read = '{"state":"present","type":"file","sha256":"'.str_repeat('c', 64).'","uid":0,"gid":0,"mode":"0640"}';
    $account = '{"state":"present","user":"orbit","uid":1000,"gid":1000,"group":"orbit","home":"/home/orbit"}';
    $outputs = ['sign-0' => "-----BEGIN CERTIFICATE-----\nEARLY\n", 'sign-1' => "-----BEGIN CERTIFICATE-----\nLATE\n",
        'site-3-read-caddy' => $read, 'final-3-read-caddy' => $read, 'site-3-account-0' => $account, 'lasting-3-account-0' => $account];
    $run = new EngineRun($operation->id, array_map(static fn (string $output): OperationEngineStep => (new OperationEngineStep)->forceFill(['output' => $output]), $outputs), 0, null);
    $caddy = static fn (string $phase): array => $flow->input($operation, "{$phase}-3-caddy", $run)['files'][0];

    expect($flow->input($operation, 'site-3-cert-0', $run))->toBe(['state' => 'file', 'path' => '/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef/cert.pem',
        'content' => ['blob' => ['content' => "-----BEGIN CERTIFICATE-----\nEARLY\n"]], 'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0644']])
        ->and($flow->input($operation, 'final-3-copylink-1', $run))->toBe(['state' => 'link', 'path' => '/home/orbit/.orbit/certificates/app-instance-7/current',
            'target' => 'versions/fedcba9876543210', 'user' => 'orbit', 'group' => 'orbit'])
        ->and($caddy('site')['content'])->toBe(['blob' => ['content' => "old.orbit {\n}\nnew.orbit {\n}\n"]])
        ->and($caddy('site')['from_sha256'])->toBe(str_repeat('c', 64))
        ->and($caddy('final')['content'])->toBe(['blob' => ['content' => "new.orbit {\n}\n"]])
        ->and($flow->input($operation, 'site-3-caddy', $run)['recovery_dir'])->toBe('/var/lib/orbit/executor/config-recovery/caddy');
});

it('leaves every URL write, public Route, edge, LAN rule and unguarded DNS move to Swamp', function (array $plan, array $intent): void {
    app(RouteUpdateEngineFlow::class)->steps(updateOperation(updateIntent($plan, $intent)));
})->throws(EngineUnsupported::class)->with([
    'APP_URL lines' => [['app_url' => updatePhase(['url_lines' => [['node_id' => 3, 'path' => '/home/orbit/apps/shop/.env', 'line' => 'APP_URL=https://new.orbit', 'owner' => 'orbit']]], [])], []],
    'a whole .env' => [['app_url' => updatePhase(['env_files' => [['node_id' => 3, 'path' => '/home/orbit/apps/shop/.env']]], [])], []],
    'a public Route' => [[], ['selected' => ['publication' => 'public', 'web_root' => null]]],
    'a publication change' => [[], ['mode' => 'publication']],
    'the Ingress edge' => [['ingress' => [['node_id' => 6]]], []],
    'a LAN rule' => [['lan_absent' => [['node_id' => 3]]], []],
    'private DNS without captured digests' => [['dns' => [['node_id' => 1, 'records' => "address=/new.orbit/10.44.0.2\n", 'catalog' => "{}\n"]]], []],
    'a leaf outside the account' => [['cleanup' => [['node_id' => 3, 'leaf' => ['user' => 'other', 'scope' => 'app-instance-7-hostname-change']]]], []],
]);

it('resumes an engine-started update after its cutover with only the post-cutover steps, from the stored plan and leaves', function (): void {
    $first = updateOperation(updateIntent(), ['swamp_run_id' => 'engine-1']);
    $first->forceFill(['status' => OperationStatus::Failed, 'state' => ['swamp_run_id' => 'engine-'.$first->id]])->save();
    foreach (['sign-1' => "-----BEGIN CERTIFICATE-----\nSTORED\n", 'cutover' => 'cutover 9 to 10'] as $name => $output) {
        OperationEngineStep::query()->forceCreate(['operation_id' => $first->id, 'name' => $name, 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
            'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 5_000, 'status' => 'done', 'output' => $output]);
    }
    // The retry's own capture renders again; the resumed steps read the stored plan, not this one.
    $retry = updateOperation(updateIntent(['retire' => updatePhase(['caddy' => [['node_id' => 3, 'content' => "other\n"]]], [1])]));

    expect(updateSteps($retry))->toBe([
        ['current', 0, 'route.plan_check', []],
        ['lasting-3-account-0', 3, 'account.read', ['current']],
        ['lasting-3-accounts', 0, 'account.check', ['lasting-3-account-0']],
        ['final-3-cert-1', 3, 'file.ensure', ['current', 'lasting-3-accounts']],
        ['final-3-current-1', 3, 'file.ensure', ['final-3-cert-1']],
        ['final-3-orbitdir-1', 3, 'file.ensure', ['final-3-current-1']],
        ['final-3-certdir-1', 3, 'file.ensure', ['final-3-orbitdir-1']],
        ['final-3-scopedir-1', 3, 'file.ensure', ['final-3-certdir-1']],
        ['final-3-versions-1', 3, 'file.ensure', ['final-3-scopedir-1']],
        ['final-3-folder-1', 3, 'file.ensure', ['final-3-versions-1']],
        ['final-3-key-1', 3, 'file.ensure', ['final-3-folder-1']],
        ['final-3-copy-1', 3, 'file.ensure', ['final-3-key-1']],
        ['final-3-copylink-1', 3, 'file.ensure', ['final-3-copy-1']],
        ['final-3-read-caddy', 3, 'file.read', ['final-3-copylink-1']],
        ['final-3-unlink-caddy', 3, 'file.ensure', ['final-3-read-caddy']],
        ['final-3-caddy', 3, 'config.apply', ['final-3-unlink-caddy']],
        ['sibling-3', 0, 'route.probe', ['final-3-caddy']],
    ]);
    $run = new EngineRun($retry->id, ['final-3-read-caddy' => (new OperationEngineStep)->forceFill(['output' => '{"state":"absent"}'])], 0, null);
    expect(app(RouteUpdateEngineFlow::class)->input($retry, 'final-3-caddy', $run)['files'][0]['content'])->toBe(['blob' => ['content' => "new.orbit {\n}\n"]])
        ->and(app(RouteUpdateEngineFlow::class)->input($retry, 'final-3-cert-1', $run)['content'])->toBe(['blob' => ['content' => "-----BEGIN CERTIFICATE-----\nSTORED\n"]]);
});

it('never mixes engines in one update chain', function (): void {
    $swamp = updateOperation(updateIntent(), ['swamp_run_id' => 'swamp-run-1']);
    $swamp->forceFill(['status' => OperationStatus::Failed])->save();
    expect(fn () => app(RouteUpdateEngineFlow::class)->steps(updateOperation(updateIntent())))->toThrow(EngineUnsupported::class);

    $swamp->forceFill(['status' => OperationStatus::Succeeded])->save();
    $engine = updateOperation(updateIntent());
    $engine->forceFill(['status' => OperationStatus::Failed, 'state' => ['swamp_run_id' => 'engine-'.$engine->id]])->save();
    expect(fn () => RouteUpdateEngineFlow::assertChain(updateOperation(updateIntent()), false))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.update_engine_chain'));
});

it('keeps an update whose Swamp start was uncertain off the engine, though it was never bound', function (): void {
    $uncertain = updateOperation(updateIntent());
    $uncertain->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'swamp.start_uncertain'])->save();

    expect(RouteUpdateEngineFlow::owner(updateOperation(updateIntent())))->toBe('swamp')
        ->and(fn () => app(RouteUpdateEngineFlow::class)->steps(updateOperation(updateIntent())))->toThrow(EngineUnsupported::class);
});

it('resumes from the attempt that committed the cutover, past a later forward retry that failed', function (): void {
    $first = updateOperation(updateIntent());
    $first->forceFill(['status' => OperationStatus::Failed, 'state' => ['swamp_run_id' => 'engine-'.$first->id]])->save();
    OperationEngineStep::query()->forceCreate(['operation_id' => $first->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 9 to 10']);
    $retry = updateOperation(updateIntent());
    $retry->forceFill(['status' => OperationStatus::Cancelled, 'state' => ['swamp_run_id' => 'engine-'.$retry->id]])->save();
    OperationEngineStep::query()->forceCreate(['operation_id' => $retry->id, 'name' => 'final-3', 'node_id' => 3, 'action' => 'route.publish_site', 'target' => '3',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 5_000, 'status' => 'failed']);

    $next = updateOperation(updateIntent());
    expect(RouteUpdateEngineFlow::cutoverOwner($next)?->id)->toBe($first->id)
        ->and(array_column(updateSteps($next), 0))->toBe(['current', 'lasting-3-account-0', 'lasting-3-accounts', ...array_map(static fn (string $part): string => "final-3-{$part}",
            ['cert-1', 'current-1', 'orbitdir-1', 'certdir-1', 'scopedir-1', 'versions-1', 'folder-1', 'key-1', 'copy-1', 'copylink-1', 'read-caddy', 'unlink-caddy', 'caddy']), 'sibling-3']);
});

it('probes any other site the Node serves, a proxy without an Instance target included, and fails a Node without an address', function (): void {
    $site = static fn (string $domain): DevelopmentSite => new DevelopmentSite(3, '10.44.0.2', 'proxy', '', '', null, $domain);
    $node = (new Node)->forceFill(['id' => 3, 'wireguard_ip' => '10.44.0.2']);

    expect(RouteUpdateEngineFlow::siblingProbe($node, [$site('new.orbit'), $site('old.orbit')], ['old.orbit', 'new.orbit']))->toBeNull()
        ->and(RouteUpdateEngineFlow::siblingProbe($node, [$site('new.orbit'), $site('proxy.orbit')], ['old.orbit', 'new.orbit']))
        ->toBe(['address' => '10.44.0.2', 'domain' => 'proxy.orbit'])
        ->and(fn () => RouteUpdateEngineFlow::siblingProbe($node->forceFill(['wireguard_ip' => null]), [$site('proxy.orbit')], ['new.orbit']))
        ->toThrow(RuntimeException::class);
});

it('labels every failure after the committed cutover as post-cutover, so the projection keeps the replacement authoritative', function (): void {
    expect(RouteUpdateEngineFlow::chartStep('site-3', false))->toBe('Install cert, publish site')
        ->and(RouteUpdateEngineFlow::chartStep('cutover', false))->toBe('Move private DNS')
        ->and(RouteUpdateEngineFlow::chartStep('final-3', true))->toBe('Withdraw the old site')
        ->and(RouteUpdateEngineFlow::chartStep('grace', true))->toBe('Wait the DNS grace')
        ->and(RouteUpdateEngineFlow::chartStep('site-3', true))->toBe('Withdraw the old site');
});

it('keeps an engine-owned update fenced until each sent step has a terminal receipt', function (): void {
    $operation = updateOperation(updateIntent());
    $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id]]);

    expect(Engine::requiresReceipt($operation))->toBeTrue();
});

it('waits the DNS grace from the stored DNS receipt as a resumable engine wait, and never shortens it on a retry', function (): void {
    Carbon::setTestNow('2026-11-27 04:00:00');
    $operation = updateOperation(updateIntent());
    $received = Engine::nowMs() - 10_000;
    $run = new EngineRun($operation->id, ['cutover' => (new OperationEngineStep)->forceFill(['name' => 'cutover', 'status' => 'done']),
        'dns-0' => (new OperationEngineStep)->forceFill(['name' => 'dns-0', 'status' => 'done', 'done_ms' => $received])], 0, null);
    $flow = app(RouteUpdateEngineFlow::class);

    expect($flow)->toBeInstanceOf(EngineWait::class)
        ->and($flow->waitUntilMs($operation, 'grace', $run))->toBe($received + 31_000)
        ->and($flow->waitUntilMs($operation, 'final-3', $run))->toBeNull();

    Carbon::setTestNow(Carbon::createFromTimestampMs($received + 31_000));
    expect($flow->waitUntilMs($operation, 'grace', $run))->toBe($received + 31_000)
        ->and($flow->local($operation, 'grace', $run))->toBe('waited 31000 ms after the DNS receipt');
    Carbon::setTestNow();
});

it('settles a retry\'s success after a post-cutover failure without making the acknowledged cutover again', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'app-dev', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit']));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $project = Project::query()->create(['name' => 'Shop', 'slug' => 'shop', 'type' => 'node-package',
        'repository_url' => 'https://github.com/example/shop.git', 'default_branch' => 'main', 'root' => 'public']);
    $route = static fn (string $domain, array $extra = []): Route => Route::query()->create(['kind' => 'app', 'project_id' => $project->id,
        'node_id' => $node->id, 'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending', ...$extra]);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'shop',
        'checkout_path' => '/home/orbit/apps/shop', 'status' => 'active', 'source_layout' => 'worktree', 'root' => 'public',
        'branch' => 'main', 'starting_commit' => str_repeat('a', 40)]);
    $old = $route('old.shop.test');
    $old->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $old->update(['status' => 'active', 'sites_published' => true]);
    $new = $route('new.shop.test', ['replaces_route_id' => $old->id, 'replacement_step' => RouteReplacementStep::Reserved]);
    $new->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $old->update(['replaced_by_route_id' => $new->id]);
    $new->update(['status' => 'activating']);
    $intent = updateIntent([], ['route_id' => $old->id, 'result_route_id' => $new->id, 'analytics_changes' => []]);
    $settle = function (OperationStatus $status, ?string $step) use ($intent): void {
        $operation = updateOperation($intent);
        $operation->forceFill(['status' => $status, 'error_code' => $step === null ? null : 'route.withdraw_failed'])->save();
        app(NativeRouteUpdateProjection::class)->settle($operation, $step);
    };

    $settle(OperationStatus::Failed, 'Withdraw the old site');
    expect($old->refresh()->status->value)->toBe('retiring')->and($new->refresh()->status->value)->toBe('active')
        ->and($new->replaces_route_id)->toBeNull();

    $settle(OperationStatus::Succeeded, null);
    expect($new->refresh()->status->value)->toBe('active')
        ->and(Route::query()->find($old->id))->toBeNull();
});

it('fences the replacement Route of an open engine-run update against a removal, and frees it at the update\'s end', function (): void {
    $update = updateOperation(updateIntent());
    $replacement = (new Route)->forceFill(['id' => 10]);
    RouteUpdateEngineFlow::assertNotFenced($replacement);

    $update->forceFill(['state' => ['swamp_run_id' => 'engine-'.$update->id]])->save();
    expect(fn () => RouteUpdateEngineFlow::assertNotFenced($replacement))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('operation.target_busy'));

    $update->forceFill(['status' => OperationStatus::Failed])->save();
    RouteUpdateEngineFlow::assertNotFenced($replacement);
});

it('keeps a chain on Swamp whose unbound uncertain start the expiry rewrote to a timeout', function (): void {
    $expired = updateOperation(updateIntent());
    $expired->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out'])->save();

    expect(RouteUpdateEngineFlow::owner(updateOperation(updateIntent())))->toBe('swamp');
});

it('refuses a record-only edit of the replacement an open engine update publishes', function (): void {
    $update = updateOperation(updateIntent());
    $update->forceFill(['state' => ['swamp_run_id' => 'engine-'.$update->id]])->save();
    $replacement = (new Route)->forceFill(['id' => 10, 'kind' => 'app']);

    expect(fn () => app(AdmitRouteOperationAction::class)->start('route.update', $replacement, ['mode' => 'publication']))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('operation.target_busy'));
});

it('resumes a stored lasting Caddyfile only while the catalog still renders it for that Node, under the hold', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'app-dev', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit']));
    app()->instance(NodeCaddyfileRenderer::class, new NodeCaddyfileRenderer([]));
    $current = app(NodeCaddyfileRenderer::class)->render($node)->content;
    $resume = function (string $lasting) use ($node): Operation {
        DB::table('route_publication_holds')->delete();
        Operation::query()->where('kind', 'route.update')->delete();
        $first = updateOperation(updateIntent(['retire' => [...updatePhase(['caddy' => [['node_id' => $node->id, 'content' => $lasting]]], [1]), 'site_nodes' => [$node->id]]]));
        $first->forceFill(['status' => OperationStatus::Failed, 'state' => ['swamp_run_id' => 'engine-'.$first->id]])->save();
        OperationEngineStep::query()->forceCreate(['operation_id' => $first->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
            'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 9 to 10']);

        // The identical retry's own capture has no lasting row: the catalog already serves the replacement.
        return updateOperation(updateIntent(['retire' => [...updatePhase([], []), 'site_nodes' => []]]));
    };

    RouteUpdateEngineFlow::assertCurrent($resume($current));
    expect(fn () => RouteUpdateEngineFlow::assertCurrent($resume($current."sibling.orbit {\n}\n")))
        ->toThrow(fn (EngineStepRefusal $exception) => expect($exception->errorCode)->toBe('route.publication_stale')
            // The recorded detail is fixed: the forwarded exception's message stays out of it (Codex round 1).
            ->and($exception->detail)->toBe('The recheck before any write refused the update (route.publication_stale).')
            ->and($exception->getMessage())->toBe('A Route changed on this update\'s Nodes since its cutover; run the update again once it settles.'));
});

it('refuses a first attempt whose Node gained a sibling Route between admission and bind, from the real catalog', function (): void {
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-root-certificate');
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'update-node', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key', 'ssh_host_fingerprint' => 'fixture']));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $control = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'control', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-control-key']));
    $control->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $site = function (string $slug, string $domain) use ($node): Route {
        $project = Project::query()->create(['name' => $slug, 'slug' => $slug, 'type' => 'node-package',
            'repository_url' => "https://github.com/example/{$slug}.git", 'default_branch' => 'main', 'root' => 'public']);
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $slug,
            'checkout_path' => "/home/orbit/apps/{$slug}", 'status' => 'active', 'source_layout' => 'worktree', 'root' => 'public',
            'branch' => 'main', 'starting_commit' => str_repeat('a', 40)]);
        $route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node->id,
            'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);

        return $route->refresh();
    };
    $route = $site('shop', 'shop.fixture.test');
    $candidate = app(RouteMutationState::class)->reserve($route, 'store.fixture.test');
    $input = ['mode' => 'replace_domain', 'domain' => 'store.fixture.test', 'publication' => 'private', 'web_root' => null,
        'candidate_route_id' => $candidate->id, 'allow_generated' => false];
    $capture = app(NativeRouteUpdateInput::class)->capture($route->refresh()->load('targets.instance.node'), $input);
    $operation = Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Running, 'target_type' => 'route',
        'target_id' => $route->id, 'node_id' => null, 'input' => [...$input, 'route_update' => $capture['intent']], 'state' => []]);
    expect(RouteUpdateEngineFlow::plan($operation)['retire']['caddy'] ?? [])->not->toBe([]);

    RouteUpdateEngineFlow::assertCurrent($operation);
    $site('blog', 'blog.fixture.test');
    expect(fn () => RouteUpdateEngineFlow::assertCurrent($operation))
        ->toThrow(fn (EngineStepRefusal $exception) => expect($exception->errorCode)->toBe('route.publication_stale'));
});

it('runs a real domain change of a Route without URL writes on the engine, withdrawing the staging leaf over the lasting Caddyfile', function (): void {
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-root-certificate');
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'update-node', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key', 'ssh_host_fingerprint' => 'fixture']));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $control = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'control', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-control-key']));
    $control->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $site = function (string $slug, string $domain) use ($node): Route {
        $project = Project::query()->create(['name' => $slug, 'slug' => $slug, 'type' => 'node-package',
            'repository_url' => "https://github.com/example/{$slug}.git", 'default_branch' => 'main', 'root' => 'public']);
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $slug,
            'checkout_path' => "/home/orbit/apps/{$slug}", 'status' => 'active', 'source_layout' => 'worktree', 'root' => 'public',
            'branch' => 'main', 'starting_commit' => str_repeat('a', 40)]);
        $route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => $node->id,
            'provenance' => 'explicit', 'publication' => 'private', 'domain' => $domain, 'status' => 'pending']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        $route->update(['status' => 'active', 'sites_published' => true]);

        return $route->refresh();
    };
    $route = $site('shop', 'shop.fixture.test');
    $candidate = app(RouteMutationState::class)->reserve($route, 'store.fixture.test');
    $input = ['mode' => 'replace_domain', 'domain' => 'store.fixture.test', 'publication' => 'private', 'web_root' => null,
        'candidate_route_id' => $candidate->id, 'allow_generated' => false];
    $capture = app(NativeRouteUpdateInput::class)->capture($route->refresh()->load('targets.instance.node'), $input);
    $operation = Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Running, 'target_type' => 'route',
        'target_id' => $route->id, 'node_id' => null, 'input' => [...$input, 'route_update' => $capture['intent']], 'state' => []]);
    $plan = RouteUpdateEngineFlow::plan($operation);
    $cleanup = $plan['cleanup'];
    expect($cleanup)->toHaveCount(1)->and($cleanup[0]['leaf']['scope'])->toEndWith('-hostname-change');

    $steps = updateSteps($operation);
    $names = array_column($steps, 0);
    $withdraw = "withdraw-{$node->id}";
    $withdrawals = array_values(array_filter($steps, static fn (array $step): bool => str_starts_with($step[0], "{$withdraw}-")));
    expect($names)->toContain('cutover', "final-{$node->id}-caddy", "sibling-{$node->id}")
        ->and(array_map(static fn (array $step): array => [$step[0], $step[2], $step[3]], $withdrawals))->toBe([
            ["{$withdraw}-caddy", 'config.apply', ["final-{$node->id}-caddy"]],
            ["{$withdraw}-leaf-0", 'file.ensure', ["{$withdraw}-caddy"]],
            ["{$withdraw}-copy-0", 'file.ensure', ["{$withdraw}-leaf-0"]],
            ["{$withdraw}-check", 'http.probe', ["{$withdraw}-copy-0"]],
        ])
        ->and($steps[array_search("sibling-{$node->id}", $names, true)][3])->toBe(["{$withdraw}-check"]);

    // The account copies lie in the home the lasting phase's account check read.
    $run = new EngineRun($operation->id, ["lasting-{$node->id}-account-0" => (new OperationEngineStep)->forceFill(['output' => '{"state":"present","user":"orbit","uid":1000,"gid":1000,"group":"orbit","home":"/home/orbit"}'])], 0, null);
    $input = static fn (string $part): array => app(RouteUpdateEngineFlow::class)->input($operation, "{$withdraw}-{$part}", $run);
    $lasting = collect($plan['retire']['caddy'])->firstWhere('node_id', $node->id)['content'];
    $scope = $cleanup[0]['leaf']['scope'];
    // The lasting file is both the guard and the desired bytes: config.apply writes nothing and reloads Caddy, or refuses a sibling's change.
    expect($input('caddy')['files'])->toBe([['path' => '/etc/caddy/Caddyfile', 'content' => ['blob' => ['content' => $lasting]], 'from_sha256' => hash('sha256', $lasting),
        'owner' => ['user' => 'root', 'group' => 'caddy', 'mode' => '0640']]])
        ->and($input('caddy')['units'])->toBe([['unit' => 'caddy.service', 'load' => 'reload']])
        ->and($input('leaf-0'))->toBe(['state' => 'absent', 'path' => "/etc/caddy/orbit-certificates/{$scope}", 'recursive' => true])
        ->and($input('copy-0'))->toBe(['state' => 'absent', 'path' => "/home/orbit/.orbit/certificates/{$scope}", 'recursive' => true])
        ->and($input('check'))->toBe(['url' => 'http://127.0.0.1:2019/config/', 'budget_ms' => 5_000, 'lacks' => ['"shop.fixture.test"']])
        ->and($lasting)->not->toContain('shop.fixture.test');
});

/** A `file.read` answer as the executor records it: a plain file with its digest, or another kind. */
function dnsRead(string $sha256, string $type = 'file'): OperationEngineStep
{
    return (new OperationEngineStep)->forceFill(['output' => json_encode($type === 'file' ? ['state' => 'present', 'type' => 'file', 'sha256' => $sha256, 'uid' => 0, 'gid' => 0, 'mode' => '0644']
        : ['state' => 'present', 'type' => $type, 'uid' => 0, 'gid' => 0, 'mode' => '0777'])]);
}

/** A DNS-moving update on VPN Node 1, with the digests RouteFileGuards::capture keeps for the catalog `$live` it was rendered from. */
function dnsUpdate(string $live, string $desired, string $records = "address=/old.orbit/10.44.0.2\n"): Operation
{
    $dns = [['node_id' => 1, 'records' => "address=/new.orbit/10.44.0.2\n", 'catalog' => $desired]];

    return updateOperation([...updateIntent(['dns' => $dns, 'grace' => [['seconds' => 31]]]), 'dns_guards' => [1 => ['records' => hash('sha256', $records),
        'catalog' => RouteFileGuards::catalogDigest($live), 'catalog_file' => hash('sha256', $live), 'catalog_swamp' => hash('sha256', RouteFileGuards::swampCatalog($live))]]]);
}

it('moves private DNS with route.destroy\'s composition: both reads, one guard before any change, a link removal, one config.apply', function (): void {
    $operation = dnsUpdate("{\"old\":1}\n", "{\"new\":1}\n");
    $steps = collect(app(RouteUpdateEngineFlow::class)->steps($operation));
    $checks = ['current', 'site-3-accounts', 'lasting-3-accounts', 'probe-0'];
    $run = new EngineRun($operation->id, ['dnsread-0-records' => dnsRead(hash('sha256', "address=/old.orbit/10.44.0.2\n")),
        'dnsread-0-catalog' => dnsRead(hash('sha256', "{\"old\":1}\n"))], 0, null);
    $input = app(RouteUpdateEngineFlow::class)->input($operation, 'dns-0', $run);

    expect($steps->filter(fn ($step): bool => str_starts_with($step->name, 'dns'))->map(fn ($step): array => [$step->name, $step->node, $step->action, $step->after])->values()->all())->toBe([
        ['dnsread-0-records', 1, 'file.read', $checks],
        ['dnsread-0-catalog', 1, 'file.read', $checks],
        ['dnsguard-0', 0, 'route.guard', ['dnsread-0-records', 'dnsread-0-catalog']],
        ['dnsunlink-0-records', 1, 'file.ensure', ['dnsguard-0']],
        ['dnsunlink-0-catalog', 1, 'file.ensure', ['dnsguard-0']],
        ['dns-0', 1, 'config.apply', ['dnsunlink-0-records', 'dnsunlink-0-catalog']],
    ])
        ->and($steps->pluck('action')->intersect(['dns.publish_records', 'route.publish_site', 'route.withdraw_site'])->all())->toBe([])
        ->and($steps->firstWhere('name', 'cutover')->after)->toContain('dns-0')
        ->and($steps->firstWhere('name', 'grace')->after)->toBe(['cutover'])
        ->and(app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $run))->toBe('both DNS files hold what the write was admitted against')
        ->and(app(RouteUpdateEngineFlow::class)->needed($operation, 'dnsunlink-0-records', $run))->toBeFalse()
        ->and($input['lock'])->toBe('/run/lock/orbit-dnsmasq.lock')
        ->and($input['recovery_dir'])->toBe("/var/lib/orbit/executor/recovery/operation-{$operation->id}/dns-0")
        ->and(array_column($input['files'], 'from_sha256', 'path'))->toBe(['/etc/dnsmasq.d/orbit-records.conf' => hash('sha256', "address=/old.orbit/10.44.0.2\n"),
            '/var/lib/orbit/private-dns/catalog.json' => hash('sha256', "{\"old\":1}\n")])
        ->and(RouteUpdateEngineFlow::chartStep('dnsguard-0', false))->toBe('Move private DNS');
});

it('guards the catalog captured on the nested VPN Node: its admitted state in any serialization and the desired bytes pass, a changed answer refuses', function (): void {
    // The catalog on the nested VPN Node and the canonical digest the Gateway captured from its render (RouteFileGuards::capture).
    $fixture = json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/nested-vpn-catalog.json')), true, 512, JSON_THROW_ON_ERROR);
    $live = $fixture['live'];
    $state = json_decode($live, true, 512, JSON_THROW_ON_ERROR);
    $state['records']['new.orbit'] = '10.45.0.2';
    $desired = json_encode($state, JSON_UNESCAPED_SLASHES)."\n";
    $operation = dnsUpdate($live, $desired);
    $records = dnsRead(hash('sha256', "address=/old.orbit/10.44.0.2\n"));
    $catalog = static fn (string $bytes): EngineRun => new EngineRun($operation->id, ['dnsread-0-records' => $records, 'dnsread-0-catalog' => dnsRead(hash('sha256', $bytes))], 0, null);
    $guard = static fn (string $bytes): string => app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $catalog($bytes));
    $from = static fn (string $bytes): ?string => app(RouteUpdateEngineFlow::class)->input($operation, 'dns-0', $catalog($bytes))['files'][1]['from_sha256'];
    $changed = str_replace('"swamp.orbit":"10.45.0.1"', '"swamp.orbit":"10.45.0.9"', $live);

    expect(RouteFileGuards::catalogDigest($live))->toBe($fixture['admitted_catalog_digest'])
        // The admitted state as the Gateway rendered it, and as Swamp's withdrawal serializes it: config.apply takes the live bytes.
        ->and($guard($live))->toBeString()->and($from($live))->toBe(hash('sha256', $live))
        ->and($guard(RouteFileGuards::swampCatalog($live)))->toBeString()->and($from(RouteFileGuards::swampCatalog($live)))->toBe(hash('sha256', RouteFileGuards::swampCatalog($live)))
        // A retry after the write: the desired bytes are kept.
        ->and($guard($desired))->toBeString()->and($from($desired))->toBe(hash('sha256', $desired))
        ->and(fn () => $guard($changed))->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict'));
});

it('refuses a symlinked catalog and a conflict on the second file before either DNS file changes', function (): void {
    $operation = dnsUpdate("{\"old\":1}\n", "{\"new\":1}\n");
    $records = dnsRead(hash('sha256', "address=/old.orbit/10.44.0.2\n"));
    $run = static fn (OperationEngineStep $catalog): EngineRun => new EngineRun($operation->id, ['dnsread-0-records' => $records, 'dnsread-0-catalog' => $catalog], 0, null);
    $refused = static fn (EngineRun $run) => fn () => app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $run);
    $steps = collect(app(RouteUpdateEngineFlow::class)->steps($operation))->keyBy('name');

    // Every step that changes either file waits for the guard: a refusal there leaves both files untouched.
    expect($steps['dnsunlink-0-records']->after)->toBe(['dnsguard-0'])->and($steps['dnsunlink-0-catalog']->after)->toBe(['dnsguard-0'])
        ->and($steps['dns-0']->after)->toBe(['dnsunlink-0-records', 'dnsunlink-0-catalog'])
        // The records still hold the admitted bytes; the catalog alone changed.
        ->and($refused($run(dnsRead(str_repeat('e', 64)))))->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict'))
        // A directory, or anything but a file or a link, in the catalog's place.
        ->and($refused($run(dnsRead('', 'directory'))))->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict'));

    // A link in the catalog's place passes the guard and is removed, never followed, before the unguarded write.
    $linked = $run(dnsRead('', 'symlink'));
    expect(app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $linked))->toBeString()
        ->and(app(RouteUpdateEngineFlow::class)->needed($operation, 'dnsunlink-0-catalog', $linked))->toBeTrue()
        ->and(app(RouteUpdateEngineFlow::class)->needed($operation, 'dnsunlink-0-records', $linked))->toBeFalse()
        ->and(app(RouteUpdateEngineFlow::class)->input($operation, 'dnsunlink-0-catalog', $linked))->toBe(['state' => 'absent', 'path' => '/var/lib/orbit/private-dns/catalog.json'])
        ->and(array_column(app(RouteUpdateEngineFlow::class)->input($operation, 'dns-0', $linked)['files'], 'from_sha256'))->toBe([hash('sha256', "address=/old.orbit/10.44.0.2\n"), null]);
});

it('checks the trust anchor before its first request and refuses a root rotation before any change, as route.create', function (): void {
    $root = "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n";
    $operation = updateOperation(updateIntent(['publish' => [...updatePhase(['caddy' => [['node_id' => 3, 'content' => "old.orbit {\n}\nnew.orbit {\n}\n"]]], [0]), 'trust' => [3]]]));
    $steps = collect(updateSteps($operation))->keyBy(0);
    $read = static fn (string $digest): EngineRun => new EngineRun($operation->id, ['site-3-read-trust' => (new OperationEngineStep)->forceFill(['output' => '{"state":"present","type":"file","sha256":"'.$digest.'","uid":0,"gid":0,"mode":"0644"}'])], 0, null);

    expect($steps['site-3-read-trust'])->toBe(['site-3-read-trust', 3, 'file.read', ['current']])
        ->and($steps['site-3-trustcheck'])->toBe(['site-3-trustcheck', 0, 'trust.check', ['site-3-read-trust']])
        ->and($steps['csr-0'][3])->toContain('site-3-trustcheck')
        ->and(app(RouteUpdateEngineFlow::class)->local($operation, 'site-3-trustcheck', $read(hash('sha256', $root))))->toBe('node 3 trusts the root')
        ->and(fn () => app(RouteUpdateEngineFlow::class)->local($operation, 'site-3-trustcheck', $read(str_repeat('d', 64))))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('route.trust_rotation'))
        ->and(RouteUpdateEngineFlow::chartStep('site-3-trustcheck', false))->toBe('Install cert, publish site')
        ->and(RouteUpdateEngineFlow::chartStep('lasting-3-accounts', false))->toBe('Install cert, publish site');
});

it('takes main\'s catalog forms only: the render admitted or already desired, Swamp\'s requesters-first form, and refuses a changed answer', function (): void {
    // main's Swamp fixture: the Gateway's render and the catalog Swamp's withdrawal wrote from it, `requesters` first.
    $fixture = json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/swamp-withdrawn-catalog.json')), true, 512, JSON_THROW_ON_ERROR);
    $render = $fixture['gateway_render'];
    $records = dnsRead(hash('sha256', "address=/old.orbit/10.44.0.2\n"));
    $run = static fn (Operation $operation, string $bytes): EngineRun => new EngineRun($operation->id, ['dnsread-0-records' => $records, 'dnsread-0-catalog' => dnsRead(hash('sha256', $bytes))], 0, null);
    $guard = static fn (Operation $operation, string $bytes): string => app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $run($operation, $bytes));
    $catalog = static fn (Operation $operation, string $bytes): array => app(RouteUpdateEngineFlow::class)->input($operation, 'dns-0', $run($operation, $bytes))['files'][1];
    $refused = fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict');

    // Admitted: the render itself, and Swamp's form of it (`catalog_swamp`, main's fixture) pass.
    $admitted = dnsUpdate($render, "{\"records\":{\"new.orbit\":\"10.45.0.2\"}}\n");
    expect($guard($admitted, $render))->toBeString()->and($catalog($admitted, $render)['from_sha256'])->toBe(hash('sha256', $render))
        ->and($fixture['written'])->toBe(RouteFileGuards::swampCatalog($render))
        ->and($guard($admitted, $fixture['written']))->toBeString()->and($catalog($admitted, $fixture['written'])['from_sha256'])->toBe(hash('sha256', $fixture['written']));

    // Already desired: the render's bytes are the guard and the content, so config.apply finds nothing to change.
    $desired = dnsUpdate("{\"records\":{\"old.orbit\":\"10.44.0.2\"}}\n", $render);
    expect($guard($desired, $render))->toBeString()
        ->and($catalog($desired, $render))->toBe(['path' => '/var/lib/orbit/private-dns/catalog.json', 'content' => ['blob' => ['content' => $render]],
            'from_sha256' => hash('sha256', $render), 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']]);

    // A changed answer refuses, admitted or desired.
    $changed = str_replace('"other.example":"10.44.0.8"', '"other.example":"10.44.0.9"', $fixture['written']);
    expect($changed)->not->toBe($fixture['written'])
        ->and(fn () => $guard($admitted, $changed))->toThrow($refused)
        ->and(fn () => $guard($desired, $changed))->toThrow($refused);
});

// The catalog Swamp's withdrawal wrote on the nested VPN Node and the Gateway's render of the same state, verbatim from the dns
// crate (crates/dns/src/tests.rs, SWAMP_CATALOG and GATEWAY_CATALOG). Swamp kept the key order of the file it merged into, which no
// digest the Gateway captures names: main's guard refuses it. C2's canonical writer (ORB-6408) normalises such catalogs, and
// route.update stays off until it is released and existing catalogs are normalised.
const UPDATE_SWAMP_CATALOG = '{"records":{"gateway.orbit":"10.45.0.1","reverb.orbit":"10.45.0.1","swamp.orbit":"10.45.0.1"},"requesters":{"10.45.0.1":1,"10.45.0.10":2,"10.45.0.2":3,"10.45.0.3":4},"suffixes":{"nested-dev":"10.45.0.2","nested-prod":"10.45.0.3"},"overrides":{}}'."\n";
const UPDATE_GATEWAY_CATALOG = '{"requesters":{"10.45.0.1":1,"10.45.0.10":2,"10.45.0.2":3,"10.45.0.3":4},"records":{"gateway.orbit":"10.45.0.1","reverb.orbit":"10.45.0.1","swamp.orbit":"10.45.0.1"},"suffixes":{"nested-dev":"10.45.0.2","nested-prod":"10.45.0.3"},"overrides":[]}'."\n";

it('refuses the catalog Swamp wrote on the nested VPN Node in an earlier file\'s key order, as main does, until C2\'s canonical writer normalises it', function (): void {
    $records = dnsRead(hash('sha256', "address=/old.orbit/10.44.0.2\n"));
    $run = static fn (Operation $operation): EngineRun => new EngineRun($operation->id, ['dnsread-0-records' => $records, 'dnsread-0-catalog' => dnsRead(hash('sha256', UPDATE_SWAMP_CATALOG))], 0, null);

    // The same state, canonically: the captured bytes are neither the render, nor main's Swamp form of it, nor the canonical form.
    expect(RouteFileGuards::catalogDigest(UPDATE_SWAMP_CATALOG))->toBe(RouteFileGuards::catalogDigest(UPDATE_GATEWAY_CATALOG))
        ->and(hash('sha256', UPDATE_SWAMP_CATALOG))->not->toBeIn([hash('sha256', UPDATE_GATEWAY_CATALOG), hash('sha256', RouteFileGuards::swampCatalog(UPDATE_GATEWAY_CATALOG)),
            RouteFileGuards::catalogDigest(UPDATE_GATEWAY_CATALOG)]);
    foreach ([dnsUpdate(UPDATE_GATEWAY_CATALOG, "{\"records\":{\"new.orbit\":\"10.45.0.2\"}}\n"), dnsUpdate("{\"records\":{\"old.orbit\":\"10.44.0.2\"}}\n", UPDATE_GATEWAY_CATALOG)] as $operation) {
        expect(fn () => app(RouteUpdateEngineFlow::class)->local($operation, 'dnsguard-0', $run($operation)))
            ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict'));
    }
});

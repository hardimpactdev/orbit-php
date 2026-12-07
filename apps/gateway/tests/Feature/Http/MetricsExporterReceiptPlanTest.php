<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Instances\ProductionPhpRuntimeIdentity;
use App\Domain\Metrics\ExporterPackageOwnership;
use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Metrics\MetricsExporterOperationProjection;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->database = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-exporter-plan-');
    MigratedDatabaseCopy::write($this->database);
    config(['database.connections.sqlite.database' => $this->database, 'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(function (): void {
        DB::purge('sqlite');
        unlink($this->database);
    });
    $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->gateway = $node('gateway', '10.44.0.1');
    $this->gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $this->gateway->roles()->create(['role' => RoleName::Metrics, 'status' => 'active']);
    $this->member = $node('member', '10.44.0.2');
    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip]);
    $this->preferences = app(ExporterPreferenceRepository::class);
    $this->preferences->put($this->member->id, ExporterPreference::Disabled);
    $store = stat($this->database);
    Http::fake(['*/engine/local-plans' => Http::response(['plans' => ['metrics.exporter_enable.r1', 'metrics.exporter_disable.r1'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
    Bus::fake();
});

/**
 * Every Node reports `$actions` and `$features`. Reads answer from `$paths` (path => file.read result), else absent; the
 * package is absent, and the Metrics Node's prometheus.yml holds `old`.
 *
 * @param  list<string>  $actions
 * @param  list<string>  $features
 * @param  array<string, array<string, mixed>>  $paths
 */
function exporterNodes(array $actions, array $features, array $paths = [], array $observations = []): void
{
    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturn(new Payload(json_encode(['actions' => $actions, 'node_targets' => $actions, 'features' => $features], JSON_THROW_ON_ERROR)));
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
    $paths[MetricsExporterPrometheus] = ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', "old\n"), 'uid' => 0, 'gid' => 0, 'mode' => '0644'];
    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(static fn (int $node, array $orders): array => array_map(
        static function ($order) use ($node, $paths, $observations): array {
            $payload = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
            $input = $payload['input'];
            $value = match ($payload['action']) {
                'package.read' => $observations['package'] ?? ['present' => false, 'held' => false, 'coordinate' => null],
                'systemd.unit.read' => $observations['units'][$input['unit']] ?? ['load_state' => 'not-found'],
                'ufw.rule.list' => ['rules' => $observations['rules'][$input['comment_prefix']] ?? []],
                'file.read' => $paths[$input['path']] ?? ['state' => 'absent'],
            };

            return ['status' => 'output', 'action' => $payload['action'], 'target' => (string) $node, 'operation' => $order->operation, 'stdout' => json_encode($value, JSON_THROW_ON_ERROR)];
        }, $orders));
}

const MetricsExporterPrometheus = '/etc/orbit/metrics/prometheus.yml';
const ExporterMemberActions = ['apt.candidates_install', 'config.apply', 'file.delete_if_digest', 'file.download.ensure', 'file.ensure',
    'file.read', 'package.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.restart', 'ufw.ensure_rule',
    'docker.container.signal', 'docker.promtool.validate', 'file.overwrite_in_place', 'http.probe'];
const ExporterFeatures = ['file.download.ensure_expected_digest', 'file.read_content', 'systemd.manager.ensure_files', 'ufw.ensure_rule_tuple', 'docker.promtool.validate_rules'];

const ExporterRemovalActions = [...ExporterMemberActions, 'package.ensure', 'systemd.unit.read', 'ufw.rule.list'];
const ExporterRemovalFeatures = [...ExporterFeatures, 'systemd.unit.read_effective', 'systemd.unit.ensure_expected_identity',
    'systemd.manager.ensure_force', 'systemd.unit.ensure_reset_failed', 'ufw.rule.list_untagged', 'http.probe.body'];

it('refuses a member whose executor lacks the host actions, recording nothing and pointing to a converge', function (): void {
    exporterNodes(['file.read', 'ufw.ensure_rule'], []);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()
        ->assertJsonPath('error.code', 'metrics.executor_unavailable')
        ->assertJsonPath('error.details.converge.0.node_id', $this->member->id)
        ->assertJsonPath('error.message', 'The executor cannot run the exporter change on member, gateway. Run node:converge member --base, then node:converge gateway --base, then retry.');

    expect(Operation::query()->count())->toBe(0)
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Disabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('binds the member and Metrics Node steps under the Metrics fence, with no Swamp run', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])->assertAccepted()->json('data.id');

    $operation = Operation::query()->findOrFail($id);
    $steps = $operation->state['engine']['receipt_plan']['steps'];
    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and($operation->lock_key)->toBe(MetricsMutationFence::LockKey)
        ->and($operation->node_id)->toBe($this->member->id)
        ->and($steps['install-exporter-package']['action'])->toBe('apt.candidates_install')
        ->and($steps['install-exporter-package']['node'])->toBe($this->member->id)
        ->and($steps['publish-prometheus']['action'])->toBe('file.overwrite_in_place')
        ->and($steps['publish-prometheus']['input']['from_sha256'])->toBe(hash('sha256', "old\n"))
        ->and($steps['publish-prometheus']['node'])->toBe($this->gateway->id)
        ->and($steps['reload-prometheus']['action'])->toBe('docker.container.signal')
        ->and($steps['reload-prometheus']['input']['signal'])->toBe('HUP')
        ->and($steps['reload-prometheus']['receipt_expect'])->toBe(['signal' => 'HUP'])
        ->and(OperationEngineStep::query()->where('operation_id', $id)->where('name', 'reload-prometheus')->value('success'))->toBe('output')
        ->and($steps['remove-prometheus-candidate']['cleanup_after'])->toBe('stage-prometheus')
        ->and($steps['scrape-target']['input']['contains'])->toBe(['"10.44.0.2:9100"'])
        ->and($steps['exporter-rule-0']['input'])->toBe([
            'route' => false, 'action' => 'allow', 'source' => '10.44.0.1', 'destination' => '10.44.0.2',
            'port' => '9100', 'protocol' => 'tcp', 'comment' => 'orbit:metrics-node-exporter', 'interface_in' => 'orbit', 'ensure' => 'present',
        ])
        ->and($steps['exporter-rule-1']['input']['comment'])->toBe('orbit:metrics-cadvisor')
        ->and($steps['exporter-rule-2']['input'])->toMatchArray(['comment' => 'orbit:metrics-service-fpm-allow', 'ensure' => 'absent'])
        ->and($steps['exporter-rule-3']['input'])->toMatchArray(['comment' => 'orbit:metrics-service-caddy-allow', 'ensure' => 'absent'])
        ->and($steps['exporter-deny-fpm']['input'])->toBe([
            'route' => false, 'action' => 'deny', 'source' => 'any', 'destination' => '10.44.0.2',
            'port' => '9114', 'protocol' => 'tcp', 'comment' => 'orbit:metrics-service-fpm-deny', 'interface_in' => 'orbit', 'ensure' => 'absent',
        ])
        ->and($steps['exporter-deny-caddy']['input'])->toBe([
            'route' => false, 'action' => 'deny', 'source' => 'any', 'destination' => '10.44.0.2',
            'port' => '9103', 'protocol' => 'tcp', 'comment' => 'orbit:metrics-service-caddy-deny', 'interface_in' => 'orbit', 'ensure' => 'absent',
        ])
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Enabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('refuses while a Swamp exporter disable still rewrites prometheus.yml', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures);
    Operation::query()->create(['kind' => 'metrics.exporter_disable', 'target_type' => 'metrics', 'target_id' => $this->gateway->id,
        'node_id' => $this->member->id, 'input' => [], 'status' => 'running', 'lock_key' => 'node:'.$this->member->id]);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    expect(Operation::query()->count())->toBe(1);
});

it('refuses while another Metrics Operation holds the fence', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures);
    Operation::query()->create(['kind' => 'metrics.credentials_reset', 'target_type' => 'metrics', 'target_id' => $this->gateway->id,
        'node_id' => $this->gateway->id, 'input' => [], 'status' => 'running', 'lock_key' => MetricsMutationFence::LockKey]);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    expect(Operation::query()->count())->toBe(1);
});

/** A production Instance on the member, and its PHP runtime's user and identity marker. @return array{0: string, 1: string} */
function exporterProductionPool(Node $member): array
{
    $member->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
    $project = Project::query()->create(['name' => 'monitored', 'slug' => 'monitored', 'repository_url' => 'https://example.test/monitored.git', 'default_branch' => 'main', 'root' => 'public']);
    $user = 'orbit-app-'.$project->id;
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $member->id, 'name' => 'default', 'environment' => 'production', 'status' => 'active',
        'checkout_path' => '/home/'.$user.'/releases/initial', 'production_user' => $user, 'production_home' => '/home/'.$user, 'root' => 'public', 'selected_php_version' => '8.5']);
    $instance->update(ProductionPhpRuntimeIdentity::forProvisioning($instance, '8.5')->attributes());
    $instance->refresh();

    return [(string) $instance->production_user, ProductionPhpRuntimeIdentity::from($instance)->marker()];
}

/** @return array<string, mixed> a file.read answer for `$content`, with its head */
function exporterFile(string $content): array
{
    return ['state' => 'present', 'type' => 'file', 'uid' => 0, 'gid' => 0, 'mode' => '0644', 'sha256' => hash('sha256', $content),
        'content' => ['offset' => 0, 'length' => strlen($content), 'base64' => base64_encode($content)], 'size' => strlen($content)];
}

const ExporterDropIn = '/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf';
const ExporterIncusDropIn = '/run/systemd/system/service.d/zzz-lxc-service.conf';
const ExporterIncusDefaults = "[Service]\nProcSubset=all\nProtectProc=default\nProtectControlGroups=no\n"
    ."ProtectKernelTunables=no\nNoNewPrivileges=no\nLoadCredential=\nPrivateNetwork=no\nImportCredential=\n";

it('refuses a PHP pool whose runtime carries no Orbit identity marker, recording nothing', function (): void {
    [$user] = exporterProductionPool($this->member);
    exporterNodes(ExporterMemberActions, ExporterFeatures, [
        "/etc/orbit/php-fpm/{$user}/generated/php-fpm.conf" => exporterFile('main'),
        "/etc/orbit/php-fpm/{$user}/generated/pool.conf" => exporterFile('hand-edited'),
    ]);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()
        ->assertJsonPath('error.code', 'metrics.exporter_footprint_foreign')
        ->assertJsonPath('error.details.path', "/etc/orbit/php-fpm/{$user}/generated/pool.conf");
    expect(Operation::query()->count())->toBe(0)
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Disabled);
});

it('rewrites a pool an older template rendered when the runtime carries its Orbit identity marker', function (): void {
    [$user, $marker] = exporterProductionPool($this->member);
    exporterNodes(ExporterMemberActions, ExporterFeatures, [
        "/etc/orbit/php-fpm/{$user}/generated/php-fpm.conf" => exporterFile('main'),
        "/etc/orbit/php-fpm/{$user}/generated/pool.conf" => exporterFile("; an Orbit pool from September\n"),
        "/etc/orbit/php-fpm/{$user}/orbit.identity" => exporterFile($marker),
    ]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])->assertAccepted()->json('data.id');

    $pool = Operation::query()->findOrFail($id)->state['engine']['receipt_plan']['steps']['exporter-pool-0'];
    expect($pool['action'])->toBe('config.apply')
        ->and(json_encode($pool['input'], JSON_THROW_ON_ERROR))->toContain(hash('sha256', "; an Orbit pool from September\n"));
});

it('refuses a foreign exporter drop-in, recording nothing', function (): void {
    exporterNodes(ExporterMemberActions, ExporterFeatures, [ExporterDropIn => exporterFile("[Service]\nExecStart=\nExecStart=/opt/my-exporter\n")]);

    $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])
        ->assertConflict()
        ->assertJsonPath('error.code', 'metrics.exporter_footprint_foreign')
        ->assertJsonPath('error.details.path', ExporterDropIn);
    expect(Operation::query()->count())->toBe(0)
        ->and($this->preferences->get($this->member->id))->toBe(ExporterPreference::Disabled);
});

it('replaces an Orbit-marked drop-in only while it still holds what admission read', function (): void {
    $old = "# Managed by Orbit: metrics\n[Service]\nExecStart=\nExecStart=/usr/bin/prometheus-node-exporter --old\n";
    exporterNodes(ExporterMemberActions, ExporterFeatures, [ExporterDropIn => exporterFile($old)]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])->assertAccepted()->json('data.id');

    $write = collect(Operation::query()->findOrFail($id)->state['engine']['receipt_plan']['steps'])
        ->first(fn (array $step): bool => ($step['input']['path'] ?? null) === ExporterDropIn);
    expect($write['action'])->toBe('file.ensure')->and($write['input']['from_sha256'])->toBe(hash('sha256', $old));
});

it('records that Orbit installed the package from a completed install receipt, and a disable carries it', function (): void {
    exporterNodes(ExporterRemovalActions, ExporterRemovalFeatures);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->twice();
    $id = $this->putJson('/api/v1/metrics/exporters/'.$this->member->id, [])->assertAccepted()->json('data.id');
    $ownership = app(ExporterPackageOwnership::class);
    expect($ownership->owns($this->member->id))->toBeFalse();

    OperationEngineStep::query()->where('operation_id', $id)->where('name', 'install-exporter-package')->update(['status' => 'done']);
    $operation = Operation::query()->findOrFail($id);
    $state = $operation->state;
    $state['engine'] = [...$state['engine'], 'started_ms' => 1, 'finished_ms' => 2, 'receipt_outcome' => ['status' => 'succeeded', 'published' => true]];
    $operation->forceFill(['state' => $state])->save();
    app(MetricsExporterOperationProjection::class)->applyReceipt($operation);

    expect($ownership->owns($this->member->id))->toBeTrue()
        ->and(Operation::query()->findOrFail($id)->status->value)->toBe('succeeded');
    $disable = $this->deleteJson('/api/v1/metrics/exporters/'.$this->member->id)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($disable);
    $steps = $operation->state['engine']['receipt_plan']['steps'];
    expect($operation->input['package_owned'])->toBeTrue()
        ->and(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and($steps['verify-exporter-package-absent']['receipt_expect'])->toBe(['present' => false]);
    OperationEngineStep::query()->where('operation_id', $disable)->where('name', 'verify-exporter-package-absent')->update(['status' => 'done']);
    $state = $operation->state;
    $state['engine'] = [...$state['engine'], 'started_ms' => 3, 'finished_ms' => 4, 'receipt_outcome' => ['status' => 'succeeded']];
    $operation->forceFill(['state' => $state])->save();
    app(MetricsExporterOperationProjection::class)->applyReceipt($operation);

    expect($ownership->owns($this->member->id))->toBeFalse()
        ->and($operation->fresh()->result['preference_only'])->toBeFalse();
});


it('withdraws scrape targets before taking down the owned member and restoring its PHP pool', function (): void {
    [$user, $marker] = exporterProductionPool($this->member);
    $generated = "/etc/orbit/php-fpm/{$user}/generated";
    $drop = "# Managed by Orbit: metrics\n[Service]\n";
    exporterNodes(ExporterRemovalActions, ExporterRemovalFeatures, [
        ExporterDropIn => exporterFile($drop),
        ExporterIncusDropIn => exporterFile(ExporterIncusDefaults),
        "{$generated}/php-fpm.conf" => exporterFile('main'),
        "{$generated}/pool.conf" => exporterFile('status-enabled'),
        "/etc/orbit/php-fpm/{$user}/orbit.identity" => exporterFile($marker),
    ], [
        'package' => ['present' => true],
        'units' => ['prometheus-node-exporter.service' => [
            'load_state' => 'loaded', 'active_state' => 'active', 'fragment_path' => '/usr/lib/systemd/system/prometheus-node-exporter.service',
            'drop_in_paths' => ExporterDropIn.' '.ExporterIncusDropIn,
        ]],
    ]);
    app(ExporterPackageOwnership::class)->record($this->member->id);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->deleteJson('/api/v1/metrics/exporters/'.$this->member->id)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    $steps = $operation->state['engine']['receipt_plan']['steps'];
    $ordered = array_keys($steps);
    expect(array_search('verify-scrape-withdrawal', $ordered))->toBeLessThan(array_search('stop-unit-0', $ordered))
        ->and($steps['verify-scrape-withdrawal']['input']['lacks'])->toBe(['"10.44.0.2:9100"', '"10.44.0.2:9102"', '"10.44.0.2:9103"', '"10.44.0.2:9114"'])
        ->and($steps['verify-incus-service-defaults']['receipt_expect'])->toBe(['type' => 'file', 'uid' => 0, 'sha256' => hash('sha256', ExporterIncusDefaults)])
        ->and($steps['stop-unit-0']['input']['expected_identity']['drop_in_paths'])->toBe(ExporterDropIn.' '.ExporterIncusDropIn)
        ->and($steps['restore-pool-0']['action'])->toBe('config.apply')
        ->and(json_encode($steps['restore-pool-0']['input'], JSON_THROW_ON_ERROR))->toContain(hash('sha256', 'status-enabled'))
        ->and($steps['remove-exporter-package']['input']['state'])->toBe('absent');
});

it('preserves the service and package when the Incus drop-in has operator changes', function (): void {
    exporterNodes(ExporterRemovalActions, ExporterRemovalFeatures, [
        ExporterDropIn => exporterFile("# Managed by Orbit: metrics\n[Service]\n"),
        ExporterIncusDropIn => exporterFile(ExporterIncusDefaults."ExecStart=/opt/another-exporter\n"),
    ], [
        'package' => ['present' => true],
        'units' => ['prometheus-node-exporter.service' => [
            'load_state' => 'loaded', 'active_state' => 'active', 'fragment_path' => '/usr/lib/systemd/system/prometheus-node-exporter.service',
            'drop_in_paths' => ExporterDropIn.' '.ExporterIncusDropIn,
        ]],
    ]);
    app(ExporterPackageOwnership::class)->record($this->member->id);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->deleteJson('/api/v1/metrics/exporters/'.$this->member->id)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    $steps = $operation->state['engine']['receipt_plan']['steps'];

    expect(array_intersect_key($steps, array_flip(['stop-unit-0', 'refresh-packaged-service', 'remove-exporter-package'])))->toBe([])
        ->and($operation->state['exporter_residue'])->toContain(['package' => 'prometheus-node-exporter', 'reason' => 'operator_service']);
});

it('refuses a foreign managed path before changing the preference, or creating an Operation', function (array $file): void {
    $this->preferences->put($this->member->id, ExporterPreference::Enabled);
    exporterNodes(ExporterRemovalActions, ExporterRemovalFeatures, [ExporterDropIn => $file]);

    $this->deleteJson('/api/v1/metrics/exporters/'.$this->member->id)
        ->assertConflict()->assertJsonPath('error.code', 'metrics.exporter_footprint_foreign');
    $this->assertDatabaseCount('operations', 0);
    $this->assertDatabaseCount('operation_engine_steps', 0);
    expect($this->preferences->get($this->member->id))->toBe(ExporterPreference::Enabled);
})->with([
    'foreign file' => [exporterFile('[Service]')],
    'symlink' => [['state' => 'present', 'type' => 'symlink']],
]);

it('withdraws only the exact tagged Metrics allow and lists older untagged allows as residue', function (): void {
    $tagged = ['route' => false, 'action' => 'allow', 'source' => '10.44.0.1', 'destination' => '10.44.0.2',
        'port' => '9100', 'protocol' => 'tcp', 'comment' => 'orbit:metrics-node-exporter', 'interface_in' => 'orbit'];
    $differing = [...$tagged, 'comment' => 'orbit:metrics-cadvisor', 'port' => '9102', 'destination' => '10.44.0.9'];
    $legacy = array_diff_key([...$tagged, 'comment' => '', 'destination' => 'any'], ['interface_in' => true]);
    exporterNodes(ExporterRemovalActions, ExporterRemovalFeatures, observations: [
        'rules' => ['orbit:metrics-' => [$tagged, $differing], '' => [$legacy]],
    ]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();

    $id = $this->deleteJson('/api/v1/metrics/exporters/'.$this->member->id)->assertAccepted()->json('data.id');
    $state = Operation::query()->findOrFail($id)->state;
    $steps = $state['engine']['receipt_plan']['steps'];

    expect($steps['withdraw-allow-0']['input'])->toBe([...$tagged, 'ensure' => 'absent'])
        ->and($steps)->not->toHaveKey('withdraw-allow-1')
        ->and($state['exporter_residue'])->toBe([
            ['rule' => 'orbit:metrics-cadvisor', 'reason' => 'rule_tuple_differs'],
            ['rule' => $legacy, 'reason' => 'untagged_rule'],
        ]);
});

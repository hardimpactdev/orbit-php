<?php

declare(strict_types=1);

use App\Actions\Operations\CancelOperationAction;
use App\Domain\Operations\OperationStatus;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A clone retry admitted after a failed preview: its pending Route's published record was cleared at admission. */
function cancelledCloneRetry(bool $wasPublished, OperationStatus $status): array
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'prod', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit', 'tld' => 'prod.orbit']));
    $project = Project::query()->create(['name' => 'shop', 'slug' => 'shop', 'type' => 'laravel-app',
        'repository_url' => 'https://github.com/laravel/laravel.git', 'default_branch' => 'main', 'root' => 'public']);
    $target = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'production',
        'checkout_path' => '/home/orbit-app-'.$project->id.'/releases/initial', 'status' => 'reserved']);
    $route = Route::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'domain' => 'shop.prod.orbit',
        'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending', 'sites_published' => false]);
    $operation = Operation::query()->create(['kind' => 'instance.clone', 'target_type' => 'instance', 'target_id' => $target->id,
        'node_id' => $node->id, 'input' => ['instance_id' => $target->id, 'route_id' => $route->id, 'preview_was_published' => $wasPublished],
        'status' => $status, 'state' => [], 'sequence' => 1, 'attempts' => 0]);

    return [$operation, $route];
}

it('puts the published record back when a retry is cancelled before its run', function (OperationStatus $status): void {
    [$operation, $route] = cancelledCloneRetry(true, $status);

    app(CancelOperationAction::class)->execute($operation->refresh());

    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and($route->refresh()->sites_published)->toBeTrue();
})->with(['waiting on another Route write' => [OperationStatus::Waiting], 'queued before its start' => [OperationStatus::Queued]]);

it('leaves the record alone when the cancelled attempt was the first', function (): void {
    [$operation, $route] = cancelledCloneRetry(false, OperationStatus::Waiting);

    app(CancelOperationAction::class)->execute($operation->refresh());

    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and($route->refresh()->sites_published)->toBeFalse();
});

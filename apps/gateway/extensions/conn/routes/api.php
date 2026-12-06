<?php

declare(strict_types=1);

use App\Http\Middleware\RecordCommandActivity;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireEnabledExtension;
use App\Http\Middleware\RequireNodeAccess;
use Illuminate\Support\Facades\Route;
use Orbit\Extensions\Conn\Http\Controllers\ConnAttentionController;
use Orbit\Extensions\Conn\Http\Controllers\ConnEnvironmentsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnInstancesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnLaunchesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnManagedTargetsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnModelPricesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnNodesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnOperationsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnPairingsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnProfilesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnProjectBranchesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnProjectsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnPushCredentialsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnPushDevicesController;
use Orbit\Extensions\Conn\Http\Controllers\ConnRealtimeController;
use Orbit\Extensions\Conn\Http\Controllers\ConnReservationsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnSessionsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnTasksController;
use Orbit\Extensions\Conn\Http\Controllers\ConnThreadsController;
use Orbit\Extensions\Conn\Http\Controllers\ConnThreadUsageController;
use Orbit\Extensions\Conn\Http\Middleware\AuthenticateConnManagedTarget;
use Orbit\Extensions\Conn\Http\Middleware\RequireConnManagedTargets;
use Orbit\Extensions\Conn\Http\Middleware\RequireConnPush;

// Conn reuses node access (/reference/conn#access): a server is reached through its registering Node.
// Registration needs none: it ties the server to the calling Node.
Route::middleware([
    'api',
    RequireActiveWireGuardPeer::class,
    RequireEnabledExtension::class.':conn',
])->prefix('api/v1/conn')->group(function (): void {
    Route::post('environments', [ConnEnvironmentsController::class, 'store'])->name('conn:environment:register');

    Route::middleware(RequireNodeAccess::class)->group(function (): void {
        Route::get('me', [ConnNodesController::class, 'show'])->name('conn:me');
        Route::get('operations/{operation}', [ConnOperationsController::class, 'show'])->whereNumber('operation')->name('conn:operation:show');
        Route::post('operations/{operation}/cancel', [ConnOperationsController::class, 'cancel'])->whereNumber('operation')->name('conn:operation:cancel');
        Route::withoutMiddleware(RecordCommandActivity::class)->group(function (): void {
            Route::get('launches', [ConnLaunchesController::class, 'index'])->name('conn:launch:list');
            Route::post('launches', [ConnLaunchesController::class, 'store'])->withoutMiddleware(RequireNodeAccess::class)->name('conn:launch:create');
            Route::get('launches/{operation_id}', [ConnLaunchesController::class, 'show'])->whereNumber('operation_id')->name('conn:launch:show');
            Route::post('launches/{operation_id}/cancel', [ConnLaunchesController::class, 'cancel'])->whereNumber('operation_id')->name('conn:launch:cancel');
            Route::post('launches/{operation_id}/retry', [ConnLaunchesController::class, 'retry'])->whereNumber('operation_id')->name('conn:launch:retry');
        });
        // Profile events (/reference/conn#profile-events): NATS WebSocket discovery for Conn profile notices.
        Route::withoutMiddleware(RecordCommandActivity::class)->group(function (): void {
            Route::get('realtime', [ConnRealtimeController::class, 'show'])->name('conn:realtime:show');
        });
        Route::put('me/profile', [ConnNodesController::class, 'bindProfile'])->name('conn:me:profile');
        Route::middleware(RequireConnPush::class)->group(function (): void {
            Route::put('me/push-device', [ConnPushDevicesController::class, 'upsert'])->name('conn:me:push-device:upsert');
            Route::get('me/push-device', [ConnPushDevicesController::class, 'show'])->name('conn:me:push-device:show');
            Route::delete('me/push-device/{device_id}', [ConnPushDevicesController::class, 'destroy'])->whereUuid('device_id')->name('conn:me:push-device:destroy');
            Route::post('environments/{environment}/attention', [ConnAttentionController::class, 'native'])->name('conn:attention:record');
            Route::get('push-credentials', [ConnPushCredentialsController::class, 'show'])->name('conn:push-credentials:show');
            Route::put('push-credentials', [ConnPushCredentialsController::class, 'update'])->name('conn:push-credentials:set');
        });
        Route::get('profiles', [ConnProfilesController::class, 'index'])->name('conn:profile:list');
        Route::post('profiles', [ConnProfilesController::class, 'store'])->name('conn:profile:create');
        Route::prefix('profiles/{profile}')->where(['profile' => '.+'])->controller(ConnProfilesController::class)->group(function (): void {
            Route::get('settings', 'settings')->name('conn:profile:settings:show');
            Route::put('settings', 'replaceSettings')->name('conn:profile:settings:update');
            Route::patch('settings', 'patchSettings')->name('conn:profile:settings:patch');
            Route::get('panels', 'panels')->name('conn:profile:panel:list');
            Route::put('panels', 'upsertPanel')->name('conn:profile:panel:upsert');
            Route::delete('panels/{panel_id}', 'deletePanel')->name('conn:profile:panel:delete');
        });
        Route::get('projects/{project}/branches', [ConnProjectBranchesController::class, 'index'])->whereNumber('project')->name('conn:project:branches');
        Route::get('projects', [ConnProjectsController::class, 'index'])->withoutMiddleware(RecordCommandActivity::class)->name('conn:project:list');
        Route::get('projects/{project}/instances/check', [ConnProjectsController::class, 'checkInstanceName'])
            ->withoutMiddleware(RecordCommandActivity::class)->whereNumber('project')->name('conn:instance:name:check');
        Route::post('projects/{project}/instances', [ConnProjectsController::class, 'createInstance'])->whereNumber('project')->name('conn:instance:create');
        // Reserved clones (/reference/conn#reserve-a-clone): made when a new thread opens, named when its user submits.
        Route::post('projects/{project}/reservations', [ConnReservationsController::class, 'store'])->whereNumber('project')->name('conn:reservation:create');
        Route::get('reservations/{reservation}', [ConnReservationsController::class, 'show'])->whereUuid('reservation')
            ->withoutMiddleware(RecordCommandActivity::class)->name('conn:reservation:show');
        Route::delete('reservations/{reservation}', [ConnReservationsController::class, 'destroy'])->whereUuid('reservation')->name('conn:reservation:release');
        Route::post('reservations/{reservation}/finalize', [ConnReservationsController::class, 'finalize'])->whereUuid('reservation')->name('conn:reservation:finalize');
        Route::get('instances/{instance_id}/work', [ConnInstancesController::class, 'work'])
            ->withoutMiddleware(RecordCommandActivity::class)->whereNumber('instance_id')->name('conn:instance:work');
        Route::post('instances/{instance_id}/destroy', [ConnInstancesController::class, 'destroy'])->whereNumber('instance_id')->name('conn:instance:destroy');
        Route::post('instances/{instance_id}/complete', [ConnInstancesController::class, 'complete'])->whereNumber('instance_id')->name('conn:instance:complete');
        Route::get('environments', [ConnEnvironmentsController::class, 'index'])->name('conn:environment:list');
        // Renew the Gateway session for an Instance server (/reference/conn#renewal-of-an-instance-server).
        Route::post('environments/{environment}/renew', [ConnEnvironmentsController::class, 'renew'])->name('conn:environment:renew');
        Route::get('environments/{environment}/session', [ConnSessionsController::class, 'show'])->name('conn:environment:session');
        Route::post('environments/{environment}/sessions/cleanup', [ConnEnvironmentsController::class, 'cleanup'])->name('conn:environment:cleanup');
        Route::delete('environments/{environment}', [ConnEnvironmentsController::class, 'destroy'])->name('conn:environment:unregister');
        // The read-only Tasks panel (/reference/conn#tasks-panel): the task list and show, read for a device.
        Route::middleware(RequireEnabledExtension::class.':tasks')->withoutMiddleware(RecordCommandActivity::class)->group(function (): void {
            Route::get('tasks', [ConnTasksController::class, 'index'])->name('conn:task:list');
            Route::get('tasks/{task}', [ConnTasksController::class, 'show'])->whereNumber('task')->name('conn:task:show');
        });
        Route::get('threads', [ConnThreadsController::class, 'index'])->withoutMiddleware(RecordCommandActivity::class)->name('conn:thread:list');
        Route::post('environments/{environment}/threads', [ConnThreadsController::class, 'store'])->name('conn:thread:record');
        // Thread usage (/reference/conn#thread-usage): Conn Server pushes it after every run, so it records no activity.
        Route::withoutMiddleware(RecordCommandActivity::class)->group(function (): void {
            Route::post('environments/{environment}/threads/{threadId}/usage', [ConnThreadUsageController::class, 'store'])->name('conn:thread:usage:record');
            Route::get('environments/{environment}/threads/{threadId}/usage', [ConnThreadUsageController::class, 'show'])->name('conn:thread:usage:show');
        });
        Route::get('model-prices', [ConnModelPricesController::class, 'index'])->name('conn:model-price:list');
        Route::post('model-prices', [ConnModelPricesController::class, 'store'])->name('conn:model-price:create');
        Route::get('environments/{environment}/pairings', [ConnPairingsController::class, 'index'])->name('conn:pairing:list');
        Route::get('environments/{environment}/pairings/{pairing}', [ConnPairingsController::class, 'show'])->whereNumber('pairing')->name('conn:pairing:show');
        Route::post('environments/{environment}/pairings', [ConnPairingsController::class, 'store'])->name('conn:pairing:create');
        Route::post('environments/{environment}/pairings/revoke', [ConnPairingsController::class, 'revoke'])->name('conn:pairing:revoke');
    });
});

// Managed grant revocation (/reference/conn#managed-grant-revocation), behind `orbit.conn.managed_targets`, which every route
// checks before the peer and the extension. The caller route needs a direct edge, never Gateway authority, so it skips
// RequireNodeAccess. Target routes record no activity: they carry tokens and run every second.
Route::middleware(['api', RequireConnManagedTargets::class])->prefix('api/v1/conn')->group(function (): void {
    Route::post('environments/{environment}/managed-tokens', [ConnManagedTargetsController::class, 'issue'])->name('conn:managed:token:create');
    Route::middleware(AuthenticateConnManagedTarget::class)->withoutMiddleware(RecordCommandActivity::class)->prefix('managed')->group(function (): void {
        Route::post('realtime', [ConnManagedTargetsController::class, 'realtime'])->name('conn:managed:realtime');
        Route::post('broadcasting/auth', [ConnManagedTargetsController::class, 'broadcastingAuth'])->name('conn:managed:broadcasting-auth');
        Route::post('authority', [ConnManagedTargetsController::class, 'authority'])->name('conn:managed:authority');
        Route::post('introspect', [ConnManagedTargetsController::class, 'introspect'])->name('conn:managed:introspect');
        Route::post('ack', [ConnManagedTargetsController::class, 'ack'])->name('conn:managed:ack');
    });
    Route::middleware([RequireConnPush::class, AuthenticateConnManagedTarget::class])->withoutMiddleware(RecordCommandActivity::class)->prefix('managed')->group(function (): void {
        Route::post('attention', [ConnAttentionController::class, 'managed'])->name('conn:managed:attention');
    });
});

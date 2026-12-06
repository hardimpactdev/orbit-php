<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Deployment\ProductionContainerUnits;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceState;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Schedule;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use SensitiveParameter;
use Throwable;

final readonly class ScheduleTargetResolver
{
    public function __construct(
        private ScheduleRuntimeAccountResolver $accounts,
    ) {}

    public function resolve(ScheduleTargetType $type, int $id): ScheduleTarget
    {
        if ($id < 1) {
            $this->invalid();
        }

        try {
            return match ($type) {
                ScheduleTargetType::Node => $this->node(Node::query()->findOrFail($id)),
                ScheduleTargetType::Instance => $this->instance(
                    Instance::query()->with('node')->findOrFail($id),
                ),
            };
        } catch (ModelNotFoundException) {
            $this->invalid();
        }
    }

    /** The Placement alone: the host Node, the user and the working directory, with no read of the Node. */
    public function placement(ScheduleTargetType $type, int $id, bool $allowContainer = false): ScheduleTarget
    {
        if ($id < 1) {
            $this->invalid();
        }

        try {
            $target = match ($type) {
                ScheduleTargetType::Node => $this->node(Node::query()->findOrFail($id), lookup: false),
                ScheduleTargetType::Instance => $this->instance(Instance::query()->with('node')->findOrFail($id), lookup: false),
            };
            if ($target->container !== null && ! isset($target->container['release']) && ! $allowContainer
                && ! (RustContainerSchedule::selected() && ($target->instance?->placedOnAppDev() ?? false))) {
                throw new ResourceOperationException('schedule.target_unsupported',
                    'Creating container Schedules is not available yet; migrated Schedules support list, show and logs.', 409);
            }

            return $target;
        } catch (ModelNotFoundException) {
            $this->invalid();
        }
    }

    public function placementOf(#[SensitiveParameter] Schedule $schedule): ScheduleTarget
    {
        $target = $schedule->trigger === ScheduleTrigger::Container ? $this->forSchedule($schedule) : $this->placement($this->typeForModel($schedule->target_type), $schedule->target_id, allowContainer: true);
        if ($target->node->id !== $schedule->host_node_id) {
            $this->unavailable();
        }

        return $target;
    }

    public function forSchedule(#[SensitiveParameter] Schedule $schedule): ScheduleTarget
    {
        $type = $this->typeForModel($schedule->target_type);
        $target = $schedule->trigger === ScheduleTrigger::Container
            ? $this->instance(Instance::query()->with('node')->findOrFail($schedule->target_id), applicationUser: true)
            : $this->resolve($type, $schedule->target_id);

        if ($target->node->id !== $schedule->host_node_id) {
            $this->unavailable();
        }

        return $target;
    }

    public function forInstallation(#[SensitiveParameter] Schedule $schedule, bool $clone = false): ScheduleTarget
    {
        if (! is_string($schedule->source_definition_id)) {
            return $this->forSchedule($schedule);
        }

        if (! Instance::isMorphType($schedule->target_type)) {
            $this->unavailable();
        }

        $instance = Instance::query()
            ->with('node')
            ->findOrFail($schedule->target_id);

        if (
            $instance->node->status !== LifecycleStatus::Active
            || $instance->status === InstanceState::Removing
        ) {
            $this->unavailable();
        }

        InstanceMigration::assertSettled($instance);
        $target = $this->instance($instance, requireActive: false, lookup: ! $clone);
        if ($clone && $instance->placedOnAppProd() && $target->container === null) {
            // Clone admission precedes account creation. The clone creates the primary group with the same name as the user.
            $target = new ScheduleTarget(node: $target->node, user: $target->user, group: $target->user, home: $instance->production_home,
                workingDirectory: $target->workingDirectory, shell: $target->shell, loginShell: $target->loginShell, instance: $instance);
        }

        if ($target->node->id !== $schedule->host_node_id) {
            $this->unavailable();
        }

        return $target;
    }

    public function forInspection(#[SensitiveParameter] Schedule $schedule): ScheduleTarget
    {
        $type = $this->typeForModel($schedule->target_type);

        try {
            $target = match ($type) {
                ScheduleTargetType::Node => $this->node(
                    Node::query()->findOrFail($schedule->target_id),
                    requireActive: false,
                ),
                ScheduleTargetType::Instance => $this->instance(
                    Instance::query()->with('node')->findOrFail($schedule->target_id),
                    requireActive: false,
                    applicationUser: $schedule->trigger === ScheduleTrigger::Container,
                ),
            };
        } catch (ModelNotFoundException) {
            $this->unavailable();
        }

        return $target;
    }

    public function forRemoval(#[SensitiveParameter] Schedule $schedule): ScheduleTarget
    {
        $target = $this->forInspection($schedule);
        if ($target->instance !== null) {
            InstanceMigration::assertSettled($target->instance);
        }

        if ($target->node->id !== $schedule->host_node_id) {
            $this->unavailable();
        }

        return $target;
    }

    public function typeForModel(string $model): ScheduleTargetType
    {
        return match (true) {
            $model === Node::class => ScheduleTargetType::Node,
            Instance::isMorphType($model) => ScheduleTargetType::Instance,
            default => $this->invalid(),
        };
    }

    private function node(Node $node, bool $requireActive = true, bool $lookup = true): ScheduleTarget
    {
        $this->assertNode($node, $requireActive);
        if (! $lookup) {
            return new ScheduleTarget(node: $node, user: $node->user, group: null, home: null, workingDirectory: null,
                shell: null, loginShell: true, instance: null);
        }
        $account = $this->account($node, $node->user);
        $this->assertAccount($account, $node);

        return new ScheduleTarget(
            node: $node,
            user: $account->user,
            group: $account->group,
            home: $account->home,
            workingDirectory: $account->home,
            shell: $account->shell,
            loginShell: true,
            instance: null,
        );
    }

    private function instance(Instance $instance, bool $requireActive = true, bool $lookup = true, bool $applicationUser = false): ScheduleTarget
    {
        $instance->loadMissing('node');
        $this->assertNode($instance->node, $requireActive);

        if ($requireActive) {
            InstanceMigration::assertSettled($instance);
        }
        if (
            $requireActive
            && ($instance->status !== InstanceState::Active
                || $instance->provisioning_step !== 'active')
        ) {
            $this->unavailable();
        }

        $production = ProductionContainerRelease::target($instance);
        if ($production !== null) {
            return new ScheduleTarget(node: $instance->node, user: 'orbit', group: 'orbit', home: '/home/orbit',
                workingDirectory: ProductionContainerUnits::directory($instance), shell: '/bin/bash', loginShell: true,
                instance: $instance, container: $production);
        }

        $runtime = $instance->runtime()->first();
        if ($runtime !== null && ! InstanceMigration::pending($instance)) {
            $user = $applicationUser && $instance->placedOnAppDev() ? 'www-data' : ($applicationUser ? 'orbit' : $instance->node->user);
            if (! in_array($user, ['orbit', 'agent', 'www-data'], true)) {
                $this->unavailable();
            }

            return new ScheduleTarget(node: $instance->node, user: $user, group: $user, home: $user === 'www-data' ? '/var/www' : '/home/'.$user,
                workingDirectory: $instance->source_is_laravel === true ? InstanceContainer::application($instance) : InstanceHostIntent::Workspace,
                shell: '/bin/bash', loginShell: true, instance: $instance,
                container: ['project' => $runtime->incus_project, 'name' => $runtime->container_name]);
        }
        if (! $lookup) {
            [$user, $workingDirectory, $loginShell] = match (true) {
                $instance->placedOnAppDev() => [$instance->node->user,
                    $instance->source_is_laravel === true ? $instance->applicationDirectory() : $instance->checkout_path, true],
                $instance->placedOnAppProd() && is_string($instance->production_user) && is_string($instance->production_home) => [$instance->production_user,
                    $instance->source_is_laravel === true ? $instance->applicationDirectory() : $instance->production_home.'/current', false],
                default => $this->unavailable(),
            };
            if (! $this->safePath($workingDirectory) || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $user) !== 1) {
                $this->unavailable();
            }

            return new ScheduleTarget(node: $instance->node, user: $user, group: null, home: null, workingDirectory: $workingDirectory,
                shell: $loginShell ? null : '/bin/bash', loginShell: $loginShell, instance: $instance);
        }
        if ($instance->placedOnAppDev()) {
            $account = $this->account($instance->node, $instance->node->user);
            $this->assertAccount($account, $instance->node);
            $workingDirectory = $instance->source_is_laravel === true ? $instance->applicationDirectory() : $instance->checkout_path;
            $loginShell = true;
        } elseif ($instance->placedOnAppProd()) {
            $user = $instance->production_user;
            $home = $instance->production_home;

            if (! is_string($user) || ! is_string($home)) {
                $this->unavailable();
            }

            $account = $this->account($instance->node, $user);

            if (
                $account->user !== $user
                || $account->home !== $home
                || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $account->group) !== 1
            ) {
                $this->unavailable();
            }

            $account = new ScheduleRuntimeAccount($user, $account->group, $home, '/bin/bash');
            $workingDirectory = $instance->source_is_laravel === true ? $instance->applicationDirectory() : "{$home}/current";
            $loginShell = false;
        } else {
            $this->unavailable();
        }

        if (! $this->safePath($workingDirectory)) {
            $this->unavailable();
        }

        return new ScheduleTarget(
            node: $instance->node,
            user: $account->user,
            group: $account->group,
            home: $account->home,
            workingDirectory: $workingDirectory,
            shell: $account->shell,
            loginShell: $loginShell,
            instance: $instance,
        );
    }

    private function assertNode(Node $node, bool $requireActive): void
    {
        if ($node->platform !== 'linux') {
            throw new ResourceOperationException(
                'schedule.platform_unsupported',
                'Schedules require a Linux node.',
                422,
            );
        }

        if (
            ($requireActive && $node->status !== LifecycleStatus::Active)
            || ! is_string($node->wireguard_ip)
            || $node->wireguard_ip === ''
        ) {
            $this->unavailable();
        }
    }

    private function assertAccount(ScheduleRuntimeAccount $account, Node $node): void
    {
        if (
            $account->user !== $node->user
            || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $account->user) !== 1
            || preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $account->group) !== 1
            || ! $this->safePath($account->home)
            || ! $this->safePath($account->shell)
        ) {
            $this->unavailable();
        }
    }

    private function account(Node $node, string $user): ScheduleRuntimeAccount
    {
        try {
            return $this->accounts->resolve($node, $user);
        } catch (ScheduleOperationException $exception) {
            throw $exception;
        } catch (Throwable) {
            $this->unavailable();
        }
    }

    private function safePath(string $path): bool
    {
        return
            str_starts_with($path, '/')
            && ! str_contains($path, "\n")
            && ! str_contains($path, "\r")
            && array_all(
                array_slice(explode('/', $path), 1),
                static fn (string $part): bool => ! in_array($part, ['', '.', '..'], strict: true),
            );
    }

    private function invalid(): never
    {
        throw new ResourceOperationException(
            ScheduleErrorCode::TargetInvalid->value,
            'The Schedule target is invalid.',
        );
    }

    private function unavailable(): never
    {
        throw new ResourceOperationException(
            ScheduleErrorCode::TargetUnavailable->value,
            'The Schedule target is unavailable.',
            409,
        );
    }
}

<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Tasks\TaskSyncEngineFlow;

/** A Node executor that can run both task check plans, so a check binds its plan instead of answering 409 `tasks.executor_unavailable`. */
final class TaskCheckExecutor
{
    /** @param  callable(callable(): void): void  $cleanup  registers the fixture database's removal, such as `$this->beforeApplicationDestroyed(...)` */
    public static function install(callable $cleanup): RustExecutorFixture
    {
        return RustExecutorFixture::install(['tasks.check.r1', 'tasks.check.r2'], [
            'incus.instance.read', 'account.read', 'git.worktree.snapshot', 'guest.path.clear', 'guest.receipt.read', 'guest.output.read',
            'systemd.guest_service.start', 'systemd.guest_service.observe', 'systemd.guest_service.read', 'systemd.guest_service.stop',
            'git.merge', 'git.commit', 'git.ref.ensure', 'git.tree.export', 'guest.dir.stage', 'guest.file.write',
        ], ['systemd.guest_service.environment', ...TaskSyncEngineFlow::GuestFeatures], $cleanup);
    }
}

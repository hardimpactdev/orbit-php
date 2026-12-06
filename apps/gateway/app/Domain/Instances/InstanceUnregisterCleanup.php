<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Processes\ProcessLifecycleInput;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Instance;
use App\Models\Process;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Str;
use RuntimeException;

/** Plans host cleanup from a locked Instance inventory and signed, read-only executor observations. */
final readonly class InstanceUnregisterCleanup
{
    private const array FileActions = ['file.ensure', 'file.read'];

    private const array UnitActions = ['systemd.unit.ensure', 'systemd.unit.read', 'systemd.manager.ensure'];

    private const array UnitFeatures = ['file.ensure.absent_link_revision', 'file.read.owner_line', 'file.read_entries',
        'systemd.unit.read_effective', 'systemd.unit.read_unit_drop_ins', 'systemd.unit.strict_parity', 'systemd.unit.ensure_reset_failed',
        'systemd.unit.ensure_preserve_enabled', 'systemd.manager.ensure_force'];

    private const array DockerLabels = ['orbit.managed', 'orbit.container.kind', 'orbit.process.id'];

    private const int EnvironmentRange = 32768;

    private const int MaximumSealedFile = 1048576;

    public function __construct(private EngineBus $bus, private RustReceiptPlan $receipts) {}

    /** @param list<Process> $processes
     * @param list<Schedule> $schedules
     * @return array<string,array<string,mixed>>
     */
    public function inventory(Instance $instance, array $processes, array $schedules): array
    {
        $items = [];
        foreach ($schedules as $schedule) {
            if ($schedule->trigger === ScheduleTrigger::Swamp) {
                continue;
            }
            if ($schedule->trigger !== ScheduleTrigger::Node || ! Str::isUuid($schedule->id)) {
                throw self::conflict();
            }
            $id = $schedule->id;
            $base = 'orbit-schedule-'.$id;
            $items['schedule-'.$id] = [
                'node' => $schedule->host_node_id, 'timer' => true,
                'timeout' => min(300_000, max(2_000, $schedule->timeout_seconds * 1000 + 5000)),
                'units' => [$base.'.timer', $base.'.service'],
                'files' => [
                    '/etc/systemd/system/'.$base.'.timer' => 'X-Orbit-Schedule-ID='.$id,
                    '/etc/systemd/system/'.$base.'.service' => 'X-Orbit-Schedule-ID='.$id,
                    '/etc/orbit/schedules/'.$id.'.sh' => '# X-Orbit-Schedule-ID='.$id,
                    '/etc/orbit/schedules/'.$id.'.complete' => '# X-Orbit-Schedule-ID='.$id,
                ],
                'link' => '/etc/systemd/system/timers.target.wants/'.$base.'.timer',
            ];
        }
        $vite = false;
        foreach ($processes as $process) {
            if ($process->retired_runtime !== null) {
                // A failed runtime switch can leave both render families at the same Process ID.
                throw self::conflict();
            }
            $id = $process->id;
            $item = ['node' => $instance->node_id, 'environment' => '/etc/orbit/processes/'.$id, 'process' => $id];
            if ($process->runtime === ProcessRuntime::Docker) {
                $items['process-'.$id] = [...$item, 'docker' => app(DockerProcessRenderer::class)->containerName($process),
                    'environment_digest' => hash('sha256', self::dockerEnvironment($process))];
                continue;
            }
            $unit = app(SystemdProcessRenderer::class)->unitName($process);
            $items['process-'.$id] = [...$item, 'units' => [$unit],
                'files' => ['/etc/systemd/system/'.$unit => 'X-Orbit-Process-ID='.$id],
                'link' => '/etc/systemd/system/multi-user.target.wants/'.$unit];
            $vite = $vite || $process->isVpDev();
        }
        if ($vite) {
            $items['vite'] = ['node' => $instance->node_id,
                'files' => [SystemdProcessRenderer::viteEnvironmentPath($instance->id) => '# Orbit Instance '.$instance->id]];
        }

        $id = $instance->id;
        $key = RuntimeHibernation::key($id);
        $items['hibernation'] = ['node' => $instance->node_id, 'files' => array_fill_keys(
            [RuntimeHibernation::awakePath($key), RuntimeHibernation::coldPath($key), RuntimeHibernation::accessLogPath($key)], null)];
        return $items;
    }

    /** @param array<string,array<string,mixed>> $inventory */
    public function assertAvailable(array $inventory): void
    {
        $requirements = [];
        foreach ($inventory as $item) {
            $node = ValidatedData::integer($item['node']);
            [$actions, $features] = $requirements[$node] ?? [self::FileActions, ['file.ensure.path_guard', 'file.read_root']];
            if (isset($item['units'])) {
                $actions = [...$actions, ...self::UnitActions];
                $features = [...$features, ...self::UnitFeatures];
            }
            if (isset($item['timer'])) {
                $features = [...$features, 'systemd.unit.read_effective_timer', 'systemd.unit.wait_idle'];
            }
            if (isset($item['docker'])) {
                $actions = [...$actions, 'docker.container.ensure', 'docker.container.read'];
                $features = [...$features, 'docker.container.expected_id', 'docker.container.stop_expected', 'docker.container.read_presence', 'file.read_entries'];
            }
            if (isset($item['files']) && array_filter(ValidatedData::object($item['files']), is_string(...)) !== []) {
                $features[] = 'file.read.owner_line';
            }
            $requirements[$node] = [array_values(array_unique($actions)), array_values(array_unique($features))];
        }
        foreach ($requirements as $node => [$actions, $features]) {
            if (! $this->bus->supportsNodePlan($node, $actions, $features)
                || $this->receipts->read($node, ['root' => ['file.read', ['path' => '/']]]) === null) {
                throw self::unavailable();
            }
        }
    }

    /** The source stays in place. A live checkout witness and the locked owner record suffice without a Git commit. */
    public function verifyCommitlessCheckout(int $node, string $checkout): void
    {
        $git = rtrim($checkout, '/').'/.git';
        if (! $this->bus->supportsNodePlan($node, ['file.read'], ['file.read_resolve'])) {
            throw self::unavailable();
        }
        $live = $this->receipts->read($node, [
            'checkout' => ['file.read', ['path' => $checkout]],
            'canonical' => ['file.read', ['path' => $checkout, 'resolve' => true]],
            'git' => ['file.read', ['path' => $git]],
        ]);
        if (data_get($live, 'checkout.type') !== 'directory' || data_get($live, 'canonical.resolved_path') !== $checkout
            || ! in_array(data_get($live, 'git.type'), ['directory', 'file'], true)
            || ! is_int($uid = data_get($live, 'checkout.uid')) || data_get($live, 'git.uid') !== $uid) {
            throw self::unverifiedCheckout();
        }
    }

    /** @param array<string,mixed> $item
     * @param array<string,mixed>|null $original
     * @return array{observed:array<string,mixed>,steps:array<string,array<string,mixed>>}
     */
    public function observe(string $name, array $item, ?array $original): array
    {
        $node = ValidatedData::integer($item['node']);
        $files = ValidatedData::object($item['files'] ?? []);
        $units = ValidatedData::stringList($item['units'] ?? []);
        $link = ValidatedData::nullableString($item['link'] ?? null);
        $docker = ValidatedData::nullableString($item['docker'] ?? null);
        $environment = ValidatedData::nullableString($item['environment'] ?? null);
        $entries = null;
        if ($environment !== null) {
            $entries = $this->read($node, ['env' => ['file.read', ['path' => $environment, 'entries' => ['limit' => 64]]]])['env'];
            if ($entries !== ['state' => 'absent']) {
                if (($entries['type'] ?? null) !== 'directory' || ($entries['uid'] ?? null) !== 0
                    || data_get($entries, 'listing.state') !== 'names' || data_get($entries, 'listing.truncated') !== false) {
                    throw self::conflict();
                }
                foreach (ValidatedData::stringList(data_get($entries, 'listing.names')) as $file) {
                    if (preg_match('/\A[a-f0-9]{64}\.env\z/D', $file) !== 1) {
                        throw self::conflict();
                    }
                    $files[$environment.'/'.$file] = $docker === null ? '# Orbit Process '.ValidatedData::integer($item['process']) : null;
                }
            }
        }
        $requests = [];
        foreach ($files as $path => $marker) {
            $requests[$path] = ['file.read', ['path' => $path, ...($marker === null ? [] : ['owner_line' => $marker])]];
        }
        if ($link !== null) {
            $requests['link'] = ['file.read', ['path' => $link, 'entries' => ['limit' => 1]]];
        }
        foreach ($units as $unit) {
            $requests[$unit] = ['systemd.unit.read', self::unitRead($unit)];
        }
        if ($docker !== null) {
            $requests['docker'] = ['docker.container.read', ['name' => $docker, 'labels' => self::DockerLabels,
                'presence' => true, 'timeout_seconds' => 2]];
        }
        $live = $this->read($node, $requests, $docker === null ? [] : ['docker']);
        $observed = ['files' => [], 'link' => null, 'docker' => null];
        $checks = $steps = $verify = [];
        if ($entries !== null) {
            $directory = ['path' => $environment, 'entries' => ['limit' => 64]];
            $checks['environment'] = self::step($node, 'file.read', $directory, $entries);
            $empty = $entries === ['state' => 'absent'] ? $entries
                : [...$entries, 'listing' => ['state' => 'names', 'names' => [], 'truncated' => false]];
            $verify['environment'] = self::step($node, 'file.read', $directory, $empty);
        }
        foreach ($files as $path => $marker) {
            $facts = $live[$path];
            $revision = $this->fileRevision($facts, $marker !== null);
            if ($revision !== null && $environment !== null && str_starts_with($path, $environment.'/')) {
                $this->checkEnvironmentFile($node, ValidatedData::integer($item['process']), $path, $revision,
                    $docker === null ? null : ValidatedData::string($item['environment_digest']));
            }
            if ($revision !== null && $original !== null && (ValidatedData::object($original['files'] ?? null)[$path] ?? null) !== $revision) {
                throw self::conflict();
            }
            $observed['files'][$path] = $revision;
            $index = 'file-'.count($observed['files']);
            $read = ['path' => $path];
            $checks[$index] = self::step($node, 'file.read', $read, $revision === null ? ['state' => 'absent'] : ['state' => 'present', ...$revision]);
            if ($revision !== null) {
                $steps[$index] = self::step($node, 'file.ensure', ['path' => $path, 'state' => 'absent', 'from_revision' => $revision]);
            }
            $verify[$index] = self::step($node, 'file.read', $read, ['state' => 'absent']);
        }
        if ($link !== null) {
            $facts = $live['link'];
            $target = data_get($facts, 'listing.target');
            $expected = '/etc/systemd/system/'.$units[0];
            if ($facts !== ['state' => 'absent']) {
                if (($facts['type'] ?? null) !== 'symlink' || ($facts['uid'] ?? null) !== 0 || ($facts['gid'] ?? null) !== 0
                    || ! in_array($target, [$expected, '../'.$units[0]], true)
                    || $observed['files'][$expected] === null) {
                    throw self::conflict();
                }
                $revision = ['sha256' => hash('sha256', ValidatedData::string($target)), 'uid' => 0, 'gid' => 0];
                if ($original !== null && ($original['link'] ?? null) !== $revision) {
                    throw self::conflict();
                }
                $observed['link'] = $revision;
            }
            $checks['link'] = self::step($node, 'file.read', ['path' => $link, 'entries' => ['limit' => 1]], $facts);
            if ($observed['link'] !== null) {
                $steps = ['link' => self::step($node, 'file.ensure', ['path' => $link, 'state' => 'absent', 'from_link' => $observed['link']]), ...$steps];
            }
            $verify['link'] = self::step($node, 'file.read', ['path' => $link], ['state' => 'absent']);
        }
        $stop = [];
        foreach ($units as $index => $unit) {
            $key = 'unit-'.$index;
            $path = '/etc/systemd/system/'.$unit;
            $facts = $live[$unit];
            $present = $observed['files'][$path] !== null;
            $this->checkUnit($facts, $path, $present, $observed['link'] !== null && $unit === $units[0], $original !== null);
            $check = Arr::only($facts, ['fragment_path', 'unit_drop_in_paths', 'load_state', 'unit_file_state']);
            $checks[$key] = self::step($node, 'systemd.unit.read', self::unitRead($unit), $check);
            if ($present) {
                $isTimerService = isset($item['timer']) && str_ends_with($unit, '.service');
                if ($isTimerService) {
                    $timeout = ValidatedData::integer($item['timeout']);
                    $stop[$key.'-idle'] = [...self::step($node, 'systemd.unit.read',
                        [...self::unitRead($unit), 'wait_idle' => true, 'budget_ms' => $timeout], ['fragment_path' => $path, 'job' => '']),
                        'budget_ms' => $timeout + 5000];
                }
                // A timer service has had a chance to finish. Reset a cached failure without stopping it.
                $stop[$key] = self::step($node, 'systemd.unit.ensure', [
                    'unit' => $unit, 'enabled' => false, 'strict' => true, 'reset_failed' => true,
                    ...($isTimerService ? [] : ['state' => 'stopped', 'final_stop' => true]),
                    // Only ask systemd to disable a unit whose boot link was checked.
                    'preserve_enabled' => $unit !== $units[0] || $observed['link'] === null, 'budget_ms' => 15_000,
                ]);
            }
            $verify[$key] = self::step($node, 'systemd.unit.read', self::unitRead($unit),
                ['load_state' => 'not-found', 'fragment_path' => '', 'unit_file_state' => '', 'job' => '', 'unit_drop_in_paths' => '']);
        }
        if ($docker !== null) {
            $facts = $live['docker'];
            $id = $facts === [] ? null : $this->containerId($facts, ValidatedData::integer($item['process']));
            if ($id !== null && $original !== null && ($original['docker'] ?? null) !== $id) {
                throw self::conflict();
            }
            $observed['docker'] = $original['docker'] ?? $id;
            // Stops, deletes and reads back the observed immutable ID. A changed name or a renamed ID fails closed.
            if ($id !== null) {
                $stop['docker'] = self::step($node, 'docker.container.ensure', [
                    'name' => $docker, 'state' => 'stopped', 'expected_id' => $id, 'timeout_seconds' => 20,
                ]);
            }
            $stop['docker-delete'] = self::step($node, 'docker.container.ensure', [
                'name' => $docker, 'state' => 'absent', 'expected_id' => $observed['docker'], 'timeout_seconds' => 20,
            ]);
        }
        if ($units !== []) {
            $steps['reload'] = self::step($node, 'systemd.manager.ensure', ['reloaded' => true, 'force' => true, 'budget_ms' => 15_000]);
        }
        $group = [];
        foreach (['check' => $checks, 'stop' => $stop, 'remove' => $steps, 'verify' => $verify] as $stage => $part) {
            foreach ($part as $suffix => $step) {
                $group[$name.'-'.$stage.'-'.$suffix] = $step;
            }
        }

        return ['observed' => $observed, 'steps' => $group];
    }

    /** @param array<string,mixed> $facts
     * @return array{sha256:string,uid:int,gid:int,mode:string}|null
     */
    private function fileRevision(array $facts, bool $marked): ?array
    {
        if ($facts === ['state' => 'absent']) {
            return null;
        }
        if (($facts['state'] ?? null) !== 'present'
            || ($marked ? ($facts['owner_matches'] ?? null) !== true : ($facts['type'] ?? null) !== 'file')
            || ! is_string($facts['sha256'] ?? null) || ! is_int($facts['uid'] ?? null) || ! is_int($facts['gid'] ?? null)
            || ! is_string($facts['mode'] ?? null) || $marked && $facts['uid'] !== 0) {
            throw self::conflict();
        }

        return ['sha256' => $facts['sha256'], 'uid' => $facts['uid'], 'gid' => $facts['gid'], 'mode' => $facts['mode']];
    }

    /** @param array{sha256:string,uid:int,gid:int,mode:string} $revision */
    private function checkEnvironmentFile(int $node, int $process, string $path, array $revision, ?string $dockerDigest): void
    {
        if ($revision['uid'] !== 0 || $revision['mode'] !== '0600' || ($dockerDigest !== null && $revision['sha256'] !== $dockerDigest)) {
            throw self::conflict();
        }
        if (basename($path) === $revision['sha256'].'.env') {
            return;
        }
        if ($dockerDigest !== null) {
            // Docker's recorded environment already binds the on-disk bytes by their SHA-256.
            $record = Process::query()->find($process) ?? throw self::conflict();
            $bytes = self::dockerEnvironment($record);
        } else {
            // Older systemd revisions can still be present. Read the observed revision without sending clear bytes.
            $bytes = $this->readSealedEnvironment($node, $path, $revision);
        }
        if (hash('sha256', $bytes) !== $revision['sha256'] || ProcessRuntimeDigest::environmentPath($process, $bytes) !== $path) {
            throw self::conflict();
        }
    }

    private static function dockerEnvironment(Process $process): string
    {
        return app(ProcessLifecycleInput::class)->dockerEnvironment(ValidatedData::object($process->runtime_config['environment'] ?? []));
    }

    /** @param array{sha256:string,uid:int,gid:int,mode:string} $revision */
    private function readSealedEnvironment(int $node, string $path, array $revision): string
    {
        if (! $this->bus->supportsNodePlan($node, ['file.read'], ['file.read_sealed_guard'])) {
            throw self::unavailable();
        }
        $signer = ExecutorOrderSigner::fromConfig();
        $input = ['path' => $path, 'guard' => ['uid' => 0, 'max_size' => self::MaximumSealedFile], 'seal_to' => $signer->sealRecipient()];
        $range = static fn (int $offset): array => ['file.read', [...$input, 'content' => ['offset' => $offset, 'length' => self::EnvironmentRange]]];
        $first = $this->read($node, ['first' => $range(0)])['first'];
        $size = $first['size'] ?? null;
        if (! is_int($size) || $size < 0 || $size > self::MaximumSealedFile) {
            throw self::conflict();
        }
        $remaining = [];
        for ($offset = self::EnvironmentRange; $offset < $size; $offset += self::EnvironmentRange) {
            $remaining['range-'.$offset] = $range($offset);
        }
        $ranges = $remaining === [] ? [$first] : [$first, ...array_values($this->read($node, $remaining))];
        $bytes = '';
        foreach ($ranges as $index => $reply) {
            $offset = $index * self::EnvironmentRange;
            $length = min(self::EnvironmentRange, $size - $offset);
            $sealed = data_get($reply, 'content.sealed');
            if ($this->fileRevision($reply, marked: false) !== $revision || ($reply['size'] ?? null) !== $size
                || data_get($reply, 'content.offset') !== $offset || data_get($reply, 'content.length') !== $length
                || ! is_string($sealed) || data_get($reply, 'content.base64') !== null) {
                throw self::conflict();
            }
            try {
                $part = $signer->open($sealed);
            } catch (RuntimeException) {
                throw self::conflict();
            }
            if (strlen($part) !== $length) {
                throw self::conflict();
            }
            $bytes .= $part;
        }

        return $bytes;
    }

    /** @param array<string,mixed> $facts */
    private function checkUnit(array $facts, string $path, bool $present, bool $linked, bool $retry): void
    {
        $load = $facts['load_state'] ?? null;
        $from = $facts['fragment_path'] ?? null;
        $state = $facts['unit_file_state'] ?? null;
        if (($facts['unit_drop_in_paths'] ?? null) !== ''
            || $load === 'loaded' && ($from !== $path || ! $present && (! $retry || ($facts['active_state'] ?? null) !== 'inactive'))
            || $load === 'not-found' && ($from !== '' || $present)
            || ! in_array($load, ['loaded', 'not-found'], true)
            || ! in_array($state, $linked ? ['enabled'] : ['', 'static', 'disabled'], true)) {
            throw self::conflict();
        }
    }

    /** @param array<string,mixed> $facts */
    private function containerId(array $facts, int $process): string
    {
        $id = $facts['id'] ?? null;
        $labels = ValidatedData::object($facts['labels'] ?? []);
        if (! is_string($id) || preg_match('/\A[a-f0-9]{64}\z/D', $id) !== 1
            || ($labels['orbit.managed'] ?? null) !== 'true' || ($labels['orbit.container.kind'] ?? null) !== 'process'
            || ($labels['orbit.process.id'] ?? null) !== (string) $process) {
            throw self::conflict();
        }

        return $id;
    }

    /** @param array<string,array{0:string,1:array<string,mixed>}> $requests
     * @param list<string> $absent
     * @return array<string,array<string,mixed>>
     */
    private function read(int $node, array $requests, array $absent = []): array
    {
        return $this->receipts->read($node, $requests, absent: $absent) ?? throw self::conflict();
    }

    /** @return array{unit:string,budget_ms:int,effective:true} */
    private static function unitRead(string $unit): array
    {
        return ['unit' => $unit, 'budget_ms' => 2000, 'effective' => true];
    }

    /** @param array<string,mixed> $input
     * @param array<string,mixed>|null $expect
     * @return array<string,mixed>
     */
    private static function step(int $node, string $action, array $input, ?array $expect = null): array
    {
        return ['node' => $node, 'action' => $action, 'input' => $input, ...($expect === null ? [] : ['expect' => $expect])];
    }

    public static function unverifiedCheckout(): ResourceOperationException
    {
        return new ResourceOperationException('instance.removal_conflict',
            'This checkout has no recorded starting commit and its ownership could not be verified.', 409,
            details: ['reason' => 'checkout_ownership_unverified']);
    }

    public static function conflict(): ResourceOperationException
    {
        return new ResourceOperationException('instance.removal_conflict', 'The checkout removal inventory or an owned artifact could not be verified.', 409);
    }

    public static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.executor_unavailable', 'An executor required to unregister this checkout is unavailable.', 409);
    }
}

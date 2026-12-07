<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\ToolManagerRecord;
use App\Support\ValidatedData;
use Illuminate\Process\Exceptions\ProcessTimedOutException;
use Illuminate\Support\Facades\Process;

final readonly class RustAptToolAdmission
{
    private const string Source = '/etc/apt/sources.list';

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string, mixed> $input */
    public static function eligibleDirect(string $verb, array $input, bool $firstInstall, bool $explicitPin): bool
    {
        return self::eligible($input)
            && ($input['manager_ready'] ?? false) === true
            && ($verb !== 'install' || $firstInstall)
            && ($verb === 'install' || ($input['package_owned'] ?? false) === true)
            && ($verb === 'remove' || ($explicitPin && is_string($input['desired_version'] ?? null)));
    }

    /** @param list<array<string, mixed>> $tools */
    public static function canConverge(array $tools): bool
    {
        return $tools !== [] && array_all(
            $tools,
            static fn (array $tool): bool => self::eligible($tool)
                && ($tool['manager_unavailable'] ?? false) !== true
                && ToolManagerRecord::query()->whereKey($tool['manager_id'])->where('status', LifecycleStatus::Active)->exists()
                && ($tool['tool_status'] ?? null) === ToolStatus::Installed->value
                && ($tool['owned'] ?? false) === true
                && is_string($tool['desired_version'] ?? null),
        );
    }

    /** @param array<string, mixed> $input
     * @return array<string, array<string, mixed>>|null
     */
    public function direct(int $node, string $verb, array $input, bool $firstInstall, bool $explicitPin): ?array
    {
        if (! self::eligibleDirect($verb, $input, $firstInstall, $explicitPin)
            || ! $this->available($node, 'tool.'.$verb)) {
            return null;
        }

        return $this->member($node, $input, $verb);
    }

    /** @param list<array<string, mixed>> $tools
     * @return array<string, array<string, mixed>>|null
     */
    public function converge(int $node, array $tools): ?array
    {
        if (! self::canConverge($tools) || ! $this->available($node, 'tool.converge', ['file.read', 'apt.index_refresh'])) {
            return null;
        }
        $layout = $this->worker->read($node, [
            'brew' => ['file.read', ['path' => '/home/linuxbrew/.linuxbrew']],
            'parts' => ['file.read', ['path' => '/etc/apt/sources.list.d']],
            'source' => ['file.read', ['path' => self::Source]],
        ]);
        if (($layout['brew']['state'] ?? null) !== 'absent' || ($layout['parts']['state'] ?? null) !== 'absent'
            || ($layout['source']['type'] ?? null) !== 'file') {
            return null;
        }
        $steps = [];
        foreach ($tools as $tool) {
            $member = $this->member($node, $tool, 'converge');
            if ($member === null) {
                return null;
            }
            $requires = null;
            foreach ($member as $name => $spec) {
                $step = ValidatedData::integer($tool['id']).'-'.$name;
                $steps[$step] = [...$spec, 'optional' => true, 'requires' => $requires];
                $requires = $step;
            }
        }

        return $steps;
    }

    /** @param list<string> $extra */
    private function available(int $node, string $kind, array $extra = []): bool
    {
        return $this->worker->available($kind, $node, ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply', ...$extra], []);
    }

    /** @param array<string, mixed> $input */
    private static function eligible(array $input): bool
    {
        return ($input['platform'] ?? null) === 'linux' && ($input['manager'] ?? null) === 'apt'
            && ($input['repository'] ?? null) === null;
    }

    private static function higher(string $before, string $desired): bool
    {
        try {
            return Process::timeout(2)->run(['/usr/bin/dpkg', '--compare-versions', $before, 'lt', $desired])->successful();
        } catch (ProcessTimedOutException) {
            return false;
        }
    }

    /** @param array<string, mixed> $input
     * @return array<string, array<string, mixed>>|null
     */
    private function member(int $node, array $input, string $verb): ?array
    {
        $package = $input['package'];
        $version = $verb === 'remove' ? null : ($input['desired_version'] ?? null);
        if ($verb !== 'remove' && ! is_string($version)) {
            return null;
        }
        $query = ['package' => $package];
        $inventory = $this->worker->read($node, ['manager' => ['apt.manager_version', []], 'prior' => ['package.read', $query]]);
        if ($inventory === null || ! is_string($inventory['manager']['version'] ?? null)) {
            return null;
        }
        $prior = $inventory['prior'];
        $before = $prior['coordinate'] ?? null;
        $held = $prior['held'] ?? null;
        if (! array_key_exists('coordinate', $prior) || ($before !== null && ! is_string($before))
            || ! is_bool($held) || ($prior['present'] ?? null) !== ($before !== null)) {
            return null;
        }
        $mutate = $before !== $version;
        if (($verb === 'install' && $before !== null) || ($mutate && $held)
            || ($verb === 'update' && ($before === null || (is_string($version) && $mutate && ! self::higher($before, $version))))) {
            return null;
        }

        $steps = [
            'manager' => ['action' => 'apt.manager_version', 'input' => (object) [], 'expect' => $inventory['manager'], 'capture' => true],
            'prior' => ['action' => 'package.read', 'input' => $query, 'expect' => $prior, 'capture' => true],
        ];
        if ($mutate) {
            $desired = $version === null ? ['state' => 'absent'] : ['state' => 'present', 'version' => $version];
            $candidate = $this->worker->read($node, ['candidate' => ['apt.plan', [...$query, ...$desired]]]);
            // An oversized or unreadable plan leaves admission on the stock workflow, which reads its own resolver output.
            $expected = ['candidate' => $version, 'install' => $version === null ? [] : [['package' => $package, 'version' => $version]],
                'remove' => $version === null ? [$package] : []];
            if ($candidate === null || ! array_all($expected, static fn (mixed $value, string $key): bool => array_key_exists($key, $candidate['candidate'])
                && $candidate['candidate'][$key] == $value)) {
                return null;
            }
            if ($verb === 'converge') {
                $steps['refresh'] = ['action' => 'apt.index_refresh', 'input' => ['source_list' => self::Source]];
            }
            $steps['candidate'] = ['action' => 'apt.plan', 'input' => [...$query, ...$desired], 'expect' => $candidate['candidate']];
            $steps['apply'] = ['action' => 'apt.apply', 'input' => [...$query, 'expected' => ['coordinate' => $before, 'held' => $held], 'desired' => $desired],
                'optional' => true];
        }
        $steps['verify'] = ['action' => 'package.read', 'input' => $query, 'expect' => (object) [], 'capture' => true,
            ...($mutate && $verb !== 'remove' ? ['requires' => 'apply'] : [])];

        return $steps;
    }
}

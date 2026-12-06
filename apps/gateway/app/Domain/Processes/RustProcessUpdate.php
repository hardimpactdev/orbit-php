<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Metrics\RustMetricsEnableAdmission;
use App\Domain\Nodes\LinuxUserName;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\Node;
use App\Models\Process;
use App\Support\ValidatedData;
use SensitiveParameter;
use SodiumException;

/** Admits the Node-owned app-dev update into the Rust engine's signed receipt plan. */
final readonly class RustProcessUpdate
{
    private const string Kind = 'process.update';

    private const string Unit = 'systemd.unit.file.converge';

    private const string ReplaceContainer = 'docker.container.process.replace';

    private const string RemoveContainer = 'docker.container.process.remove';

    private const string WriteEnvironment = 'file.sealed.digest.ensure';

    private const string PruneEnvironment = 'process.environment.prune';

    public function __construct(private RustReceiptPlan $receipts, private ProcessOperationSecrets $secrets, private ProcessLifecycleInput $lifecycle) {}

    /** @param list<string> $command */
    public static function selects(Process $process, ProcessTarget $target, array $command): bool
    {
        $node = $target->node;

        return $process->owner_type === Node::class && $process->owner_id === $node->id
            && $node->placementEnvironment() === 'development' && $node->roles->contains('role', RoleName::AppDev)
            && $target->container === null && ! $target->productionReleaseLayout && ! $target->onDemandHostStart
            && $process->source_definition_id === null && ! isset($process->runtime_config['preset']) && ! $process->isVpDev()
            && ! GatewayHorizon::runs($process) && array_slice($command, 1, 2) !== ['artisan', 'horizon']
            && (! GatewayReleaseHost::hasProcess($process) || GatewayReleaseHost::target($node) === null);
    }

    /** Resolve an explicit host user from the executor's current NSS view. */
    public function home(Node $node, string $user): string
    {
        if (! LinuxUserName::isValid($user) || $user === 'root') {
            throw new ResourceOperationException('process.user_invalid', 'Process user must be a valid non-root account name.');
        }
        $this->requireExecutor($node, ['account.read']);
        $answer = $this->receipts->read($node->id, ['account' => ['account.read', ['user' => $user]]]);
        if ($answer === null) {
            $this->unavailable($node);
        }
        $account = $answer['account'];
        $home = $account['home'] ?? null;
        if (($account['state'] ?? null) !== 'present' || ($account['user'] ?? null) !== $user
            || ! is_int($account['uid'] ?? null) || $account['uid'] === 0 || ! is_string($home)
            || preg_match('#\A/(?:[^/\x00-\x1F\x7F]+/)*[^/\x00-\x1F\x7F]+\z#D', $home) !== 1
            || strlen($home) > 4096 || array_intersect(['.', '..'], explode('/', $home)) !== []) {
            throw new ResourceOperationException('process.user_unavailable', 'The Process user account or its home is unavailable.');
        }

        return $home;
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(Process $process, ProcessTarget $target, array $input): array
    {
        $node = $target->node;
        $docker = $process->runtime === ProcessRuntime::Docker;
        $running = $process->desired_state === DesiredProcessState::Running;
        $managed = ($process->runtime_config['environment'] ?? []) !== [];
        $actions = ['account.read', self::PruneEnvironment, ...($managed ? [self::WriteEnvironment] : []),
            ...($docker ? ['docker.image.pull', self::ReplaceContainer, 'docker.container.read'] : [self::Unit, 'file.read', 'systemd.unit.read']),
            ...match ($process->retired_runtime) {
                ProcessRuntime::Docker => [self::RemoveContainer],
                ProcessRuntime::Systemd => [self::Unit],
                null => [],
            },
        ];
        $features = ! $docker && $running ? ['systemd.unit.read_effective'] : [];
        $recipient = $managed ? RustMetricsEnableAdmission::recipient($node) : null;
        if ($managed && $recipient === null) {
            $this->unavailable($node);
        }
        $this->requireExecutor($node, $actions, $features);
        // A recent capability report can outlive its executor. A signed read proves the Node is answering now.
        $account = $process->runtime_config['user'] ?? null;
        if ($account === null && $this->receipts->read($node->id, ['account' => ['account.read', ['user' => $target->user]]]) === null) {
            $this->unavailable($node);
        }

        $material = ValidatedData::object($this->secrets->materialFor($process, $target, $input)->value);
        $name = ValidatedData::string($input['name']);
        $retirement = $this->retirement($process, $input);
        if ($docker) {
            $definition = ValidatedData::object($material['definition']);
            $environment = $this->lifecycle->dockerEnvironment(ValidatedData::object((array) $definition['environment']));
            $plan = RustProcessLifecycle::createContainer($name, $process->id, ValidatedData::string($input['spec']), $definition, $running, false);
            $replace = $plan['create-container'];
            $replace['action'] = self::ReplaceContainer;
            [$digest, $environmentSteps] = $this->environment($process->id, $environment, $recipient);
            $container = [...ValidatedData::object($replace['input']), 'running' => $running, 'owner_label' => 'orbit.process.id'];
            $replace['input'] = ['definition' => self::blobs(json_encode($container, JSON_THROW_ON_ERROR | JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES)),
                ...($digest === null ? [] : ['environment_file' => self::environmentPath($process->id, $digest)])];
            $verify = $running ? [
                'first-container-read' => $plan['first-container-read'],
                'second-container-read' => $plan['second-container-read'],
            ] : [
                'verify-container' => ['action' => 'docker.container.read', 'input' => ['name' => $name, 'timeout_seconds' => 60],
                    'expect' => (object) [], 'expect_from' => ['step' => 'create-container', 'field' => 'id'],
                    'expect_one_of' => ['status' => ['created', 'exited']]],
            ];

            return ['pull-image' => $plan['pull-image'], ...$environmentSteps, ...$retirement, 'create-container' => $replace,
                ...$verify, 'prune-environment' => self::prune($process->id, $digest)];
        }

        $bytes = ValidatedData::string($material['content']);
        $environment = ValidatedData::string($material['environment']);
        [$digest, $environmentSteps] = $this->environment($process->id, $environment === '# Orbit Process '.$process->id."\n" ? '' : $environment, $recipient);
        $user = ValidatedData::string($process->runtime_config['user'] ?? $target->user);
        $plan = ['check-account' => ['action' => 'account.read', 'input' => ['user' => $user], 'expect' => ['state' => 'present']]];
        if ($running) {
            foreach (ValidatedData::stringList($input['required_mount_paths'] ?? []) as $index => $mount) {
                $plan['check-mount-'.$index] = ['action' => 'file.read', 'input' => ['path' => $mount],
                    'expect' => ['state' => 'present', 'type' => 'directory']];
            }
        }
        $read = ['unit' => $name, 'budget_ms' => 20_000];
        $checks = $running ? [
            'first-stability-read' => self::invocation($read),
            'second-stability-read' => [...self::invocation($read), 'delay_after' => 'first-stability-read', 'delay_ms' => UnitStability::DelayMs],
        ] : [];

        return [...$plan, ...$environmentSteps, ...$retirement,
            'activate-unit' => ['action' => self::Unit, 'input' => self::unit($process, $name) + ['installation' => [
                'running' => $running, 'pending' => ($input['activation_pending'] ?? null) === true,
                'content' => self::blobs($bytes),
            ]], 'receipt_expect' => (object) []], ...$checks,
            'verify-unit' => ['action' => 'systemd.unit.read', 'input' => $read, 'expect' => [
                'load_state' => 'loaded', 'active_state' => $running ? 'active' : 'inactive', 'unit_file_state' => $running ? 'enabled' : 'disabled',
            ]],
            'prune-environment' => self::prune($process->id, $digest),
        ];
    }

    /** @param array<string,mixed> $read
     * @return array<string,mixed>
     */
    private static function invocation(array $read): array
    {
        return ['action' => 'systemd.unit.read', 'input' => [...$read, 'effective' => true],
            'expect' => ['load_state' => 'loaded', 'active_state' => 'active', 'unit_file_state' => 'enabled'],
            'expect_from' => ['step' => 'activate-unit', 'field' => 'invocation_id']];
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    private function retirement(Process $process, array $input): array
    {
        if ($process->retired_runtime === null) {
            return [];
        }
        $name = ValidatedData::string($input['retired_name']);

        return match ($process->retired_runtime) {
            ProcessRuntime::Docker => ['retire-container' => ['action' => self::RemoveContainer,
                'input' => ['name' => $name, 'owner_label' => 'orbit.process.id', 'owner_value' => (string) $process->id, 'timeout_seconds' => 60]]],
            ProcessRuntime::Systemd => ['retire-unit' => ['action' => self::Unit, 'input' => self::unit($process, $name), 'receipt_expect' => (object) []]],
        };
    }

    /** @return array<string,mixed> */
    private static function unit(Process $process, string $name): array
    {
        return ['unit' => $name, 'owner_line' => 'X-Orbit-Process-ID='.$process->id,
            'activation_path' => '/run/orbit-process-activation-'.$process->id,
            ...($process->systemd_activation_hash === null ? [] : ['verified_revision' => $process->systemd_activation_hash])];
    }

    /** @return array{?string, array<string,array<string,mixed>>} */
    private function environment(int $id, #[SensitiveParameter] string $bytes, #[SensitiveParameter] ?string $recipient): array
    {
        if ($bytes === '' || $recipient === null) {
            return [null, []];
        }
        $digest = basename(ProcessRuntimeDigest::environmentPath($id, $bytes), '.env');
        try {
            $sealed = sodium_crypto_box_seal($bytes, $recipient);
        } catch (SodiumException) {
            throw new ResourceOperationException('process.executor_unavailable', 'The Process environment could not be sealed to its Node.', 409);
        }

        return [$digest, ['write-environment' => ['action' => self::WriteEnvironment, 'input' => [
            'path' => self::environmentPath($id, $digest), 'recipient_path' => '/etc/orbit/executor/database.key', 'sealed' => self::blobs($sealed),
        ]]]];
    }

    private static function environmentPath(int $id, string $digest): string
    {
        return '/etc/orbit/processes/'.$id.'/'.$digest.'.env';
    }

    /** @return array<string,mixed> */
    private static function prune(int $id, ?string $digest): array
    {
        return ['action' => self::PruneEnvironment, 'input' => ['process_id' => $id, ...($digest === null ? [] : ['keep_digest' => $digest])]];
    }

    /** @return list<array{blob:array{base64:string}}> */
    private static function blobs(#[SensitiveParameter] string $bytes): array
    {
        return array_map(static fn (string $part): array => ['blob' => ['base64' => base64_encode($part)]], str_split($bytes, 256 * 1024));
    }

    /** @param list<string> $actions
     * @param  list<string>  $features
     */
    private function requireExecutor(Node $node, array $actions, array $features = []): void
    {
        if (! $this->receipts->available(self::Kind, $node->id, array_values(array_unique($actions)), $features, owned: true)) {
            $this->unavailable($node);
        }
    }

    private function unavailable(Node $node): never
    {
        throw new ResourceOperationException('process.executor_unavailable', "Node [{$node->name}] cannot run the Process update on its executor.", 409);
    }
}

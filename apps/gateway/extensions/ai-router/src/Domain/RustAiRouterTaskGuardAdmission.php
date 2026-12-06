<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Domain\Metrics\RustMetricsEnableAdmission;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\SwampNode;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\WireGuard\Ipv4Subnet;
use App\Domain\WireGuard\WireGuardAddressAllocator;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\UfwRuleShape;
use App\Models\Node;
use SodiumException;

final readonly class RustAiRouterTaskGuardAdmission
{
    public const string Kind = 'ai_router.task_guard';

    private const string RecipientPath = '/etc/orbit/executor/database.key';

    public function __construct(
        private RustReceiptPlan $worker,
        private AiRouterTaskGuard $guard,
        private AiRouterSecrets $secrets,
        private AiRouterState $state,
        private ManagedNodeEligibility $eligibility,
    ) {}

    /** @param array<string,mixed> $intent
     * @return array{witness:int,steps:array<string,array<string,mixed>>}|null
     */
    public function plan(Node $node, array $intent, bool $remove): ?array
    {
        if (! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || $node->status !== LifecycleStatus::Active || ! $this->eligibility->allows($node)
            || $this->guard->forwarders($node) !== []) {
            return null;
        }

        $witnessId = SwampNode::idOrNull();
        $witness = $witnessId === null || $witnessId === $node->id ? null : Node::query()->find($witnessId);
        $source = $witness?->wireguard_ip;
        $destination = $this->guard->address($node);
        if (! $witness instanceof Node || $witness->status !== LifecycleStatus::Active || ! $this->eligibility->allows($witness)
            || ! is_string($source) || filter_var($source, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || filter_var($destination, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false || $source === $destination
            || Ipv4Subnet::from(WireGuardAddressAllocator::ReservedRange)->contains($source)
            || ! $this->worker->available(self::Kind, $witness->id, ['tcp.connect.read'], [])) {
            return null;
        }

        $directory = AiRouterTaskGuard::Directory;
        $unit = AiRouterTaskGuard::Unit;
        $unitPath = '/etc/systemd/system/'.$unit;
        $actions = ['file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'ufw.ensure_rule', 'ufw.rule.list'];
        if (! $this->worker->available(self::Kind, $node->id,
            $remove ? $actions : [...$actions, 'config.apply', 'file.create_if_absent', 'file.private.match', 'file.sealed.ensure', 'http.local_bearer.read'],
            ['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'ufw.ensure_rule_placed'])) {
            return null;
        }

        $reads = [
            'forwarders' => ['ufw.rule.list', ['comment_prefix' => AiRouterTaskGuard::AllowComment.'-node-']],
            'trust' => ['ufw.rule.list', ['comment_prefix' => 'orbit:wireguard-members']],
        ];
        if (! $remove) {
            $reads += [
                'directory' => ['file.read', ['path' => $directory]],
                'unit' => ['file.read', ['path' => $unitPath]],
                'recipient' => ['file.read', ['path' => self::RecipientPath]],
            ];
        }
        $live = $this->worker->read($node->id, $reads);
        $trust = $live['trust']['rules'] ?? null;
        if (($live['forwarders']['rules'] ?? null) !== [] || ! is_array($trust) || count($trust) !== 1
            || ! is_array($rule = $trust[0] ?? null)
            || ($rule['unaddressable'] ?? null) !== true || ($rule['comment'] ?? null) !== 'orbit:wireguard-members') {
            return null;
        }

        $rules = $this->guard->rules($node);
        $steps = [];
        $reload = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => 30_000]];
        if ($remove) {
            $steps += [
                'withdraw-allow' => $this->rule($rules['allow']->shape, remove: true),
                'withdraw-deny' => $this->rule($rules['deny']->shape, remove: true),
                'stop-guard' => ['action' => 'systemd.unit.ensure', 'input' => ['unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 30_000, 'strict' => true]],
                'remove-unit' => ['action' => 'file.ensure', 'input' => RouteHostSteps::absent($unitPath)],
                'remove-directory' => ['action' => 'file.ensure', 'input' => [...RouteHostSteps::absent($directory), 'recursive' => true]],
                'reload-systemd' => $reload,
            ];
        } else {
            // The first-install scope avoids replacing an existing guard or its credentials.
            if (($live['directory']['state'] ?? null) !== 'absent' || ($live['unit']['state'] ?? null) !== 'absent'
                || ($live['recipient']['type'] ?? null) !== 'file' || ($live['recipient']['uid'] ?? null) !== 0
                || ($live['recipient']['mode'] ?? null) !== '0600') {
                return null;
            }

            $credentials = $this->credentials($node);
            $unitBytes = file_get_contents(__DIR__.'/../../resources/task-guard.service');
            $caddyfile = $intent['caddyfile'] ?? null;
            if ($credentials === null || ! is_string($unitBytes) || ! is_string($caddyfile)) {
                return null;
            }
            $caddy = $directory.'/Caddyfile';
            $steps += [
                'create-guard-directory' => ['action' => 'file.ensure', 'input' => RouteHostSteps::directory($directory, 'root', 'root', '0755')],
                ...$credentials,
                'publish-guard-config' => ['action' => 'config.apply', 'input' => RouteHostSteps::apply('/etc/orbit/.ai-router-guard.lock', 'ai-router-guard',
                    [RouteHostSteps::file($caddy, $caddyfile, null, 'root', 'root', '0644')], [['kind' => 'caddy', 'config' => $caddy, 'user' => 'root']])],
                'install-unit' => RustReceiptPlan::createFile($unitPath, $unitBytes),
                'reload-systemd' => $reload,
                'start-guard' => ['action' => 'systemd.unit.ensure', 'input' => [...RouteHostSteps::running($unit), 'strict' => true]],
                'place-deny' => $this->rule($rules['deny']->shape, position: 1),
                'place-allow' => $this->rule($rules['allow']->shape, position: 1),
                'verify-local-refusal' => ['action' => 'http.local_bearer.read', 'input' => [
                    'destination' => $destination.':'.AiRouterTaskGuard::Port, 'path' => '/v1/responses',
                    'credential_path' => $directory.'/task.key', 'budget_ms' => 5000,
                ], 'expect' => ['status' => 403]],
            ];
        }

        $steps['verify-witness-ssh'] = $this->connect($witness->id, $source, $destination.':22', 'connected');
        $steps['verify-witness-refusal'] = $this->connect($witness->id, $source, $destination.':'.AiRouterTaskGuard::Port, $remove ? 'refused' : 'timed_out');

        return ['witness' => $witness->id, 'steps' => $steps];
    }

    /** @return array<string,array<string,mixed>>|null */
    private function credentials(Node $node): ?array
    {
        $recipient = RustMetricsEnableAdmission::recipient($node);
        if ($recipient === null) {
            return null;
        }
        $task = $this->secrets->task();
        $anchor = $this->secrets->anchor(rtrim((string) $this->state->routerUrl(), '/'));
        if ($task === $anchor || preg_match('/\A[0-9a-f]{64}\z/D', $task) !== 1 || preg_match('/\A[0-9a-f]{64}\z/D', $anchor) !== 1) {
            return null;
        }
        $steps = [];
        foreach (['task' => $task, 'anchor' => $anchor] as $slot => $key) {
            try {
                $sealed = base64_encode(sodium_crypto_box_seal($key, $recipient));
            } catch (SodiumException) {
                return null;
            }
            $input = ['path' => AiRouterTaskGuard::Directory.'/'.$slot.'.key', 'sha256' => hash('sha256', $key)];
            $steps['deliver-'.$slot] = ['action' => 'file.sealed.ensure', 'input' => [
                ...$input, 'recipient_path' => self::RecipientPath, 'sealed' => $sealed,
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'],
            ]];
            $steps['verify-'.$slot] = ['action' => 'file.private.match', 'input' => $input, 'expect' => ['matches' => true]];
        }

        return $steps;
    }

    /** @return array<string,mixed> */
    private function rule(UfwRuleShape $rule, bool $remove = false, ?int $position = null): array
    {
        return ['action' => 'ufw.ensure_rule', 'input' => [
            'route' => false, 'action' => $rule->action, 'source' => $rule->source,
            'destination' => $rule->destination, 'port' => $rule->port, 'protocol' => $rule->protocol, 'comment' => $rule->comment,
            ...($rule->inInterface === null ? [] : ['interface_in' => $rule->inInterface]),
            ...($position === null ? [] : ['position' => $position]), 'ensure' => $remove ? 'absent' : 'present',
        ]];
    }

    /** @return array<string,mixed> */
    private function connect(int $node, string $source, string $destination, string $state): array
    {
        return ['action' => 'tcp.connect.read', 'node' => $node, 'input' => [
            'source' => $source, 'destination' => $destination, 'budget_ms' => 1500,
        ], 'expect' => ['state' => $state]];
    }
}

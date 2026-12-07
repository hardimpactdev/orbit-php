<?php

declare(strict_types=1);

namespace App\Actions\Firewall;

use App\Domain\Firewall\FirewallInspectionInput;
use App\Domain\Firewall\LiveFirewallBackendStatus;
use App\Domain\Firewall\LiveFirewallSnapshot;
use App\Domain\NodeFacts\NodeFactKind;
use App\Models\FirewallRule;
use App\Models\Node;
use App\Models\NodeFact;
use UnexpectedValueException;

/**
 * The live firewall rules of a Node, from the fact its agent reported, compared with what Orbit intends there. It
 * never reaches the Node. Until the agent reports, or when a rule cannot be read, every intended rule is unverifiable.
 * A ufw Node reports the `ufw` fact. A Node on Orbit's nftables table reports the `firewall` fact, whose rules have the
 * `ufw` fact's shape (docs/reference/firewall-nftables.md#the-live-view).
 */
final readonly class ListLiveFirewallRulesAction
{
    public function __construct(private FirewallInspectionInput $desired) {}

    /** @return array{backend_status:string,observed_at:?string,live:list<array<string,mixed>>,missing:list<array<string,mixed>>} */
    public function execute(Node $node): array
    {
        if ($node->platform !== 'linux') {
            return ['backend_status' => 'unverifiable', 'observed_at' => null, 'live' => [], 'missing' => []];
        }
        $expected = $this->desired->expected($node);
        $fact = self::fact($node);
        $data = $fact === null ? null : self::data($node, $fact);
        if ($fact !== null && ($data['installed'] ?? null) === false) {
            return ['backend_status' => LiveFirewallBackendStatus::Absent->value, 'observed_at' => $fact->observed_at->toIso8601ZuluString(), 'live' => [], 'missing' => []];
        }
        try {
            $snapshot = $data === null ? null : LiveFirewallSnapshot::compare($data, $expected);
        } catch (UnexpectedValueException) {
            $snapshot = null;
        }
        if ($snapshot === null) {
            return ['backend_status' => 'unverifiable', 'observed_at' => $fact?->observed_at->toIso8601ZuluString(), 'live' => array_map(static fn (array $rule): array => [
                'name' => $rule['name'], 'comment' => $rule['shape']['comment'], 'action' => $rule['shape']['action'],
                'source' => $rule['shape']['source'], 'destination' => $rule['shape']['destination'], 'port' => $rule['shape']['port'],
                'protocol' => $rule['shape']['protocol'], 'interface' => $rule['shape']['in_interface'], 'family' => $rule['shape']['family'],
                'match' => 'unverifiable',
            ], $expected), 'missing' => []];
        }

        return ['backend_status' => $snapshot['backend'], 'observed_at' => $fact?->observed_at->toIso8601ZuluString(), 'live' => $snapshot['live'], 'missing' => $snapshot['missing']];
    }

    /**
     * Whether each operator rule has all its lines in the UFW report: `exact`, `drift`, or `missing` when a line is absent.
     * Only an active firewall can be compared; call it when `execute()` reported `active`.
     *
     * @param  iterable<FirewallRule>  $rules
     * @return array<int, string> the match by rule ID
     */
    public function matchRules(Node $node, iterable $rules): array
    {
        $fact = self::fact($node);
        $data = $fact === null ? null : self::data($node, $fact);
        $nft = $node->firewall_backend === 'nft';
        $matches = [];

        foreach ($rules as $rule) {
            try {
                if ($data === null) {
                    $matches[$rule->id] = 'unverifiable';

                    continue;
                }
                $matches[$rule->id] = LiveFirewallSnapshot::comparison($data, $this->desired->forRule($rule, $nft));
            } catch (UnexpectedValueException) {
                $matches[$rule->id] = 'unverifiable';
            }
        }

        return $matches;
    }

    private static function fact(Node $node): ?NodeFact
    {
        $kind = $node->firewall_backend === 'nft' ? NodeFactKind::Firewall : NodeFactKind::Ufw;

        return NodeFact::query()->where('node_id', $node->id)->where('kind', $kind)->first();
    }

    /**
     * The fact as the `ufw` fact the comparison reads. On nftables the table is the backend, active while it is loaded,
     * and its rules are the ones the executor read back from the kernel.
     *
     * @return array<string, mixed>
     */
    private static function data(Node $node, NodeFact $fact): array
    {
        $data = $fact->data;
        if ($node->firewall_backend !== 'nft') {
            return $data;
        }
        $loaded = ($data['live_present'] ?? null) === true && ($data['state'] ?? null) !== 'absent';
        $rules = is_array($data['rules'] ?? null)
            ? array_values(array_filter(
                $data['rules'],
                static fn (mixed $rule): bool => ! is_array($rule) || ($rule['comment'] ?? null) !== 'orbit:docker-bridges',
            ))
            : [];

        return ['installed' => true, 'enabled' => $loaded, 'rules' => $rules];
    }
}

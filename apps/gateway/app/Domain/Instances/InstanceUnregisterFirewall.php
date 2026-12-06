<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Nodes\NativeNodeRoleRemovalInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\NativeRouteLanInput;
use App\Domain\Routes\RouteRenderContext;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Models\Node;
use App\Support\ValidatedData;
use Illuminate\Support\Collection;

/** Withdraws the exact UFW rules the Route and Ingress publishers own. */
final readonly class InstanceUnregisterFirewall
{
    private const string List = 'ufw.rule.list';

    private const string Ensure = 'ufw.ensure_rule';

    public function __construct(
        private NativeRouteLanInput $lan,
        private RouteRenderContext $context,
        private NodeFirewallRuleCatalog $catalog,
        private EngineBus $bus,
        private RustReceiptPlan $receipts,
    ) {}

    /**
     * @param  Collection<int,DevelopmentSite>  $before
     * @param  Collection<int,DevelopmentSite>  $after
     * @param  array<int,string>  $lanDomains  Admitted LAN Route IDs and their domains on this Node.
     * @return array{retain:array<string,array<string,mixed>>,retire:array<string,array<string,mixed>>}
     */
    public function plan(Node $node, Collection $before, Collection $after, array $lanDomains, bool $ingress): array
    {
        $departing = $before->reject(static fn (DevelopmentSite $site): bool => $after->contains($site));
        $affected = array_column($this->lan->forSites($node, $departing), null, 'source');
        $surviving = array_column($this->lan->forSites($node, $after), null, 'source');
        $workload = $this->context->lanIp($node);
        $tagged = is_string($workload) && $workload !== '' ? $lanDomains : [];
        $closeIngress = $ingress && ! $after->contains(static fn (DevelopmentSite $site): bool => $site->nodeId === $node->id && $site->publicListener);
        $retain = $retire = [];
        if ($affected === [] && $tagged === [] && ! $closeIngress) {
            return ['retain' => $retain, 'retire' => $retire];
        }

        $features = ['file.read_content', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced'];
        $requests = ['backend' => ['file.read', ['path' => '/etc/orbit/firewall-backend', 'content' => ['offset' => 0, 'length' => 256]]]];
        if ($affected !== []) {
            $features = [...$features, 'ufw.rule.list_untagged', 'ufw.ensure_rule_untagged_input'];
            $requests['shared'] = [self::List, ['comment_prefix' => '']];
        }
        foreach (array_keys($tagged) as $id) {
            $requests["lan-{$id}"] = [self::List, ['comment_prefix' => "orbit:route-{$id}-lan"]];
        }
        if ($closeIngress) {
            $requests['ingress'] = [self::List, ['comment_prefix' => 'orbit:ingress-']];
        }
        if (! $this->bus->supportsNodePlan($node->id, ['file.read', self::List, self::Ensure], $features)) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $facts = $this->receipts->read($node->id, $requests) ?? throw InstanceUnregisterCleanup::unavailable();
        self::assertUfw($facts['backend']);
        $shared = $affected === [] ? [] : self::rules($facts['shared']);
        $operatorSources = $affected === [] ? [] : $node->firewallRules()->where('port', '443')
            ->whereIn('protocol', ['tcp', 'any'])->pluck('source')->all();

        foreach (array_diff_key($affected, $surviving) as $source => $tuple) {
            $rule = self::lanRule($tuple);
            if (in_array($rule, $shared) && ! in_array($source, $operatorSources, true)) {
                $retire[] = $rule;
            }
        }
        foreach ($tagged as $id => $domain) {
            $comment = "orbit:route-{$id}-lan";
            $possible = array_column($this->lan->forSites($node, $before->where('domain', $domain)), null, 'source');
            foreach (self::rules($facts["lan-{$id}"]) as $seen) {
                if (($seen['comment'] ?? null) !== $comment) {
                    continue;
                }
                $source = $seen['source'] ?? null;
                $tuple = is_string($source) ? ($possible[$source] ?? null) : null;
                if ($tuple === null || $seen != self::lanRule($tuple, $comment, (string) $workload)) {
                    throw InstanceUnregisterCleanup::conflict();
                }
                $rule = self::lanRule($tuple);
                if (isset($surviving[$source]) && ! in_array($rule, $shared)) {
                    // Preserve the shared allowance before removing a rule labelled for the departing Route.
                    $retain[$source] = $rule;
                }
                $retire[] = $seen;
            }
        }
        if ($closeIngress) {
            $ingressRules = self::rules($facts['ingress']);
            foreach ($this->catalog->ownedByRole($node, RoleName::Ingress) as $entry) {
                $rule = NativeNodeRoleRemovalInput::rule($entry);
                foreach ($ingressRules as $seen) {
                    if (($seen['comment'] ?? null) !== $rule['comment']) {
                        continue;
                    }
                    if ($seen != $rule) {
                        throw InstanceUnregisterCleanup::conflict();
                    }
                    $retire[] = $rule;
                }
            }
        }

        return ['retain' => self::steps($node->id, 'retain', 'present', array_values($retain)),
            'retire' => self::steps($node->id, 'retire', 'absent', $retire)];
    }

    /**
     * @param  array<string,mixed>  $answer
     * @return list<array<string,mixed>>
     */
    private static function rules(array $answer): array
    {
        $rules = $answer['rules'] ?? null;
        if (! is_array($rules) || ! array_is_list($rules) || ! array_all($rules, static fn (mixed $rule): bool => is_array($rule))) {
            throw InstanceUnregisterCleanup::unavailable();
        }

        return array_map(ValidatedData::object(...), $rules);
    }

    /** @param array<string,mixed> $flag */
    private static function assertUfw(array $flag): void
    {
        if (($flag['state'] ?? null) === 'absent') {
            return;
        }
        $encoded = data_get($flag, 'content.base64');
        $bytes = is_string($encoded) ? base64_decode($encoded, true) : false;
        if (($flag['type'] ?? null) !== 'file' || $bytes === false || strlen($bytes) !== ($flag['size'] ?? null)
            || trim($bytes) === 'nft') {
            throw InstanceUnregisterCleanup::unavailable();
        }
    }

    /**
     * @param  array{source:string,port:int,protocol:string}  $tuple
     * @return array<string,mixed>
     */
    private static function lanRule(array $tuple, string $comment = '', string $destination = 'any'): array
    {
        return ['route' => false, 'action' => 'allow', 'source' => $tuple['source'], 'destination' => $destination,
            'port' => (string) $tuple['port'], 'protocol' => $tuple['protocol'], 'comment' => $comment];
    }

    /**
     * @param  list<array<string,mixed>>  $rules
     * @return array<string,array<string,mixed>>
     */
    private static function steps(int $node, string $name, string $ensure, array $rules): array
    {
        $steps = [];
        foreach ($rules as $index => $rule) {
            $steps["route-firewall-{$name}-{$node}-{$index}"] = ['node' => $node, 'action' => self::Ensure,
                'input' => [...$rule, 'ensure' => $ensure]];
        }

        return $steps;
    }
}

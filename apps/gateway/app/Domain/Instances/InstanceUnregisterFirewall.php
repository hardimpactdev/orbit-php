<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Routes\NativeRouteLanInput;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use Illuminate\Support\Collection;

/** Selects only the native input rules the admitted Route inventory owns. */
final readonly class InstanceUnregisterFirewall
{
    private const string Remove = 'firewall.policy.rules.remove';

    public function __construct(private NativeRouteLanInput $lan, private EngineBus $bus, private RustReceiptPlan $receipts) {}

    /**
     * @param  Collection<int,DevelopmentSite>  $before
     * @param  Collection<int,DevelopmentSite>  $after
     * @return array{array<string,mixed>,array<string,mixed>}|null
     */
    public function plan(Node $node, Collection $before, Collection $after): ?array
    {
        $prior = $this->rules($node, $before);
        $retained = $this->rules($node, $after);
        $departing = $before->reject(static fn (DevelopmentSite $site): bool => $after->contains($site));
        $difference = $this->rules($node, $departing);
        if ($difference === [] && array_keys($prior) === array_keys($retained)) {
            return null;
        }
        // A LAN tuple can link a departing site to a retained one. Count it using the full renders.
        $remove = array_values(array_diff_key($prior, $retained));
        $retain = array_values(array_intersect_key($retained, $difference));
        if ($retain === [] && $remove === []) {
            return null;
        }
        $actions = ['firewall.policy.read', self::Remove];
        if (! $this->bus->supportsNodePlan($node->id, $actions, [])) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $facts = $this->receipts->read($node->id, ['firewall' => ['firewall.policy.read', []]]);
        $status = data_get($facts, 'firewall.status');
        if (data_get($status, 'backend') !== 'nft' || data_get($status, 'state') !== 'applied'
            || data_get($status, 'mode') !== 'enforce' || data_get($status, 'live_matches') !== true
            || data_get($status, 'ufw_loaded') !== false) {
            throw InstanceUnregisterCleanup::unavailable();
        }

        return [
            ['node' => $node->id, 'action' => self::Remove, 'input' => ['retain' => $retain, 'remove' => []]],
            ['node' => $node->id, 'action' => self::Remove, 'input' => ['retain' => $retain, 'remove' => $remove]],
        ];
    }

    /**
     * @param  Collection<int,DevelopmentSite>  $sites
     * @return array<string,array<string,mixed>>
     */
    private function rules(Node $node, Collection $sites): array
    {
        $rules = [];
        foreach ($this->lan->forSites($node, $sites) as $rule) {
            $source = $rule['source'];
            $family = str_contains($source, ':') ? 'ip6' : 'ip';
            $port = (string) $rule['port'];
            $name = 'orbit:route-lan:'.substr(hash('sha256', $port.'/'.$rule['protocol'].'/'.$source), 0, 16);
            $rules[$name] = ['comment' => $name, 'action' => 'accept', 'family' => $family,
                'protocol' => $rule['protocol'], 'saddr' => $source, 'dport' => $port];
        }
        if ($sites->contains(static fn (DevelopmentSite $site): bool => $site->nodeId === $node->id && $site->publicListener)) {
            foreach (['ip', 'ip6'] as $family) {
                foreach (['80', '443'] as $port) {
                    $name = "orbit:route-ingress:{$family}:tcp:{$port}";
                    $rules[$name] = ['comment' => $name, 'action' => 'accept', 'family' => $family, 'protocol' => 'tcp', 'dport' => $port];
                }
            }
        }
        ksort($rules);

        return $rules;
    }
}

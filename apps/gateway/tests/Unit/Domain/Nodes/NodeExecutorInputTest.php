<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeExecutorInput;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Nodes\NodeBootstrapPackageCatalog;
use App\Models\Node;

$artifacts = ['executor-linux-x86_64' => ['sha256' => str_repeat('a', 64), 'url' => 'https://example.test/orbit-executor-linux-x86_64']];

it('enables proof on managed Linux Nodes, adds firewall from agent 0.16.0 and host from 0.36.0, whatever their roles', function (array $roles) use ($artifacts): void {
    $intent = fn (string $version): array => NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], $version);

    expect($intent('0.15.0'))->toMatchArray(['skip' => null, 'enabled' => "proof\n"])
        ->and($intent('0.16.0'))->toMatchArray(['skip' => null, 'enabled' => "firewall\nproof\n"])
        ->and($intent('0.36.0'))->toMatchArray(['skip' => null, 'enabled' => "firewall\nhost\nproof\n"])
        ->and($intent('0.56.0'))->toMatchArray(['skip' => null, 'enabled' => "firewall\nhost\nproof\n"]);
})->with([
    'ingress' => [[RoleName::Ingress]],
    'router and ingress' => [[RoleName::Router, RoleName::Ingress]],
    'swamp' => [[RoleName::Swamp]],
    'agent' => [[RoleName::Agent]],
    'no role' => [[]],
]);

it('enables incus on a CI runner, whose removal reads and purges its Incus project, once the pinned delivery knows it', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::CiRunner], $artifacts, ['k'], '0.38.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::CiRunner], $artifacts, ['k'], '0.39.0')['enabled'] ?? null)->toBe("firewall\nhost\nincus\nproof\n");
});

it('relies on the base packages of node:add for ufw on every Node, whatever its roles', function (): void {
    expect((new NodeBootstrapPackageCatalog)->forNode(new Node))->toContain('ufw');
});

it('adds the firewall family to the families of a Node\'s roles once, never twice', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev, RoleName::Vpn, RoleName::Gateway], $artifacts, ['k'], '0.43.0')['enabled'] ?? null)
        ->toBe("dns\ndocker\nfirewall\ngit\nhost\nincus\ninstance\npower\nprocess\nproof\nroute\n");
});

it('pins the binary digest, the keys, the Node id and the role allowlist for app-dev', function () use ($artifacts): void {
    $intent = NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev, RoleName::AppProd], $artifacts, ['k1', 'k2'], '0.15.0');

    expect($intent)->toMatchArray([
        'skip' => null,
        'plan_error' => null,
        'path' => '/usr/local/libexec/orbit-executor',
        'sha256' => str_repeat('a', 64),
        'url' => 'https://example.test/orbit-executor-linux-x86_64',
        'node' => "7\n",
        'enabled' => "power\nproof\n",
        'restore_threads' => "32\n",
        'gateway_keys' => "k1\nk2\n",
        'sudoers' => "orbit ALL=(orbit-executor-relay) NOPASSWD: /usr/local/libexec/orbit-executor relay\n",
    ]);
});

it('runs the executor from a plain service that only starts and restarts it', function (): void {
    expect(NodeExecutorInput::unit())->toContain("ExecStart=/usr/local/libexec/orbit-executor serve\n", "Restart=always\n", "LimitNOFILE=1048576\n", "WantedBy=multi-user.target\n")
        ->not->toContain('ExecStartPre')->not->toContain('Type=oneshot')->not->toContain('.path')->not->toContain('.socket');
});

it('skips the install with its reason until the pinned delivery has the executor and the Gateway pins a key', function () use ($artifacts): void {
    $missing = NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], [], ['k'], '0.15.0');
    $keyless = NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, [], '0.15.0');

    expect($missing)->toHaveKey('skip', 'executor.release_missing')->toHaveKey('plan_error', null)
        ->and($keyless)->toHaveKey('skip', 'executor.keys_missing')->toHaveKey('plan_error', null)
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.15.0'))->toHaveKey('skip', null);
});

it('fails the converge on a wrong pin once the install is due', function () use ($artifacts): void {
    $local = ['executor-linux-x86_64' => ['sha256' => str_repeat('a', 64), 'path' => 'orbit-executor-linux-x86_64']];

    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $local, ['k'], '0.15.0')['plan_error'] ?? null)->toBe('executor.release_invalid')
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['a', 'b', 'c'], '0.15.0')['plan_error'] ?? null)->toBe('executor.keys_invalid');
});

it('names no intent field like a Python dict method, which Ansible would read instead of the value', function () use ($artifacts): void {
    $intent = NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.15.0');

    expect(array_intersect(array_keys($intent ?? []), ['keys', 'values', 'items', 'get', 'pop', 'update', 'copy', 'clear', 'setdefault', 'popitem', 'fromkeys']))->toBe([]);
});

it('enables the firewall family only once the pinned delivery\'s executor knows it', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.15.0')['enabled'] ?? null)->toBe("power\nproof\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.16.0')['enabled'] ?? null)->toBe("firewall\npower\nproof\n");
});

it('enables the instance family on an app-dev Node once the pinned delivery\'s executor knows it', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.18.1')['enabled'] ?? null)->toBe("firewall\npower\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.19.0')['enabled'] ?? null)->toBe("firewall\ninstance\npower\nproof\nroute\n");
});

it('installs the executor on the Gateway\'s own Node, so it joins the bus and reports its clock', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('14', 'orbit', 'executor-linux-x86_64', [RoleName::Gateway], $artifacts, ['k'], '0.20.0')['enabled'] ?? null)->toBe("firewall\nproof\n");
});

it('enables docker on a Metrics Node, for Prometheus, Grafana and promtool, once the pinned delivery knows it', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('4', 'orbit', 'executor-linux-x86_64', [RoleName::Metrics], $artifacts, ['k'], '0.41.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('4', 'orbit', 'executor-linux-x86_64', [RoleName::Metrics], $artifacts, ['k'], '0.42.0')['enabled'] ?? null)->toBe("docker\nfirewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('4', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd, RoleName::Metrics], $artifacts, ['k'], '0.56.0')['enabled'] ?? null)->toBe("docker\nfirewall\ngit\nhost\nincus\nproof\nroute\n");
});

it('installs the executor on a VPN Node for the private DNS records once the pinned delivery knows the dns family', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.17.0')['enabled'] ?? null)->toBe("firewall\nproof\n")
        ->and(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.18.0')['enabled'] ?? null)->toBe("dns\nfirewall\nproof\n");
});

it('enables the host primitives where Route steps run, app-dev and vpn, only once the pinned delivery knows the host family', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.35.0')['enabled'] ?? null)
        ->toBe("firewall\ninstance\npower\nprocess\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.36.0')['enabled'] ?? null)
        ->toBe("firewall\nhost\ninstance\npower\nprocess\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.35.0')['enabled'] ?? null)->toBe("dns\nfirewall\nproof\n")
        ->and(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.36.0')['enabled'] ?? null)->toBe("dns\nfirewall\nhost\nproof\n")
        // Every managed Linux Node gets the host primitives as a possible Metrics exporter member; the Gateway's own Node gets no
        // other family from its role, and app-prod's incus waits for agent 0.39.0 (its clone `route` is there since 0.17.0).
        ->and(NodeExecutorInput::intent('14', 'orbit', 'executor-linux-x86_64', [RoleName::Gateway], $artifacts, ['k'], '0.36.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd], $artifacts, ['k'], '0.36.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\nroute\n");
});

it('enables the production clone families on app-prod, each once the pinned delivery knows it', function (array $roles) use ($artifacts): void {
    $intent = fn (string $version): ?string => NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], $version)['enabled'] ?? null;

    expect($intent('0.16.0'))->toBe("firewall\nproof\n")
        ->and($intent('0.36.0'))->toBe("firewall\nhost\nproof\nroute\n")
        ->and($intent('0.56.0'))->toBe("firewall\ngit\nhost\nincus\nproof\nroute\n");
})->with([
    'production app' => [[RoleName::AppProd]],
    'production app and router' => [[RoleName::AppProd, RoleName::Router]],
]);

it('enables the Incus primitives on app-dev, the role that runs Incus instances, only once the pinned delivery knows the incus family', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.38.0')['enabled'] ?? null)
        ->toBe("firewall\nhost\ninstance\npower\nprocess\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.39.0')['enabled'] ?? null)
        ->toBe("firewall\nhost\nincus\ninstance\npower\nprocess\nproof\nroute\n")
        // A VPN Node and the Gateway's own Node hold no Incus instance.
        ->and(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.39.0')['enabled'] ?? null)->toBe("dns\nfirewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('14', 'orbit', 'executor-linux-x86_64', [RoleName::Gateway], $artifacts, ['k'], '0.39.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\n");
});

it('enables the Docker and Git primitives on app-dev only once the pinned delivery is agent 0.42.0, the first pin that carries them', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.41.0')['enabled'] ?? null)
        ->toBe("firewall\nhost\nincus\ninstance\npower\nprocess\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.42.0')['enabled'] ?? null)
        ->toBe("docker\nfirewall\ngit\nhost\nincus\ninstance\npower\nprocess\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.42.0')['enabled'] ?? null)->toBe("dns\nfirewall\nhost\nproof\n")
        ->and(NodeExecutorInput::intent('14', 'orbit', 'executor-linux-x86_64', [RoleName::Gateway], $artifacts, ['k'], '0.42.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\n");
});

it('enables only families the agent executor knows, so strict systemd.unit.ensure rides the host family as a reported feature', function () use ($artifacts): void {
    // The executor refuses to start on an unknown line in its enabled file (Family::parse in executor-core). Strict mode
    // (#4285) is the `systemd.unit.strict` feature of the host family from agent 0.42.0, gated by admission on the Node's
    // report, never a family of its own.
    $known = ['dns', 'docker', 'firewall', 'git', 'host', 'incus', 'instance', 'power', 'process', 'proof', 'route'];
    $families = array_merge(NodeExecutorInput::LinuxFamilies, array_keys(NodeExecutorInput::FamilySince), ...array_values(NodeExecutorInput::RoleFamilies));

    expect(NodeExecutorInput::LinuxFamilies)->toBe(['firewall', 'host', 'proof'])
        ->and(array_values(array_diff(array_unique($families), $known)))->toBe([])
        ->and(NodeExecutorInput::FamilySince)->not->toHaveKey('systemd.unit.strict')
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.42.0')['enabled'] ?? '')
        ->toContain("host\n")->not->toContain('strict');
});

it('keeps the enabled families at agent 0.43.0, whose new primitives are host actions and reported features', function () use ($artifacts): void {
    // Agent 0.43.0 adds json.ensure (#4286), file.line.ensure (#4290) and file.ensure/account.read inside an instance (#4295) to
    // the host family, and the posix.acl.tree_options (#4291) and systemd.unit.strict_parity (#4298) features. Admission gates
    // them per Node on its reported actions and features; none is a family, so none may appear in FamilySince.
    foreach (['posix.acl.tree_options', 'systemd.unit.strict_parity', 'json', 'file', 'account'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.43.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.42.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.44.0, which adds git actions and drops the old Route and DNS actions', function () use ($artifacts): void {
    // Agent 0.44.0 adds git.history.read and git.bundle.ensure and the `at` input to the git family (#4297), and deletes
    // route.publish_site, route.withdraw_site and dns.publish_records (#4278). The route and dns families stay known to the
    // executor (Family::parse), so a VPN Node's `dns` line still parses; no family is new or gone.
    foreach (['git.history', 'git.bundle', 'history', 'bundle', 'at'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.44.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.43.0')['enabled'] ?? null);
    }

    expect(NodeExecutorInput::intent('1', 'orbit', 'executor-linux-x86_64', [RoleName::Vpn], $artifacts, ['k'], '0.44.0')['enabled'] ?? '')
        ->toContain("dns\n");
});

it('keeps the enabled families at agent 0.45.0, which adds docker parity and git queries inside existing families', function () use ($artifacts): void {
    // Agent 0.45.0 adds `parity` to docker.container.ensure with the docker.container.parity feature (#4303), and the `ref` and
    // `common_paths` queries to git.history.read plus git.fetch without `into` (#4306). Modes and queries are host features or
    // inputs, never families, so FamilySince does not change.
    foreach (['docker.container.parity', 'parity', 'ref', 'common_paths'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.45.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.44.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.46.0, which only advertises git input features', function () use ($artifacts): void {
    // Agent 0.46.0 reports the git.history.ref, git.history.common_paths and git.fetch.objects_only host features (#4310), and
    // git.worktree.read takes `renames` with the git.worktree.renames feature (#4312).
    // Features are advertised by the executor and read by admission, never families, so FamilySince does not change.
    foreach (['git.history.ref', 'git.history.common_paths', 'git.fetch.objects_only', 'git.worktree.renames', 'renames'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.46.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.45.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.47.0, which adds restart reads and restart parity features', function () use ($artifacts): void {
    // Agent 0.47.0 adds systemd.unit.read (host) and docker.container.read (docker), new actions in known families (#4313, #4315).
    // `parity` on systemd.unit.restart and docker.container.restart is advertised as the systemd.unit.restart_parity and
    // docker.container.restart_parity host features, which admission reads; neither actions nor features are families.
    foreach (['systemd.unit.read', 'docker.container.read', 'systemd.unit.restart_parity', 'docker.container.restart_parity', 'parity'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.47.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.46.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.48.0, which adds hard-link ACL trees and journaled reads as features', function () use ($artifacts): void {
    // Agent 0.48.0 adds options only: `hard_links` on posix.acl.ensure (#4318) and `"replay": "first"` on systemd.unit.read and
    // docker.container.read (#4320). They are advertised as the posix.acl.tree_hard_links, systemd.unit.read_replay and
    // docker.container.read_replay host features, which admission reads; options and features are never families.
    foreach (['posix.acl.tree_hard_links', 'systemd.unit.read_replay', 'docker.container.read_replay', 'hard_links', 'replay'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.48.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.47.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.49.0, which adds worktree counts as a git feature', function () use ($artifacts): void {
    // Agent 0.49.0 adds one option: `counts_only` on git.worktree.read (#4319). It is advertised as the git.worktree.counts_only
    // feature with the git family, which admission reads; options and features are never families.
    foreach (['git.worktree.counts_only', 'counts_only'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.49.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.48.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.50.0, which deletes instance.sync_base and instance.clear_base', function () use ($artifacts): void {
    // Agent 0.50.0 deletes instance.sync_base and instance.clear_base (#4328); tasks.sync composes git, file.ensure and
    // account.read instead. The instance family keeps its other actions and stays known to the executor (Family::parse), so a
    // Node's `instance` line still parses; no family is new or gone, and an action is never a family.
    foreach (['instance.sync_base', 'instance.clear_base', 'sync_base', 'clear_base'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.50.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.49.0')['enabled'] ?? null);
    }

    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.50.0')['enabled'] ?? '')
        ->toContain("instance\n");
});

it('keeps the enabled families at agent 0.51.0, which deletes the process actions and adds incus, git and discard inputs', function () use ($artifacts): void {
    // Agent 0.51.0 deletes process.ensure_state, process.read_instance, process.restart and schedule.ensure_timer (#4336); the
    // process family stays known and empty (Family::parse), so app-dev's `process` line still parses. incus.volume.list is a new
    // action in the known incus family, and every new input is an advertised feature, never a family.
    foreach (['process.ensure_state', 'process.read_instance', 'process.restart', 'schedule.ensure_timer', 'incus.volume.list',
        'incus.volume.absent_snapshots', 'incus.instance.read_expanded', 'git.history.count_set', 'git.worktree.heads_bound',
        'discard.fenced', 'discard.legacy'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.51.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.50.0')['enabled'] ?? null);
    }

    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.51.0')['enabled'] ?? '')
        ->toContain("process\n")->toContain("incus\n");
});

it('keeps the enabled families at agent 0.52.0, which adds file.read content ranges as a feature', function () use ($artifacts): void {
    // Agent 0.52.0 gives file.read a typed `content` range (#4340). It is an input of a known host action, advertised as the
    // feature file.read_content, never a family.
    foreach (['file.read_content', 'file.read'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.52.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.51.0')['enabled'] ?? null);
    }

    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppDev], $artifacts, ['k'], '0.52.0')['enabled'] ?? '')
        ->toContain("host\n");
});

it('keeps the enabled families at agent 0.53.0, which adds the ufw tuple, fence and rule list inside the firewall family', function () use ($artifacts): void {
    // Agent 0.53.0 gives ufw.ensure_rule a comment-owned tuple and a fence, and adds the read-only ufw.rule.list (#4342). The
    // inputs are advertised as the features ufw.ensure_rule_tuple and ufw.ensure_rule_fenced, never as families; the new action
    // sits in the known firewall family.
    foreach (['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'ufw.rule.list', 'ufw'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }
    expect(NodeExecutorInput::FamilySince['firewall'])->toBe('0.16.0');

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.53.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.52.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.54.0, which adds reachable paging and sets inside the git family', function () use ($artifacts): void {
    // Agent 0.54.0 gives git.history.read's reachable query not_remotes, skip paging, tips_refs and blob lists (#4349). The
    // inputs are advertised as the features git.history.reachable_not_remotes, git.history.reachable_skip and
    // git.history.reachable_sets, never as families; git.history.read stays in the known git family.
    foreach (['git.history.reachable_not_remotes', 'git.history.reachable_skip', 'git.history.reachable_sets', 'git.history'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }
    expect(NodeExecutorInput::FamilySince['git'])->toBe('0.42.0');

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.54.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.53.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.55.0, which adds incus, probe and host features and removes instance.destroy', function () use ($artifacts): void {
    // Agent 0.55.0 adds incus readiness and socket_root (#4367), http.probe at/request/prefix/body (#4366) and host file.read and
    // systemd.unit instance targeting with reset_failed (#4370), and drops the instance.destroy action (#4361). Each input is
    // advertised as a feature, never as a family; the incus, host and instance families stay known at their versions.
    foreach (['incus.instance.read_ready', 'incus.socket_root', 'http.probe', 'file.read_at', 'systemd.unit'] as $notFamily) {
        expect(NodeExecutorInput::FamilySince)->not->toHaveKey($notFamily);
    }
    expect(NodeExecutorInput::FamilySince['incus'])->toBe('0.39.0')
        ->and(NodeExecutorInput::FamilySince['host'])->toBe('0.36.0')
        ->and(NodeExecutorInput::FamilySince['instance'])->toBe('0.19.0');

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.55.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.54.0')['enabled'] ?? null);
    }
});

it('keeps the enabled families at agent 0.56.0, which adds git.at_safe_directory', function () use ($artifacts): void {
    // Agent 0.56.0 makes git family calls with at trust the order's own path (#4375). It is advertised as a feature, never as a
    // family; the git family stays known at its version.
    expect(NodeExecutorInput::FamilySince)->not->toHaveKey('git.at_safe_directory')
        ->and(NodeExecutorInput::FamilySince['git'])->toBe('0.42.0');

    foreach ([['7', [RoleName::AppDev]], ['1', [RoleName::Vpn]], ['14', [RoleName::Gateway]]] as [$id, $roles]) {
        expect(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.56.0')['enabled'] ?? null)
            ->toBe(NodeExecutorInput::intent($id, 'orbit', 'executor-linux-x86_64', $roles, $artifacts, ['k'], '0.55.0')['enabled'] ?? null);
    }
});

it('enables the host and Incus reads on app-prod for env:import of a production home or release (beside the clone families), each once the pinned delivery knows it', function () use ($artifacts): void {
    expect(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd], $artifacts, ['k'], '0.35.0')['enabled'] ?? null)->toBe("firewall\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd], $artifacts, ['k'], '0.36.0')['enabled'] ?? null)->toBe("firewall\nhost\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd], $artifacts, ['k'], '0.39.0')['enabled'] ?? null)->toBe("firewall\nhost\nincus\nproof\nroute\n")
        ->and(NodeExecutorInput::intent('7', 'orbit', 'executor-linux-x86_64', [RoleName::AppProd], $artifacts, ['k'], '0.42.0')['enabled'] ?? null)->toBe("firewall\ngit\nhost\nincus\nproof\nroute\n");
});

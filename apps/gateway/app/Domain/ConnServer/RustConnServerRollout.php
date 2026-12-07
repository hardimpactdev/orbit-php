<?php

declare(strict_types=1);

namespace App\Domain\ConnServer;

use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\MachineSoftware\ConnServerRelease;
use App\Models\Operation;
use Illuminate\Support\Str;

/** @phpstan-import-type ConnServerNodeIntent from ConnServerRollout */
final readonly class RustConnServerRollout
{
    private const array Actions = ['archive.member.read', 'file.delete_if_digest', 'file.download.ensure',
        'file.ensure', 'file.read', 'http.probe', 'systemd.unit.exec_start.read'];

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<int, ConnServerNodeIntent> $nodes */
    public static function eligible(ConnServerRelease $release, array $nodes): bool
    {
        if ($nodes === []) {
            return false;
        }
        $pin = $release->linux;
        $version = $release->version;
        $host = parse_url($pin->location, PHP_URL_HOST);
        if (! is_string($host) || preg_match('~\Ahttps://(?:[A-Za-z0-9-]+\.)+[A-Za-z]+/[^\s]+\z~D', $pin->location) !== 1
            || preg_match('/\A[0-9][0-9A-Za-z.+-]{0,80}\z/D', $version) !== 1) {
            return false;
        }
        $qualified = config()->array('orbit.rust_conn_server_rollout_nodes');

        return array_all($nodes, static function (array $member) use ($qualified): bool {
            $server = $member['server'];

            return in_array((string) $member['node_id'], $qualified, true)
                && isset($member['tool_id'])
                && $server['platform'] === 'linux'
                && preg_match('~\A(?:/[A-Za-z0-9_-][A-Za-z0-9._-]*)+/current\z~D', $server['path']) === 1
                && preg_match('/\A[A-Za-z0-9_.-]+\.service\z/D', $server['service']) === 1;
        });
    }

    /** @param array<int, ConnServerNodeIntent> $nodes
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(ConnServerRelease $release, array $nodes): ?array
    {
        if (! self::eligible($release, $nodes)) {
            return null;
        }
        $pin = $release->linux;
        $version = $release->version;
        $host = parse_url($pin->location, PHP_URL_HOST);
        $steps = [];
        foreach ($nodes as $member) {
            $id = $member['node_id'];
            $server = $member['server'];
            if (! $this->worker->available(ConnServerRollout::Kind, $id, self::Actions,
                ['file.download.ensure_expected_digest', 'http.probe.body', 'http.probe.expect'])) {
                return null;
            }

            $prefix = $id.'-';
            $stage = dirname($server['path']).'/.stage-'.Str::uuid();
            $archive = $stage.'/conn-server.tar.gz';
            $sha = $pin->digest;
            $entry = "conn-server-{$version}-linux-x64/conn-server";
            $absence = ['state' => 'absent'];
            $read = static fn (string $path, array $expect): array => ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => $expect];
            $cleanup = ['cleanup_after' => $prefix.'stage', 'cleanup_after_failed_write' => true];
            $plan = [
                'current' => $read($server['path'], ['state' => 'present', 'type' => 'symlink']),
                'stage-before' => $read($stage, $absence),
                'stage' => ['action' => 'file.ensure', 'input' => ['path' => $stage, 'state' => 'directory',
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0700']]],
                'download' => ['action' => 'file.download.ensure', 'input' => ['path' => $archive, 'url' => $pin->location,
                    'redirect_hosts' => $host === 'github.com' ? ['release-assets.githubusercontent.com'] : [],
                    'expected' => 'absent', 'sha256' => $sha, 'max_bytes' => 134_217_728, 'budget_ms' => 90_000,
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600']],
                    'receipt_expect' => ['sha256' => $sha, 'uid' => 0, 'gid' => 0, 'mode' => 0600]],
                'unit' => ['action' => 'systemd.unit.exec_start.read', 'input' => ['unit' => $server['service'],
                    'address_option' => '--host', 'budget_ms' => 2_000],
                    'expect' => ['program' => $server['path'].'/conn-server', 'address' => '127.0.0.1']],
                'archive' => ['action' => 'archive.member.read', 'input' => ['archive' => $archive, 'sha256' => $sha, 'member' => $entry],
                    'expect' => ['sha256' => $sha, 'member' => $entry]],
                'health' => ['action' => 'http.probe', 'input' => ['url' => "http://127.0.0.1:{$server['port']}/health",
                    'budget_ms' => 2_500, 'status' => 200, 'answer' => 'body'], 'expect' => []],
                'remove-archive' => [...$cleanup, 'action' => 'file.delete_if_digest', 'input' => ['path' => $archive, 'sha256' => $sha]],
                'remove-stage' => [...$cleanup, 'action' => 'file.ensure', 'input' => ['path' => $stage, 'state' => 'absent']],
                'verify-absence' => [...$cleanup, ...$read($stage, $absence)],
            ];
            foreach ($plan as $name => $spec) {
                $steps[$prefix.$name] = [...$spec, 'node' => $id];
            }
        }

        return $steps === [] ? null : $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->worker->bind($operation, $steps);
    }
}

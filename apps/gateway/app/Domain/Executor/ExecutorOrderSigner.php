<?php

declare(strict_types=1);

namespace App\Domain\Executor;

use App\Models\Operation;
use Illuminate\Support\Carbon;
use InvalidArgumentException;
use RuntimeException;
use SensitiveParameter;

/**
 * Builds and signs one executor order (ADR 0266 "The order", docs/reference/executor.md#the-order). The payload holds
 * `action`, `node`, `target`, `operation`, `nonce` (128 random bits, hex) and `expires_ms` (Gateway time plus 5 s), then
 * `power_check` when the order carries one, then `input` for an engine step (ADR 0271) or a wake's readiness bound. The
 * secret key is the Gateway setting `orbit.executor.signing_key`; it never leaves this class.
 */
final readonly class ExecutorOrderSigner
{
    public const array Actions = [
        'account.ensure',
        'account.read',
        'apt.apply',
        'apt.candidates_install',
        'apt.index_refresh',
        'apt.manager_version',
        'apt.plan',
        'archive.checkout.read',
        'archive.pack',
        'archive.unpack',
        'archive.unpack.new',
        'archive.member.read',
        'bridge.link.read',
        'ca.trust.ensure',
        'cgroup.busy.read',
        'config.apply',
        'conn.access.revoke',
        'conn.guest_project.inspect',
        'conn.guest_session.issue',
        'conn.guest_thread.read',
        'conn.guest_thread.send',
        'conn.pairing.issue',
        'conn.project.ensure',
        'conn.session.issue',
        'database.admin.login.read',
        'database.dump.load.read',
        'database.dump.load.start',
        'database.login.read',
        'database.owner.create',
        'database.owner.read',
        'database.removal.drop',
        'database.removal.read',
        'database.role.ensure',
        'database.role.read',
        'database.schema.create',
        'database.sql.read',
        'database.sql.write',
        'database.sql.write_drain',
        'directory.publish_if_absent',
        'directory.discard',
        'directory.create.private',
        'directory.read',
        'directory.retire',
        'discard',
        'dns.private.query',
        'docker.container.configured.create',
        'docker.container.configured.health',
        'docker.container.ensure',
        'docker.container.oneshot',
        'docker.container.owned.read',
        'docker.container.process.create',
        'docker.container.process.remove',
        'docker.container.process.replace',
        'docker.container.read',
        'docker.container.rename',
        'docker.container.restart',
        'docker.container.signal',
        'docker.container.sweep',
        'docker.image.ensure',
        'docker.image.pull',
        'docker.promtool.validate',
        'docker.volume.dedicated',
        'docker.volume.ensure',
        'docker.volume.read',
        'dotenv.ensure',
        'dotenv.guest.merge',
        'executable.inspect',
        'executor.journal.read',
        'file.create_if_absent',
        'file.delete_if_digest',
        'file.download.ensure',
        'file.ensure',
        'file.executable.version',
        'file.line.ensure',
        'file.overwrite_in_place',
        'file.private.match',
        'file.read',
        'file.sealed.digest.ensure',
        'file.sealed.ensure',
        'file.stat',
        'firewall.policy.apply',
        'firewall.policy.confirm',
        'firewall.policy.read',
        'git.blob.read',
        'git.bundle.ensure',
        'git.checkout',
        'git.cleanup_entry',
        'git.commit',
        'git.config.ensure',
        'git.config.read',
        'git.export.scan',
        'git.fetch',
        'git.history.read',
        'git.merge',
        'git.ref.ensure',
        'git.ref.push',
        'git.tree.export',
        'git.tree.read',
        'git.worktree.read',
        'git.worktree.snapshot',
        'grafana.admin_password.rotate',
        'guest.dir.stage',
        'guest.file.write',
        'guest.output.read',
        'guest.path.clear',
        'guest.receipt.read',
        'guest.thread.read',
        'guest.thread.run.stop',
        'guest.thread.send',
        'hostname.ensure',
        'http.local_bearer.read',
        'http.probe',
        'incus.acl.ensure',
        'incus.acl.read',
        'incus.bridge_endpoint.ensure',
        'incus.config.ensure',
        'incus.device.ensure',
        'incus.image.read',
        'incus.instance.ensure',
        'incus.instance.launch',
        'incus.instance.push',
        'incus.instance.read',
        'incus.listener.ensure',
        'incus.listener.read',
        'incus.network.ensure',
        'incus.pool.read',
        'incus.profile.ensure',
        'incus.profile.read',
        'incus.project.ensure',
        'incus.project.read',
        'incus.remote.read',
        'incus.snapshot.ensure',
        'incus.snapshot.rename',
        'incus.volume.ensure',
        'incus.volume.list',
        'incus.volume.push',
        'incus.volume.read',
        'incus.volume.snapshot.ensure',
        'incus.volume.snapshot.rename',
        'instance.checkout',
        'instance.clone',
        'instance.club_key',
        'instance.copy_volume',
        'instance.fetch_branch',
        'instance.fleet_ready',
        'instance.names',
        'instance.prepare',
        'instance.spare_volume',
        'instance.start',
        'instance.stop',
        'instance.t3',
        'instance.work_read',
        'ipv4.address.ensure',
        'ipv4.route.ensure',
        'json.ensure',
        'laravel.config.cache',
        'laravel.config.clear',
        'machine.boot.read',
        'machine.kernel.read',
        'machine.reboot',
        'mysql.dump',
        'mysql.restore',
        'netns.ensure',
        'network.link.read',
        'nft.chain.read',
        'nft.counter.read',
        'nft.ruleset.read',
        'nft.table.ensure',
        'package.ensure',
        'package.read',
        'php.extensions.read',
        'php.version.read',
        'phpactor.index.ensure',
        'platform.read',
        'posix.acl.ensure',
        'postgres.acl.ensure',
        'postgres.acl.read',
        'postgres.acl.restrict',
        'postgres.catalog.read',
        'postgres.database.availability.read',
        'postgres.database.create',
        'postgres.database.drop',
        'postgres.database.guard',
        'postgres.database.journal.clear',
        'postgres.database.read',
        'postgres.dump',
        'postgres.login.read',
        'postgres.plain.load',
        'postgres.restore',
        'postgres.role.create',
        'postgres.role.credential.ensure',
        'postgres.role.drop',
        'postgres.role.read',
        'postgres.row.update',
        'postgres.schema_acl.read',
        'process.environment.prune',
        'program.version.read',
        'proof.noop',
        'resolved.link.ensure',
        'resolved.query.read',
        'sleep',
        'ssh.authorized_key.ensure',
        'symlink.digest.read',
        'symlink.publish_if_absent',
        'systemd.guest_service.observe',
        'systemd.guest_service.read',
        'systemd.guest_service.start',
        'systemd.guest_service.stop',
        'systemd.manager.ensure',
        'systemd.transient.exec.read',
        'systemd.transient.exec.start',
        'systemd.transient.exec.stop',
        'systemd.unit.active_list',
        'systemd.unit.ensure',
        'systemd.unit.exec_start.read',
        'systemd.unit.executable.read',
        'systemd.unit.failed_list',
        'systemd.unit.file.converge',
        'systemd.unit.read',
        'systemd.unit.restart',
        'systemd.unit.signal',
        'tcp.connect.read',
        'tcp.listen.read',
        'tcp.send_queue.read',
        'tls.ensure_csr',
        'tls.leaf.retire',
        'ufw.ensure_rule',
        'ufw.rule.list',
        'user.tty.read',
        'valkey.acl_file.create',
        'valkey.acl_file.ensure',
        'valkey.acl_user.ensure',
        'valkey.config.read',
        'valkey.endpoint.authenticate',
        'valkey.endpoint.read',
        'veth.pair.ensure',
        'vite.node.install',
        'vite.node.select',
        'wake',
        'wireguard.device.read',
        'wireguard.dns_hook.ensure',
        'wireguard.key.read',
        'wireguard.link.read',
        'wireguard.peers.ensure',
        'wireguard.peers.read',
    ];

    public const int MaxWireBytes = 4096;

    public const int ExpiresAfterMs = 5000;

    /** The most time a Node accepts on an order at verification (MAX_EXPIRY_AHEAD_MS in the executor). */
    public const int MaxExpiryAheadMs = 10_000;

    /**
     * An engine order may wait in its Node's JetStream consumer while the Node reconnects. The executor refuses an expiry more
     * than 10 s ahead, so the engine signs 8 s and sends a new order when a receipt says `expired` (ADR 0271).
     */
    public const int StepExpiresAfterMs = 8000;

    /**
     * A signed read (docs/reference/executor.md#signed-reads) answers within the request that asks for it: its order lives no
     * longer than that request's budget.
     */
    public const int ReadExpiresAfterMs = 4000;

    /** The executor's identifier form: 1 to 128 bytes of `[A-Za-z0-9._:-]`. */
    private const string Id = '/\A[A-Za-z0-9._:-]{1,128}\z/D';

    /** @var non-empty-string */
    private string $secretKey;

    /** @throws RuntimeException when the key is not a 64-byte Ed25519 secret key. */
    public function __construct(#[SensitiveParameter] string $secretKey)
    {
        if (strlen($secretKey) !== SODIUM_CRYPTO_SIGN_SECRETKEYBYTES) {
            throw new RuntimeException('ORBIT_EXECUTOR_SIGNING_KEY is not a base64 Ed25519 secret key.');
        }
        $this->secretKey = $secretKey;
    }

    /**
     * The X25519 key an engine step names as `seal_to`, so the executor seals secret output to this Gateway alone (ADR 0271).
     * It derives from the signing key; base64.
     */
    public function sealRecipient(): string
    {
        return base64_encode(sodium_crypto_sign_ed25519_pk_to_curve25519(sodium_crypto_sign_publickey_from_secretkey($this->secretKey)));
    }

    /**
     * Opens a sealed box the executor made to [sealRecipient()]. The plaintext is a secret: the caller stores it where its
     * reader expects it and never logs it.
     *
     * @throws RuntimeException `executor.seal_invalid` when the box is not base64 or does not open with this key.
     */
    public function open(string $sealed): string
    {
        $box = base64_decode($sealed, true);
        $public = sodium_crypto_sign_ed25519_pk_to_curve25519(sodium_crypto_sign_publickey_from_secretkey($this->secretKey));
        $pair = sodium_crypto_box_keypair_from_secretkey_and_publickey(sodium_crypto_sign_ed25519_sk_to_curve25519($this->secretKey), $public);
        $plain = is_string($box) && $box !== '' ? sodium_crypto_box_seal_open($box, $pair) : false;

        return is_string($plain) ? $plain : throw new RuntimeException('executor.seal_invalid');
    }

    /** @throws RuntimeException when the Gateway has no usable signing key. */
    public static function fromConfig(): self
    {
        $encoded = config('orbit.executor.signing_key');
        $secret = is_string($encoded) ? base64_decode(trim($encoded), true) : false;

        return new self(is_string($secret) ? $secret : '');
    }

    /**
     * Signs an order for an Operation. The order's `node` is the Operation's `node_id` and its `operation` the Operation's id, so
     * an order exists only for an Operation that names its Node.
     *
     * @throws InvalidArgumentException when the Operation has no id or `node_id`, the action is unknown, the target is not the
     *                                  executor's form, or the order passes 4 KB.
     */
    /** @param array<string, mixed> $input */
    public function sign(Operation $operation, string $action, string $target, ?string $powerCheck = null, array $input = []): SignedExecutorOrder
    {
        $node = self::nodeOf($operation);
        $id = self::idOf($operation);
        $nonce = bin2hex(random_bytes(16));
        $expiresMs = (int) Carbon::now()->getTimestampMs() + self::ExpiresAfterMs;
        $payload = self::payload($action, (string) $node, $target, $id, $nonce, $expiresMs, $powerCheck, $input);
        $wire = base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $this->secretKey));
        if (strlen($wire) > self::MaxWireBytes) {
            throw new InvalidArgumentException('An executor order may not pass '.self::MaxWireBytes.' bytes.');
        }

        return new SignedExecutorOrder($wire, $id, $nonce, $expiresMs);
    }

    /**
     * Signs one step of an engine Operation (ADR 0271). The order's `operation` is `<id>:<step>`, so each step has its own
     * done record on the Node; its `node` is the step's Node, and its `input` the primitive's typed input.
     *
     * @param  array<string, mixed>  $input
     *
     * @throws InvalidArgumentException when the Operation has no id, the action is unknown, a field is not the executor's form,
     *                                  or the order passes 4 KB.
     */
    public function signStep(Operation $operation, int $node, string $step, string $action, string $target, array $input): SignedExecutorOrder
    {
        $reference = self::idOf($operation).':'.$step;
        $nonce = bin2hex(random_bytes(16));
        $expiresMs = (int) Carbon::now()->getTimestampMs() + self::StepExpiresAfterMs;
        $payload = self::payload($action, (string) $node, $target, $reference, $nonce, $expiresMs, null, $input);
        $wire = base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $this->secretKey));
        if (strlen($wire) > self::MaxWireBytes) {
            throw new InvalidArgumentException('An executor order may not pass '.self::MaxWireBytes.' bytes.');
        }

        return new SignedExecutorOrder($wire, $reference, $nonce, $expiresMs);
    }

    /**
     * Signs a read order (docs/reference/executor.md#signed-reads): no Operation, so its `operation` is `read:<target>`, and it
     * expires with the request that waits for its reply. Each send has a fresh nonce.
     *
     * @param  array<string, mixed>  $input
     *
     * @throws InvalidArgumentException when the action is unknown, a field is not the executor's form, or the order passes 4 KB.
     */
    public function signRead(int $node, string $action, string $target, array $input, int $expiresAfterMs = self::ReadExpiresAfterMs): SignedExecutorOrder
    {
        $reference = 'read:'.$target;
        $nonce = bin2hex(random_bytes(16));
        $expiresMs = (int) Carbon::now()->getTimestampMs() + min($expiresAfterMs, self::MaxExpiryAheadMs);
        $payload = self::payload($action, (string) $node, $target, $reference, $nonce, $expiresMs, null, $input);
        $wire = base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $this->secretKey));
        if (strlen($wire) > self::MaxWireBytes) {
            throw new InvalidArgumentException('An executor order may not pass '.self::MaxWireBytes.' bytes.');
        }

        return new SignedExecutorOrder($wire, $reference, $nonce, $expiresMs);
    }

    /**
     * The Node an Operation's order goes to: its `node_id`. Slice 3's listener records a result only from that Node.
     *
     * @throws InvalidArgumentException when the Operation has no id or no `node_id`.
     */
    public static function nodeOf(Operation $operation): int
    {
        self::idOf($operation);
        if ($operation->node_id === null) {
            throw new InvalidArgumentException('An executor order needs an Operation with an id and a node_id.');
        }

        return $operation->node_id;
    }

    /**
     * The Operation's id as the numeric string an order and its event carry.
     *
     * @throws InvalidArgumentException when the Operation has no id.
     */
    public static function idOf(Operation $operation): string
    {
        $id = $operation->getKey();
        if (! is_int($id)) {
            throw new InvalidArgumentException('An executor order needs an Operation with an id and a node_id.');
        }

        return (string) $id;
    }

    /** The signed payload's exact bytes. */
    /** @param array<string, mixed> $input */
    public static function payload(string $action, string $node, string $target, string $operation, string $nonce, int $expiresMs, ?string $powerCheck = null, array $input = []): string
    {
        if (! in_array($action, self::Actions, strict: true)) {
            throw new InvalidArgumentException("Unknown executor action [{$action}].");
        }
        foreach (['node' => $node, 'target' => $target, 'operation' => $operation] as $field => $value) {
            if (preg_match(self::Id, $value) !== 1) {
                throw new InvalidArgumentException("The executor order's {$field} is not 1 to 128 characters of [A-Za-z0-9._:-].");
            }
        }
        NftTableAdmission::admit($action, $node, $target, $input);

        return json_encode([
            'action' => $action,
            'node' => $node,
            'target' => $target,
            'operation' => $operation,
            'nonce' => $nonce,
            'expires_ms' => $expiresMs,
            ...($powerCheck === null ? [] : ['power_check' => $powerCheck]),
            ...($input !== [] ? ['input' => $input] : ($action === 'apt.manager_version' ? ['input' => (object) []] : [])),
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
    }
}

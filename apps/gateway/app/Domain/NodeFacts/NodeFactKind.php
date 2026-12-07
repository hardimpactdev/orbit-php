<?php

declare(strict_types=1);

namespace App\Domain\NodeFacts;

use App\Domain\Hibernation\RuntimeHibernation;
use Closure;

/**
 * The kinds of fact a Node agent reports, each with the validation rules of its `data`. The agent only observes; the
 * Gateway answers reads such as Doctor from the stored facts.
 */
enum NodeFactKind: string
{
    /** Operating system, architecture and filesystem space. */
    case Host = 'host';

    /** CPU, memory, swap, load, uptime, pressure and data disks, at the observation time. */
    case Metrics = 'metrics';

    /** Systemd units and Docker containers the watch list names or the agent owns, with their state. */
    case Units = 'units';

    /** One Git checkout under the Node's apps root, named by its path in `subject`. */
    case Checkout = 'checkout';

    /** The paths of every checkout the agent found; a checkout row whose path it no longer names is deleted. */
    case Checkouts = 'checkouts';

    /** The packages one Tool Manager holds, named by the manager in `subject`, read from its own state files. */
    case Packages = 'packages';

    /** Whether UFW is installed and enabled, and its rules, read from its configuration and rules files. */
    case Ufw = 'ufw';
    /**
     * Orbit's nftables table as the executor last read it: the Node's backend, the policy's lifecycle state and generation,
     * whether the live table carries it, the would-drop count, and whether ufw's chains are still loaded
     * (docs/reference/executor.md#the-nftables-policy).
     */
    case Firewall = 'firewall';

    /**
     * The key names of one Instance `.env`, named by its path in `subject`; never a value. `keys` is null when the agent
     * may not read the file: Orbit writes a managed `.env` as 0640 with group `orbit-env`, which the agent's unit holds.
     */
    case EnvKeys = 'env_keys';

    /** The Node's local accounts with their primary group, home and shell, read from `/etc/passwd` and `/etc/group`. */
    case Accounts = 'accounts';

    /**
     * The outside hosts one task VM connected to, named by the VM in `subject`, read by the host's agent from the bridge logs
     * (docs/reference/task-vm-egress-log.md). The Gateway adds each row to the task group that held the VM.
     */
    case Egress = 'egress';

    /** The name of a task VM host's bridge: `orbittask` and 1 to 6 lower case letters or digits. */
    public const string EgressNetworkPattern = '/\\Aorbittask[a-z0-9]{1,6}\\z/';

    /** Free space is stored in whole steps of this size, so ordinary disk use is not a change to write. */
    public const int FreeStepBytes = 268_435_456;

    /** @return array<string, list<string>|string> */
    public function rules(): array
    {
        return match ($this) {
            self::Host => [
                'os' => ['required', 'string', 'max:64'],
                'instance_bridge' => ['sometimes', 'nullable', 'array:error_code', 'required_array_keys:error_code'],
                'instance_bridge.error_code' => ['sometimes', 'nullable', 'string', 'in:instance.container_endpoint_unresolved,instance.container_bridge_write_failed,instance.container_bridge_health_unreadable,instance.bridge_command_timeout,instance.bridge_state_unresolved'],
                'arch' => ['required', 'string', 'max:32'],
                'filesystems' => ['present', 'array', 'list', 'max:64'],
                'filesystems.*.mount' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'filesystems.*.size' => ['required', 'integer', 'min:0'],
                'filesystems.*.free' => ['required', 'integer', 'min:0'],
                'filesystems.*.observed_at' => ['sometimes', 'date_format:Y-m-d\\TH:i:s.v\\Z,Y-m-d\\TH:i:s\\Z'],
                'filesystems.*.stale' => ['sometimes', 'boolean:strict'],
            ],
            self::Metrics => [
                'cores' => ['required', 'array', 'list', 'min:1', 'max:4096'],
                'cores.*' => ['required', 'numeric', 'between:0,1'],
                'memory' => ['required', 'array:used,total'],
                'memory.used' => ['required', 'integer', 'min:0', 'lte:data.memory.total'],
                'memory.total' => ['required', 'integer', 'min:0'],
                'swap' => ['required', 'array:used,total'],
                'swap.used' => ['required', 'integer', 'min:0', 'lte:data.swap.total'],
                'swap.total' => ['required', 'integer', 'min:0'],
                'load' => ['required', 'array:one,five,fifteen'],
                'load.one' => ['required', 'numeric', 'min:0'],
                'load.five' => ['required', 'numeric', 'min:0'],
                'load.fifteen' => ['required', 'numeric', 'min:0'],
                'uptime_seconds' => ['required', 'integer', 'min:0'],
                'pressure' => ['required', 'array:cpu,memory,io'],
                'pressure.cpu' => ['required', 'array:some_avg10'],
                'pressure.memory' => ['required', 'array:some_avg10'],
                'pressure.io' => ['required', 'array:some_avg10'],
                'pressure.cpu.some_avg10' => ['required', 'numeric', 'between:0,100'],
                'pressure.memory.some_avg10' => ['required', 'numeric', 'between:0,100'],
                'pressure.io.some_avg10' => ['required', 'numeric', 'between:0,100'],
                'disks' => ['present', 'array', 'list', 'max:64'],
                'disks.*.mount' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'disks.*.used' => ['present', 'nullable', 'integer', 'min:0', 'lte:data.disks.*.total'],
                'disks.*.total' => ['present', 'nullable', 'integer', 'min:0'],
                'disks.*.observed_at' => ['present', 'nullable', 'date_format:Y-m-d\\TH:i:s\\Z'],
                'disks.*.stale' => ['required', 'boolean'],
            ],
            self::Units => [
                'docker' => ['required', 'string', 'in:available,absent'],
                'units' => ['present', 'array', 'list', 'max:4096'],
                'units.*.name' => ['required', 'string', 'max:255', 'regex:/\A[A-Za-z0-9@._:-]+\z/'],
                'units.*.runtime' => ['required', 'string', 'in:systemd,docker'],
                'units.*.state' => ['required', 'string', 'max:32', 'regex:/\A[a-z-]+\z/'],
                // Agents before 0.10.0 report neither a systemd unit's load and sub state nor the awake markers.
                'units.*.load' => ['sometimes', 'string', 'max:32', 'regex:/\A[a-z-]+\z/'],
                'units.*.sub' => ['sometimes', 'string', 'max:32', 'regex:/\A[a-z-]+\z/'],
                'awake' => ['sometimes', 'array', 'list', 'max:4096'],
                'awake.*' => ['required', 'string', 'starts_with:'.RuntimeHibernation::MarkerDirectory.'/', 'max:4096'],
            ],
            self::Checkout => [
                'owner' => ['present', 'nullable', 'string', 'max:64'],
                'top_level' => ['present', 'nullable', 'string', 'starts_with:/', 'max:4096'],
                'common_dir' => ['present', 'nullable', 'string', 'starts_with:/', 'max:4096'],
                'linked' => ['required', 'boolean'],
                'worktrees' => ['present', 'array', 'list', 'max:256'],
                'worktrees.*' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'origin' => ['present', 'nullable', 'string', 'max:2048'],
                'branch' => ['present', 'nullable', 'string', 'max:255'],
                'head' => ['present', 'nullable', 'string', 'regex:/\A[a-f0-9]{40}(?:[a-f0-9]{24})?\z/'],
                'default_branch' => ['present', 'nullable', 'string', 'max:255'],
                'application' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'artisan' => ['required', 'string', 'in:regular,symlink,absent'],
                'composer' => ['present', 'nullable', 'string', 'max:1048576'],
                // Agents before 0.8.0 do not report `env`.
                'env' => ['sometimes', 'nullable', 'array'],
                'env.kind' => ['required_with:env', 'string', 'in:regular,symlink,other'],
                'env.mode' => ['required_with:env', 'string', 'regex:/\A0[0-7]{3}\z/'],
                'env.owner' => ['present_with:env', 'nullable', 'string', 'max:64'],
            ],
            self::Firewall => [
                'backend' => ['required', 'string', 'in:ufw,nft'],
                'state' => ['required', 'string', 'in:absent,applied,pending,rolled_back,fallback,drift'],
                'generation' => ['required', 'integer', 'min:0'],
                'mode' => ['present', 'nullable', 'string', 'in:enforce,shadow'],
                'hash' => ['present', 'nullable', 'string', 'regex:/\A[a-f0-9]{64}\z/'],
                'live_matches' => ['required', 'boolean:strict'],
                'live_present' => ['required', 'boolean:strict'],
                'live_generation' => ['present', 'nullable', 'integer', 'min:0'],
                'would_drop_packets' => ['required', 'integer', 'min:0'],
                'ufw_loaded' => ['required', 'boolean:strict'],
                'rolled_back' => ['present', 'nullable', 'array:generation,restored,reason,at'],
                'rolled_back.generation' => ['required_with:data.rolled_back', 'integer', 'min:1'],
                'rolled_back.restored' => ['required_with:data.rolled_back', 'integer', 'min:0'],
                'rolled_back.reason' => ['required_with:data.rolled_back', 'string', 'in:confirm_expired,executor_restart,boot'],
                'rolled_back.at' => ['required_with:data.rolled_back', 'integer', 'min:0'],
                // Agents before the nftables live view report no `rules`.
                'rules' => ['sometimes', 'array', 'list', 'max:512'],
                'rules.*.action' => ['required', 'string', 'in:allow,deny'],
                'rules.*.protocol' => ['required', 'string', 'max:8'],
                'rules.*.port' => ['required', 'string', 'max:16'],
                'rules.*.destination' => ['required', 'string', 'max:64'],
                'rules.*.source_port' => ['required', 'string', 'max:16'],
                'rules.*.source' => ['required', 'string', 'max:64'],
                'rules.*.direction' => ['required', 'string', 'in:in,fwd'],
                'rules.*.in_interface' => ['present', 'nullable', 'string', 'max:16'],
                'rules.*.out_interface' => ['present', 'nullable', 'string', 'max:16'],
                'rules.*.family' => ['present', 'nullable', 'string', 'in:v4,v6'],
                'rules.*.comment' => ['required', 'string', 'max:96'],
                'at' => ['required', 'integer', 'min:0'],
            ],
            self::Checkouts => [
                'paths' => ['present', 'array', 'list', 'max:4096'],
                'paths.*' => ['required', 'string', 'starts_with:/', 'max:1024'],
            ],
            self::Packages => [
                'scope' => ['present', 'nullable', 'string', 'starts_with:/', 'max:4096'],
                'packages' => ['sometimes', 'array', 'list', 'max:20000'],
                'packages.*.name' => ['required', 'string', 'max:255'],
                'packages.*.version' => ['required', 'string', 'max:255'],
                // An apt package held with `apt-mark hold`; earlier agents leave held packages out.
                'packages.*.held' => ['sometimes', static function (string $attribute, mixed $value, Closure $fail): void {
                    if ($value !== true) {
                        $fail("The {$attribute} field must be true.");
                    }
                }],
                'roots' => ['sometimes', 'array', 'list', 'max:1000'],
                'roots.*' => ['required', 'string', 'max:255'],
                'sources' => ['sometimes', 'array', 'list', 'max:256'],
                'keys' => ['sometimes', 'array', 'list', 'max:256'],
                'sources.*.path' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'keys.*.path' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'sources.*.sha256' => ['required', 'string', 'regex:/\\A[a-f0-9]{64}\\z/'],
                'keys.*.sha256' => ['required', 'string', 'regex:/\\A[a-f0-9]{64}\\z/'],
                // An empty file, such as Ubuntu's removed-keys keyring, arrives as null.
                'sources.*.content' => ['present', 'nullable', 'string', 'max:87384'],
                'keys.*.content' => ['present', 'nullable', 'string', 'max:87384'],
                'formulae' => ['sometimes', 'array', 'list', 'max:5000'],
                'formulae.*.name' => ['required', 'string', 'max:255'],
                'formulae.*.versions' => ['present', 'array', 'list', 'max:64'],
                // The version `opt/<name>` links to; agents before it, and a formula without a link, leave it out.
                'formulae.*.linked' => ['sometimes', 'string', 'max:255'],
                'formulae.*.tap' => ['present', 'nullable', 'string', 'max:255'],
                'formulae.*.on_request' => ['present', 'nullable', 'boolean'],
                'formulae.*.dependencies' => ['present', 'array', 'list', 'max:1000'],
                'casks' => ['sometimes', 'array', 'list', 'max:5000'],
                'casks.*.name' => ['required', 'string', 'max:255'],
                'casks.*.versions' => ['present', 'array', 'list', 'max:64'],
            ],
            self::EnvKeys => [
                'kind' => ['required', 'string', 'in:absent,regular,symlink,other'],
                'keys' => ['present', 'nullable', 'array', 'list', 'max:2000'],
                'keys.*' => ['required', 'string', 'max:255', 'regex:/\\A[A-Za-z_][A-Za-z0-9_.]*\\z/'],
                'testing_tracked' => ['required', 'boolean'],
            ],
            self::Accounts => [
                'accounts' => ['present', 'array', 'list', 'max:512'],
                'accounts.*.user' => ['required', 'string', 'regex:/\A[a-z_][a-z0-9_-]{0,31}\$?\z/'],
                'accounts.*.uid' => ['required', 'integer', 'min:0'],
                'accounts.*.group' => ['required', 'string', 'regex:/\A[a-z_][a-z0-9_-]{0,31}\$?\z/'],
                'accounts.*.home' => ['required', 'string', 'starts_with:/', 'max:4096'],
                'accounts.*.shell' => ['required', 'string', 'starts_with:/', 'max:4096'],
            ],
            self::Egress => [
                'network' => ['required', 'string', 'regex:'.self::EgressNetworkPattern],
                'mac' => ['required', 'string', 'regex:/\A(?:[0-9a-f]{2}:){5}[0-9a-f]{2}\z/'],
                'rows' => ['present', 'array', 'list', 'max:1500'],
                'rows.*.destination' => ['required', 'string', 'max:253', 'regex:/\A[a-z0-9._-]+\z/'],
                'rows.*.kind' => ['required', 'string', 'in:name,address'],
                // A name that nothing connected to has no port and no protocol.
                'rows.*.port' => ['present', 'nullable', 'integer:strict', 'between:1,65535', 'required_with:rows.*.protocol'],
                'rows.*.protocol' => ['present', 'nullable', 'string', 'in:tcp,udp', 'required_with:rows.*.port'],
                'rows.*.addresses' => ['present', 'array', 'list', 'max:8'],
                'rows.*.addresses.*' => ['required', 'ipv4'],
                'rows.*.sources' => ['present', 'array', 'list', 'min:1', 'max:2'],
                'rows.*.sources.*' => ['required', 'string', 'in:conn,dns'],
                'rows.*.flags' => ['present', 'array', 'list', 'max:3'],
                'rows.*.flags.*' => ['required', 'string', 'in:dot,dns,doh'],
                'rows.*.first_seen' => ['required', 'date_format:Y-m-d\\TH:i:s\\Z'],
                'overflow' => ['required', 'integer', 'min:0'],
            ],
            self::Ufw => [
                'installed' => ['required', 'boolean'],
                'enabled' => ['required', 'boolean'],
                'rules' => ['present', 'array', 'list', 'max:1024'],
                // A rule the agent could not read arrives as {unreadable: true}; Doctor then reports the check unverifiable.
                'rules.*' => ['array'],
                'rules.*.unreadable' => ['sometimes', 'accepted'],
                'rules.*.action' => ['sometimes', 'string', 'max:32'],
                'rules.*.protocol' => ['sometimes', 'string', 'max:32'],
                'rules.*.port' => ['sometimes', 'string', 'max:255'],
                'rules.*.destination' => ['sometimes', 'string', 'max:64'],
                'rules.*.source_port' => ['sometimes', 'string', 'max:255'],
                'rules.*.source' => ['sometimes', 'string', 'max:64'],
                'rules.*.direction' => ['sometimes', 'string', 'in:in,out,fwd'],
                'rules.*.in_interface' => ['nullable', 'string', 'max:64'],
                'rules.*.out_interface' => ['nullable', 'string', 'max:64'],
                'rules.*.family' => ['sometimes', 'string', 'in:v4,v6'],
                // A rule without a comment arrives as "", which the request turns into null.
                'rules.*.comment' => ['sometimes', 'nullable', 'string', 'max:1024'],
                'rules.*.app' => ['sometimes', 'boolean'],
            ],
        };
    }

    /** Whether a fact of this kind names its item in `subject`. */
    public function hasSubject(): bool
    {
        return $this->subjectRules() !== ['prohibited'];
    }

    /**
     * The rules of `subject`: a checkout's or `.env` path, a Tool Manager's name, or none.
     *
     * @return list<string>
     */
    public function subjectRules(): array
    {
        return match ($this) {
            self::Checkout => ['required', 'string', 'starts_with:/', 'max:1024'],
            self::Packages => ['required', 'string', 'regex:/\\A[a-z][a-z0-9-]{0,31}\\z/'],
            self::EnvKeys => ['required', 'string', 'starts_with:/', 'ends_with:/.env', 'max:1024'],
            self::Egress => ['required', 'string', 'regex:/\\A[a-z0-9][a-z0-9._-]{0,62}\\z/'],
            default => ['prohibited'],
        };
    }

    /**
     * The data as the Gateway stores it. A `.env` fact keeps only its named fields. A host's free space moves with every log line, so it is rounded down to
     * {@see self::FreeStepBytes}; the digest of the rounded data then changes only when the space really changes.
     *
     * @param  array<string, mixed>  $data  validated by {@see self::rules()}
     * @return array<string, mixed>
     */
    public function stored(array $data): array
    {
        // A `.env` fact keeps its named fields only, so no other field of that file can ever be stored.
        if ($this === self::EnvKeys) {
            return array_intersect_key($data, array_flip(['kind', 'keys', 'testing_tracked']));
        }
        if ($this !== self::Host || ! is_array($data['filesystems'] ?? null)) {
            return $data;
        }
        $data['filesystems'] = array_map(
            static function (mixed $filesystem): mixed {
                if (! is_array($filesystem)) {
                    return $filesystem;
                }
                unset($filesystem['observed_at'], $filesystem['stale']);
                if (is_int($filesystem['free'] ?? null)) {
                    $filesystem['free'] = intdiv($filesystem['free'], self::FreeStepBytes) * self::FreeStepBytes;
                }

                return $filesystem;
            },
            $data['filesystems'],
        );

        return $data;
    }
}

<?php

declare(strict_types=1);

namespace App\Infrastructure\Ssh;

use App\Infrastructure\Processes\CommandDeadline;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Processes\ProcessInvocation;
use App\Infrastructure\Processes\ProcessRunner;
use Illuminate\Container\Attributes\Config;

final readonly class NativeSshExecutor implements SshExecutor
{
    /** How long a shared connection stays open after its last command (ADR 0127). */
    public const string ControlPersist = '60s';

    /**
     * The longest socket directory that still leaves room for OpenSSH's 40-character `%C` name,
     * a slash, and the temporary suffix it adds while creating the socket, inside the 104-byte
     * Unix socket path limit.
     */
    private const int MaxSocketDirectoryLength = 40;

    public function __construct(
        private ProcessRunner $runner,
        private SshControlGroup $group = new SshControlGroup,
        #[Config('orbit.ssh_mux_directory')] private ?string $socketRoot = null,
        private ?CommandDeadline $deadline = null,
    ) {}

    public function execute(SshConnection $connection, RemoteCommand $command): CommandResult
    {
        $limit = $command->timeout ?? $connection->commandTimeout;
        $bounded = $this->deadline?->isBounded() === true;
        $seconds = $bounded ? $this->deadline->cap($limit) : $limit;
        $arguments = $bounded ? $this->boundedArguments($command->arguments, $seconds) : $command->arguments;

        $result = $this->runner->run(new ProcessInvocation(
            arguments: [
                'ssh',
                ...$this->options($connection),
                ...$this->multiplexing($connection),
                ...$this->proxyJump($connection),
                '--',
                "{$connection->user}@{$connection->host}",
                implode(' ', array_map(escapeshellarg(...), $arguments)),
            ],
            timeout: $limit,
            input: $command->input,
            protectedInput: $command->protectedInput,
            maxOutputBytes: $command->maxOutputBytes,
            output: $command->output,
            cancelled: $command->cancelled,
            terminateGraceSeconds: $command->terminateGraceSeconds,
        ));
        if ($bounded && $seconds < $limit && in_array($result->exitCode, [124, 137], true)) {
            throw $this->deadline->exceeded();
        }

        return $result;
    }

    /**
     * Give the remote process group its own watchdog. It ends inside the local request's budget
     * even when a shared SSH connection stays alive.
     *
     * @param  non-empty-list<string>  $arguments
     * @return non-empty-list<string>
     */
    private function boundedArguments(array $arguments, float $seconds): array
    {
        $sudo = array_slice($arguments, 0, 2) === ['sudo', '-n'];
        $endsAt = (int) floor((microtime(true) + $seconds - 0.25) * 1000);
        $watchdog = <<<'SH'
            left=$(($1 - $(/usr/bin/date +%s%3N)))
            [ "$left" -gt 0 ] || exit 124
            shift
            duration=$(printf '%d.%03ds' "$((left / 1000))" "$((left % 1000))")
            exec /usr/bin/timeout --kill-after=0.15s "$duration" "$@"
            SH;

        return [
            ...($sudo ? ['sudo', '-n'] : []),
            '/bin/sh', '-c', $watchdog, 'orbit-ssh-deadline', (string) $endsAt,
            ...($sudo ? array_slice($arguments, 2) : $arguments),
        ];
    }

    /** @return list<string> */
    private function options(SshConnection $connection): array
    {
        return [
            '-i',
            $connection->identityFile,
            '-p',
            (string) $connection->port,
            '-o',
            'BatchMode=yes',
            '-o',
            'StrictHostKeyChecking=yes',
            '-o',
            "UserKnownHostsFile={$connection->knownHostsFile}",
            '-o',
            "ConnectTimeout={$connection->connectTimeout}",
            '-o',
            'ServerAliveInterval=5',
            '-o',
            'ServerAliveCountMax=2',
        ];
    }

    /**
     * Reaches the host through the jump connection. OpenSSH's `ProxyJump` passes neither `-i` nor
     * the known-hosts options to the jump hop, so the hop is an explicit `ProxyCommand` with the
     * same strict options. Its arguments are shell-quoted and their `%` doubled, so only the `-W`
     * target expands OpenSSH's tokens.
     *
     * @return list<string>
     */
    private function proxyJump(SshConnection $connection): array
    {
        $jump = $connection->proxyJump;

        if ($jump === null) {
            return [];
        }

        $quote = static fn (string $argument): string => escapeshellarg(str_replace('%', '%%', $argument));

        return [
            '-o',
            'ProxyCommand='.implode(' ', [
                ...array_map($quote, ['ssh', ...$this->options($jump), '-W']),
                "'[%h]:%p'",
                ...array_map($quote, ['--', "{$jump->user}@{$jump->host}"]),
            ]),
        ];
    }

    /**
     * Options that run the command as a channel on the Node's shared connection, or none when
     * the socket directory cannot hold a socket, so the command opens its own connection. Only a process whose
     * control group outlives it starts the master; any other rides a running master or connects alone
     * ({@see SshControlGroup}).
     *
     * A connection through a jump host shares a connection too, when it names the host's
     * identity. Hosts behind different jump hosts can have the same private address, and a
     * destroyed VM's address can go to the next VM, so its socket name hashes the jump host,
     * the target, and the identity, where `%C` hashes the target alone.
     *
     * @return list<string>
     */
    private function multiplexing(SshConnection $connection): array
    {
        $directory = $this->socketRoot ?? dirname($connection->identityFile).'/mux';
        $jump = $connection->proxyJump;
        $mode = $connection->shareConnection ? $this->group->multiplexing() : SshMultiplexing::Alone;

        if (
            $mode === SshMultiplexing::Alone
            || ($jump !== null && ($connection->hostIdentity === null || $connection->hostIdentity === ''))
            || strlen($directory) > self::MaxSocketDirectoryLength
            || ! $this->socketDirectory($directory)
        ) {
            return [];
        }

        $socket = $jump === null
            ? '%C'
            : sha1("{$jump->user}@{$jump->host}:{$jump->port}>{$connection->user}@{$connection->host}:{$connection->port}#{$connection->hostIdentity}");

        // A container-local root serves multiple SSH identities. OpenSSH's %C omits the identity.
        if ($this->socketRoot !== null) {
            $socket = sha1(implode("\0", [$connection->identityFile, $connection->host, (string) $connection->port, $connection->user, $socket]));
        }

        if ($mode === SshMultiplexing::Ride) {
            return ['-o', 'ControlMaster=no', '-o', "ControlPath={$directory}/{$socket}"];
        }

        return [
            '-o',
            'ControlMaster=auto',
            '-o',
            "ControlPath={$directory}/{$socket}",
            '-o',
            'ControlPersist='.self::ControlPersist,
        ];
    }

    private function socketDirectory(string $directory): bool
    {
        if (! is_dir($directory) && ! @mkdir($directory, 0700) && ! is_dir($directory)) {
            return false;
        }

        return (fileperms($directory) & 0777) === 0700 || @chmod($directory, 0700);
    }
}

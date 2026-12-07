<?php

declare(strict_types=1);

namespace App\Infrastructure\Processes;

use App\Domain\AppDev\DevelopmentServerEndpoint;
use App\Domain\AppDev\SsrEndpoint;
use App\Domain\Instances\ContainerProcessCommands;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\LinuxUserName;
use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Processes\ProcessTarget;
use App\Domain\Processes\RequiredMountPaths;
use App\Domain\Processes\VitePreset;
use App\Domain\Processes\VpDevPreset;
use App\Domain\Routes\RouteStatus;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\Process;
use App\Models\Route;
use InvalidArgumentException;
use SensitiveParameter;

final readonly class SystemdProcessRenderer
{
    public static function viteEnvironmentPath(int $instanceId): string
    {
        if ($instanceId < 1) {
            throw new InvalidArgumentException('A Vite environment requires a persisted Instance.');
        }

        return "/etc/orbit/vite/app-instance-{$instanceId}.env";
    }

    public function unitName(Process $process): string
    {
        if ($process->id < 1 || preg_match('/\A[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\z/D', $process->name) !== 1) {
            throw new InvalidArgumentException('A process needs a persisted ID and safe name before rendering.');
        }

        return "orbit-process-{$process->id}-{$process->name}.service";
    }

    public function unitPath(Process $process): string
    {
        return '/etc/systemd/system/'.$this->unitName($process);
    }

    public function render(Process $process, ProcessTarget $target, ?ManagedUserAccount $managedAccount = null, bool $resolveNames = true, bool $legacyEnvironmentPath = false): string
    {
        $runtimeConfig = $this->runtimeConfig($process);
        $mountPaths = RequiredMountPaths::parse($runtimeConfig['required_mount_paths'] ?? []);
        $user = $runtimeConfig['user'] ?? $target->user;
        if (! is_string($user) || ! LinuxUserName::isValid($user) || (array_key_exists('user', $runtimeConfig) && ($user === 'root' || $target->instance !== null || isset($runtimeConfig['preset'])))) {
            throw new InvalidArgumentException('A Process user must name a non-root account for a Node systemd Process without a preset.');
        }
        $command = $this->stringList($runtimeConfig['command'] ?? null);
        if ($resolveNames && $target->container !== null && $target->instance !== null && ! $target->instance->placedOnAppProd()) {
            $command = app(ContainerProcessCommands::class)->resolve($command, $target->instance->project->php_version, "Process [{$process->id}:{$process->name}]");
        }
        $environmentFile = $process->isDevServerPreset() ? null : ($runtimeConfig['environment_file'] ?? null);

        if (
            $command === []
            || ! str_starts_with($command[0], '/')
            || ($environmentFile !== null && ! is_string($environmentFile))
        ) {
            throw new InvalidArgumentException(
                'A systemd process needs an absolute executable and command argv.',
            );
        }

        $productionContainer = $target->container !== null && $target->instance?->placedOnAppProd() === true;
        $ownEnvironment = $this->stringMap($runtimeConfig['environment'] ?? []);
        $supplyDevServerOrigin = $process->isVpDev() && ! array_key_exists('DEV_SERVER_ORIGIN', $ownEnvironment);
        // The Process's own value wins, including an empty one.
        $supplyAppUrl = $process->isVite() && ! array_key_exists(VitePreset::AppUrl, $ownEnvironment);
        $environmentProjection = $this->environmentProjection($target, $managedAccount, ! $process->isDevServerPreset(), $process->isDevServerPreset(),
            $supplyDevServerOrigin, $supplyAppUrl, ! $process->isVite());
        if ($process->isVpDev()) {
            $command = VpDevPreset::command($target->container === null ? null : $target->instance?->vite_port);
            if ($target->container === null) {
                $environmentProjection['commandPrefix'] = array_values(array_filter($environmentProjection['commandPrefix'], static fn (string $value): bool => ! str_starts_with($value, 'ORBIT_DEV_SERVER_PORT=')));
            } elseif ($target->routeDomain === null) {
                $environmentProjection['directives'][] = 'Environment=ORBIT_DEV_SERVER_PORT='.$target->instance?->vite_port;
                $environmentProjection['commandPrefix'] = [...($environmentProjection['commandPrefix'] === [] ? ['/usr/bin/env'] : $environmentProjection['commandPrefix']), 'ORBIT_DEV_SERVER_PORT='.$target->instance?->vite_port];
            }
        }
        $environmentFileLine = is_string($environmentFile) && $environmentFile !== ''
            ? ['EnvironmentFile=-'.$this->escapeDirectivePath($environmentFile)]
            : [];

        return implode("\n", [
            '[Unit]',
            "Description=Orbit process {$process->name}",
            "X-Orbit-Process-ID={$process->id}",
            ...($target->container === null ? ['After=network-online.target', 'Wants=network-online.target'] : ['After=network.target']),
            ...($mountPaths === [] ? [] : ['RequiresMountsFor='.implode(' ', array_map($this->escapeDirectivePath(...), $mountPaths))]),
            '',
            '[Service]',
            'Type=simple',
            "User={$user}",
            // In an Instance container, as FrankenPHP: group `www-data`, files shared with the group, and the runtime folder's programs.
            ...($target->container === null ? [] : ['Group='.($productionContainer ? $target->user : InstanceHostIntent::AppUser), 'UMask=0007']),
            'WorkingDirectory='.$this->escapeDirectivePath($process->working_directory ?? throw new InvalidArgumentException('Systemd requires a working directory.')),
            ...($target->container === null || $target->instance === null
                ? ['Environment=PATH=/usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin']
                : ['Environment=HOME='.($productionContainer ? '/home/orbit' : InstanceHostIntent::AppHome), 'Environment=PATH='.InstanceContainer::path($target->instance->project)]),
            'Environment=NODE_USE_SYSTEM_CA=1',
            ...$environmentFileLine,
            ...($this->managedEnvironment($process, $target) === [] ? [] : ['EnvironmentFile='.$this->environmentPath($process, $target, $legacyEnvironmentPath)]),
            ...$environmentProjection['directives'],
            ...($process->isVpDev() && $target->container === null ? ['EnvironmentFile='.self::viteEnvironmentPath((int) $target->instance?->id)] : []),
            ...($process->isDevServerPreset() ? ['UnsetEnvironment=VITE_DEV_SERVER_CERT VITE_DEV_SERVER_KEY'] : []),
            'ExecStart='
                .implode(
                    ' ',
                    array_map(
                        fn (string $argument): string => ($process->isVpDev() && $argument === '--port=${ORBIT_DEV_SERVER_PORT}')
                            ? '"'.$argument.'"'
                            : $this->quoteArgument($argument),
                        [...$environmentProjection['commandPrefix'], ...$command],
                    ),
                ),
            'Restart='.$this->restartPolicy($process),
            'RestartSec=2',
            ...($target->instance === null && GatewayHorizon::runs($process) ? GatewayHorizon::stopDirectives() : []),
            '',
            '[Install]',
            'WantedBy=multi-user.target',
            '',
        ]);
    }

    public function environmentPath(Process $process, ProcessTarget $target, bool $legacy = false): string
    {
        $this->unitName($process);

        $content = $this->environmentContent($process, $target);

        return $legacy ? '/etc/orbit/processes/'.$process->id.'/'.hash('sha256', $content).'.env'
            : ProcessRuntimeDigest::environmentPath($process->id, $content);
    }

    public function environmentContent(#[SensitiveParameter] Process $process, ProcessTarget $target): string
    {
        $lines = ['# Orbit Process '.$process->id];
        foreach ($this->managedEnvironment($process, $target) as $name => $value) {
            $lines[] = $name.'="'.str_replace(['\\', '"'], ['\\\\', '\\"'], $value).'"';
        }

        return implode("\n", $lines)."\n";
    }

    /** @return array<string, string> */
    private function managedEnvironment(#[SensitiveParameter] Process $process, ProcessTarget $target): array
    {
        $environment = $this->stringMap($process->runtime_config['environment'] ?? []);
        foreach (array_keys($environment) as $name) {
            if ($this->isReservedEnvironmentName($name)
                || (is_int($target->instance?->ssr_port) && in_array($name, [SsrEndpoint::PORT_KEY, SsrEndpoint::URL_KEY], true))) {
                unset($environment[$name]);
            }
        }

        return $environment;
    }

    private function isReservedEnvironmentName(string $name): bool
    {
        return in_array($name, [
            'PATH',
            'NODE_USE_SYSTEM_CA',
            'VITE_DEV_SERVER_CERT',
            'VITE_DEV_SERVER_KEY',
            'ORBIT_DEV_SERVER_ORIGIN',
            'ORBIT_DEV_SERVER_HOST',
            'ORBIT_DEV_SERVER_PATH',
            'ORBIT_DEV_SERVER_PORT',
            '__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS',
        ], true);
    }

    /**
     * @return array<string, string>
     */
    private function stringMap(#[SensitiveParameter] mixed $value): array
    {
        if (! is_array($value)) {
            throw new InvalidArgumentException('A systemd environment must be a string map.');
        }

        $items = [];

        foreach ($value as $name => $item) {
            if (! is_string($name) || ! is_string($item)) {
                throw new InvalidArgumentException('Systemd environment values must be strings.');
            }

            if (
                preg_match('/\A[A-Za-z_][A-Za-z0-9_]*\z/D', $name) !== 1
                || str_contains($item, "\0")
                || str_contains($item, "\r")
                || str_contains($item, "\n")
            ) {
                throw new InvalidArgumentException('A systemd environment needs safe names and single-line values.');
            }

            $items[$name] = $item;
        }

        ksort($items);

        return $items;
    }

    /** @return array{directives: list<string>, commandPrefix: list<string>} */
    private function environmentProjection(ProcessTarget $target, ?ManagedUserAccount $managedAccount, bool $certificates, bool $devServer, bool $supplyDevServerOrigin, bool $supplyAppUrl, bool $vitePort): array
    {
        $directives = [];
        $commandValues = [];

        if (is_string($target->routeDomain) && $target->routeDomain !== '') {
            $origin = DevelopmentServerEndpoint::origin($target->routeDomain);
            if ($supplyDevServerOrigin) {
                $directives[] = 'Environment=DEV_SERVER_ORIGIN='.$this->escapeDirectivePath($origin);
                $commandValues[] = "DEV_SERVER_ORIGIN={$origin}";
            }
            if ($supplyAppUrl) {
                $url = 'https://'.$target->routeDomain;
                $directives[] = 'Environment='.VitePreset::AppUrl.'='.$this->escapeDirectivePath($url);
                $commandValues[] = VitePreset::AppUrl.'='.$url;
            }
            $directives[] = 'Environment=ORBIT_DEV_SERVER_ORIGIN='.$this->escapeDirectivePath($origin);
            $directives[] = 'Environment=ORBIT_DEV_SERVER_HOST='.$this->escapeDirectivePath($target->routeDomain);
            $directives[] = 'Environment=ORBIT_DEV_SERVER_PATH='.DevelopmentServerEndpoint::PATH;
            $commandValues[] = "ORBIT_DEV_SERVER_ORIGIN={$origin}";
            $commandValues[] = "ORBIT_DEV_SERVER_HOST={$target->routeDomain}";
            $commandValues[] = 'ORBIT_DEV_SERVER_PATH='.DevelopmentServerEndpoint::PATH;
            if ($devServer && $target->instance !== null) {
                // Use the authoritative Routes that select the Instance's primary hostname.
                $routes = $target->instance->routes->filter(static fn (Route $route): bool => $route->isAuthoritative())->sortBy('id');
                // Initial create reserves its primary Route before the Instance and its site become active.
                if ($routes->isEmpty() && $target->instance->first_setup_pending && $target->instance->status !== InstanceState::Active) {
                    $reserved = $target->instance->routes->firstWhere('domain', $target->routeDomain);
                    if ($reserved instanceof Route && $reserved->status === RouteStatus::Pending
                        && ! $reserved->hasWebRoot() && ! $reserved->isUnactivatedReplacement()) {
                        $routes = $routes->push($reserved);
                    }
                }
                $primary = $routes->firstWhere('domain', $target->routeDomain) ?? $routes->first();
                if ($primary instanceof Route) {
                    $hosts = implode(',', array_unique([$primary->domain, ...$routes->map(static fn (Route $route): string => $route->domain)->all()]));
                    $directives[] = 'Environment=__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS='.$hosts;
                    $commandValues[] = '__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS='.$hosts;
                }
            }

            // The vite preset listens on its own fixed port; an assigned Vite port belongs to vp-dev.
            $port = $vitePort ? $target->instance?->vite_port : null;

            if (is_int($port)) {
                $directives[] = 'Environment=ORBIT_DEV_SERVER_PORT='.(string) $port;
                $commandValues[] = 'ORBIT_DEV_SERVER_PORT='.(string) $port;
            }
        }

        if (is_int($target->instance?->ssr_port)) {
            foreach (SsrEndpoint::environment($target->instance->ssr_port) as $name => $value) {
                $directives[] = "Environment={$name}={$value}";
                $commandValues[] = "{$name}={$value}";
            }
        }

        if ($certificates && $target->certificateScope !== null) {
            if ($managedAccount === null || $managedAccount->user !== $target->user) {
                throw new InvalidArgumentException('A matching managed account is required for process certificates.');
            }

            $base = rtrim($managedAccount->home, '/')."/.orbit/certificates/{$target->certificateScope}/current/";
            $certificate = $base.'cert.pem';
            $key = $base.'key.pem';
            $directives[] = 'Environment=VITE_DEV_SERVER_CERT='.$this->escapeDirectivePath($certificate);
            $directives[] = 'Environment=VITE_DEV_SERVER_KEY='.$this->escapeDirectivePath($key);
            $commandValues[] = "VITE_DEV_SERVER_CERT={$certificate}";
            $commandValues[] = "VITE_DEV_SERVER_KEY={$key}";
        }

        return [
            'directives' => $directives,
            'commandPrefix' => $commandValues === [] ? [] : ['/usr/bin/env', ...$commandValues],
        ];
    }

    /** @return array<string, mixed> */
    private function runtimeConfig(Process $process): array
    {
        return $process->runtime_config;
    }

    /**
     * @return list<string>
     */
    private function stringList(mixed $value): array
    {
        if (! is_array($value)) {
            return [];
        }

        $arguments = [];

        foreach ($value as $argument) {
            if (! is_string($argument)) {
                return [];
            }

            $arguments[] = $argument;
        }

        return $arguments;
    }

    private function quoteArgument(string $argument): string
    {
        return
            '"'
            .str_replace(
                ['\\', '"', '$', '%'],
                ['\\\\', '\\"', '$$', '%%'],
                $argument,
            )
            .'"';
    }

    private function escapeDirectivePath(string $value): string
    {
        $escaped = preg_replace_callback(
            '/[\x00-\x20"\'$%\\\\\x7F]/',
            static fn (array $match): string => $match[0] === '%'
                ? '%%'
                : sprintf('\\x%02x', ord($match[0])),
            $value,
        );

        return $escaped ?? $value;
    }

    private function restartPolicy(Process $process): string
    {
        return match ($process->restart_policy) {
            'never' => 'no',
            'on-failure' => 'on-failure',
            'always', 'unless-stopped' => 'always',
            default => throw new InvalidArgumentException('Unsupported systemd restart policy.'),
        };
    }
}

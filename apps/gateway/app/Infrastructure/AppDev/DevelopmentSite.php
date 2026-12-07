<?php

declare(strict_types=1);

namespace App\Infrastructure\AppDev;

use App\Domain\Instances\ProductionPhpRuntimeIdentity;
use App\Domain\SourceControl\ApplicationDirectory;

final readonly class DevelopmentSite
{
    public function __construct(
        public int $nodeId,
        public string $nodeAddress,
        public string $scope,
        public string $checkoutPath,
        public string $documentRoot,
        public ?string $phpVersion,
        public string $domain,
        public ?string $upstreamAddress = null,
        /** @var list<string> */
        public array $upstreamAddresses = [],
        public bool $unavailable = false,
        public string $environment = 'development',
        public ?string $productionUser = null,
        public ?string $productionHome = null,
        public ?string $projectSlug = null,
        public ?string $certificateScope = null,
        public ?string $productionPhpSocket = null,
        public bool $publicListener = false,
        public bool $preserveForwardedIdentity = false,
        public ?string $localUnixUpstream = null,
        public ?int $vitePort = null,
        public ?string $localHttpUpstream = null,
        public ?string $analyticsUpstream = null,
        /** @var list<string> */
        public array $analyticsTrustedProxies = [],
        /**
         * The site serves a second placement or a second Router during a stored transition. The
         * current site for the same address wins, and private DNS answers with it only when a
         * Router selection names its Node.
         */
        public bool $secondary = false,
        /**
         * A proxied upstream answers with a public certificate, so the site verifies it against the Node's
         * system roots, which also hold the Orbit root, and not against the Orbit root alone.
         */
        public bool $upstreamSystemRoots = false,
        /** A Route with a web root that serves another application directory gets its own pool. */
        public ?string $poolSuffix = null,
        public ?string $websocketKey = null,
        public ?string $websocketAppId = null,
        public ?string $managedTlsUpstream = null,
        /**
         * The bridge address of a container clone whose agent's development servers this private site serves on Caddy's
         * development listener, at the port the client names (docs/reference/development-containers.md#agent-development-servers).
         */
        public ?string $devUpstream = null,
        /** A container's preset Vite server; checkout development servers use `vitePort` on loopback. */
        public ?string $viteUpstream = null,
        /**
         * A development container's site checks this asleep marker before it proxies, and sends a request that finds it to the
         * runtime activation endpoint (docs/reference/development-containers.md#sleep-and-wake).
         */
        public ?string $asleepMarker = null,
        public ?int $productionInstanceId = null,
        /** An undeployed production clone answers the fixed unavailable response and serves no checkout file. */
        public bool $undeployed = false,
        /** The Cluster Router answers private DNS even when its site also serves public Ingress. */
        public bool $clusterRouter = false,
    ) {}

    public function withWebSocket(string $key, string $websocketAppId): self
    {
        return clone ($this, ['websocketKey' => $key, 'websocketAppId' => $websocketAppId]);
    }

    public function withoutWebSocket(): self
    {
        return clone ($this, ['websocketKey' => null, 'websocketAppId' => null]);
    }

    public function withCertificateScope(string $scope): self
    {
        return clone ($this, ['certificateScope' => $scope]);
    }

    public function asSecondary(): self
    {
        return clone ($this, ['secondary' => true]);
    }

    /** Caddy serves one site block for each domain and listener on a Node. */
    public function addressKey(): string
    {
        return $this->nodeId.'|'.$this->domain.'|'.($this->publicListener ? 'public' : 'private');
    }

    public function applicationDirectory(): string
    {
        return ApplicationDirectory::resolve($this->checkoutPath, $this->documentRoot);
    }

    /** The working directory (`chdir`) of the site's PHP-FPM pool. A production site runs from its checkout. */
    public function phpWorkingDirectory(): string
    {
        return $this->environment === 'production' ? $this->checkoutPath : $this->applicationDirectory();
    }

    public function poolName(): string
    {
        return $this->poolSuffix === null ? "orbit-{$this->scope}" : "orbit-{$this->scope}-{$this->poolSuffix}";
    }

    public function socketPath(): string
    {
        if ($this->productionPhpSocket !== null) {
            return $this->poolSuffix === null
                ? $this->productionPhpSocket
                : ProductionPhpRuntimeIdentity::applicationSocketFor($this->productionPhpSocket, $this->poolSuffix);
        }

        return "/run/php/{$this->poolName()}.sock";
    }

    public function usesDedicatedPhpRuntime(): bool
    {
        return $this->productionPhpSocket !== null;
    }

    public function certificateDirectory(): string
    {
        $scope = $this->certificateScope ?? $this->scope;

        return "/etc/caddy/orbit-certificates/{$scope}/current";
    }

    /** A public listener uses Caddy automatic HTTPS and loads no Orbit certificate file. */
    public function loadsCertificate(string $scope): bool
    {
        return ! $this->publicListener && ($this->certificateScope ?? $this->scope) === $scope;
    }

    public function isLocalHttpProxy(): bool
    {
        return $this->localHttpUpstream !== null && $this->localHttpUpstream !== '';
    }

    public function isServiceHttpProxy(): bool
    {
        return $this->isLocalHttpProxy() || $this->managedTlsUpstream !== null;
    }

    /** A tracking host: only Plausible's script and event paths reach the analytics role. */
    public function isAnalyticsTracking(): bool
    {
        return $this->analyticsUpstream !== null && $this->analyticsUpstream !== '';
    }

    public function isProxy(): bool
    {
        return $this->isAnalyticsTracking()
            || $this->upstreamAddress !== null
            || $this->upstreamAddresses !== []
            || $this->localUnixUpstream !== null
            || $this->isServiceHttpProxy();
    }

    /** @return list<string> */
    public function proxyAddresses(): array
    {
        $addresses = $this->upstreamAddresses !== []
            ? $this->upstreamAddresses
            : ($this->upstreamAddress === null ? [] : [$this->upstreamAddress]);

        if (is_string($this->localUnixUpstream) && $this->localUnixUpstream !== '') {
            array_unshift($addresses, $this->localUnixUpstream);
        }

        return $addresses;
    }

    public function executionUser(string $developmentUser): string
    {
        if ($this->environment !== 'production') {
            return $developmentUser;
        }

        return $this->productionUser ?? (is_string($this->projectSlug) ? "orbit-{$this->projectSlug}" : $developmentUser);
    }

    public function executionHome(string $developmentHome): string
    {
        if ($this->environment !== 'production') {
            return $developmentHome;
        }

        return $this->productionHome ?? (is_string($this->projectSlug) ? "/var/www/{$this->projectSlug}" : $developmentHome);
    }
}

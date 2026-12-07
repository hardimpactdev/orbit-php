<?php

declare(strict_types=1);

namespace App\Infrastructure\Firewall;

final readonly class UfwManagedRule
{
    /** @param non-empty-list<string> $arguments */
    public function __construct(
        public UfwRuleShape $shape,
        public array $arguments,
        public bool $replacePort = false,
    ) {}

    /** @return array<string,mixed> The exact rule tuple accepted by the executor. */
    public function executorTuple(): array
    {
        $shape = $this->shape;

        return ['route' => $this->arguments[2] === 'route', 'action' => $shape->action,
            'source' => $shape->source, 'destination' => $shape->destination,
            'port' => $shape->port, 'protocol' => $shape->protocol, 'comment' => $shape->comment,
            ...($shape->inInterface === null ? [] : ['interface_in' => $shape->inInterface]),
            ...($shape->outInterface === null ? [] : ['interface_out' => $shape->outInterface])];
    }

    /** @return non-empty-list<string> */
    public function removalArguments(): array
    {
        $routed = $this->arguments[2] === 'route';

        return ['ufw', '--force', ...($routed ? ['route'] : []), 'delete', ...array_slice($this->arguments, $routed ? 3 : 2)];
    }
}

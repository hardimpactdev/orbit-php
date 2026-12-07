<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Node;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;

final readonly class RustCaddyBuild
{
    public function admit(Node $node): int
    {
        $socket = RustGatewayRouting::socket('route');
        if ($socket === '' || config()->string('orbit.rust_engine_socket') === '') {
            throw new ResourceOperationException('route.publication_unavailable', 'The private Caddy publication handler and worker must both be configured.', 503);
        }
        $deadline = app(CommandDeadline::class);
        $seconds = $deadline->isBounded() ? $deadline->cap(15) : 15;
        try {
            $response = Http::withoutRedirecting()->connectTimeout(min(1, $seconds))->timeout($seconds)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders(['X-Orbit-Ingress-Peer' => '127.0.0.1'])->acceptJson()
                ->post('http://127.0.0.1/internal/caddy-build', [
                    'node_id' => $node->id, 'operation_version' => OperationVersions::admit('route.caddy_converge'),
                ]);
        } catch (ConnectionException $exception) {
            if ($deadline->isBounded() && $deadline->causedTimeout($exception)) {
                throw $deadline->exceeded($exception);
            }

            throw new ResourceOperationException('route.publication_unavailable', 'The Gateway could not reach the private Caddy publication handler.', 503);
        }
        if ($response->status() === 409) {
            throw new ResourceOperationException('route.executor_unavailable', 'The Node has not reported the required Caddy publication capability.', 409);
        }
        $id = $response->json('operation_id');
        if ($response->status() !== 202 || ! is_int($id) || $id <= 0) {
            throw new ResourceOperationException('route.publication_unavailable', 'The private Caddy publication handler did not confirm admission.', 503);
        }

        return $id;
    }
}

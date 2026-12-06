<?php

declare(strict_types=1);

// Test support of the proof runner (swamp/proof/runner/steps.py `events_listen` and `events`), never installed in a release. Runs inside
// the nested Gateway, as its managed user, from the Gateway app:
//
//   php reverb-capture.php <capture file> <gateway url> <peer address> <Reverb address> <CA file> [operation kind] [channel]
//
// It joins the nested fleet's Reverb as the Node at <peer address>, subscribes to the requested channel (private-orbit by default), touches <capture file>.ready once the
// subscription holds, and appends one JSON line to <capture file> for every application event: {received_ms, channel, event, data}.
// When an operation kind is supplied, it also joins the private channel of each new matching Operation.
// It runs until it is killed. When it ends on its own (Reverb disconnected or refused, the Gateway did not answer), it writes the reason
// to <capture file>.closed first, so the runner can tell a dead listener from an event that never came. The runner reads the files;
// this program asserts nothing.

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require getcwd().'/vendor/autoload.php';

[, $capture, $gateway, $peer, $reverbAddress, $ca] = $argv;

/** @return array<string, mixed> */
function gatewayRequest(string $base, string $peer, string $path, string $ca, ?array $payload = null): array
{
    $curl = curl_init($base.'/api/v1/'.$path);
    curl_setopt_array($curl, [
        CURLOPT_RETURNTRANSFER => true,
        CURLOPT_CAINFO => $ca,
        CURLOPT_PROXY => '',
        CURLOPT_INTERFACE => $peer,
        CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json'],
        CURLOPT_TIMEOUT => 10,
    ]);
    if ($payload !== null) {
        curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($payload, JSON_THROW_ON_ERROR));
    }
    $reply = curl_exec($curl);
    $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
    if ($status !== 200 || ! is_string($reply)) {
        throw new RuntimeException("Gateway answered {$status} for {$path}");
    }

    return json_decode($reply, true, flags: JSON_THROW_ON_ERROR);
}

try {
    capture($capture, $gateway, $peer, $reverbAddress, $ca, ($argv[6] ?? '') ?: null, $argv[7] ?? 'private-orbit');
} catch (Throwable $exception) {
    file_put_contents($capture.'.closed', $exception::class.': '.$exception->getMessage()."\n");

    throw $exception;
}

function capture(string $capture, string $gateway, string $peer, string $reverbAddress, string $ca, ?string $operationKind, string $channel): never
{
    $realtime = gatewayRequest($gateway, $peer, 'realtime', $ca)['data'];
    $host = (string) parse_url($realtime['url'], PHP_URL_HOST);
    $ws = new StreamWebSocketClient;
    $ws->connect(new WebSocketEndpoint($reverbAddress, 443, $host, '/app/'.rawurlencode($realtime['key']).'?protocol=7&client=orbit-proof&version=1', $ca), 10);
    $socket = null;
    $subscribed = [];
    while ($ws->isConnected()) {
        foreach ($ws->receive(0.2) as $frame) {
            $event = $frame['event'];
            if ($event === 'pusher:connection_established') {
                $socket = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['socket_id'];
                subscribe($ws, $gateway, $peer, $ca, $socket, $channel);
            } elseif ($event === 'pusher_internal:subscription_succeeded') {
                $subscribedChannel = $frame['channel'] ?? '';
                if ($subscribedChannel === $channel) {
                    touch($capture.'.ready');
                } elseif (preg_match('/\Aprivate-operation\.([1-9][0-9]*)\z/D', $subscribedChannel, $match) === 1) {
                    touch($capture.'.operation-'.$match[1].'.ready');
                }
            } elseif ($event === 'pusher:ping') {
                $ws->send(['event' => 'pusher:pong', 'data' => (object) []]);
            } elseif ($event === 'pusher:error') {
                throw new RuntimeException('Reverb refused the subscription');
            } elseif (isset($frame['channel']) && ! str_starts_with($event, 'pusher')) {
                $data = is_string($frame['data']) ? json_decode($frame['data'], true) : $frame['data'];
                file_put_contents($capture, json_encode([
                    'received_ms' => (int) (microtime(true) * 1000), 'channel' => $frame['channel'], 'event' => $event, 'data' => $data,
                ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n", FILE_APPEND | LOCK_EX);
                $id = $data['id'] ?? null;
                if ($operationKind !== null && $event === 'operation.created' && $frame['channel'] === 'private-orbit'
                    && ($data['data']['kind'] ?? null) === $operationKind && is_int($id) && $socket !== null && ! isset($subscribed[$id])) {
                    subscribe($ws, $gateway, $peer, $ca, $socket, 'private-operation.'.$id);
                    $subscribed[$id] = true;
                }
            }
        }
    }
    throw new RuntimeException('Reverb disconnected');
}


function subscribe(StreamWebSocketClient $ws, string $gateway, string $peer, string $ca, string $socket, string $channel): void
{
    $auth = gatewayRequest($gateway, $peer, 'broadcasting/auth', $ca, ['channel_name' => $channel, 'socket_id' => $socket]);
    $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $auth['auth']]]);
}

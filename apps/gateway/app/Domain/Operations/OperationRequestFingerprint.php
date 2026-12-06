<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Http\Requests\Operations\StartsOperation;
use App\Http\Requests\TopLevelJsonObjectInspector;
use App\Models\Node;
use App\Models\Task;
use App\Support\StrictJson;
use Illuminate\Database\Eloquent\Model;
use InvalidArgumentException;
use JsonException;
use stdClass;
use UnexpectedValueException;

final readonly class OperationRequestFingerprint
{
    /** @param array<string, mixed> $parameters */
    public function make(?Node $caller, ?string $command, array $parameters, #[\SensitiveParameter] string $content, StartsOperation $start): string
    {
        return $this->fingerprint($caller, $command, $parameters, $content, $start, includeSecrets: false);
    }

    /**
     * This verifier must be encrypted at rest. It retains the original full-body comparison, including for old receipts.
     *
     * @param  array<string, mixed>  $parameters
     */
    public function secretVerifier(?Node $caller, ?string $command, array $parameters, #[\SensitiveParameter] string $content, StartsOperation $start): string
    {
        return $this->fingerprint($caller, $command, $parameters, $content, $start, includeSecrets: true);
    }

    /** @param array<string, mixed> $parameters */
    private function fingerprint(?Node $caller, ?string $command, array $parameters, #[\SensitiveParameter] string $content, StartsOperation $start, bool $includeSecrets): string
    {
        // Public selectors changed; retries still identify the original logical operation. The turn route's kind was `tasks.turn`
        // until the Pi turn left (docs/reference/old-paths.md); a copy turn's key keeps the fingerprint it had under that kind.
        if (str_starts_with($command ?? '', 'task:') && str_starts_with($start->kind, 'tasks.')) {
            $task = $parameters['task'] ?? null;
            if ($task instanceof Task) {
                $parameters = ['group' => in_array($start->kind, ['tasks.check', 'tasks.copy_turn'], true) ? $task->parent_id : $task->id];
                $command = 'tasks:'.substr($command, 5);
                if ($command === 'tasks:start') {
                    $command = 'tasks:provision';
                }
                if (in_array($start->kind, ['tasks.check', 'tasks.copy_turn'], true)) {
                    try {
                        $input = json_decode($content, flags: JSON_THROW_ON_ERROR);
                        if ($input instanceof stdClass && ! property_exists($input, 'subtask')) {
                            new TopLevelJsonObjectInspector()->inspect($content, array_keys(get_object_vars($input)));
                            $input->subtask = $task->id;
                            $content = json_encode($input, JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
                        }
                    } catch (JsonException|UnexpectedValueException) {
                        // The normal invalid-JSON fingerprint below retains the original bytes.
                    }
                }
            }
        }

        return hash('sha256', json_encode([
            ...($start->bindCaller ? ['caller_node_id' => $caller?->id, 'command' => $command] : []),
            'target' => array_map(static fn (mixed $value): mixed => $value instanceof Model ? $value->getKey() : $value, $parameters),
            'input' => $this->input($content, $start->maxJsonBytes, $includeSecrets ? [] : $start->secretInputs, $includeSecrets || ! $start->compareSecretInputs),
        ], JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION));
    }

    /** @param list<string> $secrets */
    private function input(#[\SensitiveParameter] string $content, ?int $limit, array $secrets, bool $hashInvalid): string
    {
        try {
            if ($limit !== null) {
                $input = StrictJson::decode($content, $limit);
            } else {
                $input = json_decode($content, flags: JSON_THROW_ON_ERROR);
                if ($input instanceof stdClass) {
                    new TopLevelJsonObjectInspector()->inspect($content, array_keys(get_object_vars($input)));
                }
            }

            foreach ($secrets as $path) {
                $keys = explode('.', $path);
                $last = array_pop($keys);
                $object = $input;
                foreach ($keys as $key) {
                    $object = $object instanceof stdClass ? ($object->{$key} ?? null) : null;
                }
                if ($object instanceof stdClass) {
                    unset($object->{$last});
                }
            }

            return json_encode($this->canonical($input), JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
        } catch (JsonException|InvalidArgumentException|UnexpectedValueException) {
            // If there is a separate verifier, only it may compare malformed bodies that could contain secrets.
            return $hashInvalid ? 'invalid-json:'.hash('sha256', $content) : 'invalid-json';
        }
    }

    private function canonical(mixed $value): mixed
    {
        if ($value instanceof stdClass) {
            $properties = get_object_vars($value);
            ksort($properties);

            return (object) array_map($this->canonical(...), $properties);
        }

        return is_array($value) ? array_map($this->canonical(...), $value) : $value;
    }
}

<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Shared\ResourceOperationException;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Validator;
use Illuminate\Validation\Rule;

/** The terminal wire contract. No arbitrary native output is public domain state. */
final class NodeConvergeResult
{
    private const array Phases = ['input', 'agent', 'software', 'roles', 'tools', 'network', 'check'];

    /** The phases that skip as `unchanged` when their digest equals the Node's record (NodeConvergePhaseDigest). */
    public const array Skippable = ['agent', 'software', 'roles', 'tools', 'network'];

    /** A phase that ran and passed, or skipped because its digest was unchanged: its earlier pass still holds. */
    public static function passed(mixed $phase): bool
    {
        return is_array($phase) && in_array($phase['status'] ?? null, ['succeeded', 'unchanged'], true);
    }

    /** @return array<string,mixed> */
    public static function parse(mixed $value): array
    {
        if (! is_array($value)) {
            self::invalid();
        }
        $raw = array_intersect_key($value, array_flip(['outcome', 'phases', 'failed_phase', 'changed', 'elapsed_seconds', 'tools', 'repositories', 'browser_trust', 'conn_server_restart_deferred', 't3_restart_deferred', 'error_code', 'cleanup_complete', 'failure', 'digests', 'executor_database_recipient', 'executor_transient_recipient']));
        // One release: a result stored before the rename still parses. The new name wins when both are present and equal.
        if (array_key_exists('t3_restart_deferred', $raw)) {
            if (! array_key_exists('conn_server_restart_deferred', $raw)) {
                $raw['conn_server_restart_deferred'] = $raw['t3_restart_deferred'];
            } elseif ($raw['conn_server_restart_deferred'] !== $raw['t3_restart_deferred']) {
                self::invalid();
            }
            unset($raw['t3_restart_deferred']);
        }
        $rules = [
            'failure' => ['sometimes', 'required', 'array:task,host,reason,rc'],
            'failure.task' => ['present_with:failure', 'nullable', 'string', 'min:1', 'max:120', 'regex:/\A[\x20-\x7e]+\z/D'],
            'failure.host' => ['required_with:failure', Rule::in(['target', 'hub'])],
            'failure.reason' => ['required_with:failure', Rule::in(['hidden', 'unreachable', 'timeout', 'assertion', 'command_failed', 'module_failed'])],
            'failure.rc' => ['sometimes', 'integer', 'min:-2147483648', 'max:2147483647', Rule::notIn([0, 124])],
            'outcome' => ['required', Rule::in(['succeeded', 'failed'])],
            'phases' => ['required', 'array', 'list', 'size:7'],
            'phases.*' => ['required', 'array:name,status,changed,elapsed_seconds'],
            'phases.*.status' => ['required', Rule::in(['succeeded', 'failed', 'skipped', 'unchanged'])],
            'phases.*.changed' => ['required', 'integer', 'min:0'],
            'phases.*.elapsed_seconds' => ['required', 'numeric', 'min:0', 'max:86400'],
            'changed' => ['required', 'integer', 'min:0'],
            'elapsed_seconds' => ['required', 'numeric', 'min:0', 'max:86400'],
            'cleanup_complete' => ['required', 'boolean'],
            'failed_phase' => ['sometimes', Rule::in(self::Phases)],
            'error_code' => ['sometimes', Rule::in(['operation.native_failed'])],
            'tools' => ['present', 'array', 'list', 'max:10000'],
            'tools.*' => ['required', 'array:id,status,installed_version'],
            'tools.*.id' => ['required', 'integer', 'min:1', 'distinct:strict'],
            'tools.*.status' => ['required', Rule::in(['installed', 'failed'])],
            'tools.*.installed_version' => ['present', 'nullable', 'string', 'max:255', 'not_regex:/[\x00-\x20\x7f]/'],
            // Containers whose Conn Server restart waited for an open run (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change).
            'conn_server_restart_deferred' => ['sometimes', 'array', 'list', 'max:1000'],
            'conn_server_restart_deferred.*' => ['required', 'string', 'distinct', 'regex:/\A[a-z0-9-]{1,63}\/[A-Za-z0-9-]{1,63}\z/D'],
            // Each Instance container without Chromium's trust store and why (docs/reference/development-containers.md#trust).
            'browser_trust' => ['present', 'array', 'list', 'max:1000'],
            'browser_trust.*' => ['required', 'array:container,reason'],
            'browser_trust.*.container' => ['required', 'string', 'regex:/\A[a-z0-9-]{1,63}\/[A-Za-z0-9-]{1,63}\z/D'],
            'browser_trust.*.reason' => ['required', 'string', 'max:160', 'regex:/\A[\x20-\x7e]+\z/D'],
            'digests' => ['present', 'array'],
            // The public half of the executor's database recipient key, from an agent phase that ran and passed (docs/reference/executor.md#the-database-recipient-key).
            'executor_database_recipient' => ['sometimes', 'nullable', 'string', 'size:44', 'regex:/\A[A-Za-z0-9+\/]{43}=\z/D'],
            // The same for the executor's transient recipient key (docs/reference/executor.md#the-transient-recipient-key).
            'executor_transient_recipient' => ['sometimes', 'nullable', 'string', 'size:44', 'regex:/\A[A-Za-z0-9+\/]{43}=\z/D'],
        ];
        foreach (self::Skippable as $phase) {
            $rules["digests.{$phase}"] = ['sometimes', 'string', 'regex:/\A[0-9a-f]{64}\z/D'];
        }
        foreach (self::Phases as $index => $phase) {
            $rules["phases.{$index}.name"] = ['required', Rule::in([$phase])];
        }
        if (Validator::make($raw, $rules)->fails() || array_diff(array_keys(is_array($raw['digests'] ?? null) ? $raw['digests'] : []), self::Skippable) !== []) {
            self::invalid();
        }
        $rows = array_map(ValidatedData::object(...), is_array($raw['phases'] ?? null) ? $raw['phases'] : []);
        if (($raw['conn_server_restart_deferred'] ?? []) !== [] && $rows[3]['status'] !== 'succeeded') {
            self::invalid();
        }
        if ((array_key_exists('executor_database_recipient', $raw) || array_key_exists('executor_transient_recipient', $raw))
            && $rows[1]['status'] !== 'succeeded') {
            self::invalid();
        }
        $elapsed = $raw['elapsed_seconds'];
        if ((! is_int($elapsed) && ! is_float($elapsed)) || ! is_finite((float) $elapsed)
            || ! is_int($raw['changed']) || ! is_bool($raw['cleanup_complete'])) {
            self::invalid();
        }
        $failure = null;
        foreach ($rows as $row) {
            $phaseElapsed = $row['elapsed_seconds'];
            if (! is_int($row['changed']) || (! is_int($phaseElapsed) && ! is_float($phaseElapsed)) || ! is_finite((float) $phaseElapsed)
                || (in_array($row['status'], ['skipped', 'unchanged'], true) && ($row['changed'] !== 0 || $phaseElapsed != 0))) {
                self::invalid();
            }
            $unchanged = $failure === null && $row['status'] === 'unchanged' && in_array($row['name'], self::Skippable, true);
            if (! $unchanged && $row['status'] !== ($failure === null ? ($row['status'] === 'failed' ? 'failed' : 'succeeded') : 'skipped')) {
                self::invalid();
            }
            if ($row['status'] === 'failed') {
                $failure = $row['name'];
            }
        }
        if (($raw['failed_phase'] ?? null) !== $failure || ($raw['outcome'] === 'failed') !== ($failure !== null)
            || ($failure === null && (isset($raw['error_code']) || $raw['cleanup_complete'] !== true))
            || ($failure !== null && ! isset($raw['error_code']))
            || $raw['changed'] !== array_sum(array_column($rows, 'changed'))
            || abs((float) $elapsed - array_sum(array_column($rows, 'elapsed_seconds'))) > 0.001) {
            self::invalid();
        }
        if (array_key_exists('failure', $raw)) {
            $taskFailure = ValidatedData::object($raw['failure']);
            $hasRc = array_key_exists('rc', $taskFailure);
            if ($failure === null || ($taskFailure['reason'] === 'command_failed') !== $hasRc
                || ($hasRc && ! is_int($taskFailure['rc']))
                || ($taskFailure['reason'] === 'hidden' && $taskFailure['task'] !== null)) {
                self::invalid();
            }
        }
        foreach (is_array($raw['tools'] ?? null) ? $raw['tools'] : [] as $tool) {
            $observation = ValidatedData::object($tool);
            if (! is_int($observation['id']) || in_array($rows[4]['status'], ['skipped', 'unchanged'], true)
                || ($observation['status'] === 'installed' && ($observation['installed_version'] === null || $observation['installed_version'] === ''))) {
                self::invalid();
            }
        }

        return ValidatedData::object($raw);
    }

    private static function invalid(): never
    {
        throw new ResourceOperationException('operation.result_invalid', 'The Node converge terminal result is invalid.', 422);
    }
}

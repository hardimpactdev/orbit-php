<?php

declare(strict_types=1);

namespace App\Models;

use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\AgentThreadState;
use App\Domain\Tasks\TaskBroadcastObserver;
use App\Domain\Tasks\TaskInsightObserver;
use App\Domain\Tasks\ThreadUsage;
use Illuminate\Database\Eloquent\Attributes\ObservedBy;
use Illuminate\Database\Eloquent\Attributes\Scope;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\BelongsTo;
use Illuminate\Database\Eloquent\Relations\HasMany;
use Illuminate\Support\Carbon;

/**
 * @property int $id
 * @property int $task_group_id
 * @property int|null $task_id
 * @property int|null $node_id
 * @property string $driver
 * @property string $runtime_key
 * @property string $external_id
 * @property string|null $external_id_admission how a copy thread's external_id came to be (TaskTurn::admission); null on rows made before it
 * @property string $role
 * @property string|null $model
 * @property string|null $effort
 * @property string|null $provider_instance the T3 provider instance a copy thread started on
 * @property list<array<string, mixed>>|null $questions
 * @property AgentThreadState|null $state
 * @property int $observation_version
 * @property Carbon|null $observed_at
 * @property Carbon|null $archived_at
 * @property string|null $archive_command_id
 * @property int $archive_attempts
 * @property Carbon|null $archive_retry_at
 * @property string|null $observation_error
 * @property string|null $error
 * @property int|null $tokens
 * @property int|null $input_tokens
 * @property int|null $cached_input_tokens
 * @property int|null $output_tokens
 * @property int|null $model_calls
 * @property int|null $peak_context_tokens
 * @property float|null $cost_usd
 * @property int|null $usage_revision the revision of the usage snapshot the token metrics hold (App\Domain\Tasks\ThreadUsage); null for legacy metrics
 * @property string|null $usage_root_thread_id the Conn root thread whose family total includes this child thread's usage
 * @property int|null $cache_creation_tokens
 * @property int|null $reasoning_tokens
 * @property int|null $tool_uses
 * @property int|null $duration_ms
 * @property array<string, array<string, int|float|null>>|null $by_model
 * @property int|null $lines_added
 * @property int|null $lines_deleted
 * @property int|null $t3_input_tokens
 * @property int|null $t3_cached_input_tokens
 * @property int|null $t3_output_tokens
 * @property int|null $t3_model_calls
 * @property int|null $t3_peak_context_tokens
 * @property int|null $t3_counted_total_processed_tokens
 * @property int|null $t3_observed_total_processed_tokens
 * @property int|null $t3_event_sequence
 * @property bool $t3_metrics_partial
 * @property bool $t3_metrics_initialized
 * @property Carbon|null $t3_metrics_collected_at
 * @property Carbon|null $t3_metrics_final_at
 * @property Carbon|null $t3_metrics_retry_at
 * @property int $t3_metrics_attempts
 * @property int $t3_metrics_activity_version
 * @property int|null $t3_metrics_observed_activity_version
 * @property-read Node|null $node
 */
#[ObservedBy([TaskBroadcastObserver::class, TaskInsightObserver::class])]
final class AgentThread extends Model
{
    public const string PendingPrefix = 'pending:';

    /** @var list<string> */
    #[\Override]
    protected $fillable = ['task_group_id', 'task_id', 'node_id', 'driver', 'runtime_key', 'external_id', 'external_id_admission', 'role', 'model', 'effort', 'provider_instance', 'questions', 'state', 'observation_version', 'observed_at', 'archived_at', 'archive_command_id', 'archive_attempts', 'archive_retry_at', 'observation_error', 'error', 'tokens', 'input_tokens', 'cached_input_tokens', 'output_tokens', 'model_calls', 'peak_context_tokens', 'cost_usd', 'usage_revision', 'usage_root_thread_id', 'cache_creation_tokens', 'reasoning_tokens', 'tool_uses', 'duration_ms', 'by_model', 'lines_added', 'lines_deleted', 't3_input_tokens', 't3_cached_input_tokens', 't3_output_tokens', 't3_model_calls', 't3_peak_context_tokens', 't3_counted_total_processed_tokens', 't3_observed_total_processed_tokens', 't3_event_sequence', 't3_metrics_partial', 't3_metrics_initialized', 't3_metrics_collected_at', 't3_metrics_final_at', 't3_metrics_retry_at', 't3_metrics_attempts', 't3_metrics_activity_version', 't3_metrics_observed_activity_version'];

    #[\Override]
    protected static function booted(): void
    {
        // Projected usage and its revision belong to one (node_id, external_id) identity: relinking clears stale metrics atomically in the same UPDATE.
        self::updating(static function (self $thread): void {
            if (! $thread->isDirty(['external_id', 'node_id'])) {
                return;
            }
            foreach (ThreadUsage::emptyColumns() as $column => $value) {
                if (! $thread->isDirty($column)) {
                    if ($thread->getRawOriginal($column) === null) {
                        $thread->original[$column] = '__relink_reset__';
                    }
                    $thread->setAttribute($column, $value);
                }
            }
        });
    }

    /** An admitted unfinished turn is active even while its last observation says done. */
    public function activityState(): ?AgentThreadState
    {
        $active = Operation::query()->where('target_type', 'task_group')->where('target_id', $this->task_group_id)
            ->whereNotIn('status', OperationStatus::terminalValues())->get(['input'])
            ->contains(fn (Operation $operation): bool => in_array($this->id, self::heldThreadIds($operation->input), true));

        return $active ? AgentThreadState::Working : $this->state;
    }

    /** @param array<mixed> $input
     * @return list<int>
     */
    public static function heldThreadIds(array $input): array
    {
        $ids = is_int($input['thread_id'] ?? null) ? [$input['thread_id']] : [];
        foreach ($input as $value) {
            if (is_array($value)) {
                $ids = [...$ids, ...self::heldThreadIds($value)];
            }
        }

        return array_values(array_unique($ids));
    }

    /** @return BelongsTo<Node, $this> */
    public function node(): BelongsTo
    {
        return $this->belongsTo(Node::class);
    }

    /**
     * The top-level task that owns this thread. The column still stores that id.
     *
     * @return BelongsTo<Task, $this>
     */
    public function parent(): BelongsTo
    {
        return $this->belongsTo(Task::class, 'task_group_id')->withoutGlobalScope('subtask');
    }

    /** @return BelongsTo<Task, $this> */
    public function task(): BelongsTo
    {
        return $this->belongsTo(Task::class);
    }

    /** @return HasMany<AgentThreadSendLease, $this> */
    public function sendLeases(): HasMany
    {
        return $this->hasMany(AgentThreadSendLease::class);
    }

    /** The spawner reserved this thread, but its agent conversation has not started: the external ID is a placeholder. */
    public function isPending(): bool
    {
        return str_starts_with($this->external_id, AgentThread::PendingPrefix);
    }

    /** A retired host T3 thread (pre-copy era), which never recorded a Gateway transcript; task-copy T3 threads use `instance:*`. */
    public function isRetiredHostT3(): bool
    {
        return $this->driver === 't3' && ! str_starts_with($this->runtime_key, 'instance:');
    }

    /**
     * The threads whose agent conversation has started: the opposite of {@see isPending()}.
     *
     * @param  Builder<self>  $query
     */
    #[Scope]
    protected function started(Builder $query): void
    {
        $query->where('external_id', 'not like', AgentThread::PendingPrefix.'%');
    }

    /** @return array<string, string> */
    protected function casts(): array
    {
        return ['state' => AgentThreadState::class, 'questions' => 'array', 'observation_version' => 'integer', 'observed_at' => 'datetime', 'archived_at' => 'datetime', 'archive_retry_at' => 'datetime', 'archive_attempts' => 'integer', 'tokens' => 'integer', 'input_tokens' => 'integer', 'cached_input_tokens' => 'integer', 'output_tokens' => 'integer', 'model_calls' => 'integer', 'peak_context_tokens' => 'integer', 'cost_usd' => 'float', 'usage_revision' => 'integer', 'cache_creation_tokens' => 'integer', 'reasoning_tokens' => 'integer', 'tool_uses' => 'integer', 'duration_ms' => 'integer', 'by_model' => 'array', 'lines_added' => 'integer', 'lines_deleted' => 'integer', 't3_input_tokens' => 'integer', 't3_cached_input_tokens' => 'integer', 't3_output_tokens' => 'integer', 't3_model_calls' => 'integer', 't3_peak_context_tokens' => 'integer', 't3_counted_total_processed_tokens' => 'integer', 't3_observed_total_processed_tokens' => 'integer', 't3_event_sequence' => 'integer', 't3_metrics_partial' => 'boolean', 't3_metrics_initialized' => 'boolean', 't3_metrics_collected_at' => 'datetime', 't3_metrics_final_at' => 'datetime', 't3_metrics_retry_at' => 'datetime', 't3_metrics_attempts' => 'integer', 't3_metrics_activity_version' => 'integer', 't3_metrics_observed_activity_version' => 'integer'];
    }
}

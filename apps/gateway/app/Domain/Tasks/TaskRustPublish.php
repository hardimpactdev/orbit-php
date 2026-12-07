<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Domain\GitHub\GitHubAccessToken;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Metrics\RustMetricsEnableAdmission;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\GitHub\HttpGitHubApi;
use App\Infrastructure\Swamp\NativeRunTimestamp;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

final readonly class TaskRustPublish
{
    public const string Workflow = 'operation-task-publish-read';

    public const string StockWorkflow = 'operation-task-publish';

    private const string WorkflowId = '4659d32a-95f7-478f-936a-813c27ca4c67';

    private const string Provider = 'publish_read_provider';

    private const string StockHandoff = 'publish_waiver_handoff';

    private const string RecipientPath = '/etc/orbit/executor/database.key';

    public function __construct(
        private RustReceiptPlan $plans,
        private OperationStore $store,
        private HttpGitHubApi $github,
        private GitHubAppStore $app,
    ) {}

    /** @param array<string,mixed> $input
     * @return array{number:int,url:string,remote:string,created_at:?string}|null
     */
    public function select(array $input): ?array
    {
        $node = $input['node_id'];
        if (! is_int($node) || $input['object_format'] !== 'sha1' || $input['pull_request'] === null
            || $input['base'] === $input['branch'] || self::recipient($node) === null
            || ! $this->plans->available('tasks.publish', $node, ['file.ensure', 'file.sealed.ensure', 'git.bundle.ensure', 'git.fetch', 'git.ref.push'], [
                'git.bundle.from_guest', 'git.ref.push_stable_base',
            ]) || ! app(SwampCommandStep::class)->hasWorkflow(self::WorkflowId, self::Workflow)) {
            return null;
        }
        try {
            return $this->read($input);
        } catch (Throwable) {
            // The read-only qualification did not select a candidate. The existing admission owns the request.
            return null;
        }
    }

    /** @param array{number:int,url:string,remote:string,created_at:?string} $draft */
    public function startProvider(Operation $operation, array $draft): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }
        $state = $operation->state ?? [];
        $state[self::Provider] = $draft;
        $state['swamp_start'] = [...ValidatedData::object($state['swamp_start']), 'workflow' => self::Workflow];
        $this->store->change($operation, ['state' => $state]);
        app(SwampDispatch::class)->start($operation);
    }

    public static function ownsProvider(Operation $operation): bool
    {
        return $operation->kind === 'tasks.publish' && is_array($operation->state[self::Provider] ?? null);
    }

    public static function stockStartKey(Operation $operation): ?string
    {
        return $operation->kind === 'tasks.publish' && is_string($operation->state[self::StockHandoff] ?? null)
            ? self::waiverStartKey($operation->id) : null;
    }

    private static function waiverStartKey(int $id): string
    {
        return 'operation:'.$id.':publish-waivers';
    }

    /** @param array<string,mixed> $data */
    public function qualified(Operation $operation, array $data): Operation
    {
        $run = ValidatedData::string($data['run_id']);
        $input = $operation->input;
        $draft = ValidatedData::object($operation->state[self::Provider] ?? null);
        $result = ValidatedData::object($data['result'] ?? []);
        $range = json_decode(ValidatedData::nullableString($result['publish_identity'] ?? null) ?? 'null', true);
        $workspace = ValidatedData::object($input['workspace']);
        $text = ValidatedData::object($input['pull_request']);
        $started = NativeRunTimestamp::parse($data['started_at'] ?? null);
        $finished = NativeRunTimestamp::parse($data['finished_at'] ?? null);
        $deadline = OperationRunBudgets::deadline($operation);
        if (! is_array($range) || ($range['head'] ?? null) !== $input['commit']
            || ($range['tree'] ?? null) !== $input['tree'] || ($range['start'] ?? null) !== $workspace['start']
            || ! is_string($bodyDigest = $range['pull_body_sha256'] ?? null) || preg_match('/\A[a-f0-9]{64}\z/D', $bodyDigest) !== 1
            || ! is_string($digest = $range['objects_sha256'] ?? null) || preg_match('/\A[a-f0-9]{64}\z/D', $digest) !== 1
            || $started === null || $finished === null || $deadline === null
            || $finished->lessThan($started) || $finished->greaterThan($deadline) || ! $deadline->isFuture()) {
            return $this->refuse($operation, $data, 'tasks.publish_failed');
        }
        app(DirectOperation::class)->assertRun($operation, $run);
        if ($operation->cancel_requested_at !== null) {
            return $this->refuse($operation, $data, 'tasks.publish_failed');
        }
        if ($bodyDigest !== hash('sha256', ValidatedData::string($text['body']))) {
            return $this->handoffWaivers($operation, $run);
        }
        $recipient = self::recipient(ValidatedData::integer($operation->node_id));
        if ($recipient === null || ($live = $this->read($input)) === null || $live !== $draft) {
            return $this->refuse($operation, $data, 'tasks.head_moved');
        }

        $grant = $this->grant($input, ['contents' => 'write']);
        $bound = false;
        try {
            $steps = $this->steps($input, $live['remote'], $digest, $grant, $recipient);
            $fresh = DB::transaction(function () use ($operation, $run, $steps, $draft, $grant, &$bound): Operation {
                $fresh = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                if ($fresh->status->terminal() || ! self::ownsProvider($fresh) || RustReceiptPlan::owns($fresh)) {
                    return $fresh;
                }
                app(DirectOperation::class)->assertRun($fresh, $run);
                if ($fresh->lock_key !== OperationStore::lockKey('task_group', $fresh->target_id) || $fresh->cancel_requested_at !== null) {
                    return $fresh;
                }
                $state = ValidatedData::object($fresh->state);
                unset($state[self::Provider]);
                $state['publish_provider_run_id'] = $run;
                $state['publish_draft'] = $draft;
                $state['publish_grant'] = ['encrypted' => Crypt::encryptString($grant->reveal()), 'expires_at' => $grant->expiresAt];
                $this->store->change($fresh, ['state' => $state]);
                $this->plans->bindProviderResult($fresh, $steps, $run);
                $bound = true;

                return $fresh;
            });

            return $fresh;
        } finally {
            if (! $bound) {
                $this->github->revokeInstallationToken($grant);
            }
        }
    }

    private function handoffWaivers(Operation $operation, string $run): Operation
    {
        return DB::transaction(function () use ($operation, $run): Operation {
            $fresh = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($fresh->status !== OperationStatus::Running || ! self::ownsProvider($fresh) || RustReceiptPlan::owns($fresh)
                || $fresh->lock_key !== OperationStore::lockKey('task_group', $fresh->target_id) || $fresh->cancel_requested_at !== null
                || OperationRunBudgets::deadline($fresh)?->isFuture() !== true) {
                return $fresh;
            }

            app(DirectOperation::class)->assertRun($fresh, $run);
            $state = ValidatedData::object($fresh->state);
            unset($state[self::Provider], $state['swamp_run_id'], $state['native_progress'], $state['start_deferrals'], $state['start_deferred_since']);
            $state[self::StockHandoff] = $run;
            $state['swamp_start'] = ['key' => self::waiverStartKey($fresh->id), 'workflow' => self::StockWorkflow];
            $this->store->change($fresh, ['state' => $state, 'status' => OperationStatus::Queued,
                'started_at' => null, 'dispatched_at' => null, 'current_step' => null]);
            app(SwampDispatch::class)->retry($fresh);

            return $fresh;
        });
    }

    /** @param array<string,mixed> $input
     * @return array{number:int,url:string,remote:string,created_at:?string}|null
     */
    private function read(array $input): ?array
    {
        // Qualification intentionally accepts only simple caller text. The stock workflow owns body rewrites and all other cases.
        $text = ValidatedData::object($input['pull_request']);
        $body = ValidatedData::string($text['body']);
        if (str_contains($body, '<!-- orbit:base -->') || preg_match('/[^\x09\x0A\x0D\x20-\x7E]/', $body) === 1
            || ($text['draft'] ?? null) !== true || strlen($body) > 65_000) {
            return null;
        }
        $repository = $this->repository($input);
        $branch = ValidatedData::string($input['branch']);
        $baseBranch = ValidatedData::string($input['base']);
        $workspace = ValidatedData::object($input['workspace']);
        $grant = $this->grant($input, ['contents' => 'read', 'pull_requests' => 'read']);
        try {
            $token = $grant->reveal();
            $base = $this->github->branchHead($token, $repository, $baseBranch);
            $remote = $this->github->branchHead($token, $repository, $branch);
            if ($base === null || $base !== $workspace['start'] || $remote === null) {
                return null;
            }
            $rows = array_values(array_filter($this->github->pullRequestsByHead($token, $repository, $branch),
                static fn ($row): bool => $row->state === GitHubPullRequestState::Open));
            if (count($rows) !== 1 || $rows[0]->title !== $text['title']) {
                return null;
            }
            $row = $rows[0];
            $pull = $this->github->pullRequest($token, $repository, $row->number);
            $prefix = rtrim($body);
            $expected = ($prefix === '' ? '' : $prefix."\n\n")
                ."<!-- orbit:base -->\n## Base\n\n- Checked base: `$base`\n- Default branch head: `$base`\n- Behind by: 0 commits\n- Overlapping paths: none\n";
            if ($pull->state !== GitHubPullRequestState::Open || ! $pull->draft || $pull->fromFork
                || $pull->headRef !== $input['branch'] || $pull->headSha !== $remote || $pull->baseRef !== $input['base'] || $pull->body !== $expected) {
                return null;
            }

            return ['number' => $row->number, 'url' => $row->url, 'remote' => $remote, 'created_at' => $pull->createdAt];
        } finally {
            $this->github->revokeInstallationToken($grant);
        }
    }

    /** @param array<string,mixed> $input */
    private function publishedDraftMatches(array $input, int $number): bool
    {
        $grant = $this->grant($input, ['pull_requests' => 'read']);
        try {
            $pull = $this->github->pullRequest($grant->reveal(), $this->repository($input), $number);

            return $pull->state === GitHubPullRequestState::Open && $pull->draft && ! $pull->fromFork
                && $pull->headRef === $input['branch'] && $pull->headSha === $input['commit'];
        } finally {
            $this->github->revokeInstallationToken($grant);
        }
    }

    /** @param array<string,mixed> $input
     * @param  array<string,string>  $permissions
     */
    private function grant(array $input, array $permissions): GitHubAccessToken
    {
        return $this->github->scopedRepositoryToken($this->app->credentials() ?? throw new RuntimeException('tasks.publish_failed'),
            GitHubTokenGrant::from(['repository' => $input['repository'], 'permissions' => $permissions]));
    }

    /** @param array<string,mixed> $input */
    private function repository(array $input): GitHubRepository
    {
        return GitHubRepository::fromOrigin(ValidatedData::string($input['remote'])) ?? throw new RuntimeException('tasks.publish_failed');
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    private function steps(array $input, string $remote, string $digest, GitHubAccessToken $grant, string $recipient): array
    {
        $workspace = ValidatedData::object($input['workspace']);
        $directory = '/run/orbit/task-publish-'.ValidatedData::string($workspace['snapshot_id']);
        $identity = ['user' => 'root', 'group' => 'root'];
        $file = [...$identity, 'mode' => '0600'];
        $source = $directory.'/copy.bundle';
        $bundle = $directory.'/candidate.bundle';
        $repository = $directory.'/candidate.git';
        $ref = 'refs/heads/'.ValidatedData::string($workspace['branch']);
        $target = 'refs/heads/'.ValidatedData::string($input['branch']);
        $base = $workspace['start'];
        $credential = $directory.'/credential';
        $line = 'https://x-access-token:'.rawurlencode($grant->reveal()).'@github.com';
        $credentialHash = hash('sha256', $line);
        $sealed = base64_encode(sodium_crypto_box_seal($line, $recipient));
        sodium_memzero($line);

        return [
            'prepare-publication' => ['action' => 'file.ensure', 'input' => ['state' => 'directory', 'path' => $directory, 'owner' => [...$identity, 'mode' => '0700']]],
            'export-candidate' => ['action' => 'git.bundle.ensure', 'input' => ['repository' => $input['checkout_path'], 'ref' => $ref,
                'path' => $source, 'mode' => '0600', 'guest' => ['at' => ['instance' => $workspace['runtime'], 'user' => 'agent'],
                    'expected_head' => $input['commit'], 'max_bytes' => 16 * 1024 * 1024, 'budget_ms' => 10_000]],
                'receipt_expect' => ['path' => $source, 'heads' => [['ref' => $ref, 'commit' => $input['commit']]], 'prerequisites' => []]],
            'stage-candidate' => ['action' => 'file.ensure', 'input' => ['state' => 'file', 'path' => $bundle, 'source_path' => $source, 'owner' => $file],
                'input_from' => ['step' => 'export-candidate', 'field' => 'sha256', 'target' => 'source_sha256']],
            'import-candidate' => ['action' => 'git.fetch', 'input' => ['repository' => $repository, 'ref' => $ref, 'into' => 'refs/heads/candidate',
                'source' => ['bundle' => ['path' => $bundle]], 'create' => true], 'receipt_expect' => ['commit' => $input['commit']]],
            'write-push-grant' => ['action' => 'file.sealed.ensure', 'input' => ['path' => $credential, 'owner' => $file,
                'recipient_path' => self::RecipientPath, 'sealed' => $sealed, 'sha256' => $credentialHash]],
            'push-candidate' => ['action' => 'git.ref.push', 'input' => ['repository' => $repository, 'url' => $input['remote'], 'ref' => $target,
                'head' => $input['commit'], 'expected_remote' => $remote, 'budget_ms' => 10_000, 'start' => $base,
                'objects_sha256' => $digest, 'stable_base' => ['ref' => 'refs/heads/'.ValidatedData::string($input['base']), 'commit' => $base],
                'credential_file' => ['path' => $credential, 'sha256' => $credentialHash]],
                'receipt_expect' => ['ref' => $target, 'head' => $input['commit'], 'objects_sha256' => $digest, 'base_commit' => $base]],
            'remove-publication' => ['action' => 'file.ensure', 'input' => ['state' => 'absent', 'path' => $directory, 'recursive' => true],
                'cleanup_after' => 'prepare-publication'],
        ];
    }

    /** The Node's recorded executor recipient, which its converge reported, or null when it has none. */
    private static function recipient(int $node): ?string
    {
        $record = Node::query()->find($node);

        return $record instanceof Node ? RustMetricsEnableAdmission::recipient($record) : null;
    }

    /** @param array<string,mixed> $data */
    private function refuse(Operation $operation, array $data, string $error): Operation
    {
        $status = $operation->cancel_requested_at === null ? 'failed' : 'cancelled';
        $result = $status === 'failed' ? ['error_code' => $error] : [];

        return app(DirectOperation::class)->project($operation, [...$data, 'status' => $status, 'error_code' => $result['error_code'] ?? null], $result);
    }

    /** @return array<string,mixed> */
    public function outcome(Operation $operation): array
    {
        $state = ValidatedData::object($operation->state);
        $engine = ValidatedData::object($state['engine']);
        $outcome = ValidatedData::object($engine['receipt_outcome']);
        $grant = ValidatedData::object($state['publish_grant']);
        $expires = ValidatedData::string($grant['expires_at']);
        $credential = new GitHubAccessToken(Crypt::decryptString(ValidatedData::string($grant['encrypted'])), $expires);
        $draft = ValidatedData::object($state['publish_draft']);
        $status = ValidatedData::string($outcome['status']);
        $result = [];
        if ($status === 'succeeded') {
            if ($this->publishedDraftMatches($operation->input, ValidatedData::integer($draft['number']))) {
                $base = ValidatedData::object($operation->input['workspace'])['start'];
                $result = [
                    'base' => json_encode(['base_commit' => $base, 'default_commit' => $base, 'behind_by' => 0,
                        'overlapping_paths' => [], 'overlapping_more' => 0, 'merged_default' => null], JSON_THROW_ON_ERROR),
                    'pull_receipt' => json_encode(['pull_request_number' => $draft['number'], 'pull_request_url' => $draft['url'],
                        'pull_request_created_at' => $draft['created_at']], JSON_THROW_ON_ERROR),
                ];
            } else {
                $status = 'failed';
            }
        }
        if (! $this->github->revokeInstallationToken($credential) && now()->lessThan($expires)) {
            throw new RuntimeException('tasks.publish_grant_retirement_pending');
        }
        unset($state['publish_grant']);
        $this->store->change($operation, ['state' => $state]);
        $failed = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $outcome['failed_step'])->first();
        $detail = match ($failed?->error_code) {
            'git.push_base_changed', 'git.push_lease_changed' => 'tasks.head_moved',
            'git.push_not_fast_forward' => 'tasks.not_fast_forward',
            default => null,
        };
        $failure = $status === 'failed' ? ['failed_step' => match ($failed?->name) {
            'export-candidate' => 'Export the copy',
            'import-candidate' => 'Import the bundle',
            'push-candidate' => 'Push the branch',
            'remove-publication' => 'Remove local scratch',
            default => 'Confirm publication',
        }, 'detail' => $detail, 'stderr_recorded' => false] : null;

        return [...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status, 'result' => $result, 'failure' => $failure,
            'error_code' => ($outcome['timed_out'] ?? null) === true ? 'operation.timed_out' : null];
    }
}

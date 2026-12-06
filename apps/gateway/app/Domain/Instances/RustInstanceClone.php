<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\MachineBus;
use App\Domain\Instances\Environment\InstanceEnvironmentContextResolver;
use App\Domain\Instances\Environment\InstanceEnvironmentRenderer;
use App\Domain\Instances\Environment\InstanceEnvironmentStore;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\ApplicationDirectory;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

/** Binds a fresh host clone and its preview to the fenced Rust receipt plan. */
final readonly class RustInstanceClone
{
    public const string Kind = 'instance.clone';

    private const string MemberPlan = 'instance.clone.r2';

    public function __construct(private RustEngineWorker $worker, private RustReceiptPlan $receipts,
        private MachineBus $bus, private InstanceEnvironmentContextResolver $contexts,
        private InstanceEnvironmentRenderer $renderer, private InstanceEnvironmentStore $environments,
        private RustInstanceCloneMembers $members) {}

    /** @param array<string,mixed> $input
     * @return array<string,mixed>|null
     */
    public function capture(Instance $candidate, Instance $target, array $input): ?array
    {
        // Unported source shapes and member runtimes keep their current path.
        if (! ($candidate->placedOnAppDev() || $candidate->placedOnAppProd())
            || isset(ValidatedData::object($input['candidate'])['container'])
            || $input['sqlite'] !== null || $input['initial_completed']
            || ($input['route_execution_secrets'] ?? []) !== []
            || ! is_string($input['repository'])
            || ! str_starts_with($input['repository'], 'https://')
            || ($members = $this->members->capture($input)) === null) {
            return null;
        }
        if ($members === [] && (! RustInstanceAdmission::selected('instance:clone')
            || ! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || ! $this->worker->supportsLocalPlan(self::Kind.'.r1'))) {
            return null;
        }
        $candidateApplication = ApplicationDirectory::resolve($candidate->checkout_path, $candidate->root ?? $candidate->project->root);
        $checks = [];
        // composer.json (index 0) and the framework entry point are the Composer profile, which the run reads again on the target.
        // The Node.js and Vite+ manifests (1 to 5) need a Vite+ preparation this plan does not run yet.
        foreach (['composer.json', 'package.json', 'pnpm-lock.yaml', 'package-lock.json', '.node-version', '.nvmrc'] as $index => $path) {
            $checks['profile-'.$index] = ['file.read', ['path' => $candidateApplication.'/'.$path]];
        }
        $observations = $this->receipts->read($candidate->node_id, $checks);
        if ($observations === null) {
            throw self::executorUnavailable('The candidate Node did not answer the source profile read.');
        }
        if (collect($observations)->except('profile-0')->contains(fn (array $seen): bool => ($seen['state'] ?? null) !== 'absent')) {
            return null;
        }
        if ($members !== [] && (! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || ! $this->worker->supportsLocalPlan(self::MemberPlan))) {
            throw self::executorUnavailable('The Gateway cannot bind its clone member plan.');
        }
        $context = $this->contexts->resolveForClone($target, true);
        if ($context->path !== $target->production_home) {
            return null;
        }
        $values = $this->environments->values($target);

        // A production candidate's checkout belongs to its production account; a development one to its Node's user.
        $candidateUser = $candidate->placedOnAppProd() ? $candidate->production_user : $candidate->node->user;

        return ['repository' => $input['repository'], 'candidate_application' => $candidateApplication,
            'candidate_user' => ValidatedData::string($candidateUser), 'environment_keys' => array_keys($values),
            ...($members === [] ? [] : ['members' => $members])];
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(array $input): array
    {
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(5)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
                ->acceptJson()->post('http://127.0.0.1/engine/instance-clone-plan', [
                    'instance_id' => $input['instance_id'], 'candidate' => $input['candidate'], 'branch' => $input['branch'],
                    'route_id' => $input['route_id'] ?? null, 'route_create' => $input['route_create'] ?? null,
                    'direct_provisioning' => $input['direct_provisioning'], 'rust_clone' => $input['rust_clone'],
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        // A Node that lacks an action or input the plan needs refuses the clone; the admission transaction then records nothing.
        if ($reply->status() === 412) {
            throw self::executorUnavailable('A Node of the clone cannot run its plan.');
        }
        $rows = $reply->json('steps');
        if (! $reply->ok() || ! is_array($rows) || $rows === []) {
            throw self::unavailable();
        }
        $steps = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_string($row['name'] ?? null)
                || ! is_int($row['node'] ?? null) || ! is_string($row['action'] ?? null)
                || ! is_string($row['target'] ?? null) || ! is_array($row['after'] ?? null)
                || ! is_int($row['budget_ms'] ?? null) || ! is_int($row['resend_ms'] ?? null)
                || ! in_array($row['mode'] ?? null, ['local', 'read', 'output', 'applied'], true)) {
                throw self::unavailable();
            }
            $steps[$row['name']] = [...$row, 'clone' => $row['mode'], 'input' => (object) []];
        }

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps, bool $promoted = false): void
    {
        $target = Instance::query()->findOrFail($operation->target_id);
        $context = $this->contexts->resolveForClone($target, true);
        $values = $this->environments->values($target);
        $input = $operation->input;
        $plan = ValidatedData::object($input['rust_clone']);
        $node = $operation->node_id;
        if ($node === null || $context->path !== $target->production_home || array_keys($values) !== $plan['environment_keys']) {
            throw self::unavailable();
        }
        $credential = app(InstanceGitHubReadTokens::class)->line($operation);
        $plan['environment_sha256'] = $this->bus->putContent($node, $this->renderer->render($context, $values))['sha256'];
        if ($credential !== '') {
            $plan['credential_sha256'] = $this->bus->putContent($node, $credential)['sha256'];
        }
        if (isset($plan['members'])) {
            $plan['members'] = $this->members->bind($operation, $target, $plan);
            $plan['member_reload_nonce'] = bin2hex(random_bytes(16));
        }
        $input['rust_clone'] = $plan;
        $operation->forceFill(['input' => $input])->save();
        $this->receipts->bind($operation, $steps, $promoted);
    }

    public function promote(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status !== OperationStatus::Queued || isset($current->state['swamp_run_id'])) {
                return;
            }
            $steps = $this->steps($current->input);
            $this->bind($current, $steps, promoted: true);
        });
    }

    private static function executorUnavailable(string $message): ResourceOperationException
    {
        return new ResourceOperationException('instance.executor_unavailable', $message, 409);
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.clone_worker_unavailable', 'The Gateway could not bind the clone plan.', 503);
    }
}

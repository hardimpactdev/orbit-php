<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\AppDev\RuntimeConvergenceException;
use App\Domain\Engine\EngineRun;
use App\Domain\Instances\Environment\InstanceEnvironmentContextResolver;
use App\Domain\Instances\Environment\InstanceEnvironmentRenderer;
use App\Domain\Instances\Environment\InstanceEnvironmentStore;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationLateResult;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationWorkflowInput;
use App\Domain\Operations\NativeOperationProjection;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessInstanceOperation;
use App\Domain\Processes\ProcessLifecycleInput;
use App\Domain\Projects\ProjectType;
use App\Domain\Routes\RouteStatus;
use App\Domain\Schedules\ScheduleInstanceOperation;
use App\Domain\Schedules\ScheduleOperationCompletion;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** Full native input and one terminal clone projection; no phase callbacks. */
final readonly class InstanceCloneProjection implements DirectOperationLateResult, DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationWorkflowInput, NativeOperationProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function native(Operation $operation): bool
    {
        return true;
    }

    /**
     * A retry cancelled before its run (waiting on another Route write, or queued before its Swamp start) never reaches the
     * projection. Its admission cleared the pending Route's published record so that its run could publish the site again; nothing
     * reached the Node, so the earlier attempt's site is still there and the record goes back, so that destroying the Route withdraws it.
     */
    public function neverRan(Operation $operation): void
    {
        $route = $operation->input['route_id'] ?? null;
        if (is_int($route) && ($operation->input['preview_was_published'] ?? false) === true) {
            Route::query()->whereKey($route)->update(['sites_published' => true]);
        }
    }

    /** A timed-out clone's projection already ran with its failure, which kept the published record; a late terminal changes nothing. */
    public function late(Operation $operation, string $status, array $result, array $run): void {}

    public function input(Operation $operation): array
    {
        return ['direct_provisioning' => $operation->input['direct_provisioning']];
    }

    public function workflowInput(Operation $operation): array
    {
        $instance = Instance::query()->with(['node', 'project'])->findOrFail($operation->target_id);
        $plan = ValidatedData::object($operation->input['direct_provisioning']);
        $candidate = ValidatedData::object($plan['candidate']);
        $ssh = app(SwampSshExecutionInput::class);
        $context = $instance->clone_completed_at === null
            ? app(InstanceEnvironmentContextResolver::class)->resolveForClone($instance, true)
            : app(InstanceEnvironmentContextResolver::class)->resolve($instance, true);
        $values = app(InstanceEnvironmentStore::class)->values($instance);
        $git = ['git_read' => app(InstanceGitHubReadTokens::class)->start($operation),
            'git_credential' => InstanceGitHubReadTokens::credentialReference($operation)];
        // The admitted Process and Schedule records, in the shapes their own install workflows take.
        $processes = $copies = [];
        foreach (ProcessInstanceOperation::members($operation) as $index => $member) {
            $native = app(ProcessLifecycleInput::class)->forInstanceMember($operation, $member);
            $processes[] = ['index' => $index, 'id' => $member['id'], 'intent' => $native['intent']];
            if (isset($native['execution_secrets']['environment'])) {
                $copies['member_'.$member['id']] = $native['execution_secrets']['environment'];
            }
        }
        $schedules = ValidatedData::object(app(ScheduleInstanceOperation::class)->input(self::schedules($operation))['intent'])['members'];

        return ['intent' => [...$plan, 'ssh_execution' => $ssh->forNode($instance->node), 'environment_path' => $context->path,
            'environment_keys' => array_keys($values), 'processes' => $processes, 'schedules' => $schedules,
            'candidate' => [...$candidate, 'ssh_execution' => $ssh->forNode(Node::query()->findOrFail(ValidatedData::integer($candidate['node_id'])))]],
            'execution_secrets' => [...$git, ...$copies, ...ValidatedData::object($operation->input['route_execution_secrets'] ?? []), 'environment' => app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'instance-clone-environment-operation-'.$operation->id,
                app(InstanceEnvironmentRenderer::class)->render($context, $values))]];
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? null);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? null);
            $status = ValidatedData::string($outcome['status']);
            $data = [...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']),
                ValidatedData::integer($engine['finished_ms'])))->times(), 'status' => $status];
            $steps = OperationEngineStep::query()->where('operation_id', $operation->id);
            if ($status === 'succeeded') {
                $result = ValidatedData::object($outcome['result'] ?? null);
                // On the candidate's branch the clone holds the candidate's commit; another branch names no candidate commit.
                $sameBranch = $operation->input['branch'] === data_get($operation->input, 'candidate.branch');
                if (($result['ready'] ?? false) !== true || ($result['instance_id'] ?? null) !== $operation->target_id
                    || ($result['branch'] ?? null) !== $operation->input['branch']
                    || ($result['candidate_commit'] ?? null) !== ($sameBranch ? ($result['commit'] ?? null) : null)
                    || ! is_string($result['commit'] ?? null)
                    || preg_match('/\A[a-f0-9]{40}(?:[a-f0-9]{24})?\z/D', $result['commit']) !== 1
                    || (isset($operation->input['route_id']) && ! (clone $steps)->where('name', 'probe-0')->where('status', 'done')->exists())
                    || (clone $steps)->where('status', '!=', 'done')->exists()) {
                    throw new ResourceOperationException('operation.result_invalid', 'The clone receipts are incomplete.', 422);
                }
                try {
                    $profile = $this->profile($operation, ValidatedData::object($result['profile'] ?? null));
                    $data['result'] = [...$result, 'php_version' => $profile->phpVersion, 'laravel' => $profile->laravel];
                } catch (RuntimeConvergenceException $refusal) {
                    $data = [...$data, 'status' => 'failed', 'error_code' => $refusal->errorCode,
                        'failure' => ['failed_step' => 'Prepare the source', 'stderr_recorded' => false]];
                }
            } elseif (($outcome['timed_out'] ?? false) === true) {
                $data['error_code'] = 'operation.timed_out';
            } elseif ($status === 'failed') {
                $name = ValidatedData::string($outcome['failed_step']);
                $code = $steps->where('name', $name)->where('status', 'failed')->value('error_code');
                $label = match (true) {
                    str_starts_with($name, 'clone-candidate'), str_starts_with($name, 'clone-profile'), $name === 'clone-ready' => 'Check the candidate',
                    str_starts_with($name, 'clone-env') => 'Write the environment',
                    str_starts_with($name, 'member-') => 'Install the Processes and Schedules',
                    str_starts_with($name, 'clone-') => 'Prepare the source',
                    $name === 'probe-0' => 'Check the preview',
                    default => 'Publish the preview',
                };
                $data['error_code'] = is_string($code) ? $code : 'instance.clone_failed';
                $data['failure'] = ['failed_step' => $label, 'stderr_recorded' => false];
            }
            // A preview site written before the failure stays recorded as published, so that destroying the pending Route withdraws it.
            // An earlier attempt's site stays on the Node until the retry publishes it again, so it stays recorded as well.
            $data['preview_published'] = ($operation->input['preview_was_published'] ?? false) === true
                || OperationEngineStep::query()->where('operation_id', $operation->id)
                    ->where('name', 'like', 'site-%-caddy')->where('status', 'done')->exists();
            $this->apply($operation, $data);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $terminal = $operation->refresh()->status->terminal();
            $result = Arr::only(ValidatedData::object($data['result'] ?? []), ['instance_id', 'ready', 'branch', 'commit', 'php_version', 'laravel', 'candidate_commit', 'environment_keys', 'vp_environment', 'error_code']);
            if ($data['status'] === 'succeeded') {
                $result['warnings'] = $operation->input['warnings'] ?? [];
            }
            $projected = $this->direct->project($operation, $data, $result);
            if (! $terminal) {
                // An active Instance needs its authoritative Route, so the preview Route serves first.
                $this->completePreviewRoute($operation, $projected, $data);
                $instance = Instance::query()->lockForUpdate()->findOrFail($operation->target_id);
                if ($projected->status === OperationStatus::Succeeded) {
                    $instance->forceFill(['status' => InstanceState::Active, 'provisioning_step' => 'active', 'first_setup_pending' => false,
                        'branch' => $result['branch'], 'starting_commit' => $result['commit'],
                        'selected_php_version' => $result['php_version'], 'source_is_laravel' => $result['laravel'],
                        'clone_candidate_commit' => $result['candidate_commit'], 'environment_owned_keys' => $result['environment_keys'],
                        'vp_environment' => ($result['vp_environment'] ?? null) === null ? null : [...ValidatedData::object($result['vp_environment']), 'status' => 'active', 'checkout_path' => $instance->checkout_path, 'previous' => null],
                        'clone_completed_at' => now(), 'failed_step' => null, 'error_code' => null])->save();
                } elseif ($projected->status->terminal()) {
                    $instance->update(['error_code' => $projected->error_code]);
                }
                $this->completeRuntime($operation, $projected);
            }

            return $projected;
        });
    }

    /**
     * The target's Composer profile, read by the run after its checkout, classified by the rules every other source takes: no
     * composer.json and no entry point is no profile; an entry point without composer.json, a link, or a file larger than the one
     * range the run reads is refused.
     *
     * @param  array<string,mixed>  $profile
     */
    private function profile(Operation $operation, array $profile): DevelopmentSourceProfile
    {
        $plan = ValidatedData::object($operation->input['direct_provisioning']);
        $composer = ValidatedData::object($profile['composer'] ?? null);
        $entry = ValidatedData::object($profile['entry'] ?? null);
        $unsafe = static fn (): RuntimeConvergenceException => new RuntimeConvergenceException(step: 'source-classification',
            errorCode: 'app-dev.source_metadata_unsafe', message: 'The cloned source metadata is unsafe.');
        if (($plan['skip_profile'] ?? false) === true) {
            return new DevelopmentSourceProfile(null, false);
        }
        $entryKind = match (true) {
            ($entry['state'] ?? null) === 'absent' => 'absent',
            ($entry['type'] ?? null) === 'file' => 'regular',
            default => 'unsafe',
        };
        if (($composer['state'] ?? null) === 'absent') {
            return $entryKind === 'absent' ? new DevelopmentSourceProfile(null, false) : throw $unsafe();
        }
        $json = is_string($composer['base64'] ?? null) ? base64_decode($composer['base64'], true) : false;
        if (($composer['type'] ?? null) !== 'file' || $json === false || ! is_int($composer['size'] ?? null) || $composer['size'] !== strlen($json)) {
            throw $unsafe();
        }

        return app(ComposerSourceClassifier::class)->classify($json, ProjectType::from(ValidatedData::string($plan['project_type'])), $entryKind);
    }

    /** The preview Route serves once the clone succeeds, as route.create records it; a failure stays on the pending Route. */
    /** @param array<string,mixed> $data */
    private function completePreviewRoute(Operation $operation, Operation $projected, array $data = []): void
    {
        $route = $operation->input['route_id'] ?? null;
        if (! is_int($route) || ! $projected->status->terminal()) {
            return;
        }
        // A site an earlier attempt or this one wrote stays recorded as published on the pending Route, whatever ended this
        // attempt, so that destroying the Route withdraws it (admission cleared the record for this attempt's republication).
        $published = ($data['preview_published'] ?? false) === true || ($operation->input['preview_was_published'] ?? false) === true;
        if ($projected->status === OperationStatus::Cancelled) {
            if ($published) {
                Route::query()->whereKey($route)->update(['sites_published' => true]);
            }

            return;
        }
        Route::query()->whereKey($route)->update($projected->status === OperationStatus::Succeeded
            ? ['status' => RouteStatus::Active, 'sites_published' => true, 'replacement_step' => null, 'failed_step' => null, 'error_code' => null]
            : ['failed_step' => 'instance-clone', 'error_code' => $projected->error_code, ...($published ? ['sites_published' => true] : [])]);
    }

    /** The Schedule install view of this clone: its admitted Schedule members under the shared members key. */
    private static function schedules(Operation $operation): Operation
    {
        $view = $operation->replicate();
        $view->id = $operation->id;
        $view->input = ['members' => $operation->input['schedule_members'] ?? []];

        return $view;
    }

    /** Process and Schedule records follow the clone's terminal status, as their own install kinds record them. */
    private function completeRuntime(Operation $operation, Operation $projected): void
    {
        if (! $projected->status->terminal() || $projected->status === OperationStatus::Cancelled) {
            return;
        }
        app(ProcessInstanceOperation::class)->completeMembers($operation, $projected->status, $projected->error_code, $projected->result ?? []);
        $outcome = match ($projected->status) {
            OperationStatus::Succeeded => OperationOutcome::succeeded(['ready' => true]),
            OperationStatus::Failed => OperationOutcome::failed((string) $projected->error_code, $projected->result ?? []),
            default => OperationOutcome::interrupted($projected->error_code, $projected->result ?? []),
        };
        $view = self::schedules($operation);
        foreach (ScheduleInstanceOperation::members($view) as $member) {
            app(ScheduleOperationCompletion::class)->complete(ScheduleInstanceOperation::member($view, $member), $outcome);
        }
    }
}

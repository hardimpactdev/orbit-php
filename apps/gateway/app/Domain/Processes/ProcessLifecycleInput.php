<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Routes\NativeCaddyPublicationInput;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;

/** Public direct lifecycle intent and environment-only native execution copies. */
final readonly class ProcessLifecycleInput
{
    public function __construct(private ProcessOperationSecrets $secrets, private SwampCommandStep $steps) {}

    /** @return array{intent:array<string,mixed>,execution_secrets:array<string,array{vault:string,key:string}>} */
    public function forOperation(Operation $operation): array
    {
        return $this->build($operation, str_replace('.', '-', $operation->kind).'-operation-'.$operation->id);
    }

    /** @param array{id:int,input:array<string,mixed>} $member
     * @return array{kind:string,intent:array<string,mixed>,execution_secrets:array<string,array{vault:string,key:string}>}
     */
    public function forInstanceMember(Operation $parent, array $member): array
    {
        $process = Process::query()->findOrFail($member['id']);
        $instance = Instance::query()->whereKey($parent->target_id)->where('node_id', $parent->node_id)->first();
        if (! in_array($parent->kind, ['process.install_instance_definitions', 'instance.create', 'instance.clone', 'instance.register'], true)
            || $parent->target_type !== 'instance' || $parent->target_id !== ($parent->input['instance_id'] ?? null)
            || $instance === null || ! Instance::isMorphType($process->owner_type) || $process->owner_id !== $instance->id) {
            throw new ResourceOperationException('operation.execution_forbidden', 'The runtime member belongs to another owner.', 422);
        }

        $view = ProcessInstanceOperation::member($parent, $member);

        return ['kind' => $view->kind, ...$this->build($view, 'process-instance-operation-'.$parent->id.'-member-'.$member['id'])];
    }

    /** @return array{intent:array<string,mixed>,execution_secrets:array<string,array{vault:string,key:string}>} */
    private function build(Operation $operation, string $environmentKey): array
    {
        $input = $operation->input;
        $node = Node::query()->findOrFail($operation->node_id);
        if ($operation->target_type !== 'process' || $operation->target_id !== ($input['process_id'] ?? null)) {
            throw new ResourceOperationException('operation.execution_forbidden', 'The Process intent does not match its target.', 422);
        }
        $process = Process::query()->findOrFail($operation->target_id);
        if (Instance::isMorphType($process->owner_type)) {
            $owner = Instance::query()->findOrFail($process->owner_id);
            $selected = ProductionContainerRelease::target($owner);
            if (($selected !== null || isset(ValidatedData::object($input['container'] ?? [])['release'])) && ($input['container'] ?? null) !== $selected) {
                throw new ResourceOperationException('operation.execution_forbidden', 'This Process Operation belongs to a different serving release.', 409);
            }
        }
        $material = in_array($operation->kind, ['process.create', 'process.update'], true)
            ? ValidatedData::object($this->secrets->resolve($operation, $operation->target_id, '', 'installation')->value) : null;

        return $this->forRenderedInstallation($input, $material, $node, $environmentKey);
    }

    /** The owning parent validates its frozen placement before rendering these bytes.
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>|null  $material
     * @return array{intent:array<string,mixed>,execution_secrets:array<string,array{vault:string,key:string}>}
     */
    public function forRenderedInstallation(array $input, ?array $material, Node $node, string $environmentKey): array
    {
        $processId = ValidatedData::integer($input['process_id']);
        $control = Arr::only($input, ['process_id', 'runtime', 'name', 'image', 'on_demand', 'directory', 'vite']);
        $intent = ['control' => $control, 'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($node)];
        if (isset($input['container'])) {
            $intent['container'] = $input['container'];
        }
        $copies = [];
        if ($material !== null) {
            $installation = Arr::only($input, ['process_id', 'runtime', 'name', 'desired', 'on_demand', 'directory', 'content_hash', 'activation_pending', 'spec', 'account_user', 'required_mount_paths']);
            $definition = $input['runtime'] === 'docker' ? ValidatedData::object($material['definition']) : [];
            $environment = $input['runtime'] === 'systemd'
                ? ValidatedData::string($material['environment'])
                : $this->dockerEnvironment(ValidatedData::object((array) Arr::pull($definition, 'environment')));
            $installation['retired'] = isset($input['retired_runtime'])
                ? ['runtime' => $input['retired_runtime'], 'name' => $input['retired_name']] : null;
            if ($input['runtime'] === 'systemd') {
                $installation['unit'] = $material['content'];
                $installation['has_environment'] = $environment !== '# Orbit Process '.$processId."\n";
            } else {
                $installation['definition'] = $definition;
                $installation['has_environment'] = $environment !== '';
            }
            $installation['environment_path'] = match (true) {
                $input['runtime'] === 'systemd' => ValidatedData::string($material['environment_path']),
                ($input['keyed_runtime_digest'] ?? false) === true => ProcessRuntimeDigest::environmentPath($processId, $environment),
                default => '/etc/orbit/processes/'.$processId.'/'.hash('sha256', $environment).'.env',
            };
            $intent['installation'] = $installation;
            $paths = ValidatedData::stringList($installation['required_mount_paths'] ?? []);
            $intent['mounts'] = [];
            foreach ($paths === [] ? ['/'] : $paths as $index => $path) {
                $intent['mounts'][] = ['index' => $index, 'path' => $path];
            }
            if ($installation['has_environment']) {
                $copies['environment'] = $this->steps->executionCopy('orbit-control-inputs', $environmentKey, $environment);
            }
        }
        if (isset($input['vite_plan'])) {
            $intent['vite_plan'] = $input['vite_plan'];
            $intent['caddy_publication'] = app(NativeCaddyPublicationInput::class)->forNode($node);
        }

        return ['intent' => $intent, 'execution_secrets' => $copies];
    }

    /** Docker env files preserve single-line values without shell expansion.
     * @param  array<string, mixed>  $environment
     */
    public function dockerEnvironment(array $environment): string
    {
        $lines = [];
        foreach ($environment as $name => $value) {
            $lines[] = $name.'='.ValidatedData::string($value);
        }

        return $lines === [] ? '' : implode("\n", $lines)."\n";
    }
}

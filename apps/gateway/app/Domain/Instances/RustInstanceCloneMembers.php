<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Instances\InstantiateProjectRuntimeDefinitionsAction;
use App\Domain\Engine\MachineBus;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessOperationSecrets;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\ProjectDefinitions\DefinitionEnvironment;
use App\Domain\Schedules\ScheduleInstallUnits;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Process;
use App\Models\ProcessDefinition;
use App\Support\ValidatedData;

/** Captures the covered clone members and binds their rendered bytes without storing them in the Operation. */
final readonly class RustInstanceCloneMembers
{
    public function __construct(private MachineBus $bus, private ProcessTargetResolver $targets, private ProcessOperationSecrets $secrets,
        private InstantiateProjectRuntimeDefinitionsAction $definitions, private ProcessOperationAdmission $admission) {}

    /** @param array<string,mixed> $input
     * @return array<string,array{units:array<string,array{name:string}>}>|null
     */
    public function capture(array $input): ?array
    {
        $members = [];
        foreach ($this->members($input, 'members') as $member) {
            $process = ValidatedData::object($member['input']);
            if (($process['runtime'] ?? null) !== ProcessRuntime::Systemd->value || ($process['variant'] ?? null) !== ProcessRuntime::Systemd->value
                || ($process['desired'] ?? null) !== 'stopped' || isset($process['account_user'])
                || isset($process['container']) || isset($process['retired_runtime'])) {
                return null;
            }
            $id = ValidatedData::integer($member['id']);
            $members['process-'.$id] = ['units' => ['service' => ['name' => ValidatedData::string($process['name'])]]];
        }
        foreach ($this->members($input, 'schedule_members') as $member) {
            $schedule = ValidatedData::object($member['input']);
            if (isset($schedule['container']) || isset($schedule['production_control']) || ($schedule['desired'] ?? null) !== 'disabled'
                || ScheduleTrigger::forCalendar(ValidatedData::string($schedule['calendar'])) !== ScheduleTrigger::Node
                || ScheduleInstallUnits::render($schedule) === null) {
                return null;
            }
            $id = ValidatedData::string($member['id']);
            $members['schedule-'.$id] = ['units' => ['service' => ['name' => 'orbit-schedule-'.$id.'.service'],
                'timer' => ['name' => 'orbit-schedule-'.$id.'.timer']]];
        }

        return $members;
    }

    /** Refresh a failed systemd member from the current Project definition under the clone's admission transaction.
     * Its name and ID still identify the unit left by the failed clone. A change of placement or runtime is a different operation.
     *
     * @param  array<string,mixed>  $input
     * @return array<string,mixed>
     */
    public function refreshProcesses(Instance $target, array $input): array
    {
        $placement = null;
        $members = [];
        foreach ($this->members($input, 'members') as $member) {
            $process = $this->process($target, ValidatedData::integer($member['id']));
            if ($process->status === LifecycleStatus::Failed && $process->source_definition_id !== null) {
                $definition = ProcessDefinition::query()->where('project_id', $target->project_id)->lockForUpdate()->find($process->source_definition_id);
                if ($definition !== null && ($definition->spec['runtime'] ?? null) === ProcessRuntime::Systemd->value
                    && ! isset($definition->spec['preset'])
                    && in_array(DefinitionEnvironment::Production->value, $definition->environments, true)) {
                    $placement ??= $this->targets->forPreparation($target);
                    $process->update($this->definitions->attributesForDefinition($target, $definition, $placement));
                    $member['input'] = $this->admission->inputForTarget($process, 'create', $placement);
                }
            }
            $members[] = $member;
        }
        $input['members'] = $members;

        return $input;
    }

    /** @param array<string,mixed> $plan
     * @return array<string,mixed>
     */
    public function bind(Operation $operation, Instance $target, array $plan): array
    {
        $members = ValidatedData::object($plan['members'] ?? []);
        $placement = null;
        foreach ($this->members($operation->input, 'members') as $member) {
            $id = ValidatedData::integer($member['id']);
            $process = $this->process($target, $id);
            $input = ValidatedData::object($member['input']);
            $placement ??= $this->targets->forPreparation($target);
            $material = ValidatedData::object($this->secrets->materialFor($process, $placement, $input)->value);
            $environment = ValidatedData::string($material['environment']);
            $key = 'process-'.$id;
            $members[$key]['units']['service']['sha256'] = $this->bus->putContent($target->node_id, ValidatedData::string($material['content']))['sha256'];
            if ($environment !== '# Orbit Process '.$id."\n") {
                $members[$key]['environment'] = ['path' => ProcessRuntimeDigest::environmentPath($id, $environment),
                    'sha256' => $this->bus->putContent($target->node_id, $environment)['sha256']];
            }
        }
        foreach ($this->members($operation->input, 'schedule_members') as $member) {
            $key = 'schedule-'.ValidatedData::string($member['id']);
            $units = ScheduleInstallUnits::render(ValidatedData::object($member['input'])) ?? throw self::invalid();
            foreach ($units as $part => $unit) {
                $members[$key]['units'][$part]['sha256'] = $this->bus->putContent($target->node_id, $unit)['sha256'];
            }
        }

        return $members;
    }

    private function process(Instance $target, int $id): Process
    {
        return Process::query()->whereIn('owner_type', Instance::morphTypes())->where('owner_id', $target->id)
            ->whereNotNull('source_definition_id')->find($id) ?? throw self::invalid();
    }

    /** @param array<string,mixed> $input
     * @return list<array<string,mixed>>
     */
    private function members(array $input, string $key): array
    {
        $members = $input[$key] ?? [];
        if (! is_array($members) || ! array_is_list($members)) {
            throw self::invalid();
        }

        return array_map(ValidatedData::object(...), $members);
    }

    private static function invalid(): ResourceOperationException
    {
        return new ResourceOperationException('instance.clone_worker_unavailable', 'The Gateway could not bind the clone members.', 503);
    }
}

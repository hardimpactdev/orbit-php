<?php

declare(strict_types=1);

namespace App\Domain\DatabaseServers;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseExecutionIntent;
use App\Models\Operation;
use App\Support\ValidatedData;

/** Settles Swamp writes that were already bound when executor writes took over. */
final readonly class DatabaseWriteProjection implements DirectOperationProjection
{
    public function input(Operation $operation): array
    {
        throw new ResourceOperationException('operation.kind_unavailable', 'Legacy database writes can only settle.', 503);
    }

    /** The native result decides: a failed client is database.query_failed; its last line is the affected row count. */
    public function apply(Operation $operation, array $data): Operation
    {
        $result = ['error_code' => 'database.query_failed'];
        if (($data['status'] ?? null) === 'failed') {
            $data = [...$data, 'error_code' => 'database.query_failed'];
        } elseif (($data['status'] ?? null) === 'succeeded') {
            $command = $this->intent($operation)->payload['commands']['database-apply']['input'];
            $captured = ValidatedData::object($data['result'] ?? []);
            $output = ValidatedData::nullableString($captured['output'] ?? $captured['local_output'] ?? null) ?? '';
            try {
                $result = DatabaseRead::written(DatabaseDriver::from(ValidatedData::string($operation->input['driver'])), $output,
                    ValidatedData::string($command['null']));
            } catch (ResourceOperationException) {
                $data = [...$data, 'status' => 'failed', 'error_code' => 'database.write_outcome_unknown',
                    'failure' => ['failed_step' => 'Run the statement', 'stderr_recorded' => true]];
                $result = ['error_code' => 'database.write_outcome_unknown'];
            }
        }

        return app(DirectOperation::class)->project($operation, $data, $result);
    }

    private function intent(Operation $operation): DatabaseExecutionIntent
    {
        $id = app(DatabaseIntentSource::class)->ownerId($operation);
        if ($operation->kind !== 'database.write' || $operation->target_type !== 'database_connection' || $id === null) {
            throw new ResourceOperationException('database.write_intent_invalid', 'The write does not match its admitted Connection and Node.', 422);
        }

        return DatabaseExecutionIntent::recorded($id);
    }
}

<?php

declare(strict_types=1);

use App\Domain\Metrics\MetricsRoleProjection;

return ['metrics.enable' => [
    'workflow' => 'operation-metrics-enable',
    'projection' => MetricsRoleProjection::class,
    'workflow_inputs' => true,
    'terminal_result' => ['job' => 'role', 'step' => 'Publish metrics.orbit', 'native' => true],
    'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^metrics-role-operation-[1-9][0-9]*$']],
], 'metrics.disable' => [
    'workflow' => 'operation-metrics-disable',
    'projection' => MetricsRoleProjection::class,
    'workflow_inputs' => true,
    'terminal_result' => ['job' => 'role', 'step' => 'Check it is gone', 'native' => true],
]];

<?php

declare(strict_types=1);

use App\Domain\DatabaseServers\DatabaseDestroyRun;
use App\Domain\Instances\Deployment\InstanceDeployProjection;
use App\Domain\Instances\Deployment\InstanceRollbackProjection;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\DevelopmentInstanceCreateProjection;
use App\Domain\Instances\DevelopmentInstanceDestroyProjection;
use App\Domain\Instances\Environment\ContainerConnectionEnvironment;
use App\Domain\Instances\InstanceCloneProjection;
use App\Domain\Instances\InstanceCompleteProjection;
use App\Domain\Instances\InstanceGitHubReadTokens;
use App\Domain\Instances\InstanceRegisterResult;
use App\Domain\Instances\InstanceRestoreProjection;
use App\Domain\Instances\InstanceUnregisterProjection;
use App\Domain\Instances\NativeInstanceTransferProjection;
use App\Domain\Instances\NodeServiceTargetOperation;
use App\Domain\Instances\PhpSymbolIndexRefresh;
use App\Domain\Instances\StepLists\InstanceSetupProjection;
use App\Domain\Processes\RustProcessInstallMember;
use App\Domain\Proof\ProofSeedCopyProjection;

return [
    // The PHP symbol index of a running Laravel default and its seed, without a deployment's checkout or clean.
    'instance.php_index' => ['workflow' => 'operation-instance-php-index', 'workflow_inputs' => true,
        'projection' => PhpSymbolIndexRefresh::class,
        'terminal_result' => ['job' => 'index', 'step' => 'result']],
    // The end check is the Route create child; the journal clear after it fails the run too.
    'instance.restore' => ['workflow' => 'operation-instance-restore', 'workflow_inputs' => true,
        'projection' => InstanceRestoreProjection::class,
        'terminal_result' => ['job' => 'restore', 'step' => 'Republish the Route', 'native' => true],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => InstanceRestoreProjection::ExecutionCopy],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$']]],
    'instance.node_service_detach' => ['workflow' => 'operation-instance-node-service', 'workflow_inputs' => true,
        'projection' => NodeServiceTargetOperation::class, 'terminal_result' => ['job' => 'node-service', 'step' => 'result']],
    'instance.transfer' => ['workflow' => 'operation-instance-transfer', 'workflow_inputs' => true,
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(forward|restore)-route_material_[0-9]+$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^process-parent-operation-[1-9][0-9]*-node-[1-9][0-9]*-member-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-transfer-environment-[1-9][0-9]*$']],
        // Retire ends a moved transfer and Discard a restored one; the Route children's results say which happened.
        'terminal_result' => ['job' => 'transfer', 'step' => 'Retire the source', 'alternatives' => ['Discard the destination'], 'native' => true,
            'captures' => ['forward' => ['job' => 'transfer', 'step' => 'Publish the Route', 'field' => 'result'],
                'restore' => ['job' => 'transfer', 'step' => 'Restore the Route', 'field' => 'result']]],
        'projection' => NativeInstanceTransferProjection::class],
    'instance.clone' => ['workflow' => 'operation-instance-clone', 'workflow_inputs' => true,
        'github_token_issuer' => InstanceGitHubReadTokens::class,
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-git-(?:operation|credential)-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-clone-environment-operation-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-forward-route_material_[0-9]+$']],
        'terminal_result' => ['job' => 'clone', 'step' => 'Report the result'], 'projection' => InstanceCloneProjection::class],
    'instance.create' => ['workflow' => 'operation-instance-create', 'workflow_inputs' => true,
        'projection' => DevelopmentInstanceCreateProjection::class,
        'terminal_result' => ['job' => 'create', 'step' => 'finish', 'fallback' => 'clone-register'],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^(?:instance-git-(?:operation|credential)-[1-9][0-9]*|instance-create-environment-(?:input|testing)-[1-9][0-9]*|instance-create-(?:model|processes|clone|stage|launch|redact-token|redact-model)-[1-9][0-9]*)$'], ['vault' => 'orbit-control-inputs', 'key_pattern' => '^process-instance-operation-[1-9][0-9]*-member-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^nckrtl-instance-t3-[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}-register-session-(?:gateway|swamp)-[1-9][0-9]*-token$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$'],
            // A container default runs the Project's development deploy steps, each from its own copy.
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^development-deploy-operation-[1-9][0-9]*-step-(?:[0-9]|[12][0-9]|3[01])$'],
            // The owned server database: the same copies as database:create.
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^database-create-intent-[1-9][0-9]*$'], ['vault' => 'orbit-control-inputs', 'key_pattern' => '^database-create-owner-[1-9][0-9]*$'],
            // A nested-fleet container's Club key (NestedFleetClubKey).
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^nested-fleet-club-api-key$']]],
    // A clone's completion (docs/reference/development-containers.md#complete-a-clone): `finish` maps every step to the receipt.
    'instance.complete' => ['workflow' => 'operation-instance-complete', 'workflow_inputs' => true,
        'projection' => InstanceCompleteProjection::class,
        'terminal_result' => ['job' => 'result', 'step' => 'finish'],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-complete-processes-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$'],
            // The owned server database and Valkey user: the same copies as database:create.
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^database-create-intent-[1-9][0-9]*$'], ['vault' => 'orbit-control-inputs', 'key_pattern' => '^database-create-owner-[1-9][0-9]*$']]],
    // env:sync on a container: only the attached connections' keys, in place, from the same vault key family as the host sync.
    'instance.connection_environment' => ['workflow' => 'operation-instance-connection-environment', 'workflow_inputs' => true,
        'projection' => ContainerConnectionEnvironment::class, 'terminal_result' => ['job' => 'environment', 'step' => 'result'],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-environment-(?:testing-)?[1-9][0-9]*$']]],
    'instance.register' => ['workflow' => 'operation-instance-register', 'workflow_inputs' => true, 'projection' => InstanceRegisterResult::class,
        'alternate_workflows' => [RustProcessInstallMember::Workflow],
        'terminal_result' => ['job' => 'register', 'step' => 'Create the Route', 'alternatives' => ['Protect the .env', 'Run Project setup steps-0', 'Create, start Processes-0'], 'native' => true],
        'execution_copies' => [
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^process-instance-operation-[1-9][0-9]*-member-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$'],
        ]],
    'instance.destroy' => ['workflow' => 'operation-instance-destroy', 'workflow_inputs' => true,
        'projection' => DevelopmentInstanceDestroyProjection::class,
        // The Route child allows its own step failures; its ready result says whether the withdrawal held.
        'terminal_result' => ['job' => 'destroy', 'step' => 'Check it is gone', 'alternatives' => ['Read container removal'], 'native' => true,
            'captures' => ['withdrawal' => ['job' => 'destroy', 'step' => 'Withdraw the Route', 'field' => 'result'],
                'route_hold_release' => ['job' => 'destroy', 'step' => 'Release the Route Nodes', 'field' => 'stdout']]],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-git-(?:operation|credential)-[1-9][0-9]*$'], ['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$'], DatabaseDestroyRun::OWNED_EXECUTION_COPY]],
    // Orbit forgets a host checkout and keeps its folder: destroy's Route, Process and hibernation steps, then destroy's record projection.
    'instance.unregister' => ['workflow' => 'operation-instance-unregister', 'workflow_inputs' => true,
        'projection' => InstanceUnregisterProjection::class,
        'terminal_result' => ['job' => 'unregister', 'step' => 'Check units gone', 'native' => true,
            'captures' => ['withdrawal' => ['job' => 'unregister', 'step' => 'Withdraw the Route', 'field' => 'result'],
                'route_hold_release' => ['job' => 'unregister', 'step' => 'Release the Route Nodes', 'field' => 'stdout']]],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^route-[a-f0-9]{16}-(?:forward|restore)-route_material_[0-9]+$']]],
    'instance.deploy' => [
        'workflow' => 'operation-instance-deploy-direct', 'alternate_workflows' => ['production-release'],
        'alternate_results' => [ProductionContainerRelease::Workflow => ProductionContainerRelease::Terminal],
        // Development ends with the checkout's end check, a container default with "Finish the container", whose last phase is its
        // check, and production with the deployment's; the Vite+ runtime the steps ran under comes as one capture. Every step runs on
        // Node 209 over official SSH.
        'terminal_result' => ['job' => 'deploy', 'step' => 'Check the checkout', 'alternatives' => ['Check the deployment', 'Finish the container'], 'native' => true,
            'captures' => ['vp_runtime' => ['job' => 'dev-vp-workspaces', 'step' => 'dev-vp-requirements', 'field' => 'runtime'],
                'php_runtime' => ['job' => 'deploy', 'step' => 'Check PHP runtime', 'field' => 'status']]],
        'workflow_inputs' => true,
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^production-release-operation-[1-9][0-9]*$'], ['vault' => 'orbit-control-inputs', 'key_pattern' => '^process-parent-operation-[1-9][0-9]*-node-[1-9][0-9]*-member-[1-9][0-9]*$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^development-deploy-operation-[1-9][0-9]*-step-(?:[0-9]|[12][0-9]|3[01])$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^development-deploy-operation-[1-9][0-9]*-(?:credential|processes)$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-deploy-operation-[1-9][0-9]*-step-(?:[0-9]|[12][0-9]|3[01])$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-deploy-operation-[1-9][0-9]*-credential$'],
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^instance-environment-(?:testing-)?[1-9][0-9]*$'],
            // A nested-fleet container's Club key (NestedFleetClubKey).
            ['vault' => 'orbit-control-inputs', 'key_pattern' => '^nested-fleet-club-api-key$']],
        'projection' => InstanceDeployProjection::class,
    ],
    // The link read back after the swap is the end check; every step runs on Node 209 over official SSH.
    'instance.rollback' => ['workflow' => 'operation-instance-rollback', 'alternate_workflows' => ['production-release'],
        'alternate_results' => [ProductionContainerRelease::Workflow => ProductionContainerRelease::Terminal],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^production-release-operation-[1-9][0-9]*$']], 'workflow_inputs' => true,
        'terminal_result' => ['job' => 'rollback', 'step' => 'Check the selection', 'native' => true], 'projection' => InstanceRollbackProjection::class],
    // The seed of the proof default on each other Node that offers proof places (docs/cli/instance/seed-copy.mmd): the result step
    // prints each target's outcome, also after a failed pin or target.
    'instance.seed_copy' => ['workflow' => 'operation-instance-seed-copy', 'workflow_inputs' => true,
        'terminal_result' => ['job' => 'seed-copy', 'step' => 'result'], 'projection' => ProofSeedCopyProjection::class],
    'instance.run_steps' => ['workflow' => 'operation-instance-setup-direct', 'workflow_inputs' => true,
        'terminal_result' => ['job' => 'setup', 'step' => 'Check every step passed', 'native' => true], 'projection' => InstanceSetupProjection::class],
];

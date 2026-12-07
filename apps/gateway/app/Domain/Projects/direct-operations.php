<?php

declare(strict_types=1);

use App\Domain\Projects\ProjectMaintenanceProjection;
use App\Domain\Projects\ProjectPullRequestMergeProjection;
use App\Domain\Tasks\TaskGitHubTokens;

return [
    // project:pr-merge: the same Swamp run as task:pr-merge, for a pull request that no Task group watches.
    'project.pr_merge' => ['workflow' => 'operation-task-pr-merge', 'github_token_issuer' => TaskGitHubTokens::class, 'projection' => ProjectPullRequestMergeProjection::class,
        'workflow_inputs' => true,
        'terminal_result' => ['job' => 'cleanup', 'step' => 'Confirm the merge', 'native' => true, 'captures' => ['pr_receipt' => ['job' => 'merge', 'step' => 'Enqueue or squash on expected head', 'field' => 'stdout']]],
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^pr-merge-write-[a-f0-9-]{36}$']]],
    'project.routine' => ['workflow' => 'project-routine', 'workflow_inputs' => true,
        'terminal_result' => ['job' => 'routine', 'step' => "Select this week's routine", 'native' => true,
            'captures' => ['maintenance' => ['job' => 'routine', 'step' => "Select this week's routine", 'field' => 'result']]],
        'projection' => ProjectMaintenanceProjection::class],
];

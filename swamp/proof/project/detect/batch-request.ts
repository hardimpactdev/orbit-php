// Test support only: the project:maintenance:inspect proof's `detect_plant group` (swamp/proof/runner/steps.py) plants groups for
// Orbit's exact package request of the fixture Project's current inspection, before the Rust port of that request exists.
//
// One JSON document on stdin: {"project": {"id", "repository", "default_branch", "check"}, "source_commit": "<40 hex>",
// "targets": [<the inspection's targets>]}. One JSON line on stdout: the request exactly as the removed Swamp `updates` method built
// it (`git show 637aecbb28:swamp/extensions/behaviors/operations/project-maintenance/inspect.ts`), or null with no target.
// It reuses the kept library: the policy entry (configuredProject) and batchReceipt (key, title, brief and deliverables).
import { configuredProject } from "../../../extensions/behaviors/operations/project-maintenance/metadata.ts";
import {
    batchReceipt,
    FindingsSchema,
} from "../../../extensions/behaviors/_lib/project_schedule.ts";

type Input = {
    project: {
        id: number;
        repository: string;
        default_branch: string;
        check: string;
    };
    source_commit: string;
    targets: unknown[];
};

export async function batchRequest(input: Input) {
    const project = configuredProject(input.project);
    if (input.targets.length === 0) return null;
    // As `updates`: the blocked list is empty (the brief says 0 blocked finding(s)); the key hashes every target field.
    const findings = FindingsSchema.parse({
        schema: 1,
        key: `${project.projectId}-${input.source_commit}`,
        projectId: project.projectId,
        source: input.source_commit,
        sourceCommit: input.source_commit,
        reports: [],
        plans: [],
        targets: input.targets,
        blocked: [],
    });
    const receipt = await batchReceipt(project, findings);
    return {
        action: "create_group",
        project_id: project.projectId,
        key: receipt.key,
        input: receipt.request,
        maintenance: {
            mode: "package",
            project,
            targets: input.targets,
            source_commit: input.source_commit,
        },
    };
}

if (import.meta.main) {
    const text = await new Response(Deno.stdin.readable).text();
    console.log(JSON.stringify(await batchRequest(JSON.parse(text))));
}

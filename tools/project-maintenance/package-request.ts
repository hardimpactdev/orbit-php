/**
 * Prints the package-mode create_group request that a `project:maintenance:inspect --open` run makes for the proof fixture Project
 * 900001, built the way the removed Swamp `updates` method built it (git show 637aecbb28:swamp/extensions/behaviors/operations/
 * project-maintenance/inspect.ts). Its output is apps/gateway/tests/Fixtures/project-maintenance/package-request.json:
 *
 *   deno run --allow-read tools/project-maintenance/package-request.ts > apps/gateway/tests/Fixtures/project-maintenance/package-request.json
 */
import {
    batchReceipt,
    FindingsSchema,
} from "../../swamp/extensions/behaviors/_lib/project_schedule.ts";
import { configuredProject } from "../../swamp/extensions/behaviors/operations/project-maintenance/metadata.ts";
import { TargetsSchema } from "../../swamp/extensions/behaviors/_lib/maintenance/batch.ts";

const commit = "b".repeat(40);
const project = configuredProject({
    id: 900001,
    repository: "https://github.com/orbit--proof/detect-fixture.git",
    default_branch: "main",
    check: "composer check",
});
// One Composer major and one Composer advisory fix, as the inspection of the fixture finds them.
const targets = TargetsSchema.parse([
    {
        path: ".",
        manager: "composer",
        package: "acme/major-lib",
        version: "2.0.0",
        purpose: "major",
        advisories: [],
        advisoryUrls: [],
    },
    {
        path: ".",
        manager: "composer",
        package: "acme/secure-lib",
        version: "1.0.1",
        purpose: "security",
        advisories: ["PKSA-proof-0001"],
        advisoryUrls: ["https://advisories.example.test/PKSA-proof-0001"],
    },
]);
const findings = FindingsSchema.parse({
    schema: 1,
    key: `${project.projectId}-${commit}`,
    projectId: project.projectId,
    source: commit,
    sourceCommit: commit,
    reports: [],
    plans: [],
    targets,
    blocked: [],
});
// The request's title, brief and deliverables (taskDeliverables, private to the library) come from batchReceipt.
const receipt = await batchReceipt(project, findings);
const request = {
    action: "create_group",
    project_id: project.projectId,
    key: receipt.key,
    input: receipt.request,
    maintenance: {
        mode: "package",
        project,
        targets,
        source_commit: commit,
    },
};
console.log(JSON.stringify(request, null, 4));

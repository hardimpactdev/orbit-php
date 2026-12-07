// The differential corpus for the package group request (slice B): every case runs through the TypeScript that built the
// request before (the removed `updates` method of project-maintenance/inspect.ts, over `batchReceipt`), and requests.json
// records the whole request. The Rust test (detect/corpus.rs) builds the same requests and must match. It reads no network:
// the targets come from corpus.json. Regenerate from the repository root:
//
//   deno run -A apps/gateway-rust/src/families/conn_tasks/project/detect/corpus/requests.ts
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { batchReceipt, FindingsSchema } from "../../../../../../../../swamp/extensions/behaviors/_lib/project_schedule.ts";
import { DependencyProjectSchema } from "../../../../../../../../swamp/extensions/behaviors/_lib/dependency_project_schema.ts";
import type { UpdateTarget } from "../../../../../../../../swamp/extensions/behaviors/_lib/maintenance/batch.ts";

const here = dirname(fileURLToPath(import.meta.url));
const corpus = JSON.parse(await Deno.readTextFile(join(here, "corpus.json")));
const policy: unknown[] = JSON.parse(
    await Deno.readTextFile(join(here, "../../../../../../../../swamp/extensions/behaviors/operations/project-maintenance/projects.json")),
);

// The request exactly as the removed `updates` method built it.
async function request(entry: unknown, commit: string, targets: UpdateTarget[]) {
    const project = DependencyProjectSchema.parse(entry);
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
    const receipt = await batchReceipt(project, findings);
    return {
        action: "create_group",
        project_id: project.projectId,
        key: receipt.key,
        input: receipt.request,
        maintenance: { mode: "package", project, targets, source_commit: commit },
    };
}

const js: UpdateTarget[] = [
    { path: ".", manager: "js", package: "@scope/ui", version: "4.0.0", purpose: "major", advisories: [], advisoryUrls: [] },
    { path: "apps/web", manager: "js", package: "left-pad", version: "1.3.0", purpose: "security", advisories: ["GHSA-aaaa-bbbb-cccc"], advisoryUrls: ["https://github.com/advisories/GHSA-aaaa-bbbb-cccc"] },
    { path: "apps/web", manager: "composer", package: "acme/lib", version: "2.0.0", purpose: "major", advisories: [], advisoryUrls: [] },
];
const sets: [string, UpdateTarget[]][] = [
    ["real", corpus.updates.real.targets],
    ["crafted", corpus.updates.crafted.targets],
    ["js-and-nested", js],
    ["one", js.slice(0, 1)],
];
const cases = [];
for (const entry of policy) {
    for (const [name, targets] of sets) {
        if (targets.length === 0) continue;
        for (const commit of ["a".repeat(40), "0123456789abcdef0123456789abcdef01234567"]) {
            cases.push({ name, entry, commit, targets, request: await request(entry, commit, targets) });
        }
    }
}
await Deno.writeTextFile(join(here, "requests.json"), JSON.stringify({ cases }) + "\n");
console.log(`${cases.length} request cases`);

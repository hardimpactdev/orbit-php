import { z } from "npm:zod@4.4.3";
import projects from "./projects.json" with { type: "json" };
import { DependencyProjectSchema } from "../../_lib/dependency_project_schema.ts";
import { repositoryIdentity } from "../../_lib/dependency_results_schema.ts";
import {
    matchesScheduleBrief,
    scheduleKey,
    scheduleReceipt,
} from "../../_lib/project_schedule.ts";

export const Snapshot = z.object({
    id: z.number().int().positive(),
    repository: z.string(),
    default_branch: z.string().min(1),
    check: z.string().min(1),
}).strict();
export const ProjectIntent = z.object({
    project: Snapshot,
    groups: z.array(z.record(z.string(), z.unknown())),
    admitted_at: z.iso.datetime(),
}).strict();
const Public = z.record(z.string(), z.unknown());
type Context = {
    writeResource(spec: string, name: string, value: unknown): Promise<unknown>;
};
const output = async (
    ctx: Pick<Context, "writeResource">,
    value: Record<string, unknown>,
) => ({
    dataHandles: [await ctx.writeResource("public", "output", value)],
});

/** The source-owned policy of one Project, from `projects.json`. Maintenance is opt-in: any other Project is refused by name. */
export function configuredProject(snapshot: z.infer<typeof Snapshot>) {
    const owner = projects.find((project) => project.projectId === snapshot.id);
    if (owner === undefined) {
        throw new Error("project.maintenance_not_configured");
    }
    const project = DependencyProjectSchema.parse(owner);
    if (
        repositoryIdentity(project.repository) !==
            repositoryIdentity(snapshot.repository) ||
        project.defaultBranch !==
            snapshot.default_branch ||
        project.check !== snapshot.check
    ) {
        throw new Error("project_settings_mismatch");
    }
    return project;
}

/** Metadata only: source-owned Project policy and admitted public Gateway state. */
export const behavior = {
    type: "@nckrtl/project-maintenance-input",
    version: "2026.11.06.1",
    resources: {
        public: { schema: Public, lifetime: "infinite", garbageCollection: 1 },
    },
    methods: {
        routine: {
            description:
                "Select this week's routine group from the captured Project and its task groups",
            arguments: ProjectIntent,
            async execute(raw: z.infer<typeof ProjectIntent>, ctx: Context) {
                const args = ProjectIntent.parse(raw);
                const project = configuredProject(args.project);
                const desired = scheduleReceipt(
                    project,
                    "routine",
                    new Date(args.admitted_at),
                );
                const matchesThisSchedule = (
                    group: Record<string, unknown>,
                ) => group.project_id === project.projectId &&
                    matchesScheduleBrief(
                        group.brief,
                        desired.key,
                        String(desired.request.brief),
                    );
                // An earlier attempt needs no record here: the Gateway admits one project.* task at a time and reuses
                // the group whose brief carries this key, so a retry can never create a second group.
                const blocked = args.groups.some((group) =>
                    group.project_id === project.projectId &&
                    !matchesThisSchedule(group) &&
                    (!["completed", "cancelled", "failed"].includes(
                        String(group.status),
                    ) || group.taskable_id != null)
                );
                const completed = args.groups.some((group) =>
                    matchesThisSchedule(group) &&
                    String(group.status) === "completed"
                );
                return await output(ctx, {
                    result: {
                        project_id: project.projectId,
                        key: desired.key,
                        requests: blocked || completed ? [] : [{
                            action: "create_group",
                            project_id: project.projectId,
                            key: desired.key,
                            input: desired.request,
                            maintenance: {
                                mode: "routine",
                                project,
                                targets: [],
                            },
                        }],
                        blocked: blocked ? ["project_has_unfinished_work"] : [],
                    },
                });
            },
        },
        schedule: {
            description:
                "Tick of the hourly schedule: list the Projects this source configures, with the request keys of the fire; the Gateway selects the work from its own state",
            arguments: z.object({}).strict(),
            async execute(
                _args: Record<string, never>,
                ctx: Pick<Context, "writeResource">,
            ) {
                const now = new Date();
                const configured: {
                    id: number;
                    repository: string;
                    default_branch: string;
                    check: string;
                    keys: Record<"routine" | "observe" | "detect", string>;
                }[] = [];
                const skipped: { project_id: number; reason: string }[] = [];
                for (const entry of projects) {
                    try {
                        const project = DependencyProjectSchema.parse(entry);
                        configured.push({
                            id: project.projectId,
                            repository: repositoryIdentity(project.repository),
                            default_branch: project.defaultBranch,
                            check: project.check,
                            keys: {
                                routine: scheduleKey(
                                    project.projectId,
                                    "routine",
                                    now,
                                ),
                                observe: `${project.projectId}-observe-${
                                    now.toISOString().slice(0, 16)
                                }`,
                                detect: scheduleKey(
                                    project.projectId,
                                    "detect",
                                    now,
                                ),
                            },
                        });
                    } catch {
                        skipped.push({
                            project_id: entry.projectId,
                            reason: "project_configuration_unavailable",
                        });
                    }
                }
                return await output(ctx, {
                    result_json: JSON.stringify({
                        projects: configured,
                        skipped,
                    }),
                });
            },
        },
    },
};

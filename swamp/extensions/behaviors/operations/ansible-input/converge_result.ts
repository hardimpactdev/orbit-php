import { z } from "npm:zod@4.4.3";
import { skippable } from "./converge_input.ts";

export const phases = ["input", "agent", "software", "roles", "tools", "network", "check"] as const;
const SafeText = z.string().min(1).max(120).regex(/^[\x20-\x7e]+$/).nullable();
const ReturnCode = z.number().int().min(-2147483648).max(2147483647).refine((rc) => rc !== 0 && rc !== 124);
const Failure = z.object({
    task: SafeText, host: z.enum(["target", "hub"]),
    reason: z.enum(["hidden", "unreachable", "timeout", "assertion", "command_failed", "module_failed"]),
    rc: ReturnCode.optional(),
}).strict().refine((failure) => (failure.reason === "command_failed") === (failure.rc !== undefined) &&
    (failure.reason !== "hidden" || failure.task === null));
// A container without Chromium's trust store and why (docs/reference/development-containers.md#trust): the reasons have fixed shapes,
// so no other text of a container reaches the result.
const BrowserTrust = z.array(z.object({
    container: z.string().regex(/^[a-z0-9-]{1,63}\/[A-Za-z0-9-]{1,63}$/),
    reason: z.string().regex(/^(no agent home|not running|version mismatch: (not installed|unreadable|[0-9A-Za-z.+:~-]{1,64}) != [0-9A-Za-z.+:~-]{1,64}|path refused: \/home\/agent(\/[A-Za-z0-9._-]{1,64}){0,3} is (file|directory|symlink|other|unknown)|store failed: (timeout|exit [0-9]{1,3}|[A-Za-z]{1,40}))$/),
}).strict()).max(1000);
const DeferredRestarts = z.array(z.string().regex(/^[a-z0-9-]{1,63}\/[A-Za-z0-9-]{1,63}$/)).max(1000);
// The public half of the executor's database recipient key, which the agent phase made or read on the Node (docs/reference/executor.md#the-database-recipient-key).
const Recipient = z.string().regex(/^[A-Za-z0-9+/]{43}=$/).nullable();
export const Result = z.object({
    phases: z.array(z.object({ name: z.enum(phases), status: z.enum(["succeeded", "failed", "skipped", "unchanged"]), changed: z.number().int().nonnegative(), elapsed_seconds: z.number().finite().nonnegative() }).strict()).length(7),
    changed: z.number().int().nonnegative(), elapsed_seconds: z.number().finite().nonnegative(), cleanup_complete: z.boolean(),
    tools: z.array(z.object({ id: z.number().int().positive(), status: z.enum(["installed", "failed"]), installed_version: z.string().min(1).max(255).regex(/^[^\x00-\x20\x7f]+$/).nullable() }).strict().refine((tool) => tool.status === "failed" || tool.installed_version !== null)).max(10000),
    // Each apt repository the phase published or removed, as that repository's own add or removal (docs/reference/tools.md#apt-repositories).
    repositories: z.array(z.object({ name: z.string().regex(/^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/).max(63), status: z.enum(["ready", "failed", "removed"]),
        error_code: z.enum(["tool.repository_key_mismatch", "tool.repository_unavailable", "tool.repository_failed", "tool.repository_remove_failed"]).nullable() }).strict()
        .refine((repository) => (repository.status === "failed") === (repository.error_code !== null))).max(1000),
    browser_trust: BrowserTrust,
    conn_server_restart_deferred: DeferredRestarts,
    // Only from an agent phase that ran and passed; the Gateway records it on the Node.
    executor_database_recipient: Recipient.optional(),
    // The same for the executor's transient recipient key (docs/reference/executor.md#the-transient-recipient-key).
    executor_transient_recipient: Recipient.optional(),
    failure: Failure.optional(),
    failed_phase: z.enum(phases).optional(), error_code: z.literal("operation.native_failed").optional(),
    // Each skippable phase's digest; the Gateway records them on the Node after a succeeded converge.
    digests: z.partialRecord(z.enum(skippable), z.string().regex(/^[0-9a-f]{64}$/)),
    // The phases whose digest always moves because code they name above the Ansible bundle cannot be read, and why.
    digests_moving: z.partialRecord(z.enum(skippable), z.string().min(1).max(500)).optional(),
}).strict();
const Digests = z.object({ digests: Result.shape.digests, unchanged: z.array(z.enum(skippable)), moving: Result.shape.digests_moving }).strict();
export const ReportInput = z.object({ folder: z.string().regex(/^\/tmp\/orbit-ansible-[0-9a-f-]{36}$/) }).strict();
const Stats = z.object({ changed: z.number().int().nonnegative(), failures: z.number().int().nonnegative(), unreachable: z.number().int().nonnegative() });
const Report = z.object({ stats: z.record(z.string(), Stats), plays: z.array(z.unknown()).min(1) });
const Timing = z.object({ exit_code: z.number().int(), elapsed_seconds: z.number().finite().nonnegative() }).strict();

export async function toolConvergeResult(folder: string) {
    let tools: z.infer<typeof Result.shape.tools> = [];
    let repositories: z.infer<typeof Result.shape.repositories> = [];
    try {
        tools = await toolObservations(folder);
        repositories = await repositoryObservations(folder);
        const report = Report.parse(JSON.parse(await Deno.readTextFile(`${folder}/tools.json`)));
        const target = report.stats.target;
        const succeeded = target !== undefined && Object.values(report.stats).every((stat) => stat.failures === 0 && stat.unreachable === 0);
        return { changed: target?.changed ?? 0, tools, repositories, succeeded };
    } catch {
        return { changed: 0, tools, repositories, succeeded: false };
    }
}

async function repositoryObservations(folder: string) {
    const repositories = Result.shape.repositories.parse(JSON.parse(await Deno.readTextFile(`${folder}/repositories-result.json`)));
    if (new Set(repositories.map((repository) => repository.name)).size !== repositories.length) throw new Error("Duplicate repository outcomes");
    return repositories;
}

async function toolObservations(folder: string) {
    const tools = Result.shape.tools.parse(JSON.parse(await Deno.readTextFile(`${folder}/tools-result.json`)));
    if (new Set(tools.map((tool) => tool.id)).size !== tools.length) throw new Error("Duplicate Tool observations");
    return tools;
}

const Fields = z.record(z.string(), z.unknown());
const Play = z.object({ tasks: z.array(z.unknown()) });
const Task = z.object({ task: Fields, hosts: z.record(z.string(), Fields) });

// The characters of a converge task name. The static-name test reads both patterns and holds every task name to them.
const TaskName = /^[A-Za-z0-9 ,'+-]{1,120}$/;
const LongToken = /[A-Za-z0-9+-]{16,}/;

/** A name outside the pattern, or with a long token, could be a path or a rendered value: it is withheld. */
function safeText(value: unknown): string | null {
    return typeof value === "string" && TaskName.test(value) && !LongToken.test(value) ? value : null;
}

function hidden(value: Record<string, unknown>): boolean {
    return value.no_log === true || value._ansible_no_log === true || Object.hasOwn(value, "censored") ||
        (Array.isArray(value.results) && value.results.some((item) => {
            const parsed = Fields.safeParse(item);
            return parsed.success && hidden(parsed.data);
        }));
}

function fatalFailure(report: z.infer<typeof Report>): z.infer<typeof Failure> | undefined {
    type Candidate = { order: number; failure: z.infer<typeof Failure> };
    const failed = new Map<string, Candidate>();
    const unreachable = new Map<string, Candidate>();
    const censored = new Map<string, Candidate>();
    let order = 0;
    for (const rawPlay of report.plays) {
        const play = Play.safeParse(rawPlay);
        if (!play.success) continue;
        for (const rawTask of play.data.tasks) {
            const row = Task.safeParse(rawTask);
            if (!row.success) continue;
            for (const alias of ["hub", "target"] as const) {
                const position = order++;
                const stats = report.stats[alias];
                const result = row.data.hosts[alias];
                if (!stats || (stats.failures === 0 && stats.unreachable === 0) || !result) continue;
                const isHidden = hidden(row.data.task) || hidden(result);
                if (isHidden) censored.set(alias, { order: position, failure: { task: null, host: alias, reason: "hidden" } });
                if (result.failed !== true && result.unreachable !== true) continue;
                const rc = ReturnCode.safeParse(result.rc);
                const action = typeof result.action === "string" ? result.action.split(".").at(-1) : undefined;
                const reason = isHidden ? "hidden" : result.unreachable === true ? "unreachable"
                    : result.rc === 124 ? "timeout"
                    : action === "assert" || action === "fail" || Object.hasOwn(result, "assertion") || Object.hasOwn(result, "evaluated_to") ? "assertion"
                    : rc.success ? "command_failed" : "module_failed";
                (result.unreachable === true ? unreachable : failed).set(alias, { order: position, failure: { task: isHidden ? null : safeText(row.data.task.name), host: alias, reason,
                    ...(reason === "command_failed" && rc.success ? { rc: rc.data } : {}) } });
            }
        }
    }
    // A host stops at its fatal task. Earlier ignored/rescued failures do not explain its final stats.
    // An unreachable host ended there: a failed record of that host was ignored or rescued before it.
    return ["hub", "target"].map((host) => (report.stats[host]?.unreachable ?? 0) > 0
        ? unreachable.get(host) ?? censored.get(host) ?? failed.get(host) : failed.get(host) ?? unreachable.get(host) ?? censored.get(host))
        .filter((candidate): candidate is Candidate => candidate !== undefined)
        .sort((a, b) => a.order - b.order)[0]?.failure;
}

/** Private callbacks are untrusted. Export only counts, timing, bounded Tool observations and fixed-shape task failures. */
export async function convergeResult(folder: string) {
    const summaries: z.infer<typeof Result>["phases"] = [];
    let tools: z.infer<typeof Result>["tools"] = [];
    let repositories: z.infer<typeof Result>["repositories"] = [];
    let browserTrust: z.infer<typeof BrowserTrust> = [];
    let deferredRestarts: z.infer<typeof DeferredRestarts> = [];
    let recipient: z.infer<typeof Recipient> | undefined;
    let transientRecipient: z.infer<typeof Recipient> | undefined;
    let failed: typeof phases[number] | undefined;
    let failure: z.infer<typeof Failure> | undefined;
    // Written by the input preparation; without it no phase is unchanged and no digest is recorded.
    let plan: z.infer<typeof Digests> | undefined;
    try {
        plan = Digests.parse(JSON.parse(await Deno.readTextFile(`${folder}/digests.json`)));
    } catch {
        plan = undefined;
    }
    for (const name of phases) {
        let status: "succeeded" | "failed" | "skipped" | "unchanged" = failed ? "skipped" : "failed";
        let changed = 0;
        let elapsed = 0;
        if (!failed && name !== "input" && name !== "check" && plan?.unchanged.includes(name)) {
            // The workflow skipped the phase: its digest equals the Node's record. It ran nothing and read nothing.
            status = "unchanged";
        } else if (!failed) {
            try {
                if (name === "tools") {
                    tools = await toolObservations(folder);
                    repositories = await repositoryObservations(folder);
                }
                const timing = Timing.parse(JSON.parse(await Deno.readTextFile(`${folder}/${name}-meta.json`)));
                elapsed = timing.elapsed_seconds;
                const report = Report.parse(JSON.parse(await Deno.readTextFile(`${folder}/${name}.json`)));
                // Delegating hub work to target would corrupt this metric; the hub is a separate inventory host/play.
                changed = report.stats.target?.changed ?? 0;
                status = timing.exit_code === 0 && report.stats.target !== undefined &&
                        Object.values(report.stats).every((stat) => stat.failures === 0 && stat.unreachable === 0)
                    ? "succeeded" : "failed";
                if (status === "failed") failure = fatalFailure(report);
                if (name === "agent" && status === "succeeded") {
                    const keys = z.object({ executor_database_recipient: Recipient, executor_transient_recipient: Recipient }).strict()
                        .parse(JSON.parse(await Deno.readTextFile(`${folder}/agent-result.json`)));
                    recipient = keys.executor_database_recipient;
                    transientRecipient = keys.executor_transient_recipient;
                }
                if (name === "roles") {
                    const receipt = z.object({ browser_trust: BrowserTrust, conn_server_restart_deferred: DeferredRestarts }).strict()
                        .parse(JSON.parse(await Deno.readTextFile(`${folder}/roles-result.json`)));
                    browserTrust = receipt.browser_trust;
                    deferredRestarts = receipt.conn_server_restart_deferred;
                }
            } catch {
                // A missing, truncated or malformed callback is a phase failure, never a claimed no-op.
                status = "failed";
            }
        }
        if (status === "failed") failed = name;
        summaries.push({ name, status, changed, elapsed_seconds: elapsed });
    }
    return Result.parse({ phases: summaries, changed: summaries.reduce((sum, phase) => sum + phase.changed, 0),
        elapsed_seconds: summaries.reduce((sum, phase) => sum + phase.elapsed_seconds, 0), tools, repositories, browser_trust: browserTrust, conn_server_restart_deferred: deferredRestarts, cleanup_complete: false,
        digests: plan?.digests ?? {},
        ...(plan?.moving ? { digests_moving: plan.moving } : {}),
        ...(recipient !== undefined ? { executor_database_recipient: recipient } : {}),
        ...(transientRecipient !== undefined ? { executor_transient_recipient: transientRecipient } : {}),
        ...(failure ? { failure } : {}),
        ...(failed ? { failed_phase: failed, error_code: "operation.native_failed" } : {}) });
}

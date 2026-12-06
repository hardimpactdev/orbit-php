import { z } from "npm:zod@4.4.3";
import { redactText } from "../../_lib/public_output.ts";

/** One part of `bin/task-check` as its delivery receipt names it (docs/reference/tasks.md#handoffs). */
export const CheckPart = z.object({
    name: z.string().min(1).max(200),
    result: z.enum(["passed", "FAILED", "skipped", "not selected"]),
    seconds: z.number().nonnegative(),
}).strict();
/**
 * A part table as every reader keeps it: a non-empty list of valid parts, each name redacted, and valid again after redaction, so a
 * name that redaction empties is no table. Null for anything else.
 */
export function checkParts(value: unknown) {
    const parts = z.array(CheckPart).min(1).safeParse(value);
    if (!parts.success) return null;
    const redacted = z.array(CheckPart).safeParse(parts.data.map((part) => ({ ...part, name: redactText(part.name) })));
    return redacted.success ? redacted.data : null;
}

const Hash = z.string().regex(/^[0-9a-f]{40}([0-9a-f]{24})?$/);
const Digest = z.string().regex(/^[0-9a-f]{64}$/);
const Identity = z.object({
    root_device: z.number().int(),
    root_inode: z.number().int(),
    git_device: z.number().int(),
    git_inode: z.number().int(),
    branch: z.string(),
});
const Phase = z.enum([
    "preflight",
    "before",
    "after",
    "receipt",
    "export",
    "discard",
    "scan",
    "base",
    "base-cleanup",
]);
const Snapshot = z.object({
    runtime: z.object({ project: z.string(), name: z.string() }),
    snapshot_id: z.string().uuid(),
    checkout_fingerprint: Identity,
    head: Hash,
    tree: Hash,
    index_tree: Hash,
    index_sha256: Digest,
    digest: Digest,
    before_digest: Digest.optional(),
    changed: z.literal(false),
});
const Evidence = z.union([
    // The copy check adds a fixed reason to its refusal; it names no value.
    z.object({
        error_code: z.string().regex(/^tasks\.[a-z_]+$/),
        reason: z.string().regex(/^[A-Za-z0-9 ._-]{1,100}$/).optional(),
        // A refusal that carries a part table keeps it, redacted.
        parts: z.unknown().optional(),
    }),
    Snapshot,
    z.object({
        checkout_fingerprint: Identity,
        head: Hash,
        branch: z.string(),
        changed: z.literal(false),
    }),
    z.object({
        receipt: z.record(z.string(), z.unknown()),
        bytes: z.number().int().max(65536),
        changed: z.literal(false),
    }),
    z.object({ discarded: z.literal(true), changed: z.literal(false) }),
    z.object({
        head: Hash,
        tree: Hash,
        guest_bundle: z.string(),
        sha256: Digest,
        node_scratch: z.string().startsWith("/var/tmp/orbit-task-export-"),
        bundle: z.string().startsWith("/var/tmp/orbit-task-export-"),
        changed: z.literal(false),
    }),
    // An empty publication uses the fetched start on the worker.
    z.object({ head: Hash, tree: Hash, changed: z.literal(false) }).strict(),
    // A publication's export: the bundle sits in the publication scratch on the worker, none on the Node.
    z.object({
        head: Hash,
        tree: Hash,
        guest_bundle: z.string(),
        sha256: Digest,
        bundle: z.string().regex(/^\/tmp\/orbit-task-publish-[A-Za-z0-9]+\/candidate\.bundle$/),
        changed: z.literal(false),
    }).strict(),
    // task:sync of a copy: the default head now in refs/remotes/origin/<default>, and how far the branch is behind it.
    z.object({
        default_branch: z.string().min(1),
        default_commit: Hash,
        branch: z.string().min(1),
        branch_commit: Hash,
        behind_by: z.number().int().min(0),
        start: Hash.nullable(),
        bundled: z.boolean(),
        changed: z.boolean(),
        // The one content read (docs/reference/tasks.md#published-work-of-a-copy): what of the copy is not on the default head.
        work: z.object({
            state: z.enum(["clean", "dirty"]),
            head: Hash,
            default_commit: Hash,
            empty: z.boolean(),
            paths: z.object({
                count: z.number().int().min(0),
                names: z.array(z.string()).max(5),
            }).strict(),
            uncommitted: z.number().int().min(0),
            untracked: z.number().int().min(0),
            stashes: z.number().int().min(0),
            approved_held: z.boolean().nullable(),
        }).strict(),
    }).strict(),
    z.object({ cleaned: z.literal(true), changed: z.literal(false) })
        .strict(),
    // The copy check of a publication: paths, line numbers and secret names, never a value; the publish reads it.
    z.object({
        scan: z.object({
            secrets: z.array(z.object({
                path: z.string(),
                line: z.number().int().min(1).optional(),
                secret: z.string().min(1),
            }).strict()).max(20),
            secrets_more: z.number().int().min(0),
            sources: z.array(z.string()),
            values: z.number().int().min(0),
            short_skipped: z.record(z.string(), z.number().int().min(0)),
            objects: z.number().int().min(0),
            objects_sha256: Digest,
            seconds: z.number().min(0),
        }).strict(),
        changed: z.literal(false),
    }).strict(),
]);
const Result = z.object({ phase: Phase, evidence: Evidence });
const Args = z.object({
    folder: z.string().regex(/^\/tmp\/orbit-ansible-[0-9a-f-]{36}$/),
    phase: Phase,
});
type Context = {
    writeResource(spec: string, name: string, value: unknown): Promise<unknown>;
};

// Core command/shell cannot turn the private JSON file into typed child evidence.
// All machine work stays in Ansible; this method only bounds and validates its result.
/**
 * The evidence with its part table redacted before it is first stored (docs/reference/tasks.md#the-delivery-gate). A table that is
 * not one, also after redaction, is dropped.
 */
function redactedParts(evidence: z.infer<typeof Evidence>): z.infer<typeof Evidence> {
    if (!("parts" in evidence) || evidence.parts === undefined) return evidence;
    const { parts, ...rest } = evidence;
    const table = checkParts(parts);
    return table === null ? rest : { ...rest, parts: table };
}

export const behavior = {
    type: "@nckrtl/task-instance-workspace",
    version: "2026.11.16.1",
    resources: {
        result: { schema: Result, lifetime: "1d", garbageCollection: 10 },
    },
    methods: {
        result: {
            description:
                "Read bounded, typed evidence from one workspace phase",
            arguments: Args,
            async execute(args: z.infer<typeof Args>, ctx: Context) {
                const file = await Deno.open(args.folder + "/result.json", {
                    read: true,
                });
                const bytes = new Uint8Array(524289);
                let length = 0;
                try {
                    while (length < bytes.length) {
                        const count = await file.read(bytes.subarray(length));
                        if (count === null) break;
                        length += count;
                    }
                } finally {
                    file.close();
                }
                if (length > 524288) {
                    throw new Error("tasks.workspace_phase_failed");
                }
                const evidence = Evidence.parse(
                    JSON.parse(
                        new TextDecoder("utf-8", { fatal: true }).decode(
                            bytes.subarray(0, length),
                        ),
                    ),
                );
                const result = Result.parse({ phase: args.phase, evidence: redactedParts(evidence) });
                await ctx.writeResource("result", "result", result);
                return result;
            },
        },
    },
};

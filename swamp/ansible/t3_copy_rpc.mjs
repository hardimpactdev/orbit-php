// Reads a waiting T3 run's question, resolves its stored answered requests, interrupts that run, stops a thread's active run, or creates a new thread, through the stock
// T3 server's own WebSocket RPC in a task copy (docs/cli/task/copy-turn.mmd). task-copy-turn.yml runs it as agent in the copy, on stdin of
// the runtime's Node: `node - T3 read THREAD`, `node - T3 usage THREAD`, `node - T3 interrupt THREAD RUN REQUESTS`, `node - T3 stop THREAD RUN` and
// `node - T3 answered THREAD OWNER REQUEST...` and `node - T3 create TITLE INSTANCE MODEL OPTIONS`, T3 being the admitted path of T3's command.
// `usage` prints the token use T3 keeps on each provider turn of the thread, which the result step sums (task-copy-turn/mod.ts).
// Interrupt's REQUESTS are stored ids joined by newlines; answered takes one argument per id. OPTIONS is the thread's model options
// as JSON. `create` makes the thread with no message: stock T3's `thread start` takes
// no model options, and T3 0.1.7 runs a Codex thread at the effort of its `reasoningEffort` option alone. The first turn is then
// `t3 thread send`. `stop` ends the exact run of an earlier turn that is over in Orbit, never another run of its thread, and
// answers `over` only when T3 shows that run in a status that ends it;
// `answered` cancels only stored requests that the stored OWNER run owns. Both stops take one path: T3's `run.interrupt`, then the wait for the run's end. Stock T3's CLI can neither read
// a question nor stop a run; its server can, for a session that
// `t3 auth session issue` grants. The session lives only in this process: it is never written, printed or passed as an argument, and it
// is revoked before the exit.
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";

// The shortest session that outlives one read, or one interrupt or stop and its wait for the run to end.
const SessionTtl = "1m";
const PollMs = 1000;
// Everything fits the phase's 60 s bound: the issue gets 10 s, the RPC work and the wait for the run's end what is left of 42 s, and
// the revoke 5 s, so the helper prints its answer before the bound cuts it.
const Start = Date.now();
const WorkDeadline = Start + 42000;
const IssueMs = 10000;
const RevokeMs = 5000;
const left = () => Math.max(0, WorkDeadline - Date.now());
// The largest read that still fits the result step's 1 MiB bound once Ansible escapes it into the evidence file (up to six bytes a
// character); a larger one is not stored whole, so its run is not stopped.
const ReadBytes = 150000;
/** Run states in which T3 is done with a run. */
const Over = new Set(["completed", "failed", "cancelled", "interrupted", "rolled_back"]);

const [T3, command, ...rest] = process.argv.slice(2);
const [threadId, runId, stored] = command === "create" ? [] : rest;
const answeredOwner = command === "answered" ? rest[1] : undefined;
const answeredRequests = command === "answered" ? rest.slice(2) : [];
const [title, instance, model, options] = command === "create" ? rest : [];
const [configThread, configInstance, configModel, configOptions] = command === "configure" ? rest : [];
if (!T3 || !["read", "usage", "interrupt", "answered", "stop", "create", "configure"].includes(command)
    || (!["create", "configure"].includes(command) && !threadId)
    || (command === "interrupt" && (!runId || !stored)) || (command === "stop" && !runId)
    || (command === "answered" && (!answeredOwner || answeredRequests.length === 0 || answeredRequests.some((id) => !id)))
    || (command === "create" && (!title || !instance || !model || options === undefined))
    || (command === "configure" && (!configThread || !configInstance || !configModel || configOptions === undefined))) {
    process.stderr.write("usage: T3 read THREAD | T3 usage THREAD | T3 interrupt THREAD RUN REQUESTS | T3 answered THREAD OWNER REQUEST... | T3 stop THREAD RUN | T3 create TITLE INSTANCE MODEL OPTIONS | T3 configure THREAD INSTANCE MODEL OPTIONS\n");
    process.exit(64);
}

const userdata = `${process.env.HOME}/.t3/userdata`;
let origin;
const readOnly = ["read", "usage"].includes(command);
const scopes = readOnly ? ["orchestration:read"] : ["orchestration:read", "orchestration:operate"];

/** One RPC socket on a fresh ticket; T3's RPC frames are newline-separated JSON. */
async function connect() {
    const ticket = await fetch(`${origin}/api/auth/websocket-ticket`, { method: "POST", headers: { authorization: `Bearer ${issued.token}` },
        signal: AbortSignal.timeout(left()) });
    if (!ticket.ok) throw new Error(`T3 refused a WebSocket ticket (HTTP ${ticket.status}).`);
    const socket = new WebSocket(`${origin.replace(/^http/, "ws")}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent((await ticket.json()).ticket)}`);
    const pending = new Map();
    let next = 0;
    socket.onmessage = (event) => {
        for (const line of String(event.data).split("\n").filter(Boolean)) {
            const frame = JSON.parse(line);
            if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
            if (frame._tag === "Exit" && pending.has(String(frame.requestId))) pending.get(String(frame.requestId))(frame.exit);
            // A stream's first chunk answers it; the stream then ends.
            if (frame._tag === "Chunk" && pending.has(String(frame.requestId))) {
                pending.get(String(frame.requestId))({ _tag: "Success", value: frame.values?.[0] });
                socket.send(JSON.stringify({ _tag: "Interrupt", requestId: String(frame.requestId) }));
            }
        }
    };
    socket.onclose = () => {
        for (const finish of pending.values()) finish({ _tag: "Failure", message: "T3 closed the RPC socket." });
    };
    const timed = (promise, what) => {
        let timer;
        return Promise.race([promise, new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`T3 did not answer ${what} in time.`)), left()); })])
            .finally(() => clearTimeout(timer));
    };
    await timed(new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = () => reject(new Error("T3 refused the RPC socket.")); }), "the socket");
    const call = (tag, payload) => timed(new Promise((resolve, reject) => {
        const id = String(++next);
        pending.set(id, (exit) => {
            pending.delete(id);
            exit._tag === "Success" ? resolve(exit.value) : reject(new Error(`T3 answered ${tag} with ${JSON.stringify(exit).slice(0, 2000)}`));
        });
        socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    }), tag);
    return { call, close: () => socket.close() };
}

/** One question in the shape the result step reads: T3's own words and options, with the fields T3 may leave out made explicit. */
const question = (asked) => ({
    id: String(asked.id ?? ""),
    header: String(asked.header ?? ""),
    question: String(asked.question ?? ""),
    options: (asked.options ?? []).map((option) => ({ label: String(option.label ?? ""), description: String(option.description ?? ""),
        ...(option.value === undefined ? {} : { value: String(option.value) }) })),
    ...(asked.multiSelect === undefined ? {} : { multiSelect: asked.multiSelect === true }),
    ...(asked.allowCustomAnswer === undefined ? {} : { allowCustomAnswer: asked.allowCustomAnswer === true }),
    ...(asked.initialAnswer === undefined ? {} : { initialAnswer: String(asked.initialAnswer) }),
    ...(asked.required === undefined ? {} : { required: asked.required === true }),
});

/** Every run of the thread with its state, the runs that are not over, and every pending request with its questions. */
async function state(rpc) {
    const projection = await rpc.call("orchestration.getThreadProjection", { threadId });
    const pending = projection.runtimeRequests.filter((request) => request.status === "pending");
    const items = projection.turnItems.filter((item) => item.type === "user_input_request");
    const all = projection.runs.map((run) => ({ id: run.id, status: run.status }));
    return {
        all,
        runs: all.filter((run) => !Over.has(run.status)),
        requests: pending.map((request) => ({ request_id: request.id, kind: request.kind,
            run_id: projection.nodes.find((node) => node.id === request.nodeId)?.runId ?? null,
            questions: (items.find((item) => item.requestId === request.id)?.questions ?? []).map(question) })),
    };
}

/** The run may be stopped only when every pending request is a question Orbit can store whole, with its owner run: no approval, no empty request. */
const stoppable = (seen) => seen.requests.length > 0
    && seen.requests.every((request) => request.kind === "user_input" && request.questions.length > 0 && request.run_id !== null);
const live = (seen, run) => seen.runs.some((open) => open.id === run);
/** A run is over only when the readback shows that exact run in a status that ends it. An accepted interrupt, or a run the projection omits, is not. */
const ended = (seen, run) => Over.has(seen.all.find((known) => known.id === run)?.status);

/** Resolve only the answered turn's stored questions, without sending a message. A concurrent answer needs no second response. */
async function answered(rpc) {
    const wanted = new Set(answeredRequests);
    const before = await state(rpc);
    // A request that another run owns is never cancelled: it stays pending, and the readback refuses the launch.
    for (const request of before.requests.filter((request) => wanted.has(request.request_id) && request.kind === "user_input" && request.run_id === answeredOwner)) {
        await rpc.call("orchestration.dispatchCommand", { type: "runtime-request.respond", commandId: `orbit:${randomUUID()}`,
            threadId, requestId: request.request_id, decision: "cancel" }).catch(() => {
                // It may have been answered meanwhile. The readback decides whether the continued turn may launch.
            });
    }
    const pending = (await state(rpc)).requests.filter((request) => wanted.has(request.request_id)).map((request) => request.request_id);
    return { resolved: pending.length === 0, pending,
        error: pending.length === 0 ? null : "T3 still holds a stored answered request pending; no turn may be launched." };
}

/**
 * The one stop path of `interrupt` and `stop`: T3's `run.interrupt` for the run, then a wait for its end that takes what is left of the
 * deadline, keeping one poll's time for its last read. A refused interrupt is not waited for.
 */
async function interrupt(rpc, run, reason) {
    let error = null;
    await rpc.call("orchestration.dispatchCommand", { type: "run.interrupt", commandId: `orbit:${randomUUID()}`, threadId, runId: run, reason })
        .catch((cause) => { error = cause.message; });
    let after = await state(rpc);
    // A run the projection no longer shows is not waited for: its absence proves nothing, so the stop answers that the run is not over.
    while (error === null && !ended(after, run) && after.all.some((known) => known.id === run) && left() > 2 * PollMs) {
        await new Promise((resolve) => setTimeout(resolve, PollMs));
        after = await state(rpc);
    }
    return { error, after };
}

/**
 * A new thread of the workspace's T3 project, with the turn's title, provider instance, model and model options, in full access as
 * `t3 thread start` makes one. No message: its first turn is the phase's `t3 thread send`.
 */
async function create(rpc) {
    const project = await workspaceProject(rpc);
    if (project === undefined) return { thread_id: null, error: "T3 holds no project at /srv/workspace." };
    const created = `orbit:${randomUUID()}`;
    try {
        await rpc.call("orchestration.dispatchCommand", { type: "thread.create", commandId: `orbit:${randomUUID()}`, threadId: created,
            projectId: project.id, title, modelSelection: { instanceId: instance, model, options: JSON.parse(options) }, runtimeMode: "full-access",
            interactionMode: "default", branch: null, worktreePath: null, createdBy: "system", creationSource: "server", createdAt: new Date().toISOString() });
    } catch (cause) {
        return { thread_id: null, error: cause.message };
    }
    return { thread_id: created, error: null };
}

/** Updates an existing thread's modelSelection before continuing it (e.g. an effort-only switch). */
async function configure(rpc) {
    try {
        await rpc.call("orchestration.dispatchCommand", { type: "thread.model-selection.set", commandId: `orbit:${randomUUID()}`,
            threadId: configThread, modelSelection: { instanceId: configInstance, model: configModel, options: JSON.parse(configOptions) } });
    } catch (cause) {
        return { thread_id: null, error: cause.message };
    }
    return { thread_id: configThread, error: null };
}

async function workspaceProject(rpc) {
    const shell = await rpc.call("orchestration.subscribeShell", {});
    return (shell?.snapshot?.projects ?? []).find((entry) => entry.workspaceRoot === "/srv/workspace" && entry.archivedAt == null);
}

let raw = "";
let issued = null;
let rpc = null;
let out;
try {
    origin = JSON.parse(readFileSync(userdata + "/server-runtime.json", "utf8")).origin;
    raw = execFileSync(T3, ["auth", "session", "issue", ...scopes.flatMap((scope) => ["--scope", scope]), "--ttl", SessionTtl,
        "--label", "orbit copy turn", "--json"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: IssueMs });
    try {
        issued = JSON.parse(raw);
    } catch {
        // The parser's message would quote the output, which holds the session.
        throw new Error("t3 auth session issue printed no JSON.");
    }
    rpc = await connect();
    if (command === "create") {
        out = await create(rpc);
    } else if (command === "configure") {
        out = await configure(rpc);
    } else if (command === "answered") {
        out = await answered(rpc);
    } else if (command === "read") {
        const seen = await state(rpc);
        const read = { runs: seen.runs, requests: seen.requests };
        out = { ...read, stoppable: stoppable(seen) && Buffer.byteLength(JSON.stringify(read)) < ReadBytes };
    } else if (command === "usage") {
        // Each provider turn's usage as T3 keeps it, or null without one; only the fields the result step reads.
        const projection = await rpc.call("orchestration.getThreadProjection", { threadId });
        out = { turns: (projection.providerTurns ?? []).map(({ turnTokenUsage: usage, model }) => usage == null ? null : {
            usageStatus: usage.usageStatus,
            model: usage.model ?? model ?? null,
            inputTokens: usage.inputTokens,
            cachedInputTokens: usage.cachedInputTokens ?? null,
            cacheCreationTokens: usage.cacheCreationTokens ?? null,
            outputTokens: usage.outputTokens,
            reasoningTokens: usage.reasoningTokens ?? null,
            costUsd: usage.costUsd ?? null,
        }) };
    } else if (command === "interrupt") {
        // Only the run whose questions the phase stored, while it waits for exactly those: a run that someone answered meanwhile, or that
        // now asks something else, goes on.
        const wanted = [...new Set(stored.split("\n"))].sort();
        const before = await state(rpc);
        const asking = before.requests.map((request) => request.request_id).sort();
        const { error, after } = live(before, runId) && stoppable(before) && before.requests.every((request) => request.run_id === runId)
            && JSON.stringify(asking) === JSON.stringify(wanted)
            ? await interrupt(rpc, runId, "Orbit ended the turn at its question; the answer comes as the next turn.")
            : { error: "The run no longer waits for the stored questions: it was answered, or it asks something else.", after: await state(rpc) };
        out = { interrupted: error === null && ended(after, runId), error, runs: after.runs, pending: after.requests.length };
    } else {
        // The exact run of a turn that is over in Orbit, never another run of the thread. `over` is true only when the last readback
        // shows that run in a status that ends it: a run T3 shows over needs no stop, and a run T3 does not show at all is refused, so the
        // turn holds.
        const seen = await state(rpc);
        const known = seen.all.find((run) => run.id === runId);
        if (known === undefined) {
            out = { stopped: false, over: false, run: runId, state: null, error: "T3 shows no run of this ID on the thread; nothing was stopped." };
        } else if (ended(seen, runId)) {
            out = { stopped: false, over: true, run: runId, state: known.status };
        } else if (!live(seen, runId)) {
            // A status Orbit does not know names no end: nothing is stopped, and the turn holds.
            out = { stopped: false, over: false, run: runId, state: known.status };
        } else {
            const { error, after } = await interrupt(rpc, runId, "Orbit stopped the run: its turn is over in Orbit, cut by its bound, cancelled or lost.");
            const over = error === null && ended(after, runId);
            out = { stopped: over, over, run: runId, state: after.all.find((run) => run.id === runId)?.status ?? null };
        }
    }
} finally {
    rpc?.close();
    const session = issued?.sessionId ?? /"sessionId"\s*:\s*"([^"]+)"/.exec(raw)?.[1];
    if (session) {
        try {
            execFileSync(T3, ["auth", "session", "revoke", session], { stdio: "ignore", timeout: RevokeMs });
        } catch {
            // The session expires after its minute.
        }
    }
}
// Exit only once the answer is written: a pipe takes 64 KiB at a time, and an earlier exit would cut a long read.
process.stdout.write(JSON.stringify(out), () => process.exit(0));

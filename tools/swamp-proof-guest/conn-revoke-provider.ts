/** Disposable outside Conn provider for the standalone proof fixtures. */
const [environment, host, port] = Deno.args;
const label = "Orbit Gateway";
const admins = new Map<string, string>();
const sessions = new Map<string, Record<string, unknown>>();
const links = new Map<string, {label: string; token: string}>();
const faults = new Set<string>();
const heldReplies = new Map<string, () => void>();
let snapshotPaused = false;
const snapshotWaiters: (() => void)[] = [];
const calls: {path: string; id: string}[] = [];
const expiry = () => new Date(Date.now() + 6 * 3600_000).toISOString();
const json = (body: unknown, status = 200) => Response.json(body, {status});
function session(id: string, subject: string, clientLabel: string) {
    return {sessionId: id, subject, issuedAt: new Date().toISOString(), client: {label: clientLabel}};
}

Deno.serve({hostname: host, port: Number(port), onListen: () => {}}, async (request) => {
    const url = new URL(request.url);
    const path = url.pathname;
    const bearer = request.headers.get("authorization")?.replace(/^Bearer /, "");
    if (path === "/fixture/mint" && request.method === "POST") {
        const {id} = await request.json();
        const token = crypto.randomUUID();
        admins.set(token, id);
        sessions.set(id, session(id, "mcp-client", label));
        return json({token});
    }
    if (path === "/fixture/input" && request.method === "POST") {
        const body = await request.json();
        for (const row of body.sessions ?? []) {
            sessions.set(row.id, session(row.id, row.subject, row.label));
        }
        for (const id of body.links ?? []) links.set(id, {label: id, token: crypto.randomUUID()});
        for (const fault of body.faults ?? []) faults.add(fault);
        for (const id of body.release ?? []) heldReplies.get(id)?.();
        if (typeof body.pauseSnapshot === "boolean") {
            snapshotPaused = body.pauseSnapshot;
            if (!snapshotPaused) for (const resolve of snapshotWaiters.splice(0)) resolve();
        }
        for (const fault of body.clearFaults ?? []) faults.delete(fault);
        return json({ok: true});
    }
    if (path === "/fixture/facts") {
        return json({sessions: [...sessions.keys()].sort(), links: [...links.keys()].sort(),
            faults: [...faults].sort(), heldReplies: [...heldReplies.keys()].sort(), calls});
    }
    if (path === "/.well-known/t3/environment") {
        return json({environmentId: environment, label: environment, serverVersion: "0.7.0"});
    }
    if (path === "/oauth/token") {
        const form = await request.formData();
        const token = form.get("subject_token");
        const match = [...links].find(([, link]) => link.token === token);
        if (!match) return json({}, 400);
        const [id, link] = match;
        links.delete(id);
        const held = "held-" + id;
        sessions.set(held, session(held, "orbit-held-session", link.label));
        return json({access_token: crypto.randomUUID(), token_type: "Bearer",
            expires_in: 3600, scope: "orchestration:read"});
    }
    const current = bearer && admins.get(bearer);
    if (!current || !sessions.has(current)) return json({authenticated: false}, 401);
    if (path === "/api/auth/session") {
        return json({authenticated: true, expiresAt: expiry(), scopes: ["access:read", "access:write"]});
    }
    if (path === "/api/auth/clients/extend") return json({expiresAt: expiry()});
    const rows = [...sessions.values()].map((row) => ({...row, current: row.sessionId === current}));
    if (path === "/api/auth/clients") return json({sessions: rows});
    if (path === "/ws" && url.searchParams.get("orchestrationProtocol") === "2") {
        const {response, socket} = Deno.upgradeWebSocket(request);
        socket.onopen = () => socket.send(JSON.stringify({_tag: "Ping"}));
        socket.onmessage = async ({data}) => {
            const frame = JSON.parse(data);
            if (frame._tag === "Pong") return;
            if (frame._tag !== "Request" || frame.id !== "1" || frame.tag !== "subscribeAuthAccess") {
                socket.close();
                return;
            }
            if (snapshotPaused) await new Promise<void>((resolve) => snapshotWaiters.push(resolve));
            if (socket.readyState !== WebSocket.OPEN) return;
            socket.send(JSON.stringify({_tag: "Chunk", requestId: "1",
                values: [{type: "snapshot", version: 1, payload: {clientSessions: rows}}]}));
        };
        return response;
    }
    if (request.method !== "POST") return json({}, 404);
    const body = await request.json();
    if (path === "/api/auth/pairing-token") {
        const id = "link-" + crypto.randomUUID();
        const credential = crypto.randomUUID();
        links.set(id, {label: body.label, token: credential});
        return json({id, credential, label: body.label, expiresAt: expiry()});
    }
    if (path === "/api/auth/clients/revoke") {
        const id = body.sessionId;
        if (typeof id !== "string" || id === current) return json({}, 400);
        calls.push({path, id});
        const revoked = sessions.delete(id);
        if (faults.has("hold-" + id)) {
            await new Promise<void>((resolve) => heldReplies.set(id, resolve));
            heldReplies.delete(id);
        }
        if (faults.has(id)) {
            return new Response(new ReadableStream({
                start(controller) { controller.error(new Error("outside provider disconnected")); },
            }));
        }
        return json({revoked});
    }
    if (path === "/api/auth/pairing-links/revoke") {
        const id = body.id;
        if (typeof id !== "string") return json({}, 400);
        calls.push({path, id});
        if (faults.has(id)) return json({}, 503);
        return json({revoked: links.delete(id)});
    }
    return json({}, 404);
});

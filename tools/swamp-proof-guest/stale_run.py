"""A task copy's stale run and the Node converge's T3 restart (ORB-6553): the converge ignores only a run whose identity, its thread and
run ID, is one that an ended copy turn recorded (InstanceHostIntent::t3Files `abandoned`); a resend of the same text on the reused thread,
with new IDs, still defers the restart."""
import json

from clone_lifecycle import CancelLane, require, wait_for

RESTART_LIST = '/var/lib/orbit/instance-t3-restart.json'
THREAD = 'orbit-proof-stale-thread'
PROMPT = 'Orbit proof: the prompt of a copy turn that task:cancel ended mid-run.'
# The run the cancelled turn recorded, as its result names it.
ABANDONED_RUN = 'orbit-proof-run-abandoned'
# Writes one open run and the message that started it into the Conn Server's own store, as agent in the copy:
# `node - THREAD RUN MESSAGE TEXT`. The nested fleet has no AI router, so no provider
# run can start there; the rows stand in for the run a cancelled turn leaves open. Their fields are the ones a live Conn Server keeps.
OPEN_RUN = r"""
const { DatabaseSync } = require("node:sqlite");
const [thread, run, message, text] = process.argv.slice(-4);
const db = new DatabaseSync(process.env.HOME + "/.t3/userdata/engine.sqlite");
const at = new Date().toISOString();
const write = (kind, id, body) => {
    const seq = db.prepare("SELECT coalesce(max(seq), 0) + 1 AS next FROM entities").get().next;
    db.prepare("INSERT OR REPLACE INTO entities (thread_id, kind, id, first_seq, seq, ordinal, body) VALUES (?, ?, ?, ?, ?, 1, ?)")
        .run(thread, kind, id, seq, seq, JSON.stringify(body));
};
write("messages", message, { id: message, threadId: thread, role: "user", text, runId: run, attachments: [], createdAt: at, updatedAt: at,
    createdBy: null, creationSource: null, nodeId: null, streaming: false });
write("runs", run, { id: run, threadId: thread, status: "running", requestedAt: at, startedAt: at, completedAt: null, ordinal: 1,
    queuePosition: null, activeAttemptId: null, checkpointId: null, contextHandoffId: null, modelSelection: null, providerInstanceId: null,
    providerThreadId: null, rootNodeId: null, userMessageId: message });
db.close();
process.stdout.write(JSON.stringify({ thread, run, message }));
"""
# The columns of a copy turn Operation that the stand-in record sets; every other column is copied from the group's own start.
TURN_COLUMNS = {'kind', 'status', 'target_type', 'target_id', 'input', 'state', 'result', 'error_code', 'finished_at'}


class StaleRunLane(CancelLane):
    """One task copy, its group with one copy turn that task:cancel ended mid-run, and `node:converge --full` of its Node with the copy's
    T3 restart due."""

    def copy(self, name):
        runtime = self.runtime(self.clones[name]['instance'])
        require(runtime and runtime['status'] == 'active' and runtime['t3_port'], f'copy {name} has no T3')
        return runtime['incus_project'], runtime['container_name']

    def in_copy(self, name, *argv, stdin=None):
        project, container = self.copy(name)
        return self.guest(self.node, 'incus', 'exec', '--project', project, container, '--', *argv, stdin=stdin, timeout=75)

    def server_run(self, name):
        """The copy's Conn Server unit's run identity: it changes only when the unit restarts."""
        return self.in_copy(name, 'systemctl', 'show', 't3.service', '--property=InvocationID,ActiveEnterTimestampMonotonic,ActiveState')

    def cancelled_turn(self, name):
        """Stand-in record: a `tasks.copy_turn` of the group that task:cancel ended, with its Swamp run ended and the run it recorded, not
        ended, in its result. It names the thread and run that the copy's open run carries."""
        group, start = self.groups[name], self.clones[name]['create']
        columns = [row['name'] for row in self.db("SELECT name FROM pragma_table_info('operations')") if row['name'] != 'id']
        turn = {'subtask': 1, 'thread_id': 1, 'candidate': None, 'turn': {'title': f'Orbit task {group} thread 1', 'prompt': PROMPT,
                                                                           't3_thread_id': THREAD, 'admission': 'confirmed', 'message_id': 'orbit-proof-message'}}
        values = {'kind': "'tasks.copy_turn'", 'status': "'cancelled'", 'target_type': "'task_group'", 'target_id': str(group),
                  'input': "'" + json.dumps(turn).replace("'", "''") + "'", 'state': "'" + json.dumps({'swamp_run_id': 'orbit-proof-swamp-run'}) + "'",
                  'result': "'" + json.dumps({'run_id': ABANDONED_RUN}) + "'", 'error_code': 'NULL', 'finished_at': "strftime('%Y-%m-%d %H:%M:%S','now')"}
        keyed = {column for column in columns if 'key' in column or 'fingerprint' in column or column.startswith('parent_')}
        select = [values[column] if column in TURN_COLUMNS else ('NULL' if column in keyed else column) for column in columns]
        self.db(f"INSERT INTO operations ({', '.join(columns)}) SELECT {', '.join(select)} FROM operations WHERE id={int(start)}")
        row = self.db(f"SELECT id, status FROM operations WHERE kind='tasks.copy_turn' AND target_id={group} ORDER BY id DESC LIMIT 1")[0]
        require(row['status'] == 'cancelled', f'the cancelled turn of group {group} was not recorded')
        self.record(f'{name}-cancelled-turn', {'group': group, 'operation': row['id'], 'thread': THREAD, 'run': ABANDONED_RUN})

    def stale_run(self, name, run):
        """An open run in the copy's Conn Server on the cancelled turn's thread: `abandoned` is the run the turn recorded; `live` is a
        resend of the same text with a new run and message, as a user's on the reused thread."""
        require(run in ('abandoned', 'live'), 'invalid run')
        written = json.loads(self.in_copy(name, 'runuser', '-u', 'agent', '--', '/usr/bin/env', '-i', 'HOME=/home/agent',
                                          'PATH=/opt/orbit-runtime/current/bin:/usr/bin:/bin', 'node', '-', THREAD,
                                          ABANDONED_RUN if run == 'abandoned' else 'orbit-proof-run-resend', f'orbit-proof-message-{run}',
                                          PROMPT, stdin=OPEN_RUN))
        self.record(f'{name}-run-{run}', written)

    def stale_converge(self, name, expect):
        """Put the copy on the Node's T3 restart list, converge the Node in full, and read whether its restart ran or was deferred."""
        require(expect in ('restarted', 'deferred'), 'invalid converge expectation')
        project, container = self.copy(name)
        listed = json.loads(self.guest(self.node, 'sh', '-c', f'cat {RESTART_LIST} 2>/dev/null || echo "[]"') or '[]')
        entry = {'project': project, 'name': container}
        if entry not in listed:
            listed.append(entry)
        self.put(self.node, RESTART_LIST, json.dumps(listed) + '\n')
        before = self.server_run(name)
        result = self.cli('node:converge', str(self.node_id), '--full')
        require(result['rc'] == 0, f'node:converge failed: rc {result["rc"]} {result["stderr"]}')
        operation = self.db("SELECT id, status, json_extract(result, '$.conn_server_restart_deferred') AS deferred FROM operations "
                            f"WHERE kind='node.converge' AND target_id={self.node_id} ORDER BY id DESC LIMIT 1")[0]
        deferred = json.loads(operation['deferred'] or '[]')
        after = wait_for(lambda: (run := self.server_run(name)) and 'ActiveState=active' in run and run, f'copy {name} T3 is not active', 120, 2)
        pending = json.loads(self.guest(self.node, 'sh', '-c', f'cat {RESTART_LIST} 2>/dev/null || echo "[]"') or '[]')
        self.record(f'{name}-converge-{expect}', {'operation': operation['id'], 'status': operation['status'], 'conn_server_restart_deferred': deferred,
                                                  'restart_list': pending, 'server_before': before, 'server_after': after, 'expect': expect})
        held = f'{project}/{container}' in deferred
        if expect == 'restarted':
            require(not held and entry not in pending and before != after,
                    f'node.converge {operation["id"]} deferred copy {container} on the run its cancelled turn left: {deferred}')
        else:
            require(held and entry in pending and before == after,
                    f'node.converge {operation["id"]} restarted copy {container} under a live run on its reused thread: {deferred}')

"""Replay Project admission through the ordinary Gateway's MCP endpoint."""
from http.client import HTTPConnection
import json
import sqlite3
import sys


host, project, action, key, expected = sys.argv[1:]
command = {"merge": "project:pr-merge", "pairing-create": "conn:pairing:create", "pairing-revoke": "conn:pairing:revoke"}.get(action, f"project:maintenance:{action}")
with sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True) as db:
    before = db.execute("SELECT COALESCE(MAX(id), 0) FROM activity_log").fetchone()[0]
    client = HTTPConnection(host, 18080, timeout=4)
    target = {"environment": project} if action in ("pairing-create", "pairing-revoke") else {"project": int(project)}
    arguments = {**target, "Idempotency-Key": key}
    if action == "inspect":
        arguments["open"] = False
    if action == "merge":
        arguments.update(pull_request=42, head_sha="b" * 40)
    client.request("POST", "/mcp", json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": command.replace(":", "-"), "arguments": arguments},
    }), {"Accept": "application/json", "Content-Type": "application/json"})
    response = client.getresponse()
    assert response.status == 200, (action, response.status)
    result = json.load(response)["result"]
    payload = json.loads(result["content"][0]["text"])
    assert not result.get("isError"), (action, payload.get("code"))
    assert payload["operation"]["id"] == int(expected), (action, payload["operation"]["id"], expected)
    client.close()
    activities = db.execute(
        "SELECT request_id, status FROM activity_log WHERE id > ? AND command = ?",
        (before, command),
    ).fetchall()
    assert len(activities) == 1 and activities[0][1] == "succeeded", (action, activities)
    print(activities[0][0])

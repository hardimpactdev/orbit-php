"""Capture held-session admission and compare the ordinary Gateway's Reverb frames."""
from collections import Counter
from http.client import HTTPConnection
import hashlib
import json
from pathlib import Path
import sqlite3
import sys
import uuid


mode, root_arg, host, owner = sys.argv[1:]
root = Path(root_arg)
fixture = json.loads((root / "held-fixture.json").read_text())
capture = root / owner
db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)


def call(selector, mcp=False, expected=202):
    client = HTTPConnection(host, 18080, timeout=5)
    request_id = str(uuid.uuid4())
    headers = {"Accept": "application/json", "X-Orbit-Request-Id": request_id}
    if mcp:
        client.request("POST", "/mcp", json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "conn-environment-session", "arguments": {"environment": selector}},
        }), {**headers, "Content-Type": "application/json"})
    else:
        client.request("GET", f"/api/v1/conn/environments/{selector}/session", headers=headers)
    response = client.getresponse()
    assert response.status == (200 if mcp else expected), (mode, selector, response.status)
    payload = json.load(response)
    if mcp:
        result = payload["result"]
        assert not result.get("isError"), (mode, selector)
        payload = json.loads(result["content"][0]["text"])
        client.close()
        return payload["operation"]["id"]
    cache_control = response.getheader("Cache-Control", "")
    client.close()
    if expected == 200:
        assert "no-store" in cache_control
        token = payload["data"]["access_token"]
        assert hashlib.sha256(token.encode()).hexdigest() == fixture["held_digest"]
        assert db.execute("select count(*) from activity_log where instr(properties, ?) > 0", (token,)).fetchone()[0] == 0
        return None
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        assert db.execute("select count(*) from activity_log where request_id = ? and error_code = ?",
                          (request_id, "conn.gateway_unavailable")).fetchone()[0] == 1
        return None
    return payload["data"]["id"], payload["meta"]["request_id"]



def cancel(leg, mcp=False, expected=200):
    operation = fixture["legs"][leg]["cancel_operation"]
    request_id = str(uuid.uuid4())
    client = HTTPConnection(host, 18080, timeout=5)
    headers = {"Accept": "application/json", "Content-Type": "application/json",
               "X-Orbit-Request-Id": request_id}
    if mcp:
        client.request("POST", "/mcp", json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "conn-operation-cancel", "arguments": {"operation": operation}},
        }), headers)
    else:
        client.request("POST", f"/api/v1/conn/operations/{operation}/cancel", "{}", headers)
    response = client.getresponse()
    assert response.status == expected, (mode, leg, response.status)
    payload = json.load(response)
    client.close()
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        assert db.execute("select count(*) from activity_log where request_id = ? and error_code = ?",
                          (request_id, "conn.gateway_unavailable")).fetchone()[0] == 1
        return None
    if mcp:
        result = payload["result"]
        assert not result.get("isError"), (mode, leg)
        payload = json.loads(result["content"][0]["text"])
    data = payload["data"]
    assert data["id"] == operation and data["status"] == "cancelled" and data["cancel_requested"]
    recovery = data["result"]["recovery"]
    assert recovery["state"] == "retained_for_retry"
    assert recovery["retry"]["command"] == "instance:create"
    assert recovery["destroy"]["instance_id"] == fixture["legs"][leg]["cancel_instance"]
    assert db.execute("select lock_key from operations where id = ?", (operation,)).fetchone() == (None,)
    assert db.execute("select status from instances where id = ?",
                      (fixture["legs"][leg]["cancel_instance"],)).fetchone() == ("reserved",)
    return data["sequence"], request_id


def frames(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


if mode == "capture":
    operation, request_id = call(fixture["legs"][owner]["selector"])
    request_body, = db.execute(
        "select json_extract(input, '$.intent.request_body') from operations where id = ?",
        (operation,),
    ).fetchone()
    assert json.loads(request_body)["orbitHeld"] is True, (owner, "held-session provenance")
    assert call(fixture["legs"][owner]["selector"], mcp=True) == operation
    sequence, cancel_request = cancel(owner)
    assert cancel(owner, mcp=True)[0] == sequence
    capture.joinpath("cancel-case.json").write_text(json.dumps({"sequence": sequence, "request_id": cancel_request}))
    capture.joinpath("held-case.json").write_text(json.dumps({"operation": operation, "request_id": request_id}))
elif mode == "switchback":
    for leg in ("php", "rust"):
        case = json.loads((root / leg / "held-case.json").read_text())
        assert call(fixture["legs"][leg]["selector"], mcp=True) == case["operation"]
        cancelled = json.loads((root / leg / "cancel-case.json").read_text())
        assert cancel(leg, mcp=True)[0] == cancelled["sequence"]
    print("conn-held-switchback=matched")
elif mode == "offline":
    call(fixture["legs"]["rust"]["selector"], expected=503)
    cancel("rust", expected=503)
    print("conn-held-backend-outage=matched")
elif mode == "read-held":
    call(fixture["legs"]["rust"]["selector"], expected=200)
    print(f"conn-held-credential-read={owner}")
elif mode == "compare":
    notices = Counter()
    for line in (root / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        notices[runtime, *json.loads(notice)] += 1
    normalized = []
    cancellations = []
    for leg in ("php", "rust"):
        path = root / leg
        case = json.loads((path / "held-case.json").read_text())
        batch = []
        cancellation = []
        cancelled = json.loads((path / "cancel-case.json").read_text())
        for frame in frames(path / "frames.jsonl"):
            event = frame["event"]
            payload = json.loads(frame["data"])
            data = payload["data"]
            identifier = payload["id"]
            if event == "operation.updated" and identifier == fixture["legs"][leg]["cancel_operation"]:
                assert notices[leg, "orbit", event, identifier, data["sequence"]] == 1
                assert data["sequence"] == cancelled["sequence"]
                data["id"] = payload["id"] = "cancelled-operation"
                data["target_id"] = "retained-instance"
                payload["at"] = "timestamp"
                cancellation.append(payload)
                continue
            if event == "activity.created" and data["request_id"] == cancelled["request_id"]:
                assert notices[leg, "orbit", event, identifier, None] == 1
                data["id"] = payload["id"] = "activity"
                data["request_id"] = "cancel-request"
                data["occurred_at"] = "timestamp"
                data["duration_ms"] = 0
                payload["at"] = "timestamp"
                cancellation.append(payload)
                continue
            if event == "operation.created" and identifier == case["operation"]:
                data["id"] = payload["id"] = "operation"
                data["target_id"] = "pairing"
            elif event == "activity.created" and data["request_id"] == case["request_id"]:
                data["id"] = payload["id"] = "activity"
                data["request_id"] = "request"
                data["occurred_at"] = "timestamp"
                data["duration_ms"] = 0
            else:
                continue
            assert frame["channel"] == "private-orbit"
            assert notices[leg, "orbit", event, identifier, data.get("sequence")] == 1
            payload["at"] = "timestamp"
            batch.append(payload)
        assert [row["type"] for row in batch] == ["operation.created", "activity.created"], (leg, batch)
        normalized.append(batch)
        assert sorted(row["type"] for row in cancellation) == ["activity.created", "operation.updated"]
        cancellations.append(sorted(cancellation, key=lambda row: row["type"]))
    assert normalized[0] == normalized[1], "held-session frames differ"
    print("conn-held-admission-reverb=matched")
    assert cancellations[0] == cancellations[1], "cancel record frames differ"
    print("conn-cancel-reverb-switchback=matched")
else:
    raise SystemExit("unknown proof step")

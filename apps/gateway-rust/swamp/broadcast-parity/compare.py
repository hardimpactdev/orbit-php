"""Compare Reverb captures from repeated, signed firewall operations."""
from collections import Counter
from datetime import datetime
import json
from pathlib import Path
import re
import sys


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def normalized_timestamp(record, field):
    value = record.get(field)
    assert isinstance(value, str) and re.fullmatch(
        r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}[+-](?:[01][0-9]|2[0-3]):[0-5][0-9]", value
    ), ("invalid record timestamp", field, value)
    datetime.fromisoformat(value)  # Reject impossible dates and times.
    return "timestamp"


def normalize_record(payload, allocated_id):
    identifier = payload["id"]
    nested = payload["data"].get("id")
    assert type(identifier) is int and type(nested) is int and nested == identifier, (
        "record ID mismatch", identifier, nested
    )
    payload["at"] = normalized_timestamp(payload, "at")
    payload["data"]["id"] = payload["id"] = allocated_id


def normalize_activity(payload, allocated_request, activity_ids):
    data = payload["data"]
    request = data["request_id"]
    identifier = payload["id"]
    expected = activity_ids.setdefault(request, identifier)
    assert identifier == expected, ("Activity ID mismatch", request, expected, identifier)
    if data.get("occurred_at") != "":
        data["occurred_at"] = normalized_timestamp(data, "occurred_at")
    if data["duration_ms"] is not None:
        assert type(data["duration_ms"]) is int
        data["duration_ms"] = 0
    data["request_id"] = allocated_request
    return f"activity-{allocated_request}"


def response_delta_us(path, frame, completed_us):
    elapsed = frame["received_us"] - completed_us
    # PHP's terminating callback can reach the subscriber before the HTTP client finishes reading.
    if path.name == "rust":
        assert elapsed >= 0, (path, "before HTTP completion", elapsed, frame)
    return elapsed


def capture(path):
    ids = {int(value): index for index, value in enumerate((path / "ids").read_text().split(), 1)}
    requests = {value: index for index, value in enumerate((path / "requests").read_text().split(), 1)}
    responses = dict(line.split() for line in (path / "responses").read_text().splitlines())
    admissions = dict(zip(ids, list(responses)[::2], strict=True))
    finals = lines(path / "final.jsonl")
    assert [final["id"] for final in finals] == list(ids), (path, "missing or reordered Operations")
    assert [(final["kind"], final["input"]["action"]) for final in finals] == [
        ("firewall.allow", "allow"), ("firewall.remove", "allow"),
        ("firewall.deny", "deny"), ("firewall.remove", "deny"),
    ], (path, "unexpected firewall Operations", finals)
    operation_rules = {final["id"]: final["input"]["rule_id"] for final in finals}
    allow, remove_allow, deny, remove_deny = operation_rules.values()
    assert allow == remove_allow and deny == remove_deny and allow != deny, (path, operation_rules)
    rules = {allow: "allow", deny: "deny"}
    publishers = Counter()
    for line in (path.parents[1] / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        publishers[runtime, *json.loads(notice)] += 1
    records = []
    attributed = []
    activity_ids = {}
    for frame in lines(path / "frames.jsonl"):
        channel, event = frame["channel"], frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        identifier = payload["id"]
        request = None
        if channel != "private-orbit":
            assert event == "operation.updated" and identifier in ids and channel == f"private-operation.{identifier}", (
                path, "unexpected private Operation frame", frame
            )
        if event.startswith("operation.") and identifier in ids:
            operation = ids[identifier]
            allocated_id = operation
            if event == "operation.created":
                assert channel == "private-orbit", frame
                request = admissions[identifier]
            elif channel != "private-orbit":
                channel = f"private-operation.{operation}"
            if data["target_type"] == "firewall_rule":
                assert data["target_id"] == operation_rules[identifier], frame
                data["target_id"] = rules[data["target_id"]]
        elif event.startswith("firewall.") and identifier in rules:
            assert channel == "private-orbit", frame
            if event == "firewall.created":
                assert data["action"] == rules[identifier], frame
            allocated_id = rules[identifier]
        elif event.startswith("activity.") and data["request_id"] in requests:
            assert channel == "private-orbit", frame
            request = data["request_id"]
            allocated_id = normalize_activity(payload, requests[request], activity_ids)
        else:
            continue

        publisher = path.name, frame["channel"].removeprefix("private-"), event, identifier, data.get("sequence")
        assert publishers[publisher] > 0, (path, "missing publisher evidence", publisher)
        other = "php" if path.name == "rust" else "rust"
        assert not publishers[other, *publisher[1:]], (path, "two publishers", publisher)
        publishers[publisher] -= 1
        evidence = {"publisher": path.name, "channel": frame["channel"], "event": event,
                    "id": identifier, "sequence": data.get("sequence")}
        if request is not None:
            evidence["after_response_us"] = response_delta_us(path, frame, int(responses[request]))
        attributed.append(evidence)
        normalize_record(payload, allocated_id)
        records.append((channel, event, payload))

    orbit = [row for row in records if row[0] == "private-orbit"]
    firewall_events = [(event, payload["id"]) for _, event, payload in orbit if event.startswith("firewall.")]
    assert firewall_events == [
        ("firewall.created", "allow"), ("firewall.deleted", "allow"),
        ("firewall.created", "deny"), ("firewall.deleted", "deny"),
    ], (path, firewall_events)
    for operation in ids.values():
        admission = [i for i, (_, event, payload) in enumerate(orbit)
                     if event == "operation.created" and payload["id"] == operation]
        for request in (operation * 2 - 1, operation * 2):
            activity = [(i, event) for i, (_, event, payload) in enumerate(orbit)
                        if event.startswith("activity.") and payload["data"]["request_id"] == request]
            assert [event for _, event in activity] == ["activity.created", "activity.updated"], (path, request, activity)
            if request == operation * 2 - 1:
                assert len(admission) == 1 and activity[0][0] < admission[0] < activity[1][0], (
                    path, "admission ordering", orbit
                )

    progress = []
    for final in finals:
        identifier = final["id"]
        operation = ids[identifier]
        final["id"] = operation
        if final["target_type"] == "firewall_rule":
            assert final["target_id"] == operation_rules[identifier], final
            final["target_id"] = rules[final["target_id"]]
        final["input"]["rule_id"] = rules[final["input"]["rule_id"]]
        for step in final["steps"]:
            for field in ("started_at", "finished_at"):
                if step[field] is not None:
                    step[field] = "timestamp"
        for field in ("created_at", "started_at", "finished_at"):
            if final[field] is not None:
                final[field] = "timestamp"
        for channel in (f"private-operation.{operation}", "private-orbit"):
            updates = [payload for wire, event, payload in records
                       if wire == channel and event == "operation.updated" and payload["id"] == operation]
            assert updates, (path, "missing Operation updates", operation, channel)
            last = updates[-1]["data"]
            for field in ("status", "current_step", "sequence"):
                assert last[field] == final[field], (path, channel, field, last, final)
            if channel != "private-orbit":
                progress.append(updates)

    for row in attributed:
        print(json.dumps(row, separators=(",", ":")))
    return orbit, finals, progress



def project_capture(path, project_actions):
    requests, operations, targets = {}, {}, {}
    for line in (path / "projects").read_text().splitlines():
        action, attempt, request, identifier, *target = line.split()
        requests[request] = (action, attempt)
        operations[int(identifier)] = action
        if target and target[0] != "-":
            targets[int(identifier)] = int(target[0])
    publishers = Counter()
    for line in (path.parents[2] / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        publishers[runtime, *json.loads(notice)] += 1
    frames = []
    activity_ids = {}
    for frame in lines(path / "frames.jsonl"):
        event = frame["event"]
        payload = json.loads(frame["data"])
        identifier = payload["id"]
        data = payload["data"]
        if event == "operation.created" and identifier in operations:
            action, attempt = operations[identifier], "no"
            allocated_id = action
            if identifier in targets:
                assert data["target_id"] == targets[identifier] and data["target_type"] == "conn_pairing"
                data["target_id"] = "pairing"
        elif event.startswith("activity.") and data["request_id"] in requests:
            action, attempt = requests[data["request_id"]]
            allocated_id = normalize_activity(payload, f"{action}-{attempt}", activity_ids)
        else:
            continue
        assert frame["channel"] == "private-orbit", frame
        publisher = frame["channel"].removeprefix("private-"), event, identifier, data.get("sequence")
        assert publishers[path.name, *publisher] == 1, (path, publisher)
        other = "php" if path.name == "rust" else "rust"
        assert not publishers[other, *publisher], (path, "two publishers", publisher)
        normalize_record(payload, allocated_id)
        frames.append((action, attempt, event, payload))

    for action in project_actions:
        for attempt in ("no", "yes"):
            names = [event for name, replay, event, _ in frames if (name, replay) == (action, attempt)]
            expected = ["activity.created", "activity.updated"]
            if attempt == "no":
                expected.insert(1, "operation.created")
            assert names == expected, (path, action, attempt, names)
    return frames


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def compare_progress(expected, actual):
    sequences = [row["data"]["sequence"] for row in actual]
    assert all(type(sequence) is int for sequence in sequences)
    assert sequences == sorted(set(sequences)), ("repeated or reordered progress frame", sequences)
    assert canonical(expected) == canonical(actual), ("private Operation frames differ", expected, actual)


def main():
    base = Path(sys.argv[1])
    if len(sys.argv) == 2:
        samples = [(capture(path / "php"), capture(path / "rust")) for path in sorted(base.glob("[0-9]*"))]
        assert len(samples) >= 3, "The comparison requires at least three paired captures"
        for stock, routed in samples:
            assert canonical(stock[0]) == canonical(routed[0]), ("Orbit frames differ", stock[0], routed[0])
            assert canonical(stock[1]) == canonical(routed[1]), ("Final Operation state differs", stock[1], routed[1])
            for expected, actual in zip(stock[2], routed[2], strict=True):
                compare_progress(expected, actual)
    merge_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-project-merge"
    pairing_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-conn-pairing-create"
    revocation_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-conn-pairing-revoke"
    project_actions = ("inspect", "routine")
    if pairing_only:
        project_actions = ("pairing-create",)
    elif revocation_only:
        project_actions = ("pairing-revoke",)
    elif merge_only:
        project_actions = ("merge",)
    project_samples = sorted((base / "project").glob("[0-9]*"))
    assert len(project_samples) >= 3, "The comparison requires at least three Project captures"
    for path in project_samples:
        php_project = project_capture(path / "php", project_actions)
        rust_project = project_capture(path / "rust", project_actions)
        assert canonical(php_project) == canonical(rust_project), ("Project frames differ", php_project, rust_project)
    if pairing_only:
        print("conn-pairing-create-broadcast-parity=matched")
    elif revocation_only:
        print("conn-pairing-revoke-broadcast-parity=matched")
    else:
        print("project-merge-broadcast-parity=matched" if merge_only else "project-admission-broadcast-parity=matched")
    if len(sys.argv) == 2:
        print("broadcast-parity=matched replay=matched unauthorized=denied")


if __name__ == "__main__":
    main()

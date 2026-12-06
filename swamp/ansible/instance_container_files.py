"""Bring every existing Instance container to the image's shared files and the Node's Orbit root CA.

docs/reference/development-containers.md#existing-containers and #trust. A new container gets these files from its image. A container
made from an older image gets them here, written from the Node through the Incus file API, whether it is running, stopped or frozen.
Nothing restarts: every later process reads the files by itself.

- The dynamic linker reads its cache. A running container whose cache lacks a library of the runtime folder's `lib` runs
  `ldconfig -X` (no links: the folder is read-only). A stopped container loses its cache instead, and the stock `ldconfig.service`
  builds it again at its next start, because it runs when `/etc/ld.so.cache` is missing. A frozen container keeps its cache: it
  thaws without a boot, so nothing would rebuild it; its wake runs the check.
- The root CA goes in as the Node holds it and under its hashed name in the CA directory, where OpenSSL, curl and PHP look it up.
  A container that trusted an older root loses that root's hashed name. A running container whose CA bundle lacks the root runs
  `update-ca-certificates`; a stopped or frozen one gets the bundle at its wake.
- Chromium reads local roots only from the user's NSS store. `agent`'s store, `~/.pki/nssdb`, gets the runtime folder's trust
  module in `pkcs11.txt`: a missing store is made with only that entry, and a store without the entry gets it appended; nothing
  else in the file changes. `agent` owns these paths, so root never writes through them: only a running container gets the store,
  written by `agent` itself. A stopped or frozen container (which can wake at any moment) gets it at the next converge that finds it
  running. A container without `/home/agent`, with a path of another type, or whose library of the module (read from its dpkg
  status) is not the exact version the module needs gets no store; in the last case `agent` removes an Orbit entry it already has.
  Each is listed in `browser_trust` with its reason, and the run still passes: one container's own state never fails the converge.
- `incus exec` refuses a frozen container, so a frozen one gets only file writes and deletes.
- Each container that the Gateway names gets its presented machine name in `/etc/hostname`, the `PRETTY_HOSTNAME` line of
  `/etc/machine-info` and the `127.0.1.1` line of `/etc/hosts` (docs/reference/development-containers.md#the-machine-name), through
  the file API, by instance_machine_name.py `render`, whose text the task passes and which runs on the Node. Nothing restarts and the
  kernel hostname stays: it takes the file at the container's next start, and T3 its label at its next start.

`names` mode, a step of every Node converge's `check` tag: the presented machine name alone, as above, for each container that the
Gateway names, so the roles digest leaves the name list out (converge_input.ts churnFreeRole).

`t3` mode, its own step before the shared folders: each container with a T3 gets the root-owned drop-ins of its unit
(InstanceContainer::t3DropIns) through the file API, uid 0, gid 0, only where the text differs, running, stopped or frozen. A running
container with a new drop-in runs `systemctl daemon-reload` and joins the Node's restart list, `state`; `reload` names the whole list.
The agent folder's step then restarts each running server there once, with the folder's own restart if one is due, and removes only
completed entries (`t3_restart` mode, from instance-folder.yml). The restart uses `conn-server.service` when that unit is active,
and otherwise the image's `t3.service`. It does not stop, disable or replace `t3.service`. Right before each restart it reads that server's open runs, of every
thread, subagents and side chats included: a T3 with an open run, or whose runs cannot be read while its unit is active, does not
restart and stays on the list until a converge finds it idle. A frozen or stopped container stays on the list; a vanished container leaves it. A run
that fails between the reload and the restart leaves outstanding entries, so a later converge restarts them.
A stopped container reads the drop-in at its next boot, and a
frozen one, which refuses `incus exec`, at the first converge that finds it running and its unit not reloaded (NeedDaemonReload). The agent-owned files of a create (T3's settings, `.claude.json`,
Codex's configuration) are T3's and the agents' to change, so this mode never writes them.

The Node keeps a digest of the library names it last applied to every container, so a changed folder reaches stopped containers
too. Prints a JSON summary; a failed Incus call fails the run after every other container had its turn.
"""

import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

# The names the dynamic linker lists: a library's soname, with at most one version number after `.so`.
SONAME = re.compile(r"^lib.+\.so(\.[0-9]+)?$")
LINKER_CONFIGURATION = "/etc/ld.so.conf.d/zz-orbit-browser.conf"
CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"
# A Debian version as dpkg writes it; anything else in a container's status file is not repeated.
VERSION = re.compile(r"^[0-9A-Za-z.+:~-]{1,64}$")
class IncusFailure(Exception):
    pass


def incus(*args, stdin=None, ok=(0,), timeout=None):
    # A container's own bytes, such as its dpkg status or what its user prints, need not be UTF-8: they never fail a decode.
    result = subprocess.run(["incus", *args], input=stdin, capture_output=True, text=True, errors="surrogateescape", check=False,
                            timeout=timeout)
    if result.returncode not in ok:
        raise IncusFailure(f"incus {args[0]} {args[1] if len(args) > 1 else ''}: {result.stderr.strip()[:200]}")
    return result


def confirmed_state(project, name):
    """The container's state as Incus answers it when asked again: "gone", its status (such as "Running", "Stopped" or "Frozen"), or
    None when Incus gives no answer to rely on. A removal is admitted beside a role converge (NodeWorkAdmission), and a removal or an
    idle sleep stops a container, so a container listed at the start of a pass can be stopped or deleted before the pass reaches it.
    Only Incus's own not-found answer means gone; a failed read of any other kind is no proof, and the failure stands."""
    result = subprocess.run(["incus", "query", f"/1.0/instances/{name}?project={project}"], capture_output=True, text=True,
                            errors="surrogateescape", check=False, timeout=30)
    if result.returncode != 0:
        missing = re.fullmatch(
            rf'Error: (?:Failed to fetch instance "{re.escape(name)}" in project "{re.escape(project)}": )?Instance not found',
            result.stderr.strip())
        return "gone" if missing else None
    try:
        status = json.loads(result.stdout).get("status")
    except (ValueError, AttributeError):
        return None
    return status if isinstance(status, str) else None


def gone(project, name):
    """Whether Incus confirms, when asked again, that the container no longer exists."""
    return confirmed_state(project, name) == "gone"


# Work that only a running container takes (`incus exec`); a container that Incus confirms is no longer running gets the work of its
# state instead, as if the listing had named that state.
NOT_RUNNING = ("Stopped", "Frozen")


def subject_hash(pem):
    """OpenSSL's hashed name of a certificate, or None for text that is not one."""
    result = subprocess.run(["openssl", "x509", "-noout", "-subject_hash"], input=pem, capture_output=True, text=True, check=False)
    value = result.stdout.strip()
    return value if result.returncode == 0 and re.fullmatch(r"[0-9a-f]{8}", value) else None


def library_names(libraries):
    return sorted(name for name in os.listdir(libraries) if SONAME.match(name)) if os.path.isdir(libraries) else []


def pull(project, name, path):
    """A file's content in the container, or None when it is missing."""
    result = incus("file", "pull", "--project", project, name + path, "-", ok=(0, 1))
    return result.stdout if result.returncode == 0 else None


def installed(status, package):
    """The version of an installed amd64 package in a dpkg status file, or None."""
    for stanza in (status or "").split("\n\n"):
        fields = dict(line.split(": ", 1) for line in stanza.splitlines() if ": " in line and not line.startswith(" "))
        if fields.get("Package") == package and fields.get("Architecture") == "amd64" and fields.get("Status") == "install ok installed":
            return fields.get("Version")
    return None


def as_agent(project, name, trust, mode):
    """The store script (files/instance-browser-trust.sh) as `agent`, bounded inside the container and on the Node."""
    lines = trust["entry"].splitlines()
    return incus("exec", "--project", project, name, "--user", str(trust["uid"]), "--group", str(trust["gid"]), "--cwd", "/",
                 "--env", f"HOME={trust['home']}", "--", "timeout", "30", "sh", "-c", trust["script"], "instance-browser-trust", mode, trust["home"], trust["path"],
                 lines[0], lines[1], trust["entry"], *trust["directories"], ok=range(256), timeout=60)


def store(project, name, status, label, trust, summary):
    """`agent`'s NSS store names the trust module (docs/reference/development-containers.md#trust); the reason it does not, or None.
    Only `agent` writes it, and only in a running container: a stopped or frozen one can wake while the step runs."""
    if status != "Running":
        return "not running"
    held = installed(pull(project, name, "/var/lib/dpkg/status"), trust["library"])
    mismatch = None
    if held != trust["version"]:
        shown = "not installed" if held is None else held if VERSION.match(held) else "unreadable"
        mismatch = f"version mismatch: {shown} != {trust['version']}"
    result = as_agent(project, name, trust, "remove" if mismatch else "write")
    words = result.stdout.split()
    if result.returncode == 3:
        return "no agent home"
    if result.returncode == 4 and len(words) == 2 and words[0] in [*trust["directories"], trust["path"]]:
        return f"path refused: {words[0]} is {words[1]}"
    if result.returncode == 124:
        return "store failed: timeout"
    if result.returncode != 0 or words not in (["created"], ["appended"], ["removed"], ["unchanged"]):
        return f"store failed: exit {result.returncode}"
    if words != ["unchanged"]:
        summary["written"].append(label + trust["path"])
    return mismatch


def browser_trust(project, name, status, label, trust, summary):
    """The store, or its reason in `browser_trust`. Nothing here fails the container or the run."""
    try:
        reason = store(project, name, status, label, trust, summary)
    except subprocess.TimeoutExpired:
        reason = "store failed: timeout"
    except Exception as failure:  # noqa: BLE001 - one container's store never stops its other work or the next container
        reason = f"store failed: {type(failure).__name__}"
    if reason is not None:
        summary["browser_trust"].append({"container": label, "reason": reason})


def link_target(project, name, path):
    """Where a symlink in the container points, or None when the path is missing or is no link. The files API answers a link
    with its target as an absolute path."""
    result = incus("query", f"/1.0/instances/{name}/files?project={project}&path={path}", ok=(0, 1))
    value = result.stdout.strip()
    return value if result.returncode == 0 and value.startswith("/") and "\n" not in value else None


def delete(project, name, path):
    """Removes a file; only a missing file is no failure, anything else leaves it trusted."""
    result = incus("file", "delete", "--project", project, name + path, ok=(0, 1))
    if result.returncode and "does not exist" not in result.stderr:
        raise IncusFailure(f"incus file delete {path}: {result.stderr.strip()[:200]}")


# Incus 7 reads a container's files over SFTP and answers a missing one with exactly this text (instance_env_keys.py,
# instance_mail_line.py). Only it means missing.
MISSING_FILE = "Error: file does not exist"


def pull_named(project, name, path):
    """A file of the machine name, or None only when Incus says it does not exist; any other failed read fails the container, so a
    container that changed its state mid-read never gets a file rendered from nothing."""
    result = incus("file", "pull", "--project", project, name + path, "-", ok=(0, 1))
    if result.returncode and result.stderr.strip() != MISSING_FILE:
        raise IncusFailure(f"incus file pull {path}: {result.stderr.strip()[:200]}")
    return result.stdout if result.returncode == 0 else None


def kernel_hostname(project, name):
    """A running container's kernel hostname, or None when it cannot be read in five seconds: the alias then waits, the converge goes on."""
    try:
        return incus("exec", "--project", project, name, "--", "hostname", timeout=5).stdout.strip() or None
    except (IncusFailure, subprocess.TimeoutExpired):
        return None


def machine_name(project, name, status, label, presented, code, summary):
    """The three files of the presented name, each pushed only when instance_machine_name.py `render` changes it. A container without
    /etc/hosts keeps it missing: the line alone would drop localhost."""
    current = {path: pull_named(project, name, path) for path in ("/etc/hostname", "/etc/machine-info", "/etc/hosts")}
    # A running container keeps its kernel hostname until its next start, so the hosts line names it too.
    kernel = kernel_hostname(project, name) if status == "Running" else None
    rendered = subprocess.run(["python3", "-I", "-c", code, "render"], capture_output=True, text=True, check=False, input=json.dumps(
        {"files": current, "hostname": presented["hostname"], "pretty": presented["pretty"], "container": name, "kernel": kernel}))
    if rendered.returncode:
        raise IncusFailure(f"machine name render: {rendered.stderr.strip()[:200]}")
    for path, content in json.loads(rendered.stdout)["files"].items():
        if path == "/etc/hosts" and current[path] is None:
            continue
        incus("file", "push", "--project", project, "--uid", "0", "--gid", "0", "--mode", "0644", "-", name + path, stdin=content)
        summary["written"].append(label + path)


def container(project, row, files, trust, browser, libraries, names, libraries_changed, summary, presented=None, code=""):
    name, status = row["name"], row["status"]
    label = f"{project}/{name}"
    if status not in ("Running", "Stopped", "Frozen"):
        summary["skipped"].append(f"{label}: {status}")
        return
    try:
        written = set()
        # The root the container trusts now: its hashed name goes when the Node's root differs.
        held = pull(project, name, trust["path"])
        if held is not None and held != trust["content"]:
            old = subject_hash(held)
            if old is not None and old != trust["hash"]:
                delete(project, name, f"{trust['directory']}/{old}.0")
                summary["removed"].append(f"{label}{trust['directory']}/{old}.0")
        for file in files + trust["files"]:
            if pull(project, name, file["path"]) == file["content"]:
                continue
            incus("file", "push", "--project", project, "--create-dirs", "--uid", "0", "--gid", "0", "--mode", file["mode"], "-",
                  name + file["path"], stdin=file["content"])
            summary["written"].append(label + file["path"])
            written.add(file["path"])
        # The root's links, as `update-ca-certificates` makes them, so its rehash keeps them as they are.
        for path, target in trust["links"]:
            if link_target(project, name, path) == target:
                continue
            incus("file", "create", "--project", project, "--type=symlink", "--force", name + path, target)
            summary["written"].append(label + path)
        if status == "Running":
            if names or LINKER_CONFIGURATION in written:
                cache = incus("exec", "--project", project, name, "--", "ldconfig", "-p").stdout
                known = {line.split()[0] for line in cache.splitlines() if f"=> {libraries}/" in line}
                if LINKER_CONFIGURATION in written or set(names) - known:
                    incus("exec", "--project", project, name, "--", "ldconfig", "-X")
                    summary["ldconfig"].append(label)
            bundle = pull(project, name, CA_BUNDLE) or ""
            if trust["body"] not in bundle.replace("\r", ""):
                incus("exec", "--project", project, name, "--", "update-ca-certificates")
                summary["ca_bundle"].append(label)
        elif status == "Stopped" and (LINKER_CONFIGURATION in written or libraries_changed):
            # A missing cache is no failure: the stock unit builds it at the next start either way.
            incus("file", "delete", "--project", project, f"{name}/etc/ld.so.cache", ok=(0, 1))
            summary["cache_dropped"].append(label)
        elif status == "Frozen":
            summary["frozen"].append(label)
        # Last, so a failed read of a name file skips none of this container's trust and linker work.
        if presented is not None:
            machine_name(project, name, status, label, presented, code, summary)
    except IncusFailure as failure:
        state = confirmed_state(project, name)
        if state == "gone":
            summary["gone"].append(label)
            return
        if status == "Running" and state in NOT_RUNNING:
            # Stopped or frozen since the listing: its files and links again, and the cache or frozen work of its state.
            container(project, {**row, "status": state}, files, trust, browser, libraries, names, libraries_changed, summary,
                      presented, code)
            return
        summary["failed"].append(f"{label}: {failure}")
    browser_trust(project, name, status, label, browser, summary)


def converge(projects, files, trust_spec, browser, libraries, state, machine_names=(), machine_name_code=""):
    names = library_names(libraries)
    digest = hashlib.sha256("\n".join(names).encode()).hexdigest()
    state_file = Path(state)
    libraries_changed = (state_file.read_text().strip() if state_file.is_file() else "") != digest
    summary = {"written": [], "removed": [], "ldconfig": [], "ca_bundle": [], "cache_dropped": [], "frozen": [], "skipped": [],
               "browser_trust": [], "gone": [], "failed": []}
    try:
        pem = Path(trust_spec["source"]).read_text()
    except OSError:
        pem = ""
    digest_name = subject_hash(pem)
    if digest_name is None:
        print(json.dumps({"error_code": "instance.host_unavailable",
                          "message": f"The Node holds no readable Orbit root CA at {trust_spec['source']}: its base converge writes it.", **summary}))
        return 1
    directory = trust_spec["directory"]
    linked = f"{directory}/{Path(trust_spec['path']).stem}.pem"
    trust = {"path": trust_spec["path"], "content": pem, "hash": digest_name, "directory": directory,
             "body": "".join(line for line in pem.replace("\r", "").splitlines(keepends=True) if not line.startswith("-----")),
             "files": [{"path": trust_spec["path"], "content": pem, "mode": "0644"}],
             # The files API reports a link's target as an absolute path, so each target is written as the API reports it.
             "links": [(linked, trust_spec["path"]), (f"{directory}/{digest_name}.0", linked)]}
    # One list of every project, as the folder's restart reads it: a project that does not exist yet has no containers.
    rows = json.loads(incus("query", "/1.0/instances?all-projects=true&recursion=1").stdout)
    presented = {(entry["project"], entry["container"]): entry for entry in machine_names}
    for row in sorted((row for row in rows if row.get("project") in projects), key=lambda row: (row["project"], row["name"])):
        container(row["project"], row, files, trust, browser, libraries, names, libraries_changed, summary,
                  presented.get((row["project"], row["name"])), machine_name_code)
    if summary["failed"]:
        print(json.dumps({"error_code": "instance.host_unavailable", **summary}))
        return 1
    # The digest serves stopped containers. A skipped one has not seen these libraries, so the next converge drops a stopped cache
    # again; a frozen one keeps its cache and gets the check at its wake. A container listed in `browser_trust` has seen them.
    if not summary["skipped"]:
        state_file.parent.mkdir(parents=True, exist_ok=True)
        state_file.write_text(digest + "\n")
    print(json.dumps(summary))
    return 0


def names(projects, machine_names, code):
    """`names` mode: only the presented machine name of each listed container that Incus holds in `projects`, each file written only
    where its text differs. Every Node converge runs it, whether or not its roles phase runs, so a name that changed for a container that
    stays (a renamed Project) reaches it, while an Instance that comes or goes moves no roles digest. A container that went or that
    Incus does not list yet is no failure: its own create or removal owns it."""
    summary = {"written": [], "gone": [], "failed": []}
    presented = {(entry["project"], entry["container"]): entry for entry in machine_names}
    rows = json.loads(incus("query", "/1.0/instances?all-projects=true&recursion=1").stdout)
    for row in sorted((row for row in rows if row.get("project") in projects), key=lambda row: (row["project"], row["name"])):
        project, name, status = row["project"], row["name"], row["status"]
        entry = presented.get((project, name))
        if entry is None or status not in ("Running", "Stopped", "Frozen"):
            continue
        label = f"{project}/{name}"
        try:
            machine_name(project, name, status, label, entry, code, summary)
        except IncusFailure as failure:
            if confirmed_state(project, name) == "gone":
                summary["gone"].append(label)
            else:
                summary["failed"].append(f"{label}: {failure}")
    if summary["failed"]:
        print(json.dumps({"error_code": "instance.host_unavailable", **summary}))
        return 1
    print(json.dumps(summary))
    return 0


# The container image installs and enables t3.service. Node hosts do not run that unit.
# Converge restarts conn-server.service only when the container already has it active.
CONN_SERVER_UNIT = "conn-server.service"
INSTALLED_SERVER_UNIT = "t3.service"


def server_unit(project, name):
    """The server unit this container is running. An active conn-server.service is that unit.
    Otherwise the installed t3.service is read and restarted. Nothing here stops, disables or installs a unit."""
    shown = incus("exec", "--project", project, name, "--", "systemctl", "is-active", CONN_SERVER_UNIT, ok=(0, 3, 4), timeout=30)
    if shown.returncode == 0 and shown.stdout.strip() == "active":
        return CONN_SERVER_UNIT
    return INSTALLED_SERVER_UNIT


def t3_entry(entry, project, name, label, status, pending, state_file, summary):
    """One container's drop-ins in `status`. A container listed as running that Incus confirms has stopped or frozen since gets the
    work of that state; a confirmed-gone one is skipped."""
    try:
        changed = False
        for file in entry["files"]:
            if pull_named(project, name, file["path"]) == file["content"]:
                continue
            incus("file", "push", "--project", project, "--create-dirs", "--uid", "0", "--gid", "0", "--mode", file["mode"], "-",
                  name + file["path"], stdin=file["content"])
            summary["written"].append(label + file["path"])
            changed = True
        # A running unit that systemd has not reloaded since its drop-in changed: a container that was frozen at the write, or a
        # run that failed between the write and the reload. It gets the reload and the restart now.
        if not changed and status == "Running":
            changed = incus("exec", "--project", project, name, "--", "systemctl", "show", "-p", "NeedDaemonReload", "--value",
                            server_unit(project, name)).stdout.strip() == "yes"
        if changed and status == "Running":
            incus("exec", "--project", project, name, "--", "systemctl", "daemon-reload")
            if {"project": project, "name": name} not in pending:
                pending.append({"project": project, "name": name})
                state_file.parent.mkdir(parents=True, exist_ok=True)
                state_file.write_text(json.dumps(pending) + "\n")
        elif changed and status == "Frozen":
            summary["frozen"].append(label)
    except IncusFailure as failure:
        state = confirmed_state(project, name)
        if state == "gone":
            summary["gone"].append(label)
        elif status == "Running" and state in NOT_RUNNING:
            t3_entry(entry, project, name, label, state, pending, state_file, summary)
        else:
            summary["failed"].append(f"{label}: {failure}")


def t3_files(entries, state):
    """The T3 unit drop-ins of each container the Gateway names (`t3` mode). Prints the summary; a failed Incus call fails the run after
    every other container had its turn."""
    state_file = Path(state)
    pending = json.loads(state_file.read_text()) if state_file.is_file() else []
    summary = {"written": [], "reload": [], "frozen": [], "skipped": [], "gone": [], "failed": []}
    rows = {(row.get("project"), row["name"]): row["status"]
            for row in json.loads(incus("query", "/1.0/instances?all-projects=true&recursion=1").stdout)} if entries or pending else {}
    existing = [entry for entry in pending if (entry["project"], entry["name"]) in rows]
    if existing != pending:
        pending = existing
        if pending:
            state_file.write_text(json.dumps(pending) + "\n")
        else:
            state_file.unlink()
    for entry in sorted(entries, key=lambda entry: (entry["project"], entry["container"])):
        project, name = entry["project"], entry["container"]
        label, status = f"{project}/{name}", rows.get((project, name))
        if status not in ("Running", "Stopped", "Frozen"):
            summary["skipped"].append(f"{label}: {status or 'missing'}")
            continue
        t3_entry(entry, project, name, label, status, pending, state_file, summary)
    summary["reload"] = pending
    if summary["failed"]:
        print(json.dumps({"error_code": "instance.host_unavailable", **summary}))
        return 1
    print(json.dumps(summary))
    return 0


# The run states of a T3 thread whose turn is open: task-copy-turn.yml settles the same set.
T3_OPEN = ("preparing", "queued", "starting", "running", "waiting")
# Every open run of every thread, read-only from the server's own store. Neither server's `thread list` can serve: it lists one project,
# and it hides subagent children and side chats even with `includeSubagents` (T3 0.1.7's listProjectThreads), while a parent's
# status covers only its own runs. Both stores hold every thread's runs: T3 in `statev2.sqlite`, whose recovery index names the same
# open states, the Conn Server as `runs` entities in `engine.sqlite`. The unit's program names the store to read, but a unit switched to
# the other server keeps running the old one until its restart (instance-3728: unit on conn-server, T3 0.1.7 still running, no
# `engine.sqlite`), so a missing store falls back to the other server's. With neither store no thread ever ran here: idle. A store
# that cannot be read fails the read, and the container counts as busy. Runs as agent in the container, on stdin of the runtime
# folder's Node: `node - OPEN PROGRAM`; prints the open runs, each with its thread and run ID, the identity by which a run an ended copy
# turn recorded is known.
T3_OPEN_RUNS = r"""
const { DatabaseSync } = require("node:sqlite");
const { existsSync } = require("node:fs");
const [open, program] = process.argv.slice(-2);
const store = (conn) => process.env.HOME + "/.t3/userdata/" + (conn ? "engine.sqlite" : "statev2.sqlite");
const named = program.endsWith("/conn-server");
const conn = existsSync(store(named)) ? named : existsSync(store(!named)) ? !named : null;
if (conn === null) {
    process.stdout.write("[]");
    process.exit(0);
}
const db = new DatabaseSync(store(conn), { readOnly: true });
const runs = db.prepare(conn
    ? "SELECT thread_id AS threadId, id AS runId, json_extract(body, '$.status') AS status FROM entities WHERE kind = 'runs' AND json_extract(body, '$.status') IN (SELECT value FROM json_each(?))"
    : "SELECT thread_id AS threadId, run_id AS runId, status FROM orchestration_v2_projection_runs WHERE status IN (SELECT value FROM json_each(?))").all(open);
db.close();
process.stdout.write(JSON.stringify(runs));
"""


T3_UNREAD = "T3 is active and its open runs could not be read"


def abandoned_run(run, abandoned):
    """Whether the open run is one an ended copy turn left (InstanceHostIntent::t3Files `abandoned`): the exact run that turn recorded,
    on its thread. Identity only: a run of the same text, or of no recorded run, is not known to be that turn's, and defers."""
    return isinstance(run.get("runId"), str) and any(run.get("threadId") == known.get("thread") and run["runId"] == known.get("run")
                                                      for known in abandoned)


def t3_busy(project, name, program, abandoned=()):
    """Why T3 in the running container must not restart now, or None, and the threads of the open runs it ignored: an open run of any
    thread, or a read that failed while its unit is active. Only a run of exactly an identity in `abandoned`, which an ended copy turn
    left and no Orbit turn owns, holds nothing; an interactive turn, a side chat, a child or a new run on a reused thread still defers."""
    try:
        unit = server_unit(project, name)
        if unit != CONN_SERVER_UNIT and incus("exec", "--project", project, name, "--", "systemctl", "is-active", unit, ok=(0, 3, 4),
                                              timeout=30).stdout.strip() != "active":
            return None, [], unit
        listed = incus("exec", "--project", project, name, "--cwd", "/home/agent", "--", "/usr/sbin/runuser", "-u", "agent", "--",
                       "/usr/bin/env", "-i", "HOME=/home/agent", "PATH=/opt/orbit-runtime/current/bin:/usr/local/bin:/usr/bin:/bin",
                       "/usr/bin/timeout", "60", "node", "-", json.dumps(T3_OPEN), program, stdin=T3_OPEN_RUNS, timeout=90)
        runs = json.loads(listed.stdout)
    except (IncusFailure, subprocess.TimeoutExpired, ValueError) as failure:
        return f"{T3_UNREAD}: {str(failure)[:200]}", [], INSTALLED_SERVER_UNIT
    opened = [run for run in runs if run.get("status") in T3_OPEN]
    stale = [run for run in opened if abandoned_run(run, abandoned)]
    open_turns = sorted({run.get("threadId", "?") for run in opened if run not in stale})
    return f"open turn in {', '.join(open_turns)}" if open_turns else None, sorted({run.get("threadId", "?") for run in stale}), unit


def t3_restart(targets, t3_files, state):
    """The agent folder's T3 restarts (`t3_restart` mode): each running target whose T3 has no open turn restarts; a busy or failed one
    stays on the Node's restart list, `state`, for a later converge. Prints {restarted, deferred, stopped, gone, failed}, and `stale`,
    the threads whose abandoned runs a restart ignored, only when it ignored one; a failed restart fails the run after every other target had its turn."""
    state_file = Path(state)
    pending = json.loads(state_file.read_text()) if state_file.is_file() else []
    servers = {(entry["project"], entry["container"]): entry for entry in t3_files}
    summary = {"restarted": [], "deferred": [], "stopped": [], "gone": [], "failed": []}
    for target in targets:
        project, name = target["project"], target["name"]
        entry = {"project": project, "name": name}
        # A container the Gateway names no T3 for has none: nothing to ask.
        server = servers.get((project, name))
        if server is not None:
            reason, stale, unit = t3_busy(project, name, server["program"], server.get("abandoned", []))
        else:
            reason, stale, unit = None, [], INSTALLED_SERVER_UNIT
        if reason is None:
            try:
                if server is None:
                    unit = server_unit(project, name)
                incus("exec", "--project", project, name, "--", "systemctl", "try-restart", unit)
                summary["restarted"].append(entry)
                if stale:
                    summary.setdefault("stale", []).append({**entry, "threads": stale})
                pending = [held for held in pending if held != entry]
                continue
            except IncusFailure as failure:
                state = confirmed_state(project, name)
                if state == "gone":
                    summary["gone"].append(entry)
                    pending = [held for held in pending if held != entry]
                    continue
                if state == "Stopped":
                    # Stopped since the listing: T3 starts with its drop-ins at the next start; it stays on the list as a stopped one does.
                    summary["stopped"].append(entry)
                else:
                    summary["failed"].append(f"{project}/{name}: {failure}")
        elif reason.startswith(T3_UNREAD) and (state := confirmed_state(project, name)) in ("gone", "Stopped"):
            # Its open runs could not be read because it was deleted or stopped: nothing runs that needs the restart now.
            if state == "gone":
                summary["gone"].append(entry)
                pending = [held for held in pending if held != entry]
                continue
            summary["stopped"].append(entry)
        else:
            summary["deferred"].append({**entry, "reason": reason})
        if entry not in pending:
            pending.append(entry)
    if pending:
        state_file.parent.mkdir(parents=True, exist_ok=True)
        state_file.write_text(json.dumps(pending) + "\n")
    elif state_file.is_file():
        state_file.unlink()
    if summary["failed"]:
        print(json.dumps({"error_code": "instance.host_unavailable", **summary}))
        return 1
    print(json.dumps(summary))
    return 0


if __name__ == "__main__":
    spec = json.loads(sys.argv[1])
    if spec.get("mode") == "t3":
        sys.exit(t3_files(spec["t3_files"], spec["state"]))
    if spec.get("mode") == "names":
        sys.exit(names(spec["projects"], spec["machine_names"], spec["machine_name_code"]))
    if spec.get("mode") == "t3_restart":
        sys.exit(t3_restart(spec["targets"], spec["t3_files"], spec["state"]))
    sys.exit(converge(spec["projects"], spec["files"], spec["trust"], spec["browser_trust"], spec["libraries"], spec["state"],
                      spec["machine_names"], spec["machine_name_code"]))

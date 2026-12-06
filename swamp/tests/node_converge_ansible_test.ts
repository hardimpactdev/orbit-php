import { assert, assertEquals, assertMatch } from "jsr:@std/assert@1.0.19";
import { parse } from "jsr:@std/yaml@1.0.12";
import { fileURLToPath } from "node:url";
import { codeTree } from "./phase_code_fixture.ts";

/** The shipped code of every convergeInput call that does not test code. */
const shipped = await codeTree();
globalThis.addEventListener("unload", () => Deno.removeSync(shipped.tree, { recursive: true }));

/** The digest fields a converge intent carries (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change). */
const digestFixture = { recorded_digests: [] };

// Exercise real Ansible tasks locally, without an installer or a Node connection.
// Use the shape-gate Ansible environment to run this suite.
const taskPath = (name: string) => fileURLToPath(new URL(`../ansible/tasks/${name}.yml`, import.meta.url));
/** The play of the converge on the target Node. Other plays run on the hub and on the default's Node. */
const targetPlay = async () => (parse(await Deno.readTextFile(new URL("../ansible/operation-node-converge.yml", import.meta.url))) as Array<Record<string, unknown>>)
    .find((play) => play.hosts === "target") as { tasks: Array<Record<string, unknown>> } & Record<string, unknown>;
const recipe = JSON.parse(await Deno.readTextFile(new URL("../../apps/gateway/resources/machine-software/core.yaml", import.meta.url)));

Deno.test("generated converge vars preserve shell arguments, scalar strings and literal Jinja through Ansible", async () => {
    const { convergeInput, toolConvergeInput } = await import("../extensions/behaviors/operations/ansible-input/converge_input.ts");
    const folder = await Deno.makeTempDir();
    try {
        const fixture = {
            // The real app-dev intent includes find's negation argument. Tagging it !unsafe breaks Ansible's YAML loader.
            argv: ["find", "/etc/php", "-name", "*.conf", "!", "-name", "orbit.conf"],
            values: ["on", "off", "yes", "no", "true", "false", "null", "1", "01", "", "[]", "{}"],
            templates: ["{{ lookup('pipe', 'false') }}", "{% if false %}literal{% endif %}", "{# literal comment #}"],
            enabled: true, empty: null, count: 7,
        };
        const ssh = { identity_file: "/unused", target: { host: "localhost", port: 22, user: "unused", host_keys: ["ssh-ed25519 fixture"] } };
        await Deno.writeTextFile(`${folder}/intent.json`, JSON.stringify({ ...digestFixture, node_id: 7, ssh, roles: [], fixture }));
        await Deno.writeTextFile(`${folder}/plans.json`, "{}");
        await Deno.writeTextFile(`${folder}/roundtrip.json`, JSON.stringify([{
            hosts: "localhost", connection: "local", gather_facts: false,
            tasks: [{ name: "Read generated literal values", "ansible.builtin.copy": {
                dest: `${folder}/result.json`, content: "{{ converge_intent.fixture | to_json }}", mode: "0600",
            } }],
        }]));
        for (const prepare of [() => convergeInput(folder, 1, "/unused", "/unused", shipped.code), () => toolConvergeInput(folder, "/unused")]) {
            await prepare();
            const result = await new Deno.Command("ansible-playbook", {
                args: ["-i", "localhost,", "-e", `@${folder}/vars.yml`, `${folder}/roundtrip.json`],
                env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" }, stdout: "piped", stderr: "piped",
            }).output();
            assertEquals(result.code, 0, new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr));
            assertEquals(JSON.parse(await Deno.readTextFile(`${folder}/result.json`)), fixture);
            await Deno.remove(`${folder}/result.json`);
        }
    } finally { await Deno.remove(folder, { recursive: true }); }
});

async function localPlay(vars: Record<string, unknown>, tasks: unknown[], unchanged = true, read?: (output: string) => void) {
    const folder = await Deno.makeTempDir();
    try {
        const path = `${folder}/play.json`;
        await Deno.writeTextFile(path, JSON.stringify([{
            hosts: "localhost", connection: "local", gather_facts: false, vars, tasks,
        }]));
        const result = await new Deno.Command("ansible-playbook", {
            args: ["-i", "localhost,", path], stdout: "piped", stderr: "piped",
            env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" },
        }).output();
        const output = new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr);
        assertEquals(result.code, 0, output);
        if (unchanged) assertMatch(output, /changed=0\s/);
        read?.(output);
    } finally { await Deno.remove(folder, { recursive: true }); }
}

Deno.test("peer DNS routing domains stay literal and a second application changes nothing", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const state = `${folder}/domains`;
        const resolvectl = `${folder}/resolvectl`;
        await Deno.writeTextFile(state, "Link 2 (orbit): ~stale\n");
        // ~root is a valid routing domain and also an existing account on Linux and macOS.
        // The real command module must not turn it into that account's home directory.
        await Deno.writeTextFile(resolvectl, `#!/bin/sh\nset -eu\nif [ "$#" -eq 2 ]; then\n  cat '${state}'\nelse\n  shift 2\n  printf 'Link 2 (orbit): %s\\n' "$*" > '${state}'\nfi\n`);
        await Deno.chmod(resolvectl, 0o755);
        const tasks = parse(await Deno.readTextFile(taskPath("node-converge-network"))) as Array<Record<string, unknown>>;
        const peer = tasks.find((task) => task.name === "Reconcile the peer after its hub has completed")!;
        const dns = structuredClone((peer.block as Array<Record<string, unknown>>).filter((task) =>
            ["Read live split DNS domains", "Select the recorded DNS domains"].includes(task.name as string)
        ));
        for (const task of dns) {
            const command = task["ansible.builtin.command"] as { argv: string | string[] };
            if (Array.isArray(command.argv)) command.argv[0] = resolvectl;
            else command.argv = command.argv.replace("'resolvectl'", `'${resolvectl}'`);
        }
        const vars = { intent: { network: { apply: { peer: { domains: ["root"] } } } } };
        await localPlay(vars, dns, false);
        assertEquals(await Deno.readTextFile(state), "Link 2 (orbit): ~root\n");
        await localPlay(vars, dns);
        assertEquals(await Deno.readTextFile(state), "Link 2 (orbit): ~root\n");
    } finally { await Deno.remove(folder, { recursive: true }); }
});

for (const state of ["matching", "unavailable", "plan error", "invalid digest", "no caller"]) {
    Deno.test(`input ${state === "no caller" ? "needs no" : state === "matching" ? "accepts the matching" : "rejects the " + state} base CLI without writes`, async () => {
        const input = (await targetPlay()).tasks.filter((task) => ["Require the pinned Linux platform", "Require the recorded CLI pin only for a CLI caller"].includes(task.name as string));
        await localPlay({
            recipe, ansible_facts: { distribution: "Ubuntu", distribution_version: recipe.ubuntu.release, architecture: "x86_64" },
            secrets: { agent_verifier: "b".repeat(64) },
            intent: {
                agent: { url: "https://fixtures.invalid/agent", sha256: "a".repeat(64) },
                cli: state === "no caller" ? null : {
                    skip_reason: state === "unavailable" ? "release_unavailable" : null,
                    plan_error: state === "plan error" ? "fleet.cli_plan_failed" : null,
                    release: state === "unavailable" ? null : { url: "https://fixtures.invalid/cli", sha256: state === "invalid digest" ? "invalid" : "c".repeat(64) },
                },
            },
        }, [
            { name: "Record no input rejection yet", "ansible.builtin.set_fact": { rejected: false } },
            { name: "Validate actual base input", block: input, rescue: [{ name: "Record the input rejection", "ansible.builtin.set_fact": { rejected: true } }] },
            { name: "Require the correct input outcome", "ansible.builtin.assert": { that: `rejected == ${["matching", "no caller"].includes(state) ? "false" : "true"}`, quiet: true } },
        ]);
    });
}
const cases = [
    { name: "router does not select PHP or unrelated JavaScript runtimes", roles: ["router"], tools: [], checks: ["php_versions == []", "'php-common' not in tool_by_name", "'vp' not in tool_by_name", "'deno' not in tool_by_name", "'rustc' not in tool_by_name", "'caddy' in tool_by_name"] },
    { name: "app-dev selects its two PHP versions and JavaScript pins", roles: ["app-dev"], tools: [], checks: ["php_versions | sort == ['8.4', '8.5']", "'php-common' in tool_by_name", "'php8.4-fpm' in tool_by_name", "'php8.5-fpm' in tool_by_name", "'vp' in tool_by_name", "'chrome-headless-shell' not in tool_by_name"] },
    { name: "app-prod selects the recorded browser artifact", roles: ["app-prod"], tools: [], checks: ["php_versions == ['8.5']", "'php8.4-fpm' not in tool_by_name", "tool_by_name['chrome-headless-shell'].sha256 == recipe.tools['chrome-headless-shell'].artifacts.amd64.sha256", "'chrome-headless-shell' not in (deb_tools | map(attribute='name') | list)"] },
    { name: "a roleless recorded Composer Tool selects its manager and Git", roles: [], tools: [{ manager: "composer" }], checks: ["php_versions == []", "'composer' in tool_by_name", "'git' in tool_by_name", "'unzip' in tool_by_name", "'vp' not in tool_by_name", "'composer' in (ubuntu_tools | map(attribute='name') | list)"] },
    { name: "the Swamp Node selects the pinned Deno of the Tool helper and unzip for its archive", roles: ["swamp"], tools: [], checks: ["tool_by_name['deno'].sha256 == recipe.tools.deno.artifacts.amd64.sha256", "'unzip' in (ubuntu_tools | map(attribute='name') | list)", "'vp' not in tool_by_name"] },
    { name: "a roleless recorded VP Tool selects the locked JavaScript manager", roles: [], tools: [{ manager: "vp" }], checks: ["php_versions == []", "'vp' in tool_by_name", "'node' in tool_by_name", "'pnpm' in tool_by_name", "'bun' in tool_by_name", "'vp-cli' in tool_by_name", "'composer' not in tool_by_name"] },
];
for (const test of cases) {
    Deno.test(test.name, () => localPlay({ recipe, intent: { selected_roles: test.roles, tools: test.tools } }, [
        { name: "Select admitted software", "ansible.builtin.import_tasks": taskPath("node-converge-software-plan") },
        { name: "Require the scope contract", "ansible.builtin.assert": { that: test.checks, quiet: true } },
    ]));
}
for (const matches of [true, false]) {
    Deno.test(`the final software check ${matches ? "accepts a matching" : "rejects a drifted"} installed package without writes`, () => localPlay({
        intent: { selected_roles: [], tools: [{ manager: "apt" }] },
        recipe: {
            common: ["base-files"], roles: {}, php: { versions: {}, shared: [] },
            tools: { "base-files": { source: "ubuntu", package: "base-files", version: matches ? "{{ ansible_facts.packages['base-files'][0].version }}" : "not-the-admitted-pin" } },
        },
    }, [
        { name: "Read local fixture package metadata", "ansible.builtin.package_facts": { manager: "apt" } },
        { name: "Record no rejection yet", "ansible.builtin.set_fact": { rejected: false } },
        {
            name: "Run the real end check",
            block: [{ name: "Check admitted software", "ansible.builtin.import_tasks": taskPath("node-converge-software-check") }],
            rescue: [{ name: "Recognize only the expected pin refusal", "ansible.builtin.set_fact": { rejected: "{{ ansible_failed_task.name == 'Require every selected package pin' }}" } }],
        },
        { name: "Require the correct check outcome", "ansible.builtin.assert": { that: `rejected == ${matches ? "false" : "true"}`, quiet: true } },
    ]));
}

// The hold tasks of both files run with a dpkg whose selections live in a file; the module and the read are real.
Deno.test("package holds: a clean read skips the module, an unheld package is repaired once, check mode only reports, an unknown one fails", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const state = `${folder}/selections`;
        await Deno.writeTextFile(`${folder}/dpkg`, `#!/bin/sh
set -eu
if [ "$1" = --set-selections ]; then
  read -r name selection
  grep -v "^$name\t" '${state}' > '${state}.new' || true
  printf '%s\t%s\n' "$name" "$selection" >> '${state}.new'
  mv '${state}.new' '${state}'
elif [ "$#" -eq 1 ]; then
  cat '${state}'
elif ! grep "^$2\t" '${state}'; then
  echo "dpkg: no packages found matching $2" >&2
fi
`);
        await Deno.chmod(`${folder}/dpkg`, 0o755);
        const apt = parse(await Deno.readTextFile(taskPath("node-converge-apt"))) as Array<Record<string, unknown>>;
        const software = parse(await Deno.readTextFile(taskPath("node-converge-software"))) as Array<Record<string, unknown>>;
        const holds = [
            ...apt.filter((task) => ["Read which packages lack their hold", "Keep the file packages where they are"].includes(task.name as string)),
            software.find((task) => task.name === "Hold every recipe package at its pin")!,
        ];
        const vars = { deb_tools: [{ name: "incus" }], ubuntu_tools: [{ name: "git", package: "git" }, { name: "php", package: "php8.4-fpm" }] };
        const run = (extra: Record<string, unknown> = {}) => [{ name: "Converge the holds", environment: { PATH: `${folder}:${Deno.env.get("PATH")}` }, block: holds, ...extra }];
        const held = "incus\thold\ngit\thold\nphp8.4-fpm\thold\nother\tinstall\n";
        const loops = (output: string) => ["Keep the file packages where they are", "Hold every recipe package at its pin"]
            .map((name) => output.split(`TASK [${name}]`)[1].split("TASK [")[0].match(/\(item=[^)]+\)/g) ?? []);

        await Deno.writeTextFile(state, held);
        await localPlay(vars, run(), true, (output) => assertEquals(loops(output), [[], []]));

        const unheld = held.replace("git\thold", "git\tinstall");
        await Deno.writeTextFile(state, unheld);
        await localPlay(vars, run({ check_mode: true }), false, (output) => {
            assertMatch(output, /changed: \[localhost\] => \(item=git\)/);
            assertEquals(loops(output), [[], ["(item=git)"]]);
        });
        assertEquals(await Deno.readTextFile(state), unheld);
        await localPlay(vars, run(), false, (output) => {
            assertMatch(output, /changed=1\s/);
            assertEquals(loops(output), [[], ["(item=git)"]]);
        });
        assertEquals((await Deno.readTextFile(state)).split("\n").sort(), held.split("\n").sort());
        await localPlay(vars, run(), true, (output) => assertEquals(loops(output), [[], []]));

        await localPlay({ ...vars, ubuntu_tools: [...vars.ubuntu_tools, { name: "absent", package: "absent" }] }, [
            { name: "Record no failure yet", "ansible.builtin.set_fact": { failed_task: "" } },
            { name: "Converge the holds", block: run(), rescue: [{ name: "Record the failed task", "ansible.builtin.set_fact": { failed_task: "{{ ansible_failed_task.name }}" } }] },
            { name: "Require the unknown package to fail its hold", "ansible.builtin.assert": { that: "failed_task == 'Hold every recipe package at its pin'", quiet: true } },
        ], false);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("repository trust requires exactly one primary fingerprint, not a matching subkey or one of several keys, before any write", async () => {
    const tasks = parse(await Deno.readTextFile(taskPath("node-converge-tool-repository"))) as Array<Record<string, unknown>>;
    const repair = tasks.find((task) => task.name === "Verify a missing or different repository signing key")!;
    const block = repair.block as Array<Record<string, unknown>>;
    const trust = block.find((task) => task.name === "Require exactly the recorded primary key")!;
    const condition = (trust["ansible.builtin.assert"] as { that: string }).that;
    const fingerprint = "A".repeat(40);
    const other = "B".repeat(40);
    const key = (kind: string, fpr: string) => `${kind}:-:2048:1:1234:1234::::::scESC:\nfpr:::::::::${fpr}:\nuid:-::::1234::PUBLIC::Fixture public key::::::::::0:\n`;
    await localPlay({ ...(repair.vars as object), apt_repository: { signing_key: { fingerprint } } }, [
        { name: "Accept the sole admitted primary with unrelated subkey", "ansible.builtin.assert": { that: condition, quiet: true }, vars: { repository_candidate: { stdout: key("pub", fingerprint) + key("sub", other) } } },
        { name: "A matching trusted key needs no candidate download or publication", vars: { repository_key: { rc: 0, stdout: key("pub", fingerprint) } }, "ansible.builtin.assert": { that: `not (${repair.when})`, quiet: true } },
        ...[key("pub", other) + key("sub", fingerprint), key("pub", fingerprint) + key("pub", other), key("pub", fingerprint) + key("pub", fingerprint), ""].map((candidate) => ({
            name: "Reject a mismatched, multiple or absent primary", vars: { repository_candidate: { stdout: candidate } },
            "ansible.builtin.assert": { that: `not (${condition})`, quiet: true },
        })),
    ]);
    // Verification writes nothing; the preference, then the key, follow it, so a key that fails leaves the Node's files as they were.
    const writes = (task: Record<string, unknown>) => ["ansible.builtin.copy", "ansible.builtin.file", "ansible.builtin.command"].some((module) => module in task)
        && !String((task["ansible.builtin.command"] as { argv?: string[] } | undefined)?.argv ?? "").includes("--show-keys");
    assertEquals(block.filter(writes), []);
    const at = (name: string) => tasks.findIndex((task) => task.name === name);
    const verify = at("Verify a missing or different repository signing key");
    assertEquals(verify >= 0 && tasks.slice(0, verify).filter((task) => writes(task)).length, 0);
    assertEquals(verify < at("Hold the repository to its owned Tools before publishing it") && at("Hold the repository to its owned Tools before publishing it") < at("Publish only the verified repository key"), true);
});

Deno.test("a binary keyring and an armored key both verify from a private file, and a wrong key leaves nothing to publish", async () => {
    // The documented Rex key is a binary keyring: module output carries text only, so the candidate is read into a private file.
    const folder = await Deno.makeTempDir();
    const gnupg = await Deno.makeTempDir();
    const server = new Deno.Command("python3", { args: ["-u", "-m", "http.server", "0", "--bind", "127.0.0.1", "--directory", folder], stdout: "piped", stderr: "null" }).spawn();
    try {
        const gpg = (...args: string[]) => new Deno.Command("gpg", { args: ["--homedir", gnupg, "--batch", ...args], stdout: "piped", stderr: "piped" }).output();
        await gpg("--pinentry-mode", "loopback", "--passphrase", "", "--quick-gen-key", "Proof Key <proof@example.test>", "ed25519", "sign", "never");
        const colons = new TextDecoder().decode((await gpg("--with-colons", "--list-keys")).stdout);
        const fingerprint = colons.match(/^fpr:::::::::([A-F0-9]+):/m)![1];
        await Deno.writeFile(`${folder}/binary.gpg`, (await gpg("--export")).stdout);
        await Deno.writeFile(`${folder}/armored.asc`, (await gpg("--armor", "--export")).stdout);
        const line = new TextDecoder().decode((await server.stdout.getReader().read()).value);
        const port = line.match(/port (\d+)/)![1];
        const tasks = parse(await Deno.readTextFile(taskPath("node-converge-tool-repository"))) as Array<Record<string, unknown>>;
        const verify = tasks.find((task) => task.name === "Verify a missing or different repository signing key")!;
        const run = (key: string, expected: string) => [
            ...tasks.filter((task) => task.name === "Forget an earlier repository's verified key"),
            { name: "No recorded keyring", "ansible.builtin.set_fact": { repository_key: { rc: 2, stdout: "" } } },
            { ...verify, vars: { ...(verify.vars as object), apt_repository: { name: "proof", signing_key: { url: `http://127.0.0.1:${port}/${key}`, fingerprint: expected } } } },
            { name: "Require the verified candidate as its file", "ansible.builtin.command": { argv: ["gpg", "--batch", "--show-keys", "--with-colons", "{{ repository_verified_key }}"] }, register: "shown", changed_when: false },
            { name: "Require the recorded primary key in it", "ansible.builtin.assert": { that: `'${expected}' in shown.stdout`, quiet: true } },
            ...tasks.filter((task) => task.name === "Remove the signing-key candidate"),
        ];
        for (const key of ["binary.gpg", "armored.asc"]) {
            await localPlay({}, run(key, fingerprint), false);
        }
        // A key that does not hold the recorded primary fails before any trusted write, and keeps no key to publish.
        await localPlay({}, [
            { name: "Record no failure yet", "ansible.builtin.set_fact": { failed_task: "" } },
            { name: "Verify the wrong key", block: run("binary.gpg", "B".repeat(40)).slice(0, 3),
                rescue: [{ name: "Record the failed task", "ansible.builtin.set_fact": { failed_task: "{{ ansible_failed_task.name }}" } }] },
            { name: "Require the fingerprint refusal and no key to publish", "ansible.builtin.assert": { that: ["failed_task == 'Require exactly the recorded primary key'", "repository_verified_key is none"], quiet: true } },
        ], false);
    } finally {
        server.kill();
        await server.status;
        await Deno.remove(folder, { recursive: true });
        await Deno.remove(gnupg, { recursive: true });
    }
});

Deno.test("role phases accept generated extra vars without shadowing each role's intent", async () => {
    const { convergeInput } = await import("../extensions/behaviors/operations/ansible-input/converge_input.ts");
    const folder = await Deno.makeTempDir();
    try {
        const ssh = { identity_file: "/unused", target: { host: "localhost", port: 22, user: "unused", host_keys: ["ssh-ed25519 fixture"] } };
        const runtime = { analytics: null, websocket: null, gateway: null, gateway_dns: null, metrics: null, swamp: null, ci_host: false,
            groups: [], users: [], directories: [], files: [], secret_files: [], units: [], probes: [] };
        const roles = [1, 2].map((id) => ({ assignment_id: id, role: `fixture-${id}`, node_id: 7, ssh,
            publications: [], exporters: [], prometheus: null, runtime, php: [], directories: [], services: [],
            files: [{ path: `${folder}/role-${id}.txt`, content: `role ${id}\n`, owner: Deno.env.get("USER"), group: "", mode: "0600" }] }));
        const group = new TextDecoder().decode((await new Deno.Command("id", { args: ["-gn"] }).output()).stdout).trim();
        for (const role of roles) role.files[0].group = group;
        await Deno.writeTextFile(`${folder}/intent.json`, JSON.stringify({ ...digestFixture, node_id: 7, ssh, network: null, user: "unused", recipe: "{}", roles }));
        await Deno.writeTextFile(`${folder}/plans.json`, "{}");
        await convergeInput(folder, 1, fileURLToPath(new URL("../ansible/build_vars.py", import.meta.url)), "/unused", shipped.code);
        const production = await targetPlay();
        const tasks = (production.tasks as Array<Record<string, unknown>>).filter((task) => ["Reconcile selected recorded roles", "Check the selected role runtime"].includes(task.name as string));
        // Run the production includes and play vars through the same -e @vars.yml precedence as Swamp.
        await Deno.writeTextFile(`${folder}/phase.json`, JSON.stringify([{
            ...production, hosts: "localhost", connection: "local", become: false, tasks,
            handlers: [{ name: "Reload units", "ansible.builtin.debug": { msg: "Fixture has no system services" } }],
        }]));
        // Relative includes must resolve beside the production playbook.
        await Deno.symlink(fileURLToPath(new URL("../ansible/tasks", import.meta.url)), `${folder}/tasks`);
        // Production also has a playbook with the same basename as the runtime's renewal tasks.
        await Deno.symlink(fileURLToPath(new URL("../ansible/swamp-worker-renewal.yml", import.meta.url)), `${folder}/swamp-worker-renewal.yml`);
        for (const pass of [1, 2]) {
            const result = await new Deno.Command("ansible-playbook", {
                args: ["-i", "localhost,", "-e", `@${folder}/vars.yml`, "-e", `orbit_run=${folder}`, "--tags", "roles,check", `${folder}/phase.json`],
                env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" }, stdout: "piped", stderr: "piped",
            }).output();
            const output = new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr);
            assertEquals(result.code, 0, output);
            if (pass === 2) assertMatch(output, /changed=0\s/);
            for (const id of [1, 2]) assertEquals(await Deno.readTextFile(`${folder}/role-${id}.txt`), `role ${id}\n`);
        }
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("a node.converge of a CI Node reads the certificate of the default's Node, and its roles phase trusts that certificate", async () => {
    const { convergeInput } = await import("../extensions/behaviors/operations/ansible-input/converge_input.ts");
    const folder = await Deno.makeTempDir();
    try {
        const certificate = "-----BEGIN CERTIFICATE-----\nDEFAULT\n-----END CERTIFICATE-----";
        const ssh = { identity_file: "/unused", target: { host: "localhost", port: 22, user: "unused", host_keys: ["ssh-ed25519 fixture"] } };
        const sender = { identity_file: "/unused", target: { host: "10.44.0.9", port: 22, user: "orbit", host_keys: ["ssh-ed25519 sender"] } };
        const seed = { present: true, listen: "10.44.0.7:8444", trust: "orbit-proof-seed", project: "orbit-instances-nested", sender: { node_id: 9, ssh: sender } };
        const runtime = { analytics: null, websocket: null, gateway: null, gateway_dns: null, metrics: null, swamp: null, ci_host: false,
            groups: [], users: [], directories: [], files: [], secret_files: [], units: [], probes: [], proof_seed: seed };
        const role = { assignment_id: 1, role: "ci-runner", node_id: 7, ssh, publications: [], exporters: [], prometheus: null, runtime,
            php: [], directories: [], services: [], files: [] };
        await Deno.writeTextFile(`${folder}/intent.json`, JSON.stringify({ ...digestFixture, node_id: 7, ssh, network: null, user: "unused", recipe: "{}", roles: [role] }));
        await Deno.writeTextFile(`${folder}/plans.json`, "{}");
        await convergeInput(folder, 1, fileURLToPath(new URL("../ansible/build_vars.py", import.meta.url)), "/unused", shipped.code);
        const inventory = JSON.parse(await Deno.readTextFile(`${folder}/inventory.json`));
        assertEquals(inventory.all.children, { proof_seed_sender: { hosts: { n9: {} } } });
        assertMatch(await Deno.readTextFile(`${folder}/known_hosts`), /^10\.44\.0\.9 ssh-ed25519 sender$/m);
        // Both Nodes run here. A stub `incus` makes root's certificate on the default's Node and keeps each certificate the CI Node trusts.
        for (const host of Object.values(inventory.all.hosts)) Object.assign(host as Record<string, unknown>, { ansible_connection: "local" });
        await Deno.writeTextFile(`${folder}/inventory.json`, JSON.stringify(inventory));
        await Deno.mkdir(`${folder}/bin`);
        await Deno.writeTextFile(`${folder}/bin/incus`, `#!/bin/sh
case "$1 $2" in
  "remote generate-certificate") printf '%s\\n' '${certificate}' > '${folder}/client.crt';;
  "config get") echo;;
  "query --") echo '[]';;
  "config trust") cat "$4" >> '${folder}/trusted'; echo "$*" >> '${folder}/calls';;
  *) echo "$*" >> '${folder}/calls';;
esac
`);
        await Deno.chmod(`${folder}/bin/incus`, 0o755);
        // The production plays run beside a copy of their tasks, with root's files moved into the fixture folder.
        await new Deno.Command("cp", { args: ["-r", fileURLToPath(new URL("../ansible/tasks", import.meta.url)), `${folder}/tasks`] }).output();
        for (const [file, from, to] of [["proof-seed-certificate", "/root/.config/incus/client.crt", `${folder}/client.crt`],
            ["proof-seed-listener", "/run/orbit-proof-seed.crt", `${folder}/seed.crt`], ["proof-seed-listener", "owner: root, group: root, ", ""]]) {
            const path = `${folder}/tasks/${file}.yml`;
            await Deno.writeTextFile(path, (await Deno.readTextFile(path)).replaceAll(from, to));
        }
        await Deno.symlink(fileURLToPath(new URL("../ansible/swamp-worker-renewal.yml", import.meta.url)), `${folder}/swamp-worker-renewal.yml`);
        const plays = (parse(await Deno.readTextFile(new URL("../ansible/operation-node-converge.yml", import.meta.url))) as Array<Record<string, unknown>>)
            .filter((play) => ["proof_seed_sender", "target"].includes(play.hosts as string)).map((play) => play.hosts === "target"
                ? { ...play, become: false, tasks: (play.tasks as Array<Record<string, unknown>>).filter((task) => task.name === "Reconcile selected recorded roles"),
                    handlers: [{ name: "Reload units", "ansible.builtin.debug": { msg: "Fixture has no system services" } }] }
                : { ...play, become: false });
        await Deno.writeTextFile(`${folder}/phase.json`, JSON.stringify(plays));
        const result = await new Deno.Command("sh", {
            args: ["-c", `umask 022 && exec ansible-playbook -i ${folder}/inventory.json -e @${folder}/vars.yml -e orbit_run=${folder} --tags roles ${folder}/phase.json`],
            env: { PATH: `${folder}/bin:${Deno.env.get("PATH")}`, ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" }, stdout: "piped", stderr: "piped",
        }).output();
        assertEquals(result.code, 0, new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr));
        assertEquals(await Deno.readTextFile(`${folder}/trusted`), `${certificate}\n`);
        assertMatch(await Deno.readTextFile(`${folder}/calls`), /^config trust add-certificate \S+ --name orbit-proof-seed --restricted --projects orbit-instances-nested$/m);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("JavaScript repair replaces stale extracted runtimes and then skips matching state", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const allTasks = parse(await Deno.readTextFile(taskPath("node-converge-javascript"))) as Array<Record<string, unknown>>;
        const install = allTasks.find((task) => task.name === "Install the JavaScript tools")!;
        const block = install.block as Array<Record<string, unknown>>;
        const unpack = JSON.parse(JSON.stringify(block.find((task) => task.name === "Unpack the runtimes"))
            .replaceAll("/var/cache/orbit/js", `${folder}/cache`));
        const currentUser = Deno.env.get("USER")!;
        const currentGroup = new TextDecoder().decode((await new Deno.Command("id", { args: ["-gn"] }).output()).stdout).trim();
        const fixtureRecipe = structuredClone(recipe);
        const scope = `${folder}/scope`;
        const nodeHome = `${scope}/js_runtime/node/${recipe.tools.node.version}`;
        const entries = [
            { name: "node", dest: nodeHome, member: "node-dist/bin/node", binary: "bin/node" },
            { name: "vp-cli", dest: `${scope}/recipe/vp-cli`, member: "vp", binary: "vp" },
            { name: "pnpm", dest: `${scope}/recipe/pnpm`, member: "package/pnpm", binary: "package/pnpm" },
            { name: "bun", dest: `${scope}/recipe/bun`, member: "bun-linux-x64/bun", binary: "bun-linux-x64/bun" },
        ];
        await Deno.mkdir(`${folder}/cache`);
        for (const entry of entries) {
            const source = `${folder}/source-${entry.name}`;
            const candidate = `${source}/${entry.member}`;
            const extracted = `${entry.dest}/${entry.binary}`;
            await Deno.mkdir(candidate.slice(0, candidate.lastIndexOf("/")), { recursive: true });
            await Deno.writeTextFile(candidate, "pinned runtime\n");
            await Deno.mkdir(extracted.slice(0, extracted.lastIndexOf("/")), { recursive: true });
            await Deno.writeTextFile(extracted, "stale runtime\n");
            fixtureRecipe.tools[entry.name].artifacts.amd64.url = `https://fixtures.invalid/${entry.name}.tgz`;
            const archived = await new Deno.Command("tar", { args: ["-czf", `${folder}/cache/${entry.name}.tgz`, "-C", source, entry.member.split("/")[0]] }).output();
            assertEquals(archived.code, 0);
        }
        const checks = entries.map((entry) => ({
            name: `Read repaired ${entry.name}`, "ansible.builtin.slurp": { src: `${entry.dest}/${entry.binary}` }, register: "repaired",
        })).flatMap((read) => [read, {
            name: "Require the pinned extracted content", "ansible.builtin.assert": { that: "repaired.content | b64decode | trim == 'pinned runtime'", quiet: true },
        }]);
        const vars = { recipe: fixtureRecipe, scope, node_home: nodeHome, orbit_user: currentUser };
        const fixtureUnpack = JSON.parse(JSON.stringify(unpack).replaceAll('"group":"{{ orbit_user }}"', `"group":"${currentGroup}"`));
        await localPlay(vars, [
            { name: "Repair mismatched runtimes", when: install.when, vars: { js_current: false }, block: [fixtureUnpack] },
            ...checks,
        ], false);
        await localPlay(vars, [
            { name: "Skip matching runtimes", when: install.when, vars: { js_current: true }, block: [fixtureUnpack] },
            ...checks,
        ]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("node.add and node.converge apply the same kernel policy from the intent", async () => {
    const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
    const machine = (parse(await Deno.readTextFile(new URL("../ansible/operation-node-add.yml", import.meta.url))) as Array<{ tasks: Array<Record<string, unknown>> }>)[1];
    const imports = [base.find((task) => task.name === "Reconcile the kernel policy")!, machine.tasks.find((task) => task.name === "Apply the kernel policy")!];
    assertEquals(imports.map((task) => [String(task["ansible.builtin.import_tasks"]).replace(/^tasks\//, ""), task.vars]), [
        ["node-kernel-policy.yml", { kernel_policy: "{{ intent.kernel }}" }], ["node-kernel-policy.yml", { kernel_policy: "{{ intent.kernel }}" }],
    ]);
});

Deno.test("the kernel policy keeps a matching module file, such as one written by hand, and repairs a drifted one once", async () => {
    const folder = await Deno.makeTempDir();
    try {
        // Run the real task as a non-root user: only the ownership the fixture cannot set is left out.
        const tasks = parse(await Deno.readTextFile(taskPath("node-kernel-policy"))) as Array<Record<string, unknown>>;
        const copy = structuredClone(tasks.find((task) => task.name === "Write the kernel module policy")!);
        const module = copy["ansible.builtin.copy"] as Record<string, unknown>;
        delete module.owner;
        delete module.group;
        const path = `${folder}/orbit-no-sctp.conf`;
        const vars = { kernel_policy: { files: [{ path, content: "install sctp /bin/false\n" }], sysctl: [] } };
        await Deno.writeTextFile(path, "install sctp /bin/false\n");
        await Deno.chmod(path, 0o644);
        await localPlay(vars, [copy]);
        await Deno.writeTextFile(path, "install sctp /bin/true\n");
        await localPlay(vars, [copy], false);
        assertEquals(await Deno.readTextFile(path), "install sctp /bin/false\n");
        await localPlay(vars, [copy]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("the Gateway role and bootstrap create /run/orbit from the tmpfiles rule before the scheduler starts", async () => {
    const runtime = parse(await Deno.readTextFile(taskPath("gateway-runtime"))) as Array<Record<string, unknown>>;
    const create = runtime.find((task) => task.name === "Create the Gateway runtime folder")!;
    assertEquals(create["ansible.builtin.command"], { argv: ["systemd-tmpfiles", "--create", "{{ rt.gateway.tmpfiles }}"] });
    const bootstrap = (parse(await Deno.readTextFile(taskPath("gateway-swamp"))) as Array<Record<string, unknown>>).map((task) => task.name);
    const [write, apply, start] = ["Write the Gateway runtime folder rule", "Create the Gateway runtime folder", "Start the recorder"].map((name) => bootstrap.indexOf(name));
    assertEquals([write >= 0, write < apply, apply < start], [true, true, true]);
});

Deno.test("node.add and node.converge apply the same update policy from the intent", async () => {
    const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
    const machine = (parse(await Deno.readTextFile(new URL("../ansible/operation-node-add.yml", import.meta.url))) as Array<{ tasks: Array<Record<string, unknown>> }>)[1];
    const imports = [base.find((task) => task.name === "Reconcile the update policy")!, machine.tasks.find((task) => task.name === "Apply the update policy")!];
    assertEquals(imports.map((task) => [String(task["ansible.builtin.import_tasks"]).replace(/^tasks\//, ""), task.vars]), [
        ["node-update-policy.yml", { update_policy: "{{ intent.updates }}" }], ["node-update-policy.yml", { update_policy: "{{ intent.updates }}" }],
    ]);
});

Deno.test("node.add and node.converge reconcile the system bus before the agent starts", async () => {
    const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
    const names = base.map((task) => task.name);
    const bus = base.find((task) => task.name === "Reconcile the system bus")!;
    assertEquals(bus["ansible.builtin.import_tasks"], "node-system-bus.yml");
    assert(names.indexOf("Reconcile the system bus") < names.indexOf("Start the agent and restart only for managed changes"));
    const plays = parse(await Deno.readTextFile(new URL("../ansible/operation-node-add.yml", import.meta.url))) as Array<{ name: string; tasks: Array<Record<string, unknown>> }>;
    const machine = plays[1].tasks.find((task) => task.name === "Reconcile the system bus")!;
    assertEquals(machine["ansible.builtin.import_tasks"], "tasks/node-system-bus.yml");
    assert(plays.findIndex((play) => play.tasks.includes(machine)) < plays.findIndex((play) => play.name === "Install the Node agent"));
});

Deno.test("the agent phase clears the agent's start limit before it starts the agent, and fails only on a real reset failure", async () => {
    const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
    const names = base.map((task) => task.name);
    const reset = "Clear the agent's failed state and start limit";
    assert(names.indexOf("Reconcile the agent configuration and trust") < names.indexOf(reset));
    assertEquals(names.indexOf(reset) + 1, names.indexOf("Start the agent and restart only for managed changes"));
    const task = structuredClone(base.find((task) => task.name === reset)!);
    assertEquals(task["ansible.builtin.command"], { argv: ["systemctl", "reset-failed", "orbit-agent.service"] });
    delete task.when;
    const folder = await Deno.makeTempDir();
    try {
        // A fake systemctl that records its arguments and answers as systemd would for each case.
        const systemctl = `${folder}/systemctl`;
        const calls = `${folder}/calls`;
        const answer = `${folder}/answer`;
        await Deno.writeTextFile(systemctl, `#!/bin/sh\necho "$*" >> '${calls}'\n. '${answer}'\n`);
        await Deno.chmod(systemctl, 0o755);
        (task["ansible.builtin.command"] as { argv: string[] }).argv[0] = systemctl;
        // A crash-looping or failed agent: reset, never reported as a change.
        await Deno.writeTextFile(answer, "exit 0\n");
        await localPlay({}, [task]);
        assertEquals(await Deno.readTextFile(calls), "reset-failed orbit-agent.service\n");
        // A first install whose unit systemd has not loaded yet has nothing to reset.
        await Deno.writeTextFile(answer, "echo 'Failed to reset failed state of unit orbit-agent.service: Unit orbit-agent.service not loaded.' >&2\nexit 1\n");
        await localPlay({}, [task]);
        // Any other failure stops the converge.
        await Deno.writeTextFile(answer, "echo 'Failed to connect to system scope bus via local transport: No such file or directory' >&2\nexit 1\n");
        const play = `${folder}/play.json`;
        await Deno.writeTextFile(play, JSON.stringify([{ hosts: "localhost", connection: "local", gather_facts: false, tasks: [task] }]));
        const failed = await new Deno.Command("ansible-playbook", {
            args: ["-i", "localhost,", play], stdout: "piped", stderr: "piped", env: { ANSIBLE_NOCOLOR: "1" },
        }).output();
        assertEquals(failed.code, 2, new TextDecoder().decode(failed.stdout));
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("the system bus check passes on a socket and names the unreachable bus otherwise", async () => {
    const folder = await Deno.makeTempDir();
    const socket = `${folder}/system_bus_socket`;
    const listener = Deno.listen({ transport: "unix", path: socket });
    try {
        const tasks = parse(await Deno.readTextFile(taskPath("node-system-bus"))) as Array<Record<string, unknown>>;
        const check = ["Read the system bus socket", "Require the system bus"].map((name) => structuredClone(tasks.find((task) => task.name === name)!));
        assertEquals((check[0]["ansible.builtin.stat"] as { path: string }).path, "/run/dbus/system_bus_socket");
        const at = (path: string) => JSON.parse(JSON.stringify(check).replaceAll("/run/dbus/system_bus_socket", path));
        await localPlay({}, at(socket));
        for (const path of [`${folder}/missing`, folder]) {
            const play = `${folder}/play.json`;
            await Deno.writeTextFile(play, JSON.stringify([{ hosts: "localhost", connection: "local", gather_facts: false, tasks: at(path) }]));
            const result = await new Deno.Command("ansible-playbook", {
                args: ["-i", "localhost,", play], stdout: "piped", stderr: "piped",
                env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" },
            }).output();
            const output = new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr);
            assertEquals(result.code, 2, output);
            assertMatch(output, /systemd bus unreachable/);
        }
    } finally {
        listener.close();
        await Deno.remove(folder, { recursive: true });
    }
});

Deno.test("the update policy creates the missing folders and writes each file with its mode once, and sets the daily timers from the intent", async () => {
    const folder = await Deno.makeTempDir();
    try {
        // Run the real file task as a non-root user: only the ownership the fixture cannot set is left out.
        const tasks = parse(await Deno.readTextFile(taskPath("node-update-policy"))) as Array<Record<string, unknown>>;
        const [mkdir, copy] = ["Create the update policy folders", "Write the update policy"].map((name) => structuredClone(tasks.find((task) => task.name === name)!));
        for (const module of [mkdir["ansible.builtin.file"], copy["ansible.builtin.copy"]] as Array<Record<string, unknown>>) {
            delete module.owner;
            delete module.group;
        }
        const files = [{ path: `${folder}/52orbit-unattended-upgrades`, content: "Unattended-Upgrade::Automatic-Reboot \"false\";\n", mode: "0644" },
            { path: `${folder}/lib/orbit/reboot-due`, content: "#!/bin/sh\n", mode: "0755" }];
        await localPlay({ update_policy: { files } }, [mkdir, copy], false);
        assertEquals((await Deno.stat(`${folder}/lib/orbit/reboot-due`)).mode! & 0o777, 0o755);
        await localPlay({ update_policy: { files } }, [mkdir, copy]);
        const timers = tasks.find((task) => task.name === "Set the daily update timers")!["ansible.builtin.systemd_service"] as Record<string, unknown>;
        assertEquals([timers.enabled, timers.state], ["{{ update_policy.daily }}", "{{ 'started' if update_policy.daily else 'stopped' }}"]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

// The Tool helper is TypeScript that the tools phase runs on the Swamp Node. Production prepares the input inside the compiled Swamp binary:
// there `Deno.execPath()` names Swamp, which runs no script. This stand-in refuses `run` as that binary does.
const toolHelper = fileURLToPath(new URL("../extensions/behaviors/operations/ansible-input/converge_tool.ts", import.meta.url));
async function compiledSwamp(folder: string) {
    const path = `${folder}/swamp`;
    await Deno.writeTextFile(path, "#!/bin/sh\necho \"error: unknown command '$1'\" >&2\nexit 2\n");
    await Deno.chmod(path, 0o755);
    return path;
}
// The Tool phase reads and writes apt as root through Ansible's `become`; CI runs fixtures without sudo. This stand-in for sudo accepts
// only Ansible's non-interactive elevation to root, then runs the command as the test user with FIXTURE_BECOME_USER naming the target,
// so a fixture command can tell an elevated step from one that ran unprivileged.
async function fixtureSudo(folder: string) {
    const path = `${folder}/sudo`;
    await Deno.writeTextFile(path, `#!/bin/sh
user=
while [ $# -gt 0 ]; do
  case "$1" in
    -u) user=$2; shift 2 ;;
    -H|-S|-n) shift ;;
    -p) shift 2 ;;
    --) shift; break ;;
    -*) echo "fixture sudo: unexpected option $1" >&2; exit 64 ;;
    *) break ;;
  esac
done
[ "$user" = root ] || { echo "fixture sudo: elevation to '$user', not root" >&2; exit 65; }
FIXTURE_BECOME_USER=$user exec "$@"
`);
    await Deno.chmod(path, 0o755);
    return path;
}
async function toolsPhase(folder: string, runtime: string, tools: unknown[] | null = null, helper = toolHelper) {
    const tasks = structuredClone((await targetPlay()).tasks.filter((task) => (task.tags as string[]).includes("tools")));
    for (const task of tasks) {
        const imported = task["ansible.builtin.import_tasks"];
        if (typeof imported === "string") task["ansible.builtin.import_tasks"] = fileURLToPath(new URL(`../ansible/${imported}`, import.meta.url));
    }
    // A protected package is refused by the helper's own policy, before any machine read: one Tool failure with a working helper.
    const tool = { id: 3, manager: "apt", package: "tree", version_constraint: null, protected: ["tree"], repository: null };
    await Deno.writeTextFile(`${folder}/play.json`, JSON.stringify([{
        hosts: "localhost", connection: "local", gather_facts: false, tasks,
        vars: { intent: { node_id: 7, user: "orbit", tools: tools ?? [tool] }, converge_deno: runtime, converge_tool_helper: helper, orbit_run: folder,
            ansible_become_exe: await fixtureSudo(folder) },
    }]));
    const result = await new Deno.Command("ansible-playbook", {
        args: ["-i", "localhost,", `${folder}/play.json`], stdout: "piped", stderr: "piped",
        env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" },
    }).output();
    const recorded = await Deno.readTextFile(`${folder}/tools-result.json`).then(JSON.parse, () => null);
    return { code: result.code, output: new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr), recorded };
}

Deno.test("the Tool helper runs with the pinned Deno of the Swamp Node, not with the binary that prepares the input", async () => {
    const folder = await Deno.makeTempDir();
    const execPath = Deno.execPath;
    try {
        const swamp = await compiledSwamp(folder);
        const ssh = { identity_file: "/unused", target: { host: "localhost", port: 22, user: "unused", host_keys: ["ssh-ed25519 fixture"] } };
        await Deno.writeTextFile(`${folder}/intent.json`, JSON.stringify({ ...digestFixture, node_id: 7, ssh, roles: [] }));
        await Deno.writeTextFile(`${folder}/plans.json`, "{}");
        Deno.execPath = () => swamp;
        const { convergeInput } = await import("../extensions/behaviors/operations/ansible-input/converge_input.ts");
        await convergeInput(folder, 1, "/unused", toolHelper, shipped.code);
        const vars = parse(await Deno.readTextFile(`${folder}/vars.yml`)) as { converge_deno: string; converge_tool_helper: string };
        const install = parse(await Deno.readTextFile(taskPath("node-converge-deno"))) as Array<{ block?: Array<Record<string, unknown>> }>;
        const launcher = install.flatMap((task) => task.block ?? []).find((task) => task.name === "Publish Deno")!["ansible.builtin.file"] as { dest: string };
        assertEquals(vars.converge_deno, launcher.dest);
        assertEquals(vars.converge_tool_helper, toolHelper);
        // The software phase installs that launcher on the Swamp Node, and the end check reads it back.
        for (const name of ["node-converge-software", "node-converge-software-check"]) {
            const tasks = parse(await Deno.readTextFile(taskPath(name))) as Array<Record<string, unknown>>;
            assertEquals(tasks.filter((task) => task.when === "'deno' in tool_by_name").length, 1, name);
        }
    } finally {
        Deno.execPath = execPath;
        await Deno.remove(folder, { recursive: true });
    }
});

// The compiled Swamp binary is what main named as the runtime; a missing launcher is a Swamp Node whose software phase has not run yet.
for (const runtime of ["the compiled Swamp binary", "a missing Deno launcher"]) {
    Deno.test(`a Tool helper that cannot run with ${runtime} fails the tools phase and marks no Tool failed`, async () => {
        const folder = await Deno.makeTempDir();
        try {
            const path = runtime === "the compiled Swamp binary" ? await compiledSwamp(folder) : `${folder}/deno`;
            const phase = await toolsPhase(folder, path);
            assertEquals(phase.code, 2, phase.output);
            assertMatch(phase.output, /TASK \[Require a working Tool helper\][^]*The Tool helper does not run with \S+ on the Swamp Node, so no Tool was judged/);
            assertEquals(phase.recorded, null);
        } finally { await Deno.remove(folder, { recursive: true }); }
    });
}

Deno.test("with a working Tool helper, a refused Tool is marked failed alone and the tools phase succeeds", async () => {
    // A present package is taken over only for a Tool Orbit owns; `coreutils` stands in for one installed without Orbit.
    const folder = await Deno.makeTempDir();
    try {
        const aptVersion = await new Deno.Command("dpkg-query", { args: ["-W", "-f=${Version}", "dpkg"] }).output();
        assertEquals(aptVersion.code, 0);
        const observed = new TextDecoder().decode(aptVersion.stdout);
        const dashVersion = new TextDecoder().decode((await new Deno.Command("dpkg-query", { args: ["-W", "-f=${Version}", "dash"] }).output()).stdout);
        const protectedApt = { id: 3, manager: "apt", package: "tree", protected: ["tree"], repository: null };
        const unavailable = { id: 4, manager: "brew-cask", package: "font-orbit-test", protected: [], repository: null, manager_unavailable: true };
        const matchingApt = { id: 5, manager: "apt", package: "dpkg", protected: [], repository: null, desired_version: observed, owned: true };
        const matchingDash = { ...matchingApt, id: 6, package: "dash", desired_version: dashVersion };
        const unowned = { id: 7, manager: "apt", package: "coreutils", protected: [], repository: null, owned: false, tool_status: "installing" };
        const phase = await toolsPhase(folder, Deno.execPath(), [protectedApt, unavailable, matchingApt, matchingDash, unowned]);
        assertEquals(phase.code, 0, phase.output);
        assertMatch(phase.output, /tool\.package_protected/);
        assertMatch(phase.output, /tool\.manager_unsupported/);
        assertMatch(phase.output, /tool\.package_already_installed/);
        assertMatch(phase.output, /Refresh applicable apt candidate metadata[\s\S]*?skipping: \[localhost\]/);
        assertEquals(phase.recorded, [{ id: 3, status: "failed", installed_version: null },
            { id: 4, status: "failed", installed_version: null }, { id: 5, status: "installed", installed_version: observed },
            { id: 6, status: "installed", installed_version: dashVersion }, { id: 7, status: "failed", installed_version: null }]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("every Tools phase applies the Homebrew prefix rule from the Tool helper, and a second run changes nothing", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const tasks = parse(await Deno.readTextFile(taskPath("node-converge-tools"))) as Array<Record<string, unknown>>;
        const names = tasks.map((task) => task.name);
        const rule = names.indexOf("Make the Homebrew prefix readable");
        assertEquals(names.slice(rule - 2, rule + 1), ["Look for the Linux Homebrew prefix", "Compile the Homebrew prefix rule", "Make the Homebrew prefix readable"]);
        assertEquals([tasks[rule - 2].when, tasks[rule - 1].when, tasks[rule].when, tasks[rule].become], [undefined, "brew_prefix.stat.isdir | default(false)", "brew_prefix.stat.isdir | default(false)", false]);
        assertEquals(rule > names.indexOf("Record bounded Tool results"), true);
        const helper = fileURLToPath(new URL("../extensions/behaviors/operations/ansible-input/converge_tool.ts", import.meta.url));
        const compiled = await new Deno.Command(Deno.execPath(), { args: ["run", "--no-prompt", "--allow-read", helper, "readable"], stdout: "piped" }).output();
        const argv = JSON.parse(new TextDecoder().decode(compiled.stdout)) as string[];
        assertEquals(argv[1], "/home/linuxbrew/.linuxbrew");
        // The phase looks for the prefix it repairs, not for the brew program inside it.
        assertEquals((tasks[rule - 2]["ansible.builtin.stat"] as { path: string }).path, argv[1]);
        const prefix = `${folder}/prefix`;
        await Deno.mkdir(`${prefix}/Cellar/git/2.52.0`, { recursive: true });
        for (const path of ["", "/Cellar/git"]) await Deno.chmod(prefix + path, 0o700);
        await Deno.writeTextFile(`${folder}/play.json`, JSON.stringify([{ hosts: "localhost", connection: "local", gather_facts: false,
            vars: { brew_prefix: { stat: { exists: true, isdir: true } }, brew_readable: { stdout: JSON.stringify([argv[0], prefix, ...argv.slice(2)]) } },
            tasks: [tasks[rule]] }]));
        const apply = async () => {
            const result = await new Deno.Command("ansible-playbook", { args: ["-i", "localhost,", `${folder}/play.json`], stdout: "piped", stderr: "piped",
                env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" } }).output();
            const output = new TextDecoder().decode(result.stdout);
            assertEquals(result.code, 0, output);
            return output.match(/changed=(\d)/)![1];
        };
        assertEquals(await apply(), "1");
        assertEquals([(await Deno.stat(prefix)).mode! & 0o777, (await Deno.stat(`${prefix}/Cellar/git`)).mode! & 0o777], [0o755, 0o755]);
        assertEquals(await apply(), "0");
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("the Tools phase names every file of each removed repository, and only valid repository names", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const tasks = parse(await Deno.readTextFile(taskPath("node-converge-tools"))) as Array<Record<string, unknown>>;
        const removal = tasks.find((task) => task.name === "Remove each named apt repository's files")!;
        assertEquals(removal.become, true);
        await Deno.writeTextFile(`${folder}/play.json`, JSON.stringify([{ hosts: "localhost", connection: "local", gather_facts: false,
            vars: { intent: { removed_repositories: ["one", "../escape", "two-x"] } },
            tasks: [{ name: "Name the files", "ansible.builtin.debug": { msg: (removal["ansible.builtin.file"] as { path: string }).path }, loop: removal.loop }] }]));
        const result = await new Deno.Command("ansible-playbook", { args: ["-i", "localhost,", `${folder}/play.json`], stdout: "piped", stderr: "piped",
            env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" } }).output();
        const output = new TextDecoder().decode(result.stdout);
        assertEquals(result.code, 0, output);
        assertEquals([...output.matchAll(/"msg": "([^"]+)"/g)].map((match) => match[1]), [
            "/etc/apt/sources.list.d/orbit-one.sources", "/etc/apt/keyrings/orbit-one.gpg", "/etc/apt/preferences.d/orbit-one.pref",
            "/etc/apt/sources.list.d/orbit-two-x.sources", "/etc/apt/keyrings/orbit-two-x.gpg", "/etc/apt/preferences.d/orbit-two-x.pref",
        ]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("the apt repair refreshes even default sources as root without elevating control helpers", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const helper = `${folder}/helper.ts`;
        const refresh = `${folder}/refresh-euid`;
        const installed = `${folder}/installed`;
        await Deno.writeTextFile(installed, "1.0");
        await Deno.writeTextFile(refresh, "");
        await Deno.writeTextFile(helper, String.raw`
const mode = Deno.args[0];
const input = mode === "check" ? {} : JSON.parse(await new Response(Deno.stdin.readable).text());
const observed = ${JSON.stringify(installed)};
const refreshed = ${JSON.stringify(refresh)};
switch (mode) {
  case "check": console.log('{"ready":true}'); break;
  case "plan": console.log(JSON.stringify({version:["/bin/true"], inventory:["cat", observed],
    refresh:${JSON.stringify(["/bin/sh", "-c", 'printf %s "$FIXTURE_BECOME_USER" > "$1"', "fixture", refresh])}, candidate:["/bin/true"]})); break;
  case "inspect": console.log(JSON.stringify({needs_write: input.query.stdout !== "2.0"})); break;
  case "candidate":
    if (Deno.readTextFileSync(refreshed).trim() !== "root") throw new Error("no privileged refresh before selection");
    console.log(JSON.stringify({write:${JSON.stringify(["/bin/sh", "-c", 'printf 2.0 > "$1"', "fixture", installed])}})); break;
  case "verify": console.log(JSON.stringify({installed_version: input.query.stdout})); break;
}`);
        const tool = { id: 3, manager: "apt", package: "tree", desired_version: "2.0", protected: [], repository: null };
        const phase = await toolsPhase(folder, Deno.execPath(), [tool], helper);
        assertEquals(phase.code, 0, phase.output);
        assertEquals(phase.recorded, [{ id: 3, status: "installed", installed_version: "2.0" }], phase.output);
        assertEquals((await Deno.readTextFile(refresh)).trim(), "root");
        // The preference contract, read from what each task does rather than how it is named or how many tasks there are: a repository's
        // add computes its held preferences on the control host and writes them before anything of the repository is published; a Tool
        // joins its repository's preference only after the checkpoint records it installed. A failure writes no preference.
        type Task = Record<string, unknown>;
        // The tasks that run, in run order: a block stands for its own tasks, never for itself.
        const leaves = (items: Task[]): Task[] => items.flatMap((item) => item.block === undefined ? [item]
            : [...leaves(item.block as Task[]), ...leaves((item.rescue as Task[] | undefined) ?? [])]);
        const copied = (item: Task) => (item["ansible.builtin.copy"] ?? {}) as { dest?: string; content?: string };
        const writes = (item: Task, field: string) => new RegExp(`\\.${field}\\b`).test(String(copied(item).content ?? ""));
        const argv = (item: Task) => ((item["ansible.builtin.command"] ?? {}) as { argv?: unknown }).argv;
        const policy = (item: Task, mode?: string) => Array.isArray(argv(item)) && (argv(item) as string[]).includes("{{ converge_tool_helper }}")
            && (mode === undefined || (argv(item) as string[]).at(-1) === mode);
        const task = parse(await Deno.readTextFile(taskPath("node-converge-tool"))) as Task[];
        const add = leaves(parse(await Deno.readTextFile(taskPath("node-converge-repository"))) as Task[]);
        const repository = parse(await Deno.readTextFile(taskPath("node-converge-tool-repository"))) as Task[];
        const steps = leaves(task);
        const pins = steps.findIndex((item) => policy(item, "pins"));
        const computed = add.findIndex((item) => policy(item, "repository"));
        const publish = add.findIndex((item) => (item["ansible.builtin.include_tasks"] as { file?: string } | undefined)?.file === "node-converge-tool-repository.yml");
        const checkpoint = steps.findIndex((item) => String(copied(item).dest ?? "").endsWith("/tools-result.json"));
        const confirmed = steps.filter((item) => writes(item, "repository_preferences"));
        assertEquals(computed >= 0 && publish > computed, true, "the held preferences are computed before the repository is published");
        assertEquals(steps.some((item) => (item["ansible.builtin.include_tasks"] as { file?: string } | undefined)?.file === "node-converge-tool-repository.yml"), false,
            "a Tool never publishes its repository");
        assertEquals(confirmed.length, 1, "exactly one task writes the confirmed preference");
        assertEquals(checkpoint >= 0 && steps.indexOf(confirmed[0]) > checkpoint, true, "the confirmed preference is written only after the checkpoint");
        assertEquals(String(confirmed[0].when).includes("'installed'"), true, "the confirmed preference waits for a verified installation");
        const rescue = leaves(task.flatMap((item) => (item.rescue as Task[] | undefined) ?? []));
        assertEquals(rescue.some((item) => writes(item, "repository_preferences") || writes(item, "repository_preferences_held")), false, "a failure writes no preference");
        // Publishing holds the repository first: the held preference is written before the key or the source definition, and nothing else.
        const published = leaves(repository);
        const held = published.findIndex((item) => writes(item, "repository_preferences_held"));
        const firstWrite = published.findIndex((item) => /sources\.list\.d|keyrings/.test(String(copied(item).dest ?? "")) || (argv(item) as string[] | undefined)?.includes("--dearmor") === true);
        assertEquals(held >= 0 && firstWrite > held, true, "the held preference is written before anything of the repository is published");
        assertEquals(published.some((item) => writes(item, "repository_preferences")), false, "publishing writes only the held preference");
        // The privilege boundary: every policy helper step, the preferences included, runs on the control host unprivileged; the repository
        // runs privileged on the Node.
        const helpers = [...steps, ...add].filter((item) => policy(item));
        assertEquals(helpers.length > 0 && helpers.includes(steps[pins]) && helpers.includes(add[computed]), true);
        assertEquals(helpers.every((item) => item.delegate_to === "localhost" && item.become === false), true, "the policy helper runs on the control host, unprivileged");
        assertEquals([...steps, ...add].filter((item) => item.delegate_to === "localhost").every((item) => item.become === false), true);
        assertEquals(((add[publish]["ansible.builtin.include_tasks"] as { apply?: { become?: boolean } }).apply?.become), true);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

/** The roles-tagged tasks of the converge, each role standing in for a container step that kept `list` (none: no Instance host). */
async function rolesPhase(folder: string, list?: unknown[], deferred: string[] = []) {
    const tasks = structuredClone((await targetPlay()).tasks.filter((task) => (task.tags as string[]).includes("roles")));
    await Deno.writeTextFile(`${folder}/role.json`, JSON.stringify([list === undefined
        ? { name: "Apply a role without an Instance host", "ansible.builtin.debug": { msg: "no instance host" } }
        : { name: "Keep the containers without the browser trust store", "ansible.builtin.set_fact": { instance_browser_trust: list, instance_conn_server_restart_deferred: deferred } }]));
    for (const task of tasks) {
        const include = task["ansible.builtin.include_tasks"] as { file: string } | undefined;
        if (include) include.file = `${folder}/role.json`;
    }
    await Deno.writeTextFile(`${folder}/play.json`, JSON.stringify([{
        hosts: "localhost", connection: "local", gather_facts: false, tasks,
        vars: { intent: { node_id: 7, user: "orbit", roles: [{ role: "app-dev" }] }, orbit_run: folder },
    }]));
    const result = await new Deno.Command("ansible-playbook", {
        args: ["-i", "localhost,", `${folder}/play.json`], stdout: "piped", stderr: "piped",
        env: { ANSIBLE_NOCOLOR: "1", ANSIBLE_STDOUT_CALLBACK: "default" },
    }).output();
    const recorded = await Deno.readTextFile(`${folder}/roles-result.json`).then(JSON.parse, () => null);
    return { code: result.code, output: new TextDecoder().decode(result.stdout) + new TextDecoder().decode(result.stderr), recorded };
}

Deno.test("the roles phase records each container without Chromium's trust store for the result, and an empty list without an Instance host", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const listed = [{ container: "orbit-instances/instance-7", reason: "not running" }];
        const deferred = ["orbit-instances/instance-7"];
        let phase = await rolesPhase(folder, listed, deferred);
        assertEquals(phase.code, 0, phase.output);
        assertEquals(phase.recorded, { browser_trust: listed, conn_server_restart_deferred: deferred });
        await Deno.remove(`${folder}/roles-result.json`);
        phase = await rolesPhase(folder);
        assertEquals(phase.code, 0, phase.output);
        assertEquals(phase.recorded, { browser_trust: [], conn_server_restart_deferred: [] });
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("a converge writes the units of the Node's roles and reloads systemd once, never starts or restarts one, and a current unit changes nothing", async () => {
    const folder = await Deno.makeTempDir();
    try {
        const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
        const [write, load] = ["Write the units of the Node's roles", "Load the changed role units"].map((name) => structuredClone(base.find((task) => task.name === name)!));
        assertEquals(load["ansible.builtin.systemd"], { daemon_reload: true });
        // No task of the base names a role unit to start, stop or restart: the running service keeps its process.
        for (const task of base) {
            const unit = JSON.stringify(task["ansible.builtin.systemd"] ?? task["ansible.builtin.systemd_service"] ?? {});
            assertEquals(/orbit-(swamp|websocket)/.test(unit), false, JSON.stringify(task));
        }
        // The real write task into a fixture folder, as a non-root user; the reload is recorded instead of run.
        const copy = write["ansible.builtin.copy"] as Record<string, unknown>;
        copy.dest = `${folder}/{{ item.name }}`;
        delete copy.owner;
        delete copy.group;
        const marker = `${folder}/reloads`;
        delete load["ansible.builtin.systemd"];
        load["ansible.builtin.shell"] = `echo reload >> '${marker}'`;
        const role_units = [{ name: "orbit-swamp-worker@.service", content: "[Unit]\nDescription=worker %i\n" },
            { name: "orbit-websocket.service", content: "[Unit]\nDescription=Reverb\n" }];
        await localPlay({ intent: { role_units } }, [write, load], false);
        assertEquals(await Deno.readTextFile(`${folder}/orbit-swamp-worker@.service`), role_units[0].content);
        assertEquals(await Deno.readTextFile(`${folder}/orbit-websocket.service`), role_units[1].content);
        assertEquals(await Deno.readTextFile(marker), "reload\n");
        // A Node whose units are current: changed 0 and no reload.
        await localPlay({ intent: { role_units } }, [write, load]);
        assertEquals(await Deno.readTextFile(marker), "reload\n");
        // A Node without these roles writes nothing.
        await localPlay({ intent: { role_units: [] } }, [write, load]);
    } finally { await Deno.remove(folder, { recursive: true }); }
});

Deno.test("the base converge installs the executor only from its intent, after the agent, refusing an unplanned release first", async () => {
    const base = (parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>);
    const names = base.map((task) => task.name);
    const install = base.find((task) => task.name === "Install the executor on a Node whose roles need it")!;
    assertEquals([install.when, install["ansible.builtin.include_tasks"]], ["intent.executor | default(None) != None", "node-executor.yml"]);
    assertEquals(names.indexOf("Start the agent and restart only for managed changes") < names.indexOf(install.name as string), true);

    const steps = parse(await Deno.readTextFile(taskPath("node-executor"))) as Array<Record<string, unknown>>;
    // Rollout: a skip reason in the intent is recorded in the run and installs nothing; without one the install is required.
    assertEquals([steps[0].when, (steps[0]["ansible.builtin.debug"] as Record<string, string>).msg],
        ["intent.executor.skip != None", "executor install skipped: {{ intent.executor.skip }}"]);
    assertEquals(steps[1].when, "intent.executor.skip == None");
    const tasks = steps[1].block as Array<Record<string, unknown>>;
    assertEquals(tasks[0]["ansible.builtin.assert"], { that: ["intent.executor.plan_error == None"], fail_msg: "{{ intent.executor.plan_error | string }}", quiet: true });
    const replace = tasks.find((task) => task.name === "Reconcile the pinned executor binary")!;
    assertEquals((replace.vars as Record<string, Record<string, string>>).converge_replacement.sha256, "{{ intent.executor.sha256 }}");
    const sudoers = tasks.find((task) => task.name === "Allow the Node user the one relay command")!["ansible.builtin.copy"] as Record<string, string>;
    assertEquals([sudoers.mode, sudoers.validate], ["0440", "/usr/sbin/visudo -cf %s"]);
    const files = (tasks.find((task) => task.name === "Reconcile the executor's keys, Node id, allowlist, restore pool and unit")!.loop as Array<{ path: string }>).map((file) => file.path);
    assertEquals(files, ["/etc/orbit/executor/gateway.pub", "/etc/orbit/executor/node", "/etc/orbit/executor/enabled", "/etc/orbit/executor/restore-threads",
        "/etc/systemd/system/orbit-executor.service"]);
});

Deno.test("a converge before the executor's rollout records why it skips the install and changes nothing", async () => {
    const steps = parse(await Deno.readTextFile(taskPath("node-executor"))) as Array<Record<string, unknown>>;
    // The static import of the shared replacement cannot resolve from a temporary play; the skipped block runs none of it.
    const install = { ...steps[1], block: (steps[1].block as Array<Record<string, unknown>>).filter((task) => !task["ansible.builtin.import_tasks"]) };
    let output = "";
    await localPlay({ intent: { executor: { skip: "executor.release_missing", plan_error: null } } }, [steps[0], install], true, (text) => output = text);
    assertMatch(output, /executor install skipped: executor\.release_missing/);
});

for (const planError of [null, "executor.keys_invalid"]) {
    Deno.test(`the executor plan check ${planError === null ? "accepts a valid plan" : "rejects an invalid plan with its error code"} without writes`, async () => {
        const steps = parse(await Deno.readTextFile(taskPath("node-executor"))) as Array<Record<string, unknown>>;
        // The real block with only its plan check: the later install tasks need a Node.
        const check = { ...steps[1], block: (steps[1].block as Array<Record<string, unknown>>).slice(0, 1) };
        await localPlay({ intent: { executor: { skip: null, plan_error: planError } } }, [
            { name: "Record no plan rejection yet", "ansible.builtin.set_fact": { rejected: null } },
            { name: "Run the real plan check", block: [check],
                rescue: [{ name: "Record the plan rejection", "ansible.builtin.set_fact": { rejected: "{{ ansible_failed_result.msg }}" } }] },
            { name: "Require the correct plan outcome", "ansible.builtin.assert": {
                that: planError === null ? ["rejected == None"] : [`rejected == '${planError}'`], quiet: true } },
        ]);
    });
}

for (const automatic of [true, false]) {
    Deno.test(`${automatic ? "an automatic converge leaves a newer selected CLI to fleet delivery" : "a hand converge selects the recorded CLI release"}`, async () => {
        const folder = await Deno.makeTempDir();
        try {
            // A CI caller whose self-update selected a newer release than the converge's recorded pin.
            await Deno.writeTextFile(`${folder}/orbit-0.2163.0`, "newer\n");
            await Deno.writeTextFile(`${folder}/orbit-0.2162.0`, "pinned\n");
            await Deno.symlink(`${folder}/orbit-0.2163.0`, `${folder}/orbit`);
            const base = parse(await Deno.readTextFile(taskPath("node-converge-base"))) as Array<Record<string, unknown>>;
            const names = ["Require a valid recorded CLI release", "Reconcile the recorded CLI release", "Retire the packaged CLI where it has no caller"];
            const tasks = structuredClone(base.filter((task) => names.includes(task.name as string)));
            assertEquals(tasks.length, names.length);
            const reconcile = tasks[1];
            // Only the link selection runs here: the pinned file is already present, and the profile goes to the fixture folder.
            reconcile.block = [{ name: "Select the pinned CLI release", "ansible.builtin.file": { src: `${folder}/orbit-{{ intent.cli.release.version }}`, dest: `${folder}/orbit`, state: "link", force: true } },
                { name: "Reconcile the recorded CLI profile", "ansible.builtin.copy": { dest: `${folder}/config.json`, content: "{{ intent.cli.profile }}", mode: "0600" } }];
            assertEquals((base.find((task) => task.name === "Reconcile the recorded CLI release")!.block as Array<Record<string, unknown>>).map((task) => task.name),
                ["Install the pinned CLI", "Select the pinned CLI release", "Create the CLI profile folder", "Reconcile the recorded CLI profile"]);
            const retire = tasks[2];
            delete retire["ansible.builtin.import_tasks"];
            delete retire.vars;
            retire["ansible.builtin.file"] = { path: `${folder}/orbit`, state: "absent" };
            const target = (await targetPlay()).tasks;
            const check = JSON.stringify(target).match(/"when":"intent\.cli != None and not \(([^"]+)\)"/g) ?? [];
            // The input and artifact checks of the target play follow the same ownership.
            assertEquals(check.length, 2);
            for (const when of check) assertMatch(when, /intent\.automatic \| default\(false\)/);
            await localPlay({ intent: { automatic, cli: { plan_error: null, profile: "{}", release: { version: "0.2162.0", url: "https://fixtures.invalid/cli", sha256: "c".repeat(64) } } } }, tasks, automatic);
            assertEquals(await Deno.realPath(`${folder}/orbit`), await Deno.realPath(`${folder}/orbit-${automatic ? "0.2163.0" : "0.2162.0"}`));
        } finally { await Deno.remove(folder, { recursive: true }); }
    });
}

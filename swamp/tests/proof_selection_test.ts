/** Validates `swamp/proof/selection.txt`: every rule parses under the Gateway/CI grammar and every listed command resolves to a real cases file (or is explicitly allowlisted as uncovered). */
import { assert, assertEquals, assertThrows } from "jsr:@std/assert@1";
import { fromFileUrl, join } from "jsr:@std/path@1";
import { parse as parseYaml } from "jsr:@std/yaml@1.0.12";

const ROOT = fromFileUrl(new URL("../../", import.meta.url));
/** A repository-shaped root whose only cases file, `database/import.cases.yaml`, declares no cases. */
const EMPTY_CASES_ROOT = join(ROOT, "swamp/tests/fixtures/proof-selection-empty-cases/");
const GLOB_PATTERN = /^[^\s\\\[\]{}!/][^\s\\\[\]{}!]*$/;
const COMMAND_PATTERN = /^[a-z][a-z0-9_-]*(?::[a-z][a-z0-9_-]*)+$/;

/**
 * Commands intentionally named in `swamp/proof/selection.txt` whose fleet proof `.cases.yaml` files do not exist yet.
 * `ProofSelection::byCommand` records these as uncovered rather than failing; once a cases file is added, remove it here.
 */
const UNCOVERED_COMMANDS = new Set<string>([
    "node:access:add",
    "node:access:remove",
    "node:add",
    "node:role:relocate",
    "node:wireguard-key",
]);

type ParsedRule =
    | { line: number; glob: string; kind: "skip" }
    | { line: number; glob: string; kind: "everything" }
    | { line: number; glob: string; kind: "none"; reason: string }
    | { line: number; glob: string; kind: "commands"; commands: string[] };

function selectionRegex(glob: string): RegExp {
    let pattern = "^";
    for (let i = 0; i < glob.length;) {
        if (glob.startsWith("**/", i)) {
            pattern += "(?:.*/)?";
            i += 3;
        } else if (glob.startsWith("**", i)) {
            pattern += ".*";
            i += 2;
        } else if (glob[i] === "*") {
            pattern += "[^/]*";
            i += 1;
        } else if (glob[i] === "?") {
            pattern += "[^/]";
            i += 1;
        } else {
            pattern += glob[i].replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
            i += 1;
        }
    }
    return new RegExp(`${pattern}$`);
}

/**
 * The complete list as the CI planner reads it (`bin/ci-build-plan`, `selection_with_fragments`): selection.txt with each
 * operation's file of `swamp/proof/selection.d/` spliced in after its one `# @include selection.d/*.txt` line, in file name order.
 */
function readSelection(root: string = ROOT): string {
    const text = Deno.readTextFileSync(join(root, "swamp/proof/selection.txt"));
    const directory = join(root, "swamp/proof/selection.d");
    const names = [...Deno.readDirSync(directory)].filter((entry) => entry.isFile).map((entry) => entry.name).sort();
    const lines = text.split("\n");
    const marks = lines.flatMap((line, index) => line.trim() === "# @include selection.d/*.txt" ? [index] : []);
    assertEquals(marks.length, 1, "selection.txt needs exactly one `# @include selection.d/*.txt` line");
    // A glob lives in one place (bin/ci-build-plan, selection_with_fragments): a fragment line repeating another file's glob would
    // win by sort order and drop that line's commands.
    const globs = (body: string) => body.split("\n").map((line) => line.trim()).filter((line) => line && !line.startsWith("#")).map((line) => line.split(/\s+/)[0]);
    const owner = new Map(globs(text).map((glob) => [glob, "swamp/proof/selection.txt"]));
    for (const name of names) {
        for (const glob of globs(Deno.readTextFileSync(join(directory, name)))) {
            assert(!owner.has(glob), `swamp/proof/selection.d/${name} repeats the glob ${glob} of ${owner.get(glob)}; edit that line where it lives`);
            owner.set(glob, `swamp/proof/selection.d/${name}`);
        }
    }
    const body = names.flatMap((name) => {
        assert(/^[a-z0-9][a-z0-9_-]*\.txt$/.test(name), `swamp/proof/selection.d/${name} is not a lower-case <name>.txt file`);
        return [`# swamp/proof/selection.d/${name}`, ...Deno.readTextFileSync(join(directory, name)).replace(/\n$/, "").split("\n")];
    });
    return [...lines.slice(0, marks[0] + 1), ...body, ...lines.slice(marks[0] + 1)].join("\n");
}

function parseSelection(text: string): ParsedRule[] {
    const rules: ParsedRule[] = [];
    const lines = text.split(/\r\n|\n|\r/);
    for (let index = 0; index < lines.length; index++) {
        const line = lines[index].trim();
        const lineNumber = index + 1;
        if (!line || line.startsWith("#")) continue;
        const match = /^(\S+)\s+(.+)$/.exec(line);
        assert(match !== null, `selection.txt line ${lineNumber}: expected '<glob> <value>'`);
        const [, glob, rawValue] = match;
        assert(GLOB_PATTERN.test(glob), `selection.txt line ${lineNumber}: invalid glob [${glob}]`);
        const value = rawValue.trim();
        if (value === "skip") {
            rules.push({ line: lineNumber, glob, kind: "skip" });
        } else if (value === "*") {
            rules.push({ line: lineNumber, glob, kind: "everything" });
        } else if (value.startsWith("none:")) {
            const reason = value.slice(5).trim();
            assert(reason.length > 0, `selection.txt line ${lineNumber}: 'none:' requires a reason`);
            rules.push({ line: lineNumber, glob, kind: "none", reason });
        } else {
            const commands = value.split(/\s+/);
            for (const command of commands) {
                assert(COMMAND_PATTERN.test(command), `selection.txt line ${lineNumber}: invalid command [${command}]`);
            }
            rules.push({ line: lineNumber, glob, kind: "commands", commands });
        }
    }
    return rules;
}

function casesFileFor(command: string): string {
    const colon = command.indexOf(":");
    const family = command.slice(0, colon);
    const name = command.slice(colon + 1).replaceAll(":", "-");
    return `swamp/proof/${family}/${name}.cases.yaml`;
}

type CasesSpec = { command?: unknown; cases?: unknown };

function readCasesSpec(command: string, root: string = ROOT): CasesSpec | null {
    const path = join(root, casesFileFor(command));
    try {
        if (!Deno.statSync(path).isFile) return null;
    } catch {
        return null;
    }
    return parseYaml(Deno.readTextFileSync(path)) as CasesSpec;
}

function assertCommandValid(
    command: string,
    context: string,
    uncovered: Set<string> = UNCOVERED_COMMANDS,
    root: string = ROOT,
): void {
    const spec = readCasesSpec(command, root);
    if (uncovered.has(command)) {
        assert(
            spec === null,
            `${context}: allowlisted uncovered command [${command}] now has ${casesFileFor(command)}; remove it from UNCOVERED_COMMANDS`,
        );
        return;
    }
    assert(
        spec !== null,
        `${context}: command [${command}] has no cases file at ${casesFileFor(command)} and is not in UNCOVERED_COMMANDS`,
    );
    assertEquals(
        spec.command,
        command,
        `${context}: ${casesFileFor(command)} declares command [${String(spec.command)}], not [${command}]`,
    );
    assert(
        Array.isArray(spec.cases) && spec.cases.length > 0,
        `${context}: ${casesFileFor(command)} has no cases`,
    );
}

function validateSelection(text: string, uncovered: Set<string> = UNCOVERED_COMMANDS, root: string = ROOT): ParsedRule[] {
    const rules = parseSelection(text);
    assert(rules.length > 0, "selection.txt must not be empty");
    for (const rule of rules) {
        if (rule.kind !== "commands") continue;
        for (const command of rule.commands) {
            assertCommandValid(command, `selection.txt line ${rule.line} (${rule.glob})`, uncovered, root);
        }
        assert(
            rule.commands.some((command) => !uncovered.has(command)),
            `selection.txt line ${rule.line} (${rule.glob}): at least one command must resolve to an existing cases file`,
        );
    }
    return rules;
}

function matchRule(rules: ParsedRule[], path: string): ParsedRule | null {
    for (let i = rules.length - 1; i >= 0; i--) {
        if (selectionRegex(rules[i].glob).test(path)) return rules[i];
    }
    return null;
}

function listFiles(dir: string, prefix = ""): string[] {
    const out: string[] = [];
    for (const entry of Deno.readDirSync(dir)) {
        if (entry.name === "target" || entry.name === "node_modules" || entry.name === ".git") continue;
        const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
        const full = join(dir, entry.name);
        if (entry.isDirectory) {
            out.push(...listFiles(full, rel));
        } else if (entry.isFile) {
            out.push(rel);
        }
    }
    return out;
}

Deno.test("every rule in swamp/proof/selection.txt parses and every listed command resolves to its cases file", () => {
    const rules = validateSelection(readSelection());
    for (const command of UNCOVERED_COMMANDS) {
        assert(readCasesSpec(command) === null, `allowlisted uncovered command [${command}] now has a cases file`);
    }
    const selfRule = matchRule(rules, "swamp/proof/selection.txt");
    assert(selfRule !== null && selfRule.kind === "none", "swamp/proof/selection.txt must map to a 'none:' rule");
});

Deno.test("every Rust Gateway proof mapping in swamp/proof/selection.txt matches real sources and resolves every listed command", () => {
    const rules = validateSelection(readSelection());
    const rustCommandRules = rules.filter((rule): rule is Extract<ParsedRule, { kind: "commands" }> =>
        rule.kind === "commands" && rule.glob.startsWith("apps/gateway-rust/")
    );
    assert(rustCommandRules.length > 0, "expected apps/gateway-rust/ command mappings in selection.txt");
    const rustFiles = listFiles(join(ROOT, "apps/gateway-rust"), "apps/gateway-rust");

    for (const rule of rustCommandRules) {
        const regex = selectionRegex(rule.glob);
        const matchedFiles = rustFiles.filter((file) => regex.test(file) && !/\.(md|mdx|mmd)$/.test(file));
        assert(matchedFiles.length > 0, `selection.txt line ${rule.line}: glob [${rule.glob}] matches no non-doc files in the repository`);
        for (const file of matchedFiles) {
            const winning = matchRule(rules, file);
            assert(winning !== null && winning.kind === "commands", `${file}: expected a command rule, got ${winning?.kind ?? "unmapped"}`);
            for (const command of winning.commands) {
                assertCommandValid(command, file);
            }
        }
    }

    for (const file of ["apps/gateway-rust/src/firewall_deny.rs", "apps/gateway-rust/src/firewall_notices.rs"]) {
        const rule = matchRule(rules, file);
        assert(rule?.kind === "commands" && rule.commands.includes("firewall:deny"), file);
    }
    // The firewall commands prove their events in their own cases (`events`), not with a paired PHP and Rust proof.
    for (const command of ["firewall:allow", "firewall:deny", "firewall:remove"]) {
        const spec = readCasesSpec(command);
        assert(Array.isArray(spec?.cases) && spec.cases.every((item) =>
            !item.act?.some((step: Record<string, unknown>) => "firewall_broadcast_parity" in step)
        ), `${command} runs no paired broadcast proof`);
    }

    const packaging = matchRule(rules, "apps/gateway-rust/swamp/service-packaging/probe");
    assert(packaging !== null && packaging.kind === "commands");
    assertEquals(packaging.commands, ["gateway:release:deploy"]);
    assertCommandValid("gateway:release:deploy", "apps/gateway-rust/swamp/service-packaging/probe");
});

Deno.test("rejects a misspelled command even when sibling commands in the same rule resolve", () => {
    assertThrows(
        () => validateSelection("apps/gateway-rust/src/route*.rs route:create route:udpate route:destroy\n"),
        Error,
        "command [route:udpate] has no cases file",
    );
});

Deno.test("rejects a command whose cases file declares a different command name", () => {
    assertThrows(
        () => validateSelection("apps/gateway-rust/swamp/service-packaging/** gateway:release-deploy\n"),
        Error,
        "declares command [gateway:release:deploy], not [gateway:release-deploy]",
    );
});

Deno.test("rejects a command whose cases file has no runnable cases", () => {
    assertThrows(
        () => validateSelection("apps/gateway-rust/src/families/database/import.rs database:import\n", UNCOVERED_COMMANDS, EMPTY_CASES_ROOT),
        Error,
        "swamp/proof/database/import.cases.yaml has no cases",
    );
});

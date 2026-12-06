// The differential corpus for the Rust detect library: every case runs through the TypeScript inspection that Rust replaces
// (swamp/extensions/behaviors/_lib), and corpus.json records its answers. The Rust test (detect/corpus.rs) replays the same
// inputs and must match. Regenerate from the repository root:
//
//   TZ=UTC deno run -A apps/gateway-rust/src/families/conn_tasks/project/detect/corpus/generate.ts
//
// It reads the registries live once and records their answers, so the replay needs no network.
import semver from "npm:semver@7.7.2";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import {
    composerToNpmRange,
    isMajorJump,
    normaliseVersion,
    satisfies,
    toRange,
} from "../../../../../../../../swamp/extensions/behaviors/_lib/versions.ts";
import { compare, eligible } from "../../../../../../../../swamp/extensions/behaviors/_lib/maintenance/batch.ts";
import {
    changedSources,
    composerFacts,
    declared,
    manifests,
    npmFacts,
    type RegistryFacts,
    registryPackages,
    type SourcePackages,
    updates,
} from "../../../../../../../../swamp/extensions/behaviors/_lib/maintenance/inspect.ts";
import { inventory } from "../../../../../../../../swamp/extensions/behaviors/_lib/dependency_inventory.ts";
import { DependencyProjectSchema } from "../../../../../../../../swamp/extensions/behaviors/_lib/dependency_project_schema.ts";
import type { SourceIdentity } from "../../../../../../../../swamp/extensions/behaviors/_lib/dependency_results_schema.ts";

const here = dirname(fileURLToPath(import.meta.url));
// The Swamp Node ran the TypeScript in UTC: Date.parse reads a date-time without an offset as local time.
if (new Date(0).getTimezoneOffset() !== 0) throw new Error("Run with TZ=UTC, as the Swamp Node did.");
const NOW = Date.parse("2026-12-06T12:00:00.000Z");
const run = <T>(work: () => T): { ok: T } | { error: string } => {
    try {
        return { ok: work() };
    } catch (error) {
        return { error: error instanceof Error ? error.message : String(error) };
    }
};
const runAsync = async <T>(work: () => Promise<T>): Promise<{ ok: T } | { error: string }> => {
    try {
        return { ok: await work() };
    } catch (error) {
        return { error: error instanceof Error ? error.message : String(error) };
    }
};

// Fixture sources: real lockfiles of this repository and a generated pnpm workspace.
const cases: { name: string; source: SourceIdentity }[] = [
    { name: "composer-root", source: { path: ".", ecosystem: "composer", package_manager: "composer" } },
    { name: "composer-phpacker", source: { path: ".", ecosystem: "composer", package_manager: "composer" } },
    { name: "npm-orbit-bw", source: { path: ".", ecosystem: "npm", package_manager: "npm" } },
    { name: "bun-web", source: { path: ".", ecosystem: "npm", package_manager: "bun" } },
    { name: "bun-desktop", source: { path: ".", ecosystem: "npm", package_manager: "bun" } },
    { name: "pnpm-workspace", source: { path: ".", ecosystem: "npm", package_manager: "pnpm" } },
];
const inventories = [];
const sources: SourcePackages[] = [];
for (const { name, source } of cases) {
    const root = join(here, "sources", name);
    const manifest = JSON.parse(
        await Deno.readTextFile(join(root, source.ecosystem === "composer" ? "composer.json" : "package.json")),
    );
    const packages = await runAsync(() => inventory(root, source));
    const declaredRanges = run(() => declared(source, manifest));
    inventories.push({ name, source, packages, declared: declaredRanges });
    if ("ok" in packages && "ok" in declaredRanges) {
        sources.push({ source: { ...source, path: name }, packages: packages.ok, declared: declaredRanges.ok });
    }
}

// Version strings: every locked version, and edge cases of node-semver and the Composer forms.
const lockedVersions = [...new Set(sources.flatMap((s) => s.packages.map((p) => p.version)))].sort();
const edgeVersions = [
    "v1.2.3", "V1.2.3", "1.2", "1", "1.2.3.4", "1.2.3.4-beta", "1.2.3.4.5", "01.2.3", "1.02.3", "1.2.3-01", "1.2.3-0a",
    "1.2.3+build.5", " 1.2.3 ", "=1.2.3", "v=1.2.3", "dev-main", "2.x-dev", "1.0.x-dev", "1.0.0-RC1", "v1.0.0-alpha.1",
    "1.0.0-beta.007", "9007199254740991.0.0", "9007199254740992.0.0", "12345678901234567.0.0", "release 2.4", "abc", "",
    "1.2.3\n", "1.2.3 ", "﻿1.2.3", "1.2.3-x.7.z.92", "1.2.3-", "1.2.3-.a", "1.2.3+", "v 1.2.3", "1.2.3 beta",
    "6.0.0-rc.1+build", "0.0.0", "0.0.0-0", "4.3.0.0", "2.0.0-dev", "v2", "release-12.0.3.4", "x.y.z", "1.2.x", "*",
    "1.2.3 ", "\t1.2.3", "1.2.3-beta+exp.sha.5114f85", "99999999999999999999.0.0",
];
const versions = [...new Set([...edgeVersions, ...lockedVersions])];
const versionTable = versions.map((raw) => {
    const valid = semver.valid(raw);
    const coerced = semver.coerce(raw);
    return {
        raw,
        valid,
        coerce: coerced === null ? null : coerced.version,
        prerelease: semver.prerelease(raw) !== null,
        normalised: normaliseVersion(raw),
    };
});

// Ranges: every declared constraint and advisory range seen, and node-semver's own forms.
const edgeRanges = [
    "^1.2", "~1.2.3", "1.x", "*", "", ">=1.2.3 <2", "1.2.3 - 2.3", "1.2 - 2", "^0.0.3", "~0.2", ">1.x", "<=1.2", "<1",
    ">=1.0.0-beta.1", "||", "1 || 2 || 3", ">= 1.2.3", "^ 1.2", "~> 1.2", "=1.2.3", "v1.2.3", "1.2.3 foo", "x", "X.X",
    ">x", "<x", ">=x", "^1.2.3-beta.2", "~1.2.3-beta.2", "<2.0.0-0", "^9007199254740991", "~9007199254740990.1",
    ">2.x.x", "<=2.x", "1.2.x || >=3.0.0 <3.1", "  ^1.0.0  ||  ~2.1  ", "^0.x", "^0.0.x", "~0", ">=1.2.3-0", "1.2.3-alpha - 1.2.3",
    "1.2 - 1.3.4-beta.1", "*.*.*", "x - 2", "1 - x", ">=0.0.0", ">= 0.0.0", "<0.0.0-0", "<0.0.0", "1.2.3 || <0.0.0-0",
    "^1.2.3+build", ">=1.2.3\t<2", "1.2.3 - 2", "~>1.2.3", "^v1.2.3", "~v1", "=v1.2", "!1.2.3", "1.2.3 - ", "- 1.2.3",
    "^01.2.3", ">=2.0 <2.5", "<0 >=10.2.2.*", "<0.0.0-0 foo", ">x 1.2.3.4", "<x >=1.2.3.4", "<0 1.2.3 || 2", ">=1.2.3 <0.0.0-0 x.y", "^8.2 || ^9.0", ">=1.0 <1.9.1 || >=2.0 <2.0.1", "<1.0.0 || >=1.1.0 <1.1.4",
];
const composerConstraints = [
    ...new Set([
        ...sources.filter((s) => s.source.ecosystem === "composer").flatMap((s) => Object.values(s.declared)),
        "^8.2|^9.0", "~1.2", "~1.2.3", ">=2.0,<2.5", "1.0.*", "dev-main", "^1.0@dev", "!=1.0", ">=1.0 <2.0 || ^3.0",
        "1.0 - 2.0", "v1.2", "==1.2.3", "*", "~1", "~1.2 || ~2.3", "^1.0@stable", "x.y", "~x.1", "~.5", ">=5.4,<8.0|^8.1",
        "^7.4 | ^8.0", "1.2.3@beta", "@dev", " ^2.0 ", "~1.2,!=1.2.5", "<2.0", ">=1.0-beta", "self.version", "^2.0||^3.0",
    ]),
];
const npmConstraints = [
    ...new Set([
        ...sources.filter((s) => s.source.ecosystem === "npm").flatMap((s) => Object.values(s.declared)),
        "npm:@a/b@^1.0.0", "npm:b@1", "npm:x", "workspace:*", "workspace:^", "file:../x", "link:../y", "github:a/b",
        "git+https://x/y.git", "https://x/y.tgz", "latest", "^1.0.0 || ^2.0.0", "catalog:", " ^3.1 ",
    ]),
];
const composerRanges = composerConstraints.map((c) => ({ constraint: c, range: composerToNpmRange(c) }));
const npmRanges = npmConstraints.map((c) => ({ constraint: c, range: toRange("npm", c) }));
const ranges = [
    ...new Set([
        ...edgeRanges,
        ...composerRanges.flatMap((r) => r.range === null ? [] : [r.range]),
        ...npmConstraints.map((c) => c.trim()),
    ]),
];
const probeVersions = [
    "0.0.0", "0.0.3", "0.0.4", "0.1.0", "0.2.5", "0.3.0", "1.0.0", "1.0.0-beta.1", "1.0.0-beta.2", "1.2.0", "1.2.3",
    "1.2.3-alpha", "1.2.3-beta.2", "1.2.3-beta.3", "1.2.4", "1.3.0", "1.3.4", "1.3.4-beta.1", "1.9.0", "1.9.1", "2.0.0",
    "2.0.0-0", "2.0.1", "2.3.0", "2.3.9", "2.4.0", "2.5.0", "3.0.0", "3.0.5", "3.1.0", "4.0.0", "8.2.0", "9.1.0", "10.0.0",
    "9007199254740991.0.0", "not-a-version", "v1.2.3", " 1.2.3",
];
const rangeTable = ranges.map((range) => ({
    range,
    valid: semver.validRange(range) !== null,
    satisfied: probeVersions.filter((v) => semver.satisfies(v, range)),
}));
const majorJumps = probeVersions.filter((v) => semver.valid(v) === v).flatMap((from) =>
    ["0.0.4", "0.3.0", "1.2.4", "1.9.0", "2.0.0", "3.0.0", "10.0.0"].map((to) => ({ from, to, major: isMajorJump(from, to) }))
);
const compares = [["1.2.3", "1.2.10"], ["10.0.0", "9.9.9"], ["1.2.3", "1.2.3"], ["v1.0.0", "1.0.0"], ["0.0.1", "0.0.0"]].map((
    [a, b],
) => ({ a, b, sign: Math.sign(compare(a, b)) }));
const releases = [
    { version: "1.0.0", publishedAt: "2026-01-01T00:00:00Z" },
    { version: "1.1.0", publishedAt: "2026-12-05T00:00:00Z" },
    { version: "1.10.0", publishedAt: "2026-11-01T00:00:00+00:00" },
    { version: "1.2.0", publishedAt: "2026-06-01" },
    { version: "2.0.0-beta.1", publishedAt: "2026-06-02T00:00:00Z" },
    { version: "2.0.0", publishedAt: "not a date" },
    { version: "1.9.9", publishedAt: "2026-11-30T23:59:59.999Z" },
];
const eligibles = [
    [undefined, 0], ["1.0.0", 0], ["1.0.0", 3], ["1.2.0", 7], ["1.10.0", 0], ["3.0.0", 0],
].map(([current, days]) => ({
    current: current ?? null,
    days,
    versions: eligible(releases, current as string | undefined, days as number, NOW).map((r) => r.version),
}));

// Collation: names, keys and punctuation, as `localeCompare` sorts them.
const collation = [
    ...new Set([
        ...sources.flatMap((s) => s.packages.map((p) => p.name)),
        "a", "A", "a_b", "a-b", "a.b", "a1", "a10", "a2", "ab", "aB", "Ab", "ab-", "@scope/x", "@Scope/x", "js:.:@a/b",
        "composer:apps/web:vendor/pkg", "js:apps/web:zod", "js:.:Zod", "z~", "z$", "z|", "z ", "Z_", "0", "_", "-", ".",
    ]),
];
const sorted = [...collation].sort((a, b) => a.localeCompare(b));
const dates = [
    "2026-12-06T12:00:00Z", "2026-12-06T12:00:00.123Z", "2026-12-06T12:00:00.1234Z", "2026-12-06T14:00:00+02:00",
    "2026-12-06T14:00:00+0200", "2026-12-06", "2026-12", "2026", "2026-02-30", "2024-02-29T00:00:00Z", "2026-12-06T24:00:00Z",
    "2026-12-06T12:00Z", "not a date", "", "+002026-12-06T00:00:00Z", "2026-12-06T12:00:00", "2026-12-06 12:00:00Z",
].map((text) => ({ text, ms: Number.isNaN(Date.parse(text)) ? null : Date.parse(text) }));

// Manifests and changed sources over a synthetic tree of the fixture files.
const policy = DependencyProjectSchema.parse({
    projectId: 900001,
    repository: "https://github.com/orbit--proof/detect-fixture.git",
    check: "composer check",
    defaultBranch: "main",
    exceptions: {
        schema: 1,
        exceptions: [{ path: "bun-web", manager: "js", package: "react", recorded_on: "2026-12-01", days: 30 }],
    },
    worker: {
        composerPaths: ["composer-root", "composer-phpacker"],
        jsPaths: ["npm-orbit-bw", "bun-web", "bun-desktop", "pnpm-workspace"],
        jsPackageManagers: { "npm-orbit-bw": "npm", "bun-web": "bun", "bun-desktop": "bun", "pnpm-workspace": "pnpm" },
        policy: { "bun-web": { minimumReleaseAgeDays: 3 }, "composer-root": { minimumReleaseAgeDays: 7 } },
    },
});
const tree: { path: string; sha: string }[] = [];
for await (const entry of Deno.readDir(join(here, "sources"))) {
    const walk = async (dir: string) => {
        for await (const item of Deno.readDir(dir)) {
            const full = join(dir, item.name);
            if (item.isDirectory) await walk(full);
            else {
                const bytes = await Deno.readFile(full);
                const digest = new Uint8Array(await crypto.subtle.digest("SHA-1", bytes));
                tree.push({ path: relative(join(here, "sources"), full), sha: [...digest].map((b) => b.toString(16).padStart(2, "0")).join("") });
            }
        }
    };
    if (entry.isDirectory) await walk(join(here, "sources", entry.name));
}
tree.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
tree.push({ path: "bun-web/node_modules/x/package.json", sha: "a".repeat(40) }, { path: "bun-web/sub/package.json", sha: "b".repeat(40) });
const current = run(() => manifests(policy, tree));
const previous = "ok" in current
    ? {
        ...current.ok,
        [Object.keys(current.ok)[0]]: { ...Object.values(current.ok)[0], "composer-root/composer.lock": "c".repeat(40) },
        '["gone","npm","npm"]': { "gone/package.json": "d".repeat(40) },
    }
    : {};
const changed = "ok" in current ? changedSources(current.ok, previous) : [];
const missing = run(() => manifests(policy, tree.filter((e) => e.path !== "bun-desktop/bun.lock")));

// Registry facts, read live once and recorded with the raw answers of a few small packages.
const recorded: { url: string; body: string | null; status: number; text: string }[] = [];
const recording = (keep: boolean) => async (url: string, init?: RequestInit) => {
    const response = await fetch(url, init);
    const text = await response.text();
    if (keep) recorded.push({ url, body: typeof init?.body === "string" ? init.body : null, status: response.status, text });
    return new Response(text, { status: response.status, headers: response.headers });
};
const wanted = registryPackages(sources);
const sample = [
    ...wanted.filter((p) => p.ecosystem === "composer").slice(0, 25),
    ...wanted.filter((p) => p.ecosystem === "npm").slice(0, 25),
];
const raw = new Set(["composer:psr/log", "composer:symfony/polyfill-ctype", "npm:ms", "npm:is-number", "npm:left-pad"]);
const facts = new Map<string, RegistryFacts>();
const factErrors: Record<string, string> = {};
for (const p of [...sample, ...[...raw].map((k) => ({ ecosystem: k.split(":")[0] as "composer" | "npm", name: k.slice(k.indexOf(":") + 1) }))]) {
    const key = `${p.ecosystem}:${p.name}`;
    if (facts.has(key) || key in factErrors) continue;
    const fetcher = recording(raw.has(key));
    const result = await runAsync(() =>
        p.ecosystem === "composer" ? composerFacts(p.name, new Date(NOW), fetcher) : npmFacts(p.name, new Date(NOW), fetcher)
    );
    if ("ok" in result) facts.set(key, result.ok);
    else factErrors[key] = result.error;
}
// Crafted advisories exercise the security paths: a fix, a link that is not https, no eligible fix, merged copies.
const crafted = new Map(facts);
for (const [key, fact] of facts) {
    const installed = sources.flatMap((s) => s.packages).find((p) => `${sources.find((s) => s.packages.includes(p))!.source.ecosystem}:${p.name}` === key);
    const version = installed ? normaliseVersion(installed.version) : null;
    if (!version) continue;
    const index = [...facts.keys()].indexOf(key);
    if (index % 4 === 0) {
        crafted.set(key, { ...fact, advisories: [...fact.advisories, { id: `CRAFTED-${index}`, url: `https://advisories.test/${index}`, affected: `<=${version}` }] });
    } else if (index % 4 === 1) {
        crafted.set(key, { ...fact, advisories: [{ id: `NOURL-${index}`, url: null, affected: `<=${version}` }] });
    } else if (index % 4 === 2) {
        crafted.set(key, { ...fact, advisories: [{ id: `ALL-${index}`, url: `https://advisories.test/all/${index}`, affected: "*" }] });
    }
}
const realUpdates = updates(policy, sources, facts, NOW);
const craftedUpdates = updates(policy, sources, crafted, NOW);

// The Rust default reads package data from packagist.org, where the TypeScript read repo.packagist.org: record both.
const packagistOrg = await fetch("https://packagist.org/p2/psr/log.json");
const packagistOrgText = await packagistOrg.text();

const corpus = {
    generated_at: new Date().toISOString(),
    now: NOW,
    versions: versionTable,
    ranges: rangeTable,
    probe_versions: probeVersions,
    composer_ranges: composerRanges,
    npm_ranges: npmRanges,
    major_jumps: majorJumps,
    compares,
    releases,
    eligibles,
    collation: { input: collation, sorted },
    dates,
    inventories,
    policy,
    tree,
    manifests: { current, previous, changed, missing },
    recorded,
    packagist_org_p2: { url: "https://packagist.org/p2/psr/log.json", status: packagistOrg.status, text: packagistOrgText },
    facts: Object.fromEntries(facts),
    fact_errors: factErrors,
    // Only the advisories differ from `facts`.
    crafted_advisories: Object.fromEntries([...crafted].filter(([key, fact]) => fact !== facts.get(key)).map(([key, fact]) => [key, fact.advisories])),
    updates: { real: realUpdates, crafted: craftedUpdates },
};
await Deno.writeTextFile(join(here, "corpus.json"), JSON.stringify(corpus) + "\n");
console.log(
    `corpus: ${versionTable.length} versions, ${rangeTable.length} ranges, ${inventories.length} inventories, ${facts.size} facts, ` +
        `${realUpdates.targets.length}+${craftedUpdates.targets.length} targets, ${craftedUpdates.blocked.length} blocked`,
);

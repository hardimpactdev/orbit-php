import { z } from "npm:zod@4.4.3";
import { Container } from "../processes-schedules/container-input.ts";
const Digest = z.string().regex(/^[a-f0-9]{64}$/);
const Version = z.string().regex(/^\d+\.\d+\.\d+$/);
const Definition = Container.omit({ environment: true }).extend({
    process_id: z.number().int().positive(),
    container: z.string(),
    desired: z.literal("running"),
    spec: Digest,
});
export const Input = z.object({
    version: Version,
    previous_version: Version,
    process_id: z.number().int().positive(),
    assignment_id: z.number().int().positive(),
    before: Definition,
    after: Definition,
    health_url: z.string().url(),
    ssh_execution: z.record(z.string(), z.unknown()),
}).strict();
const RunId = z.string().regex(/^[a-f0-9-]{36}$/);
// One `docker run --rm` of the new image per initialization phase; the private env arrives on stdin.
const initialize = (
    d: z.infer<typeof Definition>,
    runId: string,
    phase: "createdb" | "migrate",
) => [
    "/usr/bin/docker",
    "--host=unix:///var/run/docker.sock",
    "run",
    "--rm",
    "--name",
    `orbit-analytics-${runId}-${phase}`,
    "--env-file",
    "/dev/stdin",
    ...d.mounts.flatMap((m) => [
        "--volume",
        `${m.source}:${m.target}${m.read_only ? ":ro" : ""}`,
    ]),
    d.image,
    "/entrypoint.sh",
    "db",
    phase,
];
// Compare the previous label on the Node so the unkeyed digest stays on protected stdin.
const inspect = `set -eu
before=$1 after=$2 legacy=$3
shift 3
observed=$("$@")
previous=
if [ "$legacy" = true ]; then IFS= read -r previous; fi
{
  IFS= read -r managed
  IFS= read -r kind
  IFS= read -r id
  IFS= read -r spec
  IFS= read -r state
} <<ORBIT_OBSERVED
$observed
ORBIT_OBSERVED
if [ "$spec" != "$before" ] && [ "$spec" != "$after" ]; then
  if [ -n "$previous" ] && [ "$spec" = "$previous" ]; then spec=$before; else spec=invalid; fi
fi
printf '%s\\n' "$managed" "$kind" "$id" "$spec" "$state"`;

export function plan(raw: unknown, rawRunId: string, legacy = false) {
    const i = Input.parse(raw), runId = RunId.parse(rawRunId);
    if (
        i.before.process_id !== i.process_id ||
        i.after.process_id !== i.process_id ||
        i.before.container !== `orbit-process-${i.process_id}-plausible` ||
        i.after.container !== i.before.container ||
        i.after.image !== `ghcr.io/plausible/community-edition:v${i.version}`
    ) throw new Error("analytics.runtime_invalid");
    const control = {
        process_id: i.process_id,
        runtime: "docker" as const,
        name: i.before.container,
        on_demand: false,
        vite: null,
    };
    const intent = (d: z.infer<typeof Definition>) => ({
        control,
        ssh_execution: i.ssh_execution,
        installation: {
            process_id: control.process_id,
            runtime: control.runtime,
            name: control.name,
            on_demand: false,
            desired: "running",
            spec: d.spec,
            retired: null,
            has_environment: true,
            environment_path:
                `/etc/orbit/processes/${i.process_id}/${d.spec}.env`,
            definition: {
                image: d.image,
                command: d.command,
                restart: d.restart,
                working_directory: d.working_directory,
                ports: d.ports,
                mounts: d.mounts,
            },
        },
    });
    return {
        control,
        before: intent(i.before),
        after: intent(i.after),
        inspect_argv: [
            "/bin/sh",
            "-c",
            inspect,
            "analytics-inspect",
            i.before.spec,
            i.after.spec,
            String(legacy),
            "/usr/bin/docker",
            "--host=unix:///var/run/docker.sock",
            "container",
            "inspect",
            "--format",
            '{{ index .Config.Labels "orbit.managed" }}{{ printf "\\n" }}' +
            '{{ index .Config.Labels "orbit.container.kind" }}{{ printf "\\n" }}' +
            '{{ index .Config.Labels "orbit.process.id" }}{{ printf "\\n" }}' +
            '{{ index .Config.Labels "orbit.process.spec" }}{{ printf "\\n" }}{{ .State.Status }}',
            i.before.container,
        ],
        createdb_argv: initialize(i.after, runId, "createdb"),
        migrate_argv: initialize(i.after, runId, "migrate"),
    };
}
export function observe(raw: unknown, stdout: string) {
    const i = Input.parse(raw),
        [managed, kind, id, spec, state] = stdout.trimEnd().split("\n");
    if (
        managed !== "true" || kind !== "process" ||
        id !== String(i.process_id) ||
        ![i.before.spec, i.after.spec].includes(spec) || state !== "running"
    ) throw new Error("analytics.runtime_changed");
    return { replace: spec !== i.after.spec };
}
export const behavior = {
    type: "@nckrtl/analytics-runtime",
    version: "2026.11.02.1",
    resources: {
        metadata: {
            schema: z.record(z.string(), z.unknown()),
            lifetime: "infinite",
            garbageCollection: 10,
        },
    },
    methods: {
        plan: {
            description:
                "Validate captured public runtime and render the initialization commands",
            arguments: z.object({
                intent: Input,
                run_id: RunId,
                legacy: z.boolean().optional(),
            }),
            execute: async (
                args: {
                    intent: z.infer<typeof Input>;
                    run_id: string;
                    legacy?: boolean;
                },
                ctx: {
                    writeResource(
                        s: string,
                        n: string,
                        v: unknown,
                    ): Promise<unknown>;
                },
            ) => {
                const v = plan(args.intent, args.run_id, args.legacy);
                await ctx.writeResource("metadata", "metadata", v);
                return v;
            },
        },
        observe: {
            description: "Check the public owned container observation",
            arguments: z.object({ intent: Input, stdout: z.string() }),
            execute: async (
                args: { intent: z.infer<typeof Input>; stdout: string },
                ctx: {
                    writeResource(
                        s: string,
                        n: string,
                        v: unknown,
                    ): Promise<unknown>;
                },
            ) => {
                const v = observe(args.intent, args.stdout);
                await ctx.writeResource("metadata", "metadata", v);
                return v;
            },
        },
    },
};

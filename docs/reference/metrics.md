---
title: "Metrics role"
description: "What the metrics role runs, how to enable, inspect, and disable it, and how Grafana access is authorized."
covers:
  - apps/gateway/app/{Actions/Metrics/{AdmitMetricsRoleAction,AdmitMetricsCredentialResetAction}.php,Infrastructure/Metrics/**,Domain/Metrics/**}
  - apps/gateway/app/Actions/Nodes/ShowNodeMetricsAction.php
  - apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php
  - apps/gateway/app/Http/{Controllers/Api/MetricsController,Controllers/Api/GrafanaAccessAuthorizationController,Controllers/Api/TaskInsightsMetricsController,Middleware/RequireMetricsNode}.php
  - apps/gateway/app/Infrastructure/Processes/PrometheusProcessRuntimeStatusIndex.php
  - apps/gateway/app/Infrastructure/Caddy/Build/Sources/MetricsCaddySiteSource.php
  - swamp/{workflows/workflow-operation-metrics-*.yaml,extensions/behaviors/operations/integrations/metrics_*.ts}
---

# Metrics role

The `metrics` role runs Prometheus and Grafana on one managed Linux Node and collects host and container metrics from selected managed Linux Nodes. Open dashboards at `https://metrics.orbit` (or `/grafana/` on the Gateway origin). [`metrics`](/cli/metrics) lists the CLI commands, and [Service metrics](/reference/service-metrics) adds Caddy and PHP-FPM monitoring on the same role.

## What runs where

The role runs two Docker containers on the Metrics Node and two exporter services and a ZFS sampling timer on each selected exporter Node:

| Part | Where | Listens on | Image / Binary |
| --- | --- | --- | --- |
| `orbit-metrics-prometheus` | Metrics Node | `127.0.0.1:9090` (no firewall rule) | `prom/prometheus:v3.5.0`, volume `orbit-metrics-prometheus-data` |
| `orbit-metrics-grafana` | Metrics Node | WireGuard address, port `3000` | `grafana/grafana:12.1.1`, volume `orbit-metrics-grafana-data`, UID/GID `472` (`orbit-grafana`) |
| `prometheus-node-exporter` | Selected Nodes | WireGuard address, port `9100` | Packaged `prometheus-node-exporter` |
| `orbit-cadvisor` | Selected Nodes | WireGuard address, port `9102` | Static binary `/usr/local/bin/orbit-cadvisor` (`v0.60.5`) |

Both containers use host networking, `json-file` logging (3 × 10 MB), and Docker health checks (`--health-start-period 30s --health-interval 5s --health-retries 12`). Prometheus scrapes node exporters and cAdvisor every 10 seconds, retains samples for 7 days, and labels each target with `node`. Grafana ships with one Prometheus datasource and three dashboards: `Orbit Node Resources`, `Orbit Caddy Traffic`, and `Orbit PHP Capacity`. None of these create Orbit `Process` or `Tool` records.

## Enable and recover

On each selected exporter Node, a timer samples all visible ZFS pools every 30 seconds. Prometheus evaluates allocated bytes divided by pool size for each `node` and `pool`, including `orbit-instances`. `OrbitZfsPoolFillWarning` fires from 85% up to 95%, and `OrbitZfsPoolFillCritical` fires at 95% or above. Nodes without ZFS publish no pool samples. Query `ALERTS{alertname=~"OrbitZfsPoolFill.*"}` in Grafana Explore with the Prometheus datasource. External notifications require a separately configured alert receiver.

For an existing Metrics role, run `orbit node:role:add <metrics-node> metrics --converge` to install the Prometheus rules mount and refresh the selected exporters.

Enable the singleton role on an active managed Linux Node (`metrics` can share a Node with any other role):

```bash
orbit metrics:enable <node>
```

The API (`POST /api/v1/metrics`) returns HTTP 202 with an [Operation](/reference/operations). Enable installs Docker, validates `prometheus.yml` with `promtool`, writes the generated Grafana `admin` password (`0600`), starts both containers, verifies Prometheus `/-/ready` and Grafana login, configures fleet exporters, signs the `metrics.orbit` certificate, updates firewall rules, and publishes `metrics.orbit` on the Gateway's Caddy and private DNS.

If a step fails, the role assignment and step history stay recorded so you can resume or retry. Move the role to another Node with `orbit node:role:relocate <node> metrics --force` ([Native role relocation](/reference/node-provisioning#native-role-relocation)); relocation keeps the `metrics.orbit` certificate and copies missing Grafana credentials to the target without overwriting existing ones.

## Exporter selection

A Node can host an exporter only when it is an active managed Linux Node with a WireGuard address and stored SSH host fingerprint. Within that eligible set, Orbit combines the Node's exporter preference and active/provisioning roles:

| Preference | Node | Selected |
| --- | --- | --- |
| none | Has an active or provisioning role other than `swamp` | Yes |
| none | Roleless or only `swamp` | No |
| `enabled` | Any eligible Node | Yes |
| `disabled` | Any eligible Node except the Metrics Node | No |
| any | Eligible Metrics Node | Yes |

`orbit metrics:exporter:enable <node>` and `orbit metrics:exporter:disable <node>` (`PUT`/`DELETE /api/v1/metrics/exporters/{node}`) store the preference and return HTTP 202 with an Operation. Preferences survive role changes and a disabled Metrics role.

Enable runs on the Rust Gateway through the agent executors of the member and the Metrics Node ([Gateway engine](/reference/gateway-engine)). It installs the exporters and allows the Metrics Node on ports `9100` and `9102`. With PHP pools and Caddy, it also writes their status pages and allows `9114` and `9103`. It checks the endpoints, then validates the new configuration with `promtool`. It rewrites `prometheus.yml` through its own inode and reloads Prometheus with `SIGHUP`, so the mounted file stays the same and Prometheus does not restart. It waits for the target to appear active.

Enable changes a managed file only when it is absent or Orbit's: it begins with `# Managed by Orbit`, or holds a digest Orbit renders for that path, such as the pinned binaries. A PHP pool counts as Orbit's when its runtime's identity marker (`/etc/orbit/php-fpm/<user>/orbit.identity`) holds that runtime's identity. Anything else is refused with `metrics.exporter_footprint_foreign` (409) before anything is recorded.

Disable reconciles the live Prometheus configuration first. It validates changed bytes with `promtool`, overwrites the mounted file against its live digest, sends SIGHUP, and verifies that the member's targets on ports `9100`, `9102`, `9103`, and `9114` are absent from the active list. Prometheus continues scraping the other Nodes without a restart. A retry sends SIGHUP again if the file already holds the desired bytes and the active targets still include the member.

The member cleanup stops units with an Orbit-owned effective fragment, removes digest-guarded files and exact tagged Metrics firewall rules, and restores the normal PHP pools and Caddy publication. Orbit records ownership after an enable's install step completes. Admission adds that step only when the package is absent. Disable removes the package only with that record and a stock service configuration. Confirmation of package absence clears the record. The result lists preserved resources such as preinstalled packages, units with operator overrides, and indistinguishable legacy firewall rules in `residue`.

On Incus Nodes, Orbit checks that root owns the shared service drop-in and that it matches the stock digest. Orbit leaves the drop-in in place.

Enable tags its allows on the member's WireGuard interface and address. Disable removes a tagged rule only when its action, source, destination, interface, port, protocol and direction still match. Older untagged rules stay in place and appear in `residue`.

When FPM or Caddy stops exposing metrics, enable removes its old tagged allow and deny together.

The `orbit:wireguard-members` rule already admits every WireGuard member to every port. Narrowing that is a firewall follow-up.

A member or Metrics Node whose executor lacks the actions is refused with `metrics.executor_unavailable` (409); `details.converge` lists the Nodes to converge with `node:converge <node> --base`. Without a Metrics Node and with no role transition running, enable and disable record only the preference. Same-key retries return the existing Operation. Use a new key after a failed Operation to reconcile from live state.

Each selected Node installs `/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf` binding to its WireGuard address with `Restart=always`, `RestartSec=2`, `--collector.systemd --collector.systemd.unit-include=orbit-node-worker[.]service`, and textfile directory `/var/lib/prometheus/node-exporter` (used by [`ci-runner`](/reference/node-provisioning#runner-state-for-the-runner-view)).

`orbit metrics:status` checks Grafana's own `/api/health` endpoint on the Metrics Node's WireGuard address (`healthy` on HTTP 200 with `database: "ok"`, `unhealthy` on any other response, `unknown` when unreachable) and queries Prometheus through Grafana (`healthy` when answered, `unhealthy` otherwise). It reports each exporter as `active` (both targets up), `inactive`, or `unknown` (Prometheus unreachable). Any non-active or skipped selected exporter marks `reconcile_status` as degraded without mutating the Node.

## cAdvisor

Because exporter Nodes may not run Docker, cAdvisor `v0.60.5` runs as a checksum-verified static binary (`/usr/local/bin/orbit-cadvisor`, `orbit-cadvisor.service`, `Restart=always`) reading cgroups directly for both systemd and Docker Processes. It collects CPU and memory only and drops Docker container labels to avoid series cardinality explosions. `GET /api/v1/processes` reads `orbit-process-{id}-{name}` (Docker) and `orbit-process-{id}-{name}.service` (systemd), returning `null` rather than `0` when no series exists.

## Task insights scrape

Prometheus scrapes `/api/v1/metrics/task-insights` on the active Gateway every 60 seconds (`job="orbit-task-insights"`, 10-second timeout, 20,000-sample limit) over the Gateway's WireGuard IP on port 443 with SNI `gateway.orbit` and the inline Orbit root CA. Only the active Metrics Node is authorized (`metrics.scraper_required`, 403, for any other peer). If no single active Gateway with a readable root CA exists, rendering logs `metrics.task_insights_job_skipped` and omits this job.

## Process runtime status

Process lists resolve `runtime_status` in priority order:

1. A runtime state recently recorded by a Gateway action (valid for 30 seconds on host/checkout Processes).
2. Fresh [Node agent view](/reference/node-agent#gateway-view).
3. Prometheus fallback (cached 10 seconds), falling back to SSH if Prometheus is unreachable.
4. For [container Processes](/reference/development-containers#processes), one batched `incus exec` SSH call per Node (4-second budget) returns `runtime_status`, `observed_at`, and `runtime_error_code`.

A failed Process Operation reports the runtime state its own run observed, or `unknown` when the run observed none, and refreshes the cache when the state is known. Only a result from before this change falls back to the cached state. [Process events](/reference/events#process)

On a container Gateway, Horizon and scheduler Process status reads the serving release's unit and verifies its revision. Sampled status is not a health check; [Doctor](/cli/doctor/doctor#what-each-family-checks) detects `process.crash_loop` directly on the Node.

## Grafana access

Open Grafana at `https://metrics.orbit` or `/grafana/` on the Gateway origin from the active Gateway Node or an active WireGuard peer with an access grant to the Gateway Node (a grant to only the Metrics Node is insufficient).

Before every request, Gateway Caddy calls `GET /api/v1/metrics/grafana/authorize` using the peer's WireGuard connection IP (ignoring forwarding headers) and proxies authorized requests to port 3000 on the Metrics Node. Removing a Node or its Gateway access grant reloads Gateway Caddy so open streaming connections close immediately (`metrics.caddy_publication_failed` on reload failure). On the Metrics Node, UFW rules `orbit:metrics-grafana-upstream` (allow Gateway) and `orbit:metrics-grafana-isolation` (deny others) restrict port 3000 to the Gateway Node ahead of broad WireGuard rules.

## Authorization and credentials

All Metrics API routes require exactly one active Gateway Node and an access grant to that Gateway Node (`node_access.required`, 403, otherwise).

The Grafana user is `admin` with a random password generated on first enable and stored encrypted on the Metrics Node. `orbit metrics:credentials` (`GET /api/v1/metrics/credentials`, `Cache-Control: no-store`) reads the stored password without contacting the Node. `orbit metrics:credentials --reset` (`POST /api/v1/metrics/credentials/reset`) starts an Operation (202) that updates the password via Grafana's API, verifies login, and promotes the new password only when the new login works. Enable, removal, and credential reset share an admission lock. A competing mutation returns `operation.target_busy` while the first Operation owns the role.

### Credential reset

The Rust Gateway runs the reset on the Metrics Node's executor as one [`grafana.admin_password.rotate`](/reference/executor#grafana-administrator-password) order. The order carries the active and the pending password, sealed to the recipient key on the Node record (`nodes.executor_database_recipient`). A converge reports that key. Neither password reaches argv, a log, the Operation input or its result. The executor talks to Grafana over loopback only.

The Gateway refuses the reset with `metrics.executor_unavailable` (409) before it records anything when:

- the Node has no WireGuard address;
- the Node record holds no recipient key;
- the Node's executor does not report the action. Every managed Linux Node enables the executor's `host` family, so a converge of the Metrics Node (`orbit node:converge <node> --base`) makes it report the action.

There is no Swamp path. PHP refuses a reset that does not reach the Rust `metrics` family in the same way.

When a reset fails, is cancelled or times out, the Gateway keeps the active and the pending password. The next reset reuses the pending one. When Grafana refuses the active password, the reset logs in with the pending one and changes nothing. So a change that landed after the deadline is settled then. A normal reset makes no failed Grafana login, so it cannot trigger Grafana's lockout of the administrator.

Grafana reads its password file (`/etc/orbit/metrics/grafana/admin-password`, mounted as `GF_SECURITY_ADMIN_PASSWORD__FILE`) only on first run. At that point it creates the administrator in an empty data volume. A reset changes the password in Grafana's database and in the Gateway's record, not in that file. The file keeps the password from enable.

## Disable and purge

`orbit metrics:disable --force` (`DELETE /api/v1/metrics`) requires `--force` (`metrics.force_required`, 422) and returns an Operation (202). It withdraws `metrics.orbit`, removes the Prometheus and Grafana containers, unit files, `/etc/orbit/metrics`, fleet exporters, and Grafana firewall rules, and deletes the role assignment on success.

By default, named volumes, stored Grafana credentials, Docker, and exporter preferences are preserved so re-enabling keeps data. Pass `--purge-data --force` to also remove both named volumes and stored credentials after native cleanup succeeds.

## Read Node metrics

[`orbit node:metrics`](/cli/node/metrics) returns the latest metrics snapshot reported by the [Node agent](/reference/node-agent#facts) with `possibly_outdated` when stale (`node.metrics_unavailable`, 422, if no snapshot exists). The [web app](/reference/web-app) queries Prometheus every 10 seconds through `/grafana/` using a 40-second rate window.

## Errors

Metrics endpoints return these error codes:

| Code | HTTP | Meaning |
| --- | --- | --- |
| `node_access.required` | 403 | Caller lacks Gateway Node access or no single active Gateway exists. |
| `metrics.scraper_required` | 403 | Non-Metrics peer requested `/api/v1/metrics/task-insights`. |
| `metrics.assignment_missing` | 409 | No active Metrics role assignment exists. |
| `metrics.assignment_drift` | 409 | Recorded Metrics assignment state does not match expected state. |
| `metrics.node_ineligible`, `metrics.node_inactive` | 409 | Target Node is inactive or ineligible for Metrics. |
| `metrics.exporter_node_inactive`, `metrics.exporter_node_ineligible` | 409 | Target exporter Node is inactive or ineligible. |
| `metrics.credentials_missing` | 409 / 422 | Stored Grafana credentials are missing (422 on read, 409 on reset). |
| `metrics.executor_unavailable` | 409 | A Node's executor cannot run the reset or the exporter enable. Nothing is recorded. [Credential reset](#credential-reset) and [Exporter selection](#exporter-selection) give the causes. |
| `metrics.exporter_footprint_foreign` | 409 | An exporter enable found a PHP pool or managed path that Orbit did not render. Nothing is recorded. |
| `node.role_conflict` | 409 / 422 | Metrics role is already assigned, or attempted to disable the Metrics Node's own exporter. |
| `metrics.platform_unsupported` | 422 | Target Node is not Linux. |
| `metrics.force_required` | 422 | `--force` was omitted on `metrics:disable`. |
| `node.metrics_unavailable` | 422 | No agent metrics snapshot exists yet for the Node. |

## Why it works this way

Running Prometheus and Grafana as standalone Docker containers on one Node keeps placement and upgrades simple without Swarm or Compose, while running cAdvisor as a static binary lets exporter Nodes without Docker report Process usage. Authorizing Grafana through the Gateway Node keeps one access boundary even when Metrics moves, and proxying web metrics through `/grafana/` keeps Prometheus unpublished on `127.0.0.1:9090`.

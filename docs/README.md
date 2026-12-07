---
title: "Orbit documentation"
description: "A map of the maintained documentation corpus and the commands that keep it consistent."
---

# Orbit documentation

These pages explain what Orbit can do, how its main parts work together, and
how to use it.

The same pages publish as the Orbit documentation site through Mintlify. `docs.json` holds the site navigation and theme, `style.css` holds the site styling, and the pages under `cli/` and `api/` exist for the site only. `openapi.json` describes the Gateway API for the site's API tab. [API reference generation](/reference/api-reference) states how `bin/docs-openapi` rebuilds that file.

The verification cases reference keeps operation rows in `docs/proof-tables/<family>-<operation>.json`. Use a table name from the reference template and add Markdown row strings to that list. Use `other-steps` for a family without a table. Existing rows carry an optional number to retain their order. New rows can omit it. To describe a new operation's case table, put its heading, introduction and table in the `case-section` string in the same file. `composer docs-build` generates the reference page; `composer docs-lint` checks that the generated page matches the inputs.

If you are new to Orbit, start with the mission and architecture. Keep the
concepts page nearby for any Orbit terms you do not know yet.

## Start here

Choose a page based on what you want to learn:

- [Mission](/mission) explains why Orbit exists and what it is trying to
  make easier.
- [Architecture](/architecture) shows how the CLI, Gateway, and managed
  machines work together.
- [CLI command vocabulary](/reference/cli-command-vocabulary) lists the verbs
  every command uses and how ownership selects create and destroy or add and
  remove.
- [Tech stack](/tech-stack) lists the main tools and technologies used by
  Orbit.
- [Concepts](/concepts) gives short explanations of common Orbit terms.
- [Using the CLI](/cli/overview) documents every command family and its arguments.
- [Product areas](/domains/README) groups feature documentation as it grows.
- [Decisions](/decisions/README) keeps the history behind important design
  choices.

## Reference pages

These pages explain commands and managed services.

- [Private DNS](/reference/private-dns) describes managed resolver selection, repair, and recovery.
- [`dns`](/cli/dns) describes caller-local macOS TLD and Route name DNS overrides.
- Application pages describe [Projects](/reference/projects), [cloning](/reference/instance-cloning), [transfer](/reference/instance-transfer), [environment variables](/reference/environment-variables), [process and Schedule definitions](/reference/processes-and-schedules), and [removal](/reference/instance-removal).
- Runtime reference pages describe the [production release layout](/reference/deployments), [PHP runtime defaults](/reference/php-runtime), [Routes](/reference/routes), [Schedules](/reference/schedules), and [App-dev runtime hibernation](/reference/app-dev-runtime-hibernation).
- Infrastructure reference pages describe [Gateway trust](/reference/gateway-trust), [Tasks](/reference/tasks), [ai-router](/reference/ai-router), the [Database role](/reference/database-role), the [Metrics role](/reference/metrics), and [Realtime events](/reference/events).
- More infrastructure reference pages describe [Node provisioning](/reference/node-provisioning), [Node settings](/reference/node-settings), [Tools](/reference/tools), and [WireGuard endpoints](/reference/wireguard-endpoints).
- [Database connections](/reference/database-connections) describes the connection registry and managed MySQL user create.

## Contributor guides

These pages help contributors design, verify, and maintain Orbit.

- [Bun and Rust projects](/reference/bun-and-rust-projects) shows how to run and check the web app, the Node agent, and the desktop app.
- [CLI design standard](/reference/cli-ux) guides command authors and reviewers through input, output, consent, terminal behavior, and verification.
- Development reference pages describe the [task copy's nested fleet](/reference/tasks#build-a-feature-in-one-copy).
- [API reference generation](/reference/api-reference) names the inputs `bin/docs-openapi` reads and the same-checkout rule for `docs/openapi.json`.
- [Solutions](/solutions/README) collects useful fixes and lessons from past
  work.

## Keeping the docs up to date

The `apps/docs` tool checks these pages and builds an index that helps
contributors find the right information for a change.

Check the documentation from the repository root:

```bash
composer docs-lint
```

After adding a page or changing what it covers, rebuild the index:

```bash
composer docs-build
```

To find pages for a part of Orbit or an Orbit term, run:

```bash
composer docs-context -- --component=apps/gateway --concept=Cluster
```

The generated index lives at `docs/generated/context.json`. Do not edit it by
hand.

---
title: "Vaultwarden"
description: "How the Gateway publishes database credentials into a Vaultwarden collection as Database items, keeps them current, and deletes them when their source is gone."
covers:
  - apps/gateway/app/Infrastructure/Certificates/OrbitCaCurlFactory.php
  - apps/gateway/extensions/vault/**
  - apps/gateway-rust/swamp/vault/teardown/**
  - swamp/extensions/behaviors/operations/vault-sync/**
  - apps/gateway-rust/src/families/core_ops/vault_*.rs
  - swamp/ansible/files/gateway-web/orbit-bw-install
  - swamp/ansible/files/gateway-web/orbit-bw/**
  - apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php
---

# Vaultwarden

The Gateway can publish the database credentials it holds into one collection of a [Vaultwarden](https://github.com/dani-garcia/vaultwarden) organization. Each credential becomes a **Database item** that the Vault app and Conn can read, so people get current credentials without asking Orbit. Orbit stays the source of truth: it creates and rewrites items, moves an item to the trash when its source is deleted, and permanently deletes its items when the setup is torn down. [`vault`](/cli/vault) lists the commands.

Vaultwarden publishing is the `vault` [extension](/reference/extensions). While the switch is off, its API endpoints and MCP tools return `extension.disabled` (409), the CLI hides its commands, and scheduled sync pauses. Turning the switch off keeps the stored setup and publishing ledger intact. New installs start with the switch off, and upgrades preserve its state.

## Set up

Prepare Vaultwarden first:

1. Create an account for the Gateway using the default PBKDF2-SHA256 KDF (at most 2,000,000 iterations). Argon2id accounts are refused.
2. Create an organization (for example `Orbit`) and a collection inside it (for example `Databases`).
3. Invite the Gateway account to the organization with **Can manage** access on the collection and confirm membership.
4. Sign in as the Gateway account and copy its personal API key (`client_id` and `client_secret`).

Vaultwarden must run behind an Orbit Route such as `https://vault.orbit`. Setup accepts only an HTTPS origin on a `.orbit` host with no user info, path, query, or fragment. Orbit verifies TLS using the Bitwarden CLI's default trust store plus the public Orbit CA root (`NODE_EXTRA_CA_CERTS`) and never disables verification.

Run [`vault:setup`](/cli/vault/setup) with the origin, API key, master password, organization, and collection (each by name or ID). Field limits: `url` up to 2,048 characters, `client_id`, `organization`, and `collection` up to 255 characters, and `client_secret` and `master_password` up to 1,024 characters.

Setup starts an [Operation](/reference/operations) that logs in with the pinned Bitwarden CLI, unlocks the account, verifies write access to the collection by creating and deleting a temporary probe item, logs out, and removes its private scratch directory. The Gateway stores the configuration only after verification and cleanup both succeed. You can re-run setup to rotate the API key or master password; changing the organization or collection while items are published fails with `vault.items_published` (run [`vault:destroy`](#tear-down) first).

Setup runs on the Gateway itself: its Rust engine worker runs the pinned CLI, with no Swamp run and no order to any Node ([How setup keeps the secrets](#how-setup-keeps-the-secrets)). If the worker lacks the CLI or plan, Orbit refuses setup before recording anything. With `vault` in `ORBIT_RUST_FAMILIES`, the refusal is `vault.worker_unavailable` (409) and includes `error.details.reason`. With the family off, it is `vault.executor_unavailable` (409) without `error.details.reason`.

No response or Activity entry exposes the API key or master password. Because the MCP `vault-setup` tool receives them as arguments, prefer the CLI (which reads them from files) when keeping secrets out of an agent transcript matters.

### Who can redirect the credentials

Setup, sync, and teardown require Gateway Node access. Anyone with that access controls which `.orbit` Vaultwarden origin receives MySQL and PostgreSQL passwords, so grant Gateway access only to trusted Nodes.

## Items

The Gateway publishes one item for each eligible source:

| Source | Item name | Credentials |
| --- | --- | --- |
| A `mysql` or `pgsql` [Database connection](/reference/database-connections) with host, port, database, username, and password | The connection slug | The connection's own |
| A [Database user](/reference/database-servers#add-a-user) whose password Orbit stores (skipping any user whose username matches its connection's username) | `<slug> (<username>)` | The user's credentials with the connection's host, port, and database |

Redis and SQLite connections get no item. Incomplete `mysql`/`pgsql` connections and Database users without a stored password appear under `skipped` in [`vault:status`](/cli/vault/status).

Each item is a Secure Note in the configured collection using schema version 1 of Vault's Database item:

| Field | Value |
| --- | --- |
| `vault.schema` | `1` |
| `type` | `database` |
| `driver` | `mysql`, or `postgresql` for a `pgsql` connection |
| `host`, `port`, `database`, `username` | From the source |
| `password` | From the source, as a hidden field |
| `tls` | `disabled` |
| `orbit.source` | `database-connection:<id>` or `database-user:<id>` |

The note indicates that Orbit manages the item. Orbit overwrites manual edits made in Vaultwarden.

### Database user passwords

[`database:user:create`](/cli/database/user-create) stores the user's password encrypted on the Database user record without returning it in any response. Any user created without a stored password gets no Vaultwarden item until `database:user:create` sets its password again.

## Sync

The scheduler runs `orbit:vault-sync` every minute while `vault` is enabled and configured, skipping whenever another Vault Operation is already running. When nothing changed locally, the sync skips contacting Vaultwarden except for an hourly reconciliation check.

Each sync runs on the Gateway's own Rust engine worker with the pinned CLI, like setup. It reads the organization's live and trashed items once, then decides per source. Every item Orbit publishes carries `orbit.source` and this Gateway's `orbit.installation` ID.

| State in Vaultwarden | Action |
| --- | --- |
| Wanted item absent from ledger and collection | Create it in the collection. |
| Wanted item content changed or edited manually | Rewrite it. |
| Recorded item missing, or put in the trash by a person | Leave it, and create a new item. |
| One unrecorded live item in Orbit's collection with this installation's mark and a wanted source | Adopt it, and rewrite it if it differs. This covers a create whose reply was lost and items kept by `vault:destroy --keep-items`. |
| Source record removed (a person deleted the connection or user) | Move the recorded item to the trash and drop its ledger row. Orbit never purges it. |
| Source still exists but is incomplete (no password, no host, another driver) | Keep the item and its ledger row. |
| Recorded or adoptable item that is also in another collection | Skip that source (`vault.item_shared`); the other sources still sync. |
| Two or more marked items for one source, or a recorded item that is not Orbit's | Skip that source (`vault.effect_ambiguous`). |
| Copies in other collections, another installation's items, items without `orbit.source` | Leave them untouched. |

A sync that would move more than 5 items to the trash, and more than half of the ledger, holds those removals back: that pattern can mean a lost catalogue rather than deleted databases. It still creates and rewrites the other items, and lists each held source as skipped with `vault.mass_delete_held`. Skipped sources wait for the hourly check. To confirm them, run `vault:sync --confirm-deletes`, or send `{"confirm_deletes": true}` (API or MCP `vault-sync`). A confirmation applies only the removals the last sync listed; a removal added since is held again.

The worker journals each write per source before it sends it, and never sends a journalled write again. A write whose reply was lost is settled from the next inventory read. After its writes, the worker reads the collection once more and takes each item's ID and revision from that read. Every terminal, success or failure, merges the confirmed writes into the ledger. On success it sets `last_synced_at` and `last_verified_at`. Skipped sources are listed in `last_error` (`vault.items_skipped`) and wait for the hourly check instead of the minute schedule.

Do not add `orbit.source` fields to manual items. Sync runs item writes one at a time in a disposable `0600` session directory and always logs out and deletes it when finished. A large sync resumes across deliveries. Ledger results are capped at 4,096 entries per list, 1 KiB per entry, and 256 KiB total.

The scheduler admits its sync through the same Rust worker. When the worker cannot run it, the scheduled run is skipped, starts no Operation, and records `vault.worker_unavailable` with its reason once in `last_error`. Database operations never wait on Vaultwarden.

[`vault:sync`](/cli/vault/sync) triggers the same full reconciliation immediately (including the hourly check) and returns HTTP 202 with an Operation. Only one Vault Operation runs at a time.

## Status

`vault:status` returns:

| Field | Meaning |
| --- | --- |
| `configured` | Whether Vaultwarden is set up (other fields are `null` or empty when `false`). |
| `url` | The Vaultwarden origin. |
| `email` | The Gateway account's email. |
| `organization`, `collection` | Objects with `id` and `name`. |
| `items` | Count of published items. |
| `pending` | Count of new or changed credential intents plus ledger records for removed sources. |
| `skipped` | Sources omitted from sync: `source`, `slug`, `username`, and `reason` (`incomplete` or `password_unknown`). |
| `last_synced_at` | Timestamp of the last error-free sync, or `null`. |
| `last_error` | `code` and `message` of the last failed run, or `null`. |

## Tear down

[`vault:destroy`](/cli/vault/destroy) runs on the Gateway's Rust engine worker with the pinned CLI, like setup and sync. It permanently deletes every published item whose recorded ID and decrypted `orbit.source` still match in the configured organization, and whose installation mark, if it has one, is this Gateway's. An item of Orbit's already in the trash is deleted too: Vaultwarden keeps its trash until someone empties it, unless `TRASH_AUTO_DELETE_DAYS` is set.

Then teardown clears the stored configuration and the publishing ledger. It keeps the installation ID. Unrecorded copies, items with another source or another installation's mark, and items in other collections stay untouched; teardown lists an item it left alone in its result.

Before removing anything, teardown refuses with `vault.item_shared` if any recorded item also belongs to another visible collection (Vaultwarden deletes the whole item across collections). Note that Vaultwarden's `collectionIds` lists only collections visible to the Gateway account. When the worker cannot run, teardown is refused with `vault.worker_unavailable` before anything is recorded.

Pass `--keep-items` (API body `{"keep_items": true}`) to clear Orbit's configuration and ledger immediately without contacting Vaultwarden. The API returns HTTP 202 with a succeeded Operation and `backend` set to `absent`. Repeating the same request with the same idempotency key returns the original Operation even after the configuration is cleared. A later setup on the same collection adopts wanted items during sync. If Vaultwarden fails to delete some items, teardown fails with `vault.teardown_failed`, keeps the configuration, and removes only the ledger rows of items it deleted, so you can retry.

## API

All endpoints require access to the Gateway Node.

| Method | Path | Result |
| --- | --- | --- |
| `GET` | `/api/v1/vault` | Show status. |
| `PUT` | `/api/v1/vault` | Set up with `url`, `client_id`, `client_secret`, `master_password`, `organization`, and `collection`. Returns an Operation (202). |
| `POST` | `/api/v1/vault/sync` | Start a sync Operation (202). Optional `{"confirm_deletes": true}` confirms the removals a sync held back. |
| `DELETE` | `/api/v1/vault` | Tear down (optional `{"keep_items": true}`). Returns an Operation (202). |

### Synchronous admission errors

The API returns these errors synchronously before admitting an Operation:

| Code | HTTP | When |
| --- | --- | --- |
| `extension.disabled` | 409 | The `vault` extension is off. |
| `vault.not_configured` | 409 | Sync or teardown called before setup. |
| `vault.sync_busy` | 409 | Another setup, sync, or teardown Operation is running. |
| `vault.gateway_missing` | 409 | The Gateway Node record is missing. |
| `vault.executor_unavailable` | 409 | `vault` is absent from `ORBIT_RUST_FAMILIES` and the local worker lacks the CLI or plan. The response omits `error.details.reason`. Nothing is recorded. |
| `vault.executor_unavailable` (Operation) | — | An Operation queued before Vault left Swamp, still waiting for its Swamp copy. The worker fails it at start and releases the Vault lock; run the command again. |
| `vault.worker_unavailable` | 409 | `vault` is selected in `ORBIT_RUST_FAMILIES` and the worker lacks the CLI or plan. `error.details.reason` says why ([the pinned CLI](#the-pinned-cli-on-the-gateway)). |
| `validation.failed` | 422 | Invalid field length, or `url` is not an HTTPS origin on a `.orbit` host. |

### Operation errors

These codes appear on failed Vault Operations:

| Code | Meaning |
| --- | --- |
| `vault.items_published` | Setup names a different organization or collection while items are published. |
| `vault.item_shared` | A sync skipped a source whose item also belongs to another collection. It appears in `last_error` as `vault.items_skipped`; the Operation still succeeds. |
| `vault.login_failed` | Vaultwarden refused the API key, or the master password could not unlock the account. |
| `vault.kdf_unsupported` | The account uses Argon2id or more than 2,000,000 PBKDF2 iterations. |
| `vault.organization_missing` | The account is not a confirmed member of the organization. |
| `vault.collection_missing` | The organization has no accessible collection matching the request. |
| `vault.collection_read_only` | The account cannot write to the collection. |
| `vault.unreachable` | Vaultwarden did not answer or returned an error. |
| `vault.sync_failed` | Sync could not complete one or more remote changes. |
| `vault.result_invalid` | The sync or setup result exceeded size limits or failed validation. |
| `vault.intent_changed` | The vault intent changed while the Operation was running. |
| `vault.effect_ambiguous` | Setup found an item with its probe's name that it did not create, and touched nothing. In a sync, the source is skipped. |
| `vault.mass_delete_held` | A skipped source whose removal a sync held back as a possible mass delete ([Sync](#sync)). A sync with `--confirm-deletes` removes it. |
| `vault.cipher_missing` | A sync could not find an item it had just written. |
| `vault.teardown_failed` | Teardown could not delete one or more items. The configuration stays. |
| `vault.setup_cleanup_failed` | Setup could not confirm that its probe item was deleted. |

## Why it works this way

### Orbit keeps its own copy

Orbit stays the source of truth so deploys and recovery never depend on Vaultwarden, and credentials are never exposed through the Orbit API where any Gateway client could read stale copies.

### TLS is disabled in items

Managed Database servers listen on WireGuard without TLS, so Orbit records `tls` as `disabled` on published items.

### Items are matched by their source

Because Vaultwarden assigns cipher IDs after creation, a timed-out create can still succeed remotely. Recording `orbit.source` lets the next sync find and adopt that item instead of duplicating it.

### How setup keeps the secrets

The Gateway's serving process holds no application key. The engine worker holds it, so the worker admits the setup over its local admission socket. It records:

- the Operation, with the intent but neither secret;
- a snapshot of the request, encrypted with the application key, whose SHA-256 binds it to the run;
- the Activity row, with `client_secret` and `master_password` as `[REDACTED]`. The Idempotency-Key fingerprint leaves both out.

The worker then runs the CLI in a private 0700 workspace under `$ORBIT_HOME/vault-workspaces`:

- The API key, the master password and the session reach the CLI only in its own cleared environment.
- Item data goes over stdin. No secret is ever a command-line argument.
- The CLI is pinned to the admitted origin and the Orbit root CA, with redirects refused.
- The CLI's stderr is discarded. Its stdout is parsed, never logged.
- Failures become fixed error codes.
- The result holds only the account email and the organization and collection IDs and names. A result that contains a secret is refused (`vault.result_invalid`).
- Every run logs in as the same Vaultwarden device: the worker seeds the CLI's application ID from the stored `device_identifier`, so a fresh workspace registers no new device.
- Logout and workspace removal end every run. A retry removes only its own Operation's stale workspace.

The probe item is the only thing setup creates in Vaultwarden. Its name carries the task's ID, and the worker journals each claim before the write and reads it back after. Setup never deletes an item it did not create. It never creates or changes an account, organization or collection.

The worker writes the end in one transaction:

- on success, the configuration (encrypted) and a cleared verification time;
- on failure, the last error, which names the task;
- in both cases, the deleted snapshot.

A failed setup keeps the earlier configuration.

### The pinned CLI on the Gateway

The Rust Gateway's install (`orbit-gateway-rust-install`) runs `orbit-bw-install`:

- Node.js, checked against its published SHA-256;
- `@bitwarden/cli@2026.6.0`, from the committed lockfile with `npm ci`, which checks every package's integrity;
- both under `/opt/orbit-bw`, run through `/usr/local/libexec/orbit-bw`.

The engine worker unit names that path in `ORBIT_RUST_VAULT_CLI`, and the worker checks its version once per installed binary. With `vault` selected in `ORBIT_RUST_FAMILIES`, a worker that does not advertise the plan `vault.setup.r1` answers setup with `vault.worker_unavailable` with `details.reason` `plan_unavailable`. When `ORBIT_RUST_VAULT_CLI` is unset, is not an executable file or is not version 2026.6.0, the reason is `cli_unavailable`. With the family off, the same condition returns `vault.executor_unavailable` without `details.reason`. Orbit records nothing and starts no Swamp run in either case.

The worker keeps the stock CLI because no maintained native Rust Bitwarden client exists. A native client would mean writing the account's key derivation and the organization's RSA and cipher-string encryption in Orbit.

### Scheduled sync with the official CLI

Running sync from the scheduler keeps database writes independent of Vaultwarden availability, and pausing sync while the `vault` extension is off stops credential publishing immediately. Delegating login, encryption, and item writes to the pinned `@bitwarden/cli` package avoids maintaining a custom Vaultwarden client. A sync moves removed items to the trash rather than purging them, so it can never destroy a person's data; only `vault:destroy` deletes permanently, as its confirmation says; the installation mark keeps one Gateway from adopting another's items.

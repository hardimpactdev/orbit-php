---
title: "Database servers"
description: "How Orbit runs a MySQL, PostgreSQL or Valkey server as a Docker Node Process, keeps its admin password only in the Gateway, and creates databases and ACL users on it."
covers:
  - apps/gateway/app/Actions/DatabaseServers/**
  - apps/gateway/app/Actions/DatabaseConnections/{CreateServerDatabaseAction,CreateDatabaseUserAction,DropServerDatabaseAction}.php
  - apps/gateway/app/Domain/DatabaseServers/**
  - apps/gateway/app/Http/{Controllers/Api/DatabaseServersController.php,Requests/DatabaseServers/**}
  - apps/gateway/{app/Models/DatabaseServer.php,database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php,database/migrations/2026_12_30_000000_add_test_processes_to_database_connections.php}
  - apps/cli/app/Commands/Database/{CreateDatabaseServerCommand,ListDatabaseServersCommand,ShowDatabaseServerCommand,DestroyDatabaseServerCommand,CreateDatabaseUserCommand}.php
  - packages/php-sdk/src/{Requests,Responses}/DatabaseServers/**
  - swamp/workflows/workflow-operation-database-{server-create,server-destroy,create,destroy}.yaml
---

# Database servers

A Database server is a MySQL, PostgreSQL, or Valkey server that Orbit runs and administers as a Docker [Node Process](/reference/processes-and-schedules#owners). The Gateway stores its admin password encrypted and uses it to create databases, manage ACL users, and [clone](/domains/applications#database-clone) default Instance databases. [`database:server`](/cli/database/server-create) lists the commands.

A server's `driver` selects the engine: `mysql` runs MySQL, `pgsql` runs PostgreSQL 18, and `redis` runs Valkey. Clients of a Valkey server use the [`redis` driver](/reference/database-connections#drivers-and-fields), so the server uses the same name.

## Create a server

`database:server:create` creates the server record and its Docker Process in one command, returning HTTP 202 with an [Operation](/reference/operations). Poll the Operation or follow its events until it settles. A Node without the required executor actions or sealed credential recipient receives HTTP 409 with `database.executor_unavailable` before Orbit records anything. An unfinished removal returns `database.server_removing`.

```bash
orbit database:server:create beast-mysql --node=beast
orbit database:server:create beast-valkey --node=beast --driver=redis
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--node=NODE` | required | Numeric Node ID or Node name. Must be an active Linux Node with Docker. |
| `--driver=DRIVER` | `mysql` | `mysql`, `pgsql`, or `redis`. |
| `--tag=TAG` | `8.4` (`mysql`), `18` (`pgsql`), `8.1` (`redis`) | Image tag: `mysql:<tag>`, `postgres:<tag>`, or `valkey/valkey:<tag>`. |
| `--port=PORT` | `3306` (`mysql`), `5432` (`pgsql`), `6379` (`redis`) | Port published on the Node's WireGuard address and its LAN address when present. |

In a JSON request to `POST /api/v1/database-servers`, omitting `port` or sending an empty string uses the driver's default port.

The [create flow](/cli/database/server-create#how-it-works) runs signed orders over NATS. The executor pulls the requested image and the Gateway records its digest. The executor binds the container to the server's private addresses and its dedicated local volume. It checks Docker health and the admin login on the exact run. After MySQL or PostgreSQL initializes, the executor recreates that container on the same volume without the first-start environment, then verifies health and login again.

### A MySQL server

Orbit creates a MySQL server in four steps:

1. Generates a random root password and stores it encrypted on the server record.
2. Creates a Docker Node Process named `<slug>` with the pinned image `mysql@sha256:…`, port published to container port `3306`, and volume `orbit-<slug>-data` at `/var/lib/mysql`.
3. Starts the container with `MYSQL_ROOT_PASSWORD` delivered in a sealed executor order and waits until MySQL accepts a root login over TCP.
4. Removes the password variable and recreates the container. The data volume keeps the root password.

Waiting for a TCP root login ensures initialization has finished before recreating the container. After step 4, the root password does not appear in the Process record, container environment, or `docker inspect`.

### A PostgreSQL server

Create PostgreSQL 18 on a free port:

```bash
orbit database:server:create services-postgres --node=services --driver=pgsql --port=5434
```

PostgreSQL follows the same steps with `postgres:<tag>`, command `postgres`, container port `5432`, volume `/var/lib/postgresql` (PostgreSQL 18 stores data in `/var/lib/postgresql/18/docker`), and first-start variables `POSTGRES_PASSWORD` and `POSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256`. Accepted tags are `18`, `18.N`, and variant suffixes of those versions; other majors and `latest` return `validation.failed`.

Each managed PostgreSQL database belongs to a `LOGIN` owner role without superuser or `CREATEDB` rights. Orbit revokes `PUBLIC` database access and `PUBLIC` schema `CREATE`. Additional users get `CONNECT` and `public` schema `USAGE`; read-only users get `SELECT` on current and future owner tables, and write users also get data-write and sequence privileges. Passwords must be printable ASCII, and Orbit sends SCRAM verifiers so plaintext passwords never enter server SQL logs.

Create application objects as the managed owner in schema `public` (custom schemas and hand-written grants are unsupported). To migrate an existing database onto a managed PostgreSQL server, dump with `pg_dump -Fc` and restore with `pg_restore --exit-on-error --no-owner --no-acl --role=<owner>`.

### Private publication

Managed Database servers bind only to private IPv4 addresses: the Node's WireGuard address and, when present, its RFC 1918 LAN address. Orbit never binds `0.0.0.0`, an IPv6 wildcard, or a Node's public address.

The private networks are the trust boundary. Ports published by Docker bypass UFW, so Orbit adds no per-port firewall rules, iptables chains, or `pg_hba.conf` IP filters; keep those private addresses unreachable from the public internet. Every managed Linux Node enables non-local binds through its [kernel policy](/reference/node-provisioning#kernel-policy), so containers starting at boot bind cleanly even before WireGuard or LAN interfaces come up.

On PostgreSQL servers created by Orbit, local sockets use `peer` authentication and every TCP connection (including loopback) requires SCRAM password authentication. Orbit's own admin commands always connect over TCP with a password, and client queries never execute client meta-commands ([Client commands](/reference/database-connections#client-commands)). MySQL servers require a client of MySQL 8.4.6 or later for queries and imports.

The stored connection host remains WireGuard; [LAN attachments](/reference/database-connections#choose-lan-for-an-instance) opt individual Instances into the LAN address when both Nodes have IPv4 LAN addresses. Repeating `database:server:create` with the original arguments repairs publication drift if a Node's address changes, and leaves an active server active if repair fails.

### A Valkey server

Orbit creates a Valkey server in four steps:

1. Generates a random admin password and stores it encrypted on the server record.
2. Writes `/data/users.acl` (mode `0600`) into volume `orbit-<slug>-data` with `user default on #<sha256 of admin password> ~* &* +@all`.
3. Creates and starts a Docker Node Process named `<slug>` with `valkey/valkey:<tag>`, volume `/data`, no environment variables, and command `valkey-server --appendonly yes --dir /data --aclfile /data/users.acl`.
4. Verifies that `default` can log in with the admin password.

The ACL file stores only SHA-256 hashes, never plaintext passwords. Valkey refuses to start if the ACL file is missing or malformed, so a damaged server stays closed. Append-only persistence keeps data across restarts.

### Retry and response

Repeating `database:server:create` with the same `--idempotency-key` returns the original Operation. After a failed Operation, a new start reuses the server record, encrypted password, Process, and volume. Passing a different Node, driver, tag, or port returns `database.server_slug_conflict`. Repeating the command on an active Valkey server [repairs it](#repair-a-valkey-server).

List and show return `id`, `slug`, `driver`, `node_id`, `process_id`, `tag`, `port`, `status`, `default_open`, and `databases_count`. Show also returns `databases`. Passwords never appear in responses.

The server's Process is an ordinary Docker Node Process that you can inspect, stop, start, or restart with [`process`](/cli/process) commands. `process:destroy` refuses it with `process.required_by_database_server`; destroy the server instead. Replacing a server's Process preserves its Docker health check.

### Update a Valkey server's image

For a `redis` server, `process:update` accepts only an image-only change to `valkey/valkey:<tag>` (for example `orbit process:update 41 --image=valkey/valkey:8.1.3`), keeping the command, `--aclfile`, and volume mounts intact. Tags must be 1 through 128 letters, digits, underscores, periods, or hyphens, starting with a letter, digit, or underscore.

Invalid input (such as supplying `user`, `start`, an empty `command`, or whitespace in the image reference) returns HTTP 422. Valid input that changes any field other than `image`, omits `image`, or names another repository returns `process.required_by_database_server` (409).

## Close an adopted server

`database:server:update <slug> --require-password` requires a password for the `default` user on an open Valkey server. Move every client to [its own ACL user](#create-an-acl-user-on-a-valkey-server) first.

```bash
orbit database:server:update beast-valkey --require-password
```

The API endpoint is `PATCH /api/v1/database-servers/{database_server}` with `{"require_password": true}`. MCP exposes the same request as `database-server-update`. Orbit answers `409 database.server_in_use` before recording an [Operation](/reference/operations) if a registered connection has no password. A Node that cannot run the close on its executor gets `409 database.executor_unavailable` before Orbit records anything.

An accepted close returns HTTP 202. Follow the Operation for the result. If another client is connected as `default` on an open server, the Operation fails with `database.server_in_use`. The client stays connected and the server stays open. Otherwise the executor saves the password requirement and probes the published endpoint. Orbit sets `default_open` to false after a passwordless `PING` returns `NOAUTH`.

Repeat the same HTTP request with its `Idempotency-Key` to get the original Operation. Reusing the key with a different target or body returns `409 operation.idempotency_conflict`.

A repeat close verifies the live and saved ACL and repeats the endpoint probe. It preserves existing authenticated `default` sessions when the ACL is correct. If the ACL has drifted and the executor can still authenticate, it repairs the file and tries `ACL LOAD` first. If Valkey lacks `ACL LOAD`, the executor can restart the verified container after checking for other `default` sessions.

## Create a database on a server

`database:create --server` creates a database and owner user on a MySQL or PostgreSQL server and records the [connection](/reference/database-connections).

```bash
orbit database:create dlf-leden --server=beast-mysql --instance=60
```

Orbit derives the database name from the slug by replacing hyphens with underscores. When needed, it shortens the name with an 8-character hash suffix to fit MySQL grant limits (64 characters for databases, 32 for users) or PostgreSQL's 63-character identifier limit (50 characters for primary names with test pools). Orbit generates the owner password automatically.

Each Instance shares one owner user per server (`<project>_<instance>`), scoped strictly to databases that Instance owns and their test databases. Databases created without `--instance` get their own user named after the database. Orbit refuses existing databases or users owned by someone else with `database.name_conflict` (409), and on MySQL also refuses any name starting with another database's test prefix.

A create that fails before it changes the server also removes the connection it reserved. That covers a failure at the name check and an owner name that someone else holds. So every recorded owner is one that Orbit made or accepted.

A managed create on MySQL or PostgreSQL runs on the server Node's executor, with no Swamp path. The Gateway holds the server fence while it runs. The executor checks that the names are free, creates the owner locked, installs its credential and opens it, then creates and restricts the databases. The connection counts as active only after the owner logs in with its own password over TCP and the server refuses a wrong one. [Managed database creation](/reference/gateway-engine#managed-database-creation)

The Node must be able to run the create: the server's Docker Process is running, the Node's database recipient is enrolled and its executor reports the create actions. Otherwise Orbit answers `database.executor_unavailable` (409) before it records anything. A definitive failure releases the server fence. An ambiguous write resumes under the same creation attempt and keeps the fence until the executor confirms the effect.

SQL writes to a managed PostgreSQL or MySQL connection run on the server Node's executor. Orbit verifies the exact Docker run and uses the connection's own database login. The write shares the server fence with managed create, import and removal. [Direct SQL writes](/reference/database-connections#direct-sql-writes)

Passing `--instance` on MySQL or PostgreSQL also creates `<name>_test` and a parallel test pool `<name>_test_test_1..N` (`--test-processes=N`, default 8, range 1–32), attaches the connection under `DB`, and records the Instance as owner. The pool count is fixed at creation; see [Test databases](/reference/database-connections#test-databases). To have the database ready before Instance setup runs, pass `--database-server` to [`instance:create`](/domains/applications#database-on-a-server) instead.

PostgreSQL creation also accepts `--locale=C.UTF-8` or `--locale=C` (builtin locale provider, `TEMPLATE template0`, UTF8). Omitting it inherits the image default, and the choice is fixed at creation. MySQL, Valkey, and external registrations refuse `--locale`.

## Reach a server from a container Instance

A [container Instance](/reference/development-containers#network) can reach only its assigned database server and port. Creation adds:

- A container NIC ACL rule allowing the server's address and port.
- A UFW rule on the Instance's Node tagged `orbit:instance-<id>-database` (an input rule from the container bridge for same-Node servers, or a route rule out to WireGuard for remote servers).

## Clone a default database for a container clone

A container clone gets its own owner and database on the default Instance's server. For PostgreSQL, Orbit clones the default database inside the server container using the admin login:

1. Closes the default database to new connections and terminates active sessions, with a cleanup trap that reopens it whether the copy succeeds or fails.
2. Drops the empty clone database and runs `CREATE DATABASE <clone> TEMPLATE <default> OWNER <clone owner>`.
3. Reassigns ownership of all objects owned by the default's owner to the clone's owner.
4. Revokes `PUBLIC` database access and the default owner's `public` schema grants.

The default Instance sees refused connections briefly while the template copy runs. MySQL defaults are cloned with a dump, the same as host checkouts. Cloning onto a different server than the default's returns `instance.database_clone_unsupported`.

## Repair a PostgreSQL test pool

Repeat the original `database:create` command for an Instance-owned PostgreSQL connection with the exact same server, Instance, locale, and `--test-processes` count (mismatched arguments return `database.slug_conflict`, 409):

```bash
orbit database:create app-dev --server=beast-pg --instance=606 --test-processes=4
```

Orbit repeats the create and adopts the recorded owner, also one an earlier Orbit made without a creation attempt. It checks `<name>_test` and each recorded worker database, creates only missing members with the recorded locale and owner, and reapplies managed ownership and `public` schema grants across all recorded members. The primary database, existing member data, credentials, and attachments stay untouched. If a pool name is owned by another role, the Operation fails with `database.name_conflict` before it changes anything. A missing managed owner is created again under the same attempt. Stop running tests before repairing, and check your [connection budget](/reference/database-connections#test-databases) before restarting them.

## Create an ACL user on a Valkey server

On a `redis` server, `database:create --server` creates a Valkey ACL user named after the slug and records a `redis` connection for it.

Valkey has no executor create action yet. Until it has one, a create on a `redis` server answers `database.executor_unavailable` (409) and records nothing.

```bash
orbit database:create gateway-queue --server=services-valkey --database=1 \
  --pattern='orbit-gateway:*' --pattern='orbit-gateway-horizon:*' \
  --allow=@connection --allow=@transaction --allow=@keyspace --allow=@string --allow=@list \
  --allow=@hash --allow=@set --allow=@sortedset --allow=eval --allow=time
```

| Option | Meaning |
| --- | --- |
| `--pattern=PATTERN` | Key pattern with a literal prefix (1–32 patterns, max 255 characters each). Required; repeat for multiple. |
| `--allow=RULE` | Command category (such as `@list`) or command (such as `eval`) (1–64 rules, max 128 characters each). Required; repeat for multiple. |
| `--database=INDEX` | Optional integer database index (0–999), checked against the live server's database count (16 by default: 0–15). |

Orbit generates the user's password and runs:

```text
ACL SETUSER <slug> reset on #<sha256 of password> resetchannels ~<pattern> ... -@all +<rule> ... -@admin -@dangerous -function -script [+flushdb]
ACL SAVE
```

Orbit controls the framing around your patterns and rules: pub/sub channels are cleared, and `-@admin -@dangerous -function -script` always denies admin, dangerous, `FUNCTION`, and `SCRIPT` commands even if a broad category like `@write` or `@slow` was allowed. `EVAL` remains available when explicitly allowed. `--allow=flushdb` appends `+flushdb` after the deny list so Laravel's `cache:clear` can flush its own database index; `FLUSHALL` stays denied.

Validation refuses the slug `default`, key patterns starting with `*`, `?`, `[`, `\`, `~`, `%`, or `&`, and the rules `@all` or `@scripting`. Key patterns restrict key access across all database indexes; Valkey 8 has no per-index ACL rule, and `SCAN`/`DBSIZE` still show key names and counts.

`database:user:list` shows the recorded rules Valkey reported. Passing `--instance` or cloning against a `redis` server returns `database.driver_unsupported`; container clones get their own Valkey user through [container cloning](/reference/development-containers#a-clones-valkey-user).

## Add a user

`database:user:create` adds or updates an additional user on a managed MySQL or PostgreSQL connection (for example a read-only reporting login). `database:user:list` lists users created for a connection.

```bash
orbit database:user:create dlf-leden --username=reporting --read-only
```

The CLI reads the password from piped standard input or prompts interactively; see [`database:user:create`](/cli/database/user-create). A read-only user gets `SELECT`; a regular MySQL user gets all privileges on the database, and a regular PostgreSQL user gets data-write and sequence privileges on `public`. Repeating the command rotates the password and replaces privileges.

The executor uses sqlx on the server's published endpoint. Orbit returns HTTP 202 after admission. Follow the [Operation](/reference/operations) to success before using the new credential. If the Gateway cannot route the request to Rust, or the Node lacks a running Docker Process, a database recipient or the required actions, Orbit returns `database.executor_unavailable` (409) before recording an Operation, intent or user.

Orbit refuses external connections (`database.server_required`, 422), Valkey (`database.driver_unsupported`, 422), and reserved system names (`database.user_reserved`, 422). Only one user creation runs per server at a time (`operation.target_busy`, 409). An unfinished removal returns `database.server_in_use` (409).

An existing plain login must have a user row for this connection or carry the exact creation attempt tag for this server, connection and username. A password or verifier match alone returns `database.name_conflict` (409) and leaves the role and grants intact. The same code applies to a connection owner, a user recorded for another connection and a live role with administrative rights.

### Rotate a user

Submit the same username with a new password and the desired grants. Orbit swaps the credential and verifies a fresh TCP login as that user. PostgreSQL holds one verifier per role, so the old password can briefly stop working before verification. If the new login or grant check fails, the executor restores the previous verifier and the Operation fails with `database.user_login_failed`. MySQL restores the previous credential through its authentication plugin. On success Orbit updates the same user row and stores the password encrypted for [Vaultwarden](/reference/vaultwarden#database-user-passwords). The previous verifier stays in executor memory.

A new login created before a failed check stays tagged. A retry can resume it with a new Operation, and the user row is stored only after the login and grants pass.

### Logical replication users

Create a read-only PostgreSQL login for logical replication consumers such as PowerSync:

```bash
orbit database:user:create app --username=powersync --replication
```

`--replication` (API field `replication`, boolean, default `false`) requires a managed PostgreSQL server with live `wal_level=logical`. Non-PostgreSQL servers return `database.driver_unsupported` (422), and any other WAL level returns `database.wal_level_not_logical` (422). Orbit does not change server configuration.

The user receives `LOGIN REPLICATION`, database `CONNECT`, `public` schema `USAGE`, and `SELECT` on current and future owner tables and sequences (implying `--read-only`), without superuser, `CREATEDB`, or `CREATEROLE`. Omit `--replication` on a later call to remove the replication attribute. Application migrations own creating and altering logical publications; Orbit does not create publications or replication slots.

## How Orbit runs admin commands

`database:create`, `database:user:create` and `database:destroy` log in with sqlx at the server's published endpoint, through the executor actions in [Managed database creation](/reference/executor#managed-database-creation) and [Managed database removal](/reference/executor#managed-database-removal). The admin password reaches the executor sealed to the Node's database recipient. [Managed database users](/reference/executor#managed-database-users)

Other admin batches run via `docker exec -i` inside the server container, reading the admin password from the first line of standard input followed by the statements. Passwords never appear in command arguments, host environment variables, Docker exec metadata, or files on disk. Connection [writes](/reference/database-connections#direct-sql-writes) run the same way as the connection's own user. Connection [reads](/reference/database-connections#inspect-a-registered-connection) run no client program: the executor logs in as the connection's user at the server's published port.

## Load a dump

[`database:import`](/cli/database/import) loads a plain or gzipped SQL dump into an empty database on a MySQL or PostgreSQL server as the database's owner, without using the admin password.

The Rust Gateway admits the same MySQL and PostgreSQL plain or gzip imports. It streams the dump through the existing Swamp workflow on the server Node. [SQL query and database import](/reference/gateway-engine#sql-query-and-database-import)

## Remove a database

`database:destroy` drops the primary database, test database, recorded test pool, and the users recorded for the connection that no other connection on the server records. An Instance's shared owner stays while another connection uses it; on MySQL it loses its grants on the dropped databases and the test prefix. Admin logins and system roles are never dropped. Orbit deletes the Gateway record only after every name it dropped is gone; if a failure interrupts removal, repeat the command to finish.

A managed removal on MySQL or PostgreSQL runs on the server Node's executor, with no Swamp path. The Node must be able to run it: the server's Docker Process is running, the Node's database recipient is enrolled and its executor reports the removal actions. Otherwise Orbit answers `database.executor_unavailable` (409) before it records anything. Valkey has no executor removal action yet, so removing a connection on a `redis` server gets the same answer. [Managed database removal](/reference/gateway-engine#managed-database-removal)

Before dropping anything, Orbit reads what the server holds under each name. A user is Orbit's when it is a plain login:

- It has no superuser, create-database, create-role or row-security bypass rights.
- On MySQL, it is the `'%'` account, and no account of the name exists at another host.
- The owner carries this connection's create attempt, unless Orbit adopted it.
- Orbit adopts an Instance's shared owner, the owner of a repaired connection, and an owner that the Swamp path made.
- A recorded extra user may have REPLICATION only when its record says so.

A database is Orbit's when Orbit's owner holds it. On PostgreSQL that owner owns the database. On MySQL the owner has the grant on it or on its test prefix.

Any other name is foreign, and Orbit never drops it. A foreign name on a connection that was ever created fails the Operation with `database.ownership_unproven` before any drop. The Operation result names it, and the record stays. Only a connection whose create never succeeded keeps its foreign names and goes. For example, `ALTER ROLE shop CREATEDB` for parallel tests makes the owner foreign, so the removal keeps `shop` and its data.

Orbit then checks what still uses the names it would drop:

- **PostgreSQL:** active sessions, replication slots (including inactive logical slots), prepared transactions, subscriptions, and dependencies of a user to drop outside the dropped databases.
- **MySQL:** connected clients and metadata locks on the dropped schemas. Also stored objects in other schemas whose definer is a user to drop, and foreign keys from other schemas.

Any blocker fails the Operation with `database.in_use` without dropping anything; Orbit never force-disconnects clients. Stop clients or remove blocking dependencies and retry. [`instance:destroy`](/reference/instance-removal#replication-slots) also checks PostgreSQL replication slots before admission and refuses with `instance.database_replication_slot`.

The drop binds each PostgreSQL database and role to the OID the read saw. Each database is closed to new clients first, with its original `ALLOW_CONNECTIONS` journaled by OID in `orbit_admin.database_removal_fences`, then dropped without FORCE. A failure restores each surviving database's journaled value. On MySQL the drop repeats the whole check in its own session right before each `DROP`.

## Remove a server

`database:server:destroy <slug>` returns a removal Operation. Orbit checks that no connection uses the server and that no open server Operation or Process lock blocks removal. For a server with no Process, it deletes the record and settles the Operation at once.

For a server with a Process, Orbit reads the container on its Node before recording the removal. The container's ownership labels must match the Process. A same-name container that fails the check stays in place, and the request returns `409 database.server_container_not_owned`. A Node without the required executor actions returns `409 database.executor_unavailable`. Both refusals leave the server and Process as they were.

Once accepted, the executor removes only the exact container ID from that read. It checks that the container is gone before Orbit deletes the server and Process records. The data volume stays on disk. Follow the Operation to its terminal state. If it fails, the records stay, and a new request reads the live container again. Repeating an accepted request with the same idempotency key returns its original Operation.

A Node running a Database server cannot be removed; [Node removal](/reference/node-provisioning#remove-a-node) refuses with `node.has_database_servers`, even offline.

## Check a server with Doctor

Database Operations validate server configuration, endpoints, and credentials directly. [Doctor](/cli/doctor/doctor#what-each-family-checks) does not repeat those checks; its Process family inspects the server container state.

## Repair a Valkey server

Repeat the server's `database:server:create` command with its original arguments to rebuild an active Valkey server from Gateway records:

```bash
orbit database:server:create beast-valkey --node=beast --driver=redis
```

Orbit rewrites `/data/users.acl` from the recorded default and connection users and applies it with `ACL LOAD`. Clients whose access remains valid keep their connections. When the live configuration cannot reload the managed file, Orbit restarts the attested container. The data volume stays attached.

## Errors

Database server commands return these error codes:

| Code | HTTP | Meaning |
| --- | --- | --- |
| `database.server_slug_conflict` | 409 | Another server has the slug, or retry arguments differ. |
| `database.server_port_in_use` | 409 | Another Process on the Node publishes the port. |
| `database.server_removing` | 409 | The server is currently being removed. |
| `database.server_busy` | 409 | Another server Operation is already in progress. |
| `database.executor_unavailable` | 409 | Required executor actions or recipient key are missing, the Rust route is unselected, or close lacks a running managed Valkey Process. Orbit records nothing. |
| `database.server_container_not_owned` | 409 | A container at the server's name could not be tied to its Process. If a replacement appears after admission, the Operation fails with the same code. |
| `database.server_intent_invalid` | 409 | The recorded Process is incompatible with the server or its Node. |
| `operation.target_busy` | 409 | An Operation holds the server or its Process. |
| `database.server_in_use` | 409 | A connection still points to the server, another removal or ACL change is running, or closing would lock out a client. |
| `database.server_inactive` | 409 | The server is not active yet. Repeat `database:server:create` to finish it. |
| `database.server_connection_managed` | 409 | An update would replace a managed connection's identity or credentials. |
| `database.required_by_analytics` | 409 | Analytics uses this connection; move the role first. |
| `database.in_use` | 409 | A session, replication object, prepared transaction, or user dependency blocks removal. |
| `database.name_conflict` | 409 | The name is taken on the server, a test member has a foreign owner, or the managed role is missing. |
| `database.slug_conflict` | 409 | The connection slug exists and the request is not an identical PostgreSQL pool retry. |
| `process.required_by_database_server` | 409 | `process:destroy` names a server Process, or a Valkey Process update violates the [image-update rule](#update-a-valkey-servers-image). |
| `database.server_required` | 422 | The connection has no server. |
| `database.driver_unsupported` | 422 | The driver does not support this operation (for example `instance_id` or `database:user:create` on `redis`, or `--replication` outside `pgsql`). |
| `database.wal_level_not_logical` | Operation | PostgreSQL server `wal_level` is not `logical`. The executor refuses before changing the role. |
| `database.lan_unavailable` | 422 | The server or consumer Node is not eligible for LAN endpoints. |
| `database.acl_rules_invalid` | 422 | Valkey refused a key pattern or rule. |
| `process.wireguard_ip_missing` | 422 | The target Node has no WireGuard IP address. |
| `database.server_image_pull_failed` | 502 | Docker could not pull the server image. |
| `database.server_start_failed` | 502 | Docker could not create or start the server container. |
| `database.server_unhealthy` | 502 | The container reported unhealthy or exited before becoming healthy. |
| `database.server_login_failed` | 502 | The admin login failed after the container became healthy. |
| `database.server_scrub_failed` | 502 | Docker could not recreate the container without its first-start password. |
| `database.server_inspect_failed` | 502 | Docker could not list the server's containers. |
| `database.server_remove_failed` | — | The removal Operation failed because the executor could not read or remove the server container. |
| `database.server_remove_incomplete` | — | The removal Operation failed because the executor could not confirm Docker had removed the container. |
| `database.owner_login_failed` | 502 | The new owner could not log in after creation. |
| `database.user_login_failed` | 502 | The user could not log in or did not match the requested attributes and grants. |
| `database.create_outcome_unknown` | 502 | Creation ended without a readable result; retry the command. |
| `database.server_create_failed` | 502 | Creation ended before reaching the admin login check. |
| `database.valkey_acl_failed` | 502 | Docker could not write the Valkey ACL file into the volume. |
| `database.destroy_incomplete` | 502 | A planned database or user still exists after drops; retry the command. |
| `database.destroy_outcome_unknown` | 502 | Removal ended without a readable result; retry the command. |
| `database.server_command_failed` | 502 | An admin command on the server failed. Messages omit SQL output, rules, and passwords. |

## Why it works this way

### The root password lives only in the Gateway

MySQL and PostgreSQL images read their root password variable only when initializing an empty data directory. Passing it once on standard input and recreating the container keeps the password out of the Process record and `docker inspect`.

### One user per Instance

Scoping each Instance's user to its own databases prevents one Instance or clone from reading another's data.

### A server is not a connection

A connection describes one database that an Instance uses; a server holds the admin credentials that create databases. Keeping them separate avoids giving one record two meanings.

### Valkey starts only from Orbit's ACL file

With an ACL file, Valkey ignores `requirepass`, and starting without `--aclfile` or a `default` line opens the server without authentication. Orbit writes the ACL file before first start and restricts `process:update` to image-only changes within `valkey/valkey:<tag>` so an update cannot drop `--aclfile` or the volume mount. Any open adopted server stays open until [closed](#close-an-adopted-server).

### One Valkey user is one connection

Valkey ACL users restrict keys and commands rather than databases, and each client connects with one username and password. Creating the user and connection together keeps Valkey user management atomic.

### Orbit owns the frame of each user

Accepting only key patterns and allowed rules lets Orbit enforce `resetchannels` and the final deny of `@admin`, `@dangerous`, `FUNCTION`, and `SCRIPT` so user input can never grant admin or server-wide flush commands.

### A repair rebuilds from the records

Because the Gateway holds the admin password and every recorded user's password and rules, repeating `database:server:create` rebuilds `/data/users.acl` cleanly without a separate repair command.

### Private networks are the boundary

Binding explicitly to WireGuard and LAN IPv4 addresses prevents Docker from exposing database ports on public interfaces while keeping private networking simple. WireGuard stays the default so existing consumers do not shift unexpectedly when LAN addresses appear.

### PostgreSQL workers exist before tests start

PostgreSQL has no database prefix grant, and granting `CREATEDB` would let an Instance create databases outside its managed set. Pre-creating a bounded pool owned by the Instance role lets stock Laravel parallel tests reuse worker databases and run `migrate:fresh` without `CREATEDB` or custom test runners.

### Check the whole database set before removal

Checking active sessions, replication slots, prepared transactions, and role dependencies before any drop avoids partial removals and never force-disconnects clients. On PostgreSQL, Orbit fences `ALLOW_CONNECTIONS` and journals each database's original setting in `orbit_admin.database_removal_fences` so a failed removal restores every surviving database's exact state.

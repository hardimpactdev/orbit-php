#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "task-guard runtime line %s\n" "$LINENO" >&2' ERR
trap 'systemctl --no-block exit' EXIT
umask 077
base=$1 owner=$2 bundle=$3
source="$base/source/apps/gateway"
outer=${bundle%/bundle}
export GATEWAY_ADDRESS=10.44.0.1 ROUTER_ADDRESS=10.44.0.3
as_witness() {
    ip netns exec witness /usr/bin/setpriv --reuid=orbit --regid=orbit --init-groups -- \
        /usr/bin/env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
        HOME=/home/orbit USER=orbit LOGNAME=orbit "$@"
}
export -f as_witness
forwarder_agent="$bundle/forwarder-agent-node.sh"
if [[ -f $forwarder_agent ]]; then bash "$forwarder_agent" start "$base" "$owner" "$bundle"; fi
install -o orbit -g orbit -m 0600 /dev/null "$base/sshd.log"
systemctl start systemd-user-sessions.service
(umask 022; /usr/sbin/sshd -f "$base/sshd.conf" -E "$base/sshd.log")
ufw --force reset >"$base/ufw.log" 2>&1
ufw allow in on orbit to "$ROUTER_ADDRESS" comment orbit:wireguard-members >>"$base/ufw.log" 2>&1
ufw --force enable >>"$base/ufw.log" 2>&1
chmod 0711 "$outer" "$outer/legs" "$base" "$outer/$owner" "$outer/$owner/apps" "$source" "$source/public" "$bundle"

install -d -o orbit -g orbit -m 0700 "$base/orbit" "$base/orbit/ssh" "$base/keys"
export ORBIT_HOME="$base/orbit" ORBIT_GATEWAY_CHECKOUT="$source"
export ORBIT_AGENT_DELIVERY="$bundle/agent-manifest.json"
export APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(<"$base/id.pub")" APP_KEY
APP_KEY="base64:$(openssl rand -base64 32)"
cd "$source"
install -o orbit -g orbit -m 0600 /dev/null "$DB_DATABASE"
install -o orbit -g orbit -m 0600 "$base/ssh/known_hosts" "$ORBIT_HOME/ssh/known_hosts"
as_witness php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
as_witness php "$bundle/observe.php" seed "$base" >"$base/seed.log" 2>&1
if [[ -f $forwarder_agent ]]; then
    as_witness php "$bundle/forwarder-observe.php" seed "$base" "$owner" >"$base/forwarder-seed.log" 2>&1
fi

if [[ $owner == stock-php || -f $forwarder_agent ]]; then
    if ! as_witness ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=5 -o IdentitiesOnly=yes \
        -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$base/ssh/known_hosts" \
        -i /etc/orbit/swamp-role-worker/ssh-identity "orbit@$ROUTER_ADDRESS" sudo -n true >"$base/ssh-ready.log" 2>&1; then
        printf 'task-guard fixture: stock-ssh-readiness\n'
        exit 1
    fi
    export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" DENO_DIR="$base/swamp/deno-cache"
    export DENO_TLS_CA_STORE=system,mozilla
    export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
        -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.4' -out "$base/swamp.pem" -keyout "$base/swamp.key" >"$base/swamp-tls.log" 2>&1
    chown orbit:orbit "$base/swamp.pem" "$base/swamp.key"
    (
        cd "$base/repo"
        as_witness swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
            --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only
    ) >"$base/serve.log" 2>&1 &
    timeout 20 bash -c 'until as_witness curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .3; done'
    as_witness swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" \
        --cache-dir="$base/worker-cache" --concurrency 1 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
    timeout 20 bash -c '
        until as_witness swamp worker list --server ws://127.0.0.1:9418 --token-file "$1/serve-driver.token" --json >"$1/workers.json" 2>"$1/list.log" &&
            python3 -c "import json,sys; assert \"swamp\" in str(json.load(sys.stdin))" <"$1/workers.json" 2>/dev/null; do sleep .5; done
    ' _ "$base"
    cat >"$base/SwampCaddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
    servers {
        protocols h1 h2
    }
}
https://swamp.orbit {
    bind 127.0.0.4
    tls $base/swamp.pem $base/swamp.key
    reverse_proxy 127.0.0.1:9418
}
CADDY
    chown orbit:orbit "$base/SwampCaddyfile"
    install -d -o orbit -g orbit -m 0700 "$base/swamp-caddy-data" "$base/swamp-caddy-config"
    XDG_DATA_HOME="$base/swamp-caddy-data" XDG_CONFIG_HOME="$base/swamp-caddy-config" \
        as_witness caddy run --config "$base/SwampCaddyfile" --adapter caddyfile >"$base/swamp-caddy.log" 2>&1 &
    export ORBIT_SWAMP_ADDRESS=127.0.0.4 ORBIT_SWAMP_CA_PATH="$base/swamp.pem"
    export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
    read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
    read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"
    timeout 15 bash -c '
        until as_witness curl --noproxy "*" --cacert "$ORBIT_SWAMP_CA_PATH" --resolve "swamp.orbit:443:$ORBIT_SWAMP_ADDRESS" -fsS -o /dev/null https://swamp.orbit/ready; do sleep .3; done
    ' >"$base/swamp-ready.log" 2>&1
    as_witness php "$bundle/observe.php" swamp-ready "$base" >"$base/swamp-websocket.log" 2>&1
fi
if [[ $owner == rust ]]; then
    export ORBIT_NATS_PORT=14222
    as_witness php "$bundle/observe.php" executor-keys "$base" >"$base/executor-keys.log" 2>&1
    export ORBIT_NATS_SEED="$(<"$base/keys/account")" ORBIT_EXECUTOR_SIGNING_KEY="$(<"$base/keys/signing")"
    export ORBIT_EXECUTOR_PUBLIC_KEYS="$(<"$base/keys/public")"
    as_witness php "$bundle/observe.php" nats-config "$base" >"$base/nats.conf" 2>"$base/nats-config.log"
    chown orbit:orbit "$base/nats.conf"
    as_witness "$bundle/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>"/dev/tcp/$GATEWAY_ADDRESS/14222") 2>/dev/null; do sleep .2; done'
    install -m 0600 "$base/keys/router-recipient" /etc/orbit/executor/database.key
    install -m 0644 "$base/keys/public" /etc/orbit/executor/gateway.pub
    printf '{"url":"nats://%s:14222"}\n' "$GATEWAY_ADDRESS" >/etc/orbit/executor/nats.json
    printf '2\n' >/etc/orbit/executor/node
    printf 'host\nfirewall\n' >/etc/orbit/executor/enabled
    printf '16\n' >/etc/orbit/executor/restore-threads
    install -d -o orbit -g orbit -m 0700 "$base/engine"
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine/worker.sock" ORBIT_RUST_RECEIPT_PLANS=ai_router.task_guard
    if [[ -f $forwarder_agent ]]; then ORBIT_RUST_RECEIPT_PLANS+=,ai_router.model_forwarder; fi
    export SPIKE_NATS_URL="nats://$GATEWAY_ADDRESS:14222" SPIKE_NATS_SEED_FILE="$base/keys/gateway"
    as_witness "$bundle/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .2; done'
    curl --noproxy '*' -fsS --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans \
        | python3 -c 'import json,sys; sys.exit("ai_router.task_guard.r1" not in json.load(sys.stdin)["plans"])'
    as_witness php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .2; done' _ "$base/consumer.log"
    (umask 022; exec "$bundle/agent" execute serve) >"$base/router-executor.log" 2>&1 &
    ip netns exec witness bash -ec '
        mount --make-rprivate /
        mount -t tmpfs -o mode=0755 task-guard-witness-socket /run/orbit
        mount -t tmpfs -o mode=0755 task-guard-witness-config /etc/orbit/executor
        mount -t tmpfs -o mode=0755 task-guard-witness-journal /var/lib/orbit/executor
        printf "1\n" >/etc/orbit/executor/node
        printf "host\n" >/etc/orbit/executor/enabled
        printf "16\n" >/etc/orbit/executor/restore-threads
        install -m 0644 "$1/keys/public" /etc/orbit/executor/gateway.pub
        printf "{\"url\":\"nats://%s:14222\"}\n" "$GATEWAY_ADDRESS" >/etc/orbit/executor/nats.json
        umask 022
        exec "$2/agent" execute serve
    ' _ "$base" "$bundle" >"$base/witness-executor.log" 2>&1 &
    as_witness php "$bundle/observe.php" executor-ready "$base" >"$base/executor-ready.log" 2>&1
    if [[ -f $forwarder_agent ]]; then
        bash "$forwarder_agent" executor "$base" "$owner" "$bundle" >"$base/forwarder-executor.log" 2>&1 &
        as_witness php "$bundle/forwarder-observe.php" executor-ready "$base" "$owner" >"$base/forwarder-ready.log" 2>&1
    fi
fi

as_witness php -S "$GATEWAY_ADDRESS:8080" -t public public/index.php >"$base/gateway.log" 2>&1 &
as_witness php artisan queue:work gateway --queue=operation-starts,operations-prompt,operations --sleep=1 >"$base/queue.log" 2>&1 &
timeout 20 bash -c '
    until as_witness curl --noproxy "*" --max-time 3 -fs -o /dev/null "http://$GATEWAY_ADDRESS:8080/up"; do sleep .3; done
'
test ! -e /etc/orbit/ai-router-guard
test ! -e /etc/systemd/system/orbit-ai-router-guard.service
php -S 127.0.0.1:8317 "$bundle/upstream.php" >"$base/upstream.log" 2>&1 &
timeout 10 bash -c '
    until [[ $(curl --noproxy "*" -s --max-time 1 -o /dev/null -w "%{http_code}" -X POST http://127.0.0.1:8317/v1/responses) == 422 ]]; do sleep .3; done
'
if ! as_witness php "$bundle/observe.php" apply "$base" "$owner" >"$base/apply.json"; then
    unit=orbit-ai-router-guard.service
    unit_file="/etc/systemd/system/$unit"
    if [[ -f $unit_file ]]; then
        printf 'task-guard fixture: unit-file-present\n'
        if cmp -s "$unit_file" "$source/extensions/ai-router/resources/task-guard.service"; then
            printf 'task-guard fixture: expected-unit-bytes\n'
        fi
    fi
    systemctl show "$unit" -p LoadState -p ActiveState -p UnitFileState --value | while IFS= read -r state; do
        if [[ $state =~ ^[a-z-]+$ ]]; then
            printf 'task-guard fixture: systemd-state-%s\n' "$state"
        fi
    done || true
    exit 1
fi
bash "$bundle/host-check.sh" apply >"$base/apply-host.json"
if [[ -f $forwarder_agent ]]; then
    bash "$bundle/forwarder-after-guard.sh" "$base" "$owner" "$bundle"
    exit
fi
as_witness php "$bundle/observe.php" remove "$base" "$owner" >"$base/remove.json"
bash "$bundle/host-check.sh" remove >"$base/remove-host.json"
python3 - "$base" "$owner" >"$base/result.json" <<'PYTHON'
import json
import sys
from pathlib import Path

base = Path(sys.argv[1])
load = lambda name: json.loads((base / (name + ".json")).read_text())
apply, remove = load("apply-host"), load("remove-host")
print(json.dumps({
    "owner": sys.argv[2], "status": "succeeded",
    "apply": load("apply") | apply,
    "remove": load("remove") | remove,
    "firewall_order_verified": apply["firewall_order_verified"],
    "trust_preserved": remove["trust_preserved"],
}))
PYTHON

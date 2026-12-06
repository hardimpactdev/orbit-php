#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "metrics runtime line %s\n" "$LINENO" >&2' ERR
trap 'systemctl --no-block exit' EXIT
umask 077
base=$1 owner=$2 bundle=$3
source="$base/source/apps/gateway"
outer=${bundle%/bundle}
export GATEWAY_ADDRESS=10.44.0.1
export PATH="$bundle/docker:$PATH" DOCKER_CONFIG="$base/docker-config" DOCKER_HOST=unix:///run/docker.sock
local_hosts=$(tr -s '[:space:]' '\n' <"$base/hosts" | paste -sd, -)
export NO_PROXY="${NO_PROXY:+$NO_PROXY,}$local_hosts" no_proxy="${no_proxy:+$no_proxy,}$local_hosts"
as_orbit() {
    /usr/bin/setpriv --reuid=orbit --regid=orbit --init-groups -- \
        /usr/bin/env HOME=/home/orbit USER=orbit LOGNAME=orbit "$@"
}
export -f as_orbit
ip address add "$GATEWAY_ADDRESS/32" dev lo
ufw --force enable >"$base/ufw.log" 2>&1
python3 "$bundle/registry.py" "$bundle/images" >"$base/registry.log" 2>&1 &
systemctl start docker.service
docker pull --quiet prom/prometheus:v3.5.0 >"$base/pull.log" 2>&1
docker pull --quiet grafana/grafana:12.1.1 >>"$base/pull.log" 2>&1
systemctl start systemd-user-sessions.service
test ! -e /run/nologin
/usr/sbin/sshd -t -f "$base/sshd.conf" -E "$base/sshd.log"
(
    # Match the host ssh.service umask when publishing files over SSH.
    umask 022
    exec /usr/sbin/sshd -D -f "$base/sshd.conf" -E "$base/sshd.log"
) &

chmod 0711 "$outer" "$outer/legs" "$outer/$owner" "$outer/$owner/apps" "$source" "$source/public"
install -d -o orbit -g orbit -m 0711 "$base"
install -d -o orbit -g orbit -m 0700 "$base/orbit" "$base/orbit/"{ca,ssh} "$base/web" "$base/keys" "$base/executor" "$base/engine"
export ORBIT_HOME="$base/orbit" ORBIT_GATEWAY_CHECKOUT="$source" ORBIT_GATEWAY_WEB="$base/web"
export ORBIT_AGENT_DELIVERY="$bundle/agent-manifest.json"
export APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(<"$base/id.pub")" APP_KEY
APP_KEY="base64:$(openssl rand -base64 32)"
cd "$source"
install -o orbit -g orbit -m 0600 /dev/null "$DB_DATABASE"
as_orbit /bin/sh -ec 'test -w "$1"' _ "$base"
as_orbit openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=Metrics-proof-root \
    -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
    -keyout "$ORBIT_HOME/ca/root.key" -out "$ORBIT_HOME/ca/root.pem" >"$base/root-certificate.log" 2>&1
install -m 0644 "$ORBIT_HOME/ca/root.pem" /etc/orbit/agent/ca.pem
install -m 0644 "$ORBIT_HOME/ca/root.pem" /usr/local/share/ca-certificates/orbit-managed-root-ca.crt
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-cert-current
openssl req -new -newkey rsa:2048 -nodes -subj /CN=gateway.orbit -keyout /etc/caddy/orbit-cert-current/gateway.key \
    -out "$base/gateway.csr" >"$base/gateway-certificate.log" 2>&1
printf 'subjectAltName=DNS:gateway.orbit,IP:%s\nbasicConstraints=critical,CA:FALSE\n' "$GATEWAY_ADDRESS" >"$base/gateway.ext"
openssl x509 -req -in "$base/gateway.csr" -CA "$ORBIT_HOME/ca/root.pem" -CAkey "$ORBIT_HOME/ca/root.key" \
    -set_serial 1 -days 1 -extfile "$base/gateway.ext" -out /etc/caddy/orbit-cert-current/gateway.pem >>"$base/gateway-certificate.log" 2>&1
chgrp caddy /etc/caddy/orbit-cert-current/gateway.{key,pem}
chmod 0640 /etc/caddy/orbit-cert-current/gateway.{key,pem}
install -o orbit -g orbit -m 0600 "$base/ssh/known_hosts" "$ORBIT_HOME/ssh/known_hosts"
as_orbit php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
as_orbit php "$bundle/observe.php" seed "$base" >"$base/base-caddyfile" 2>"$base/seed.log"
install -o root -g caddy -m 0640 "$base/base-caddyfile" /etc/caddy/Caddyfile
systemctl start caddy.service

if [[ $owner == stock-php ]]; then
    if ! timeout 15 bash -c '
        until as_orbit ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=4 -o IdentitiesOnly=yes \
            -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$1/ssh/known_hosts" \
            -i /etc/orbit/swamp-role-worker/ssh-identity "orbit@$GATEWAY_ADDRESS" sudo -n true; do sleep .3; done
    ' _ "$base" >"$base/ssh-ready.log" 2>&1; then
        printf 'metrics fixture: stock-ssh-readiness\n'
        exit 1
    fi
    export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" DENO_DIR="$base/swamp/deno-cache"
    export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
        -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.4' -out "$base/swamp.pem" -keyout "$base/swamp.key" >"$base/swamp-tls.log" 2>&1
    chown orbit:orbit "$base/swamp.pem" "$base/swamp.key"
    (
        cd "$base/repo"
        as_orbit swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
            --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only
    ) >"$base/serve.log" 2>&1 &
    timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .3; done'
    # Publication dispatches a Metrics workflow, a Caddy workflow, and a leaf behavior.
    as_orbit swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" \
        --cache-dir="$base/worker-cache" --concurrency 3 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
    timeout 20 bash -c '
        until as_orbit swamp worker list --server ws://127.0.0.1:9418 --token-file "$1/serve-driver.token" --json >"$1/workers.json" 2>"$1/list.log" &&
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
    XDG_DATA_HOME="$base/swamp-caddy-data" XDG_CONFIG_HOME="$base/swamp-caddy-config" \
        caddy run --config "$base/SwampCaddyfile" --adapter caddyfile >"$base/swamp-caddy.log" 2>&1 &
    export ORBIT_SWAMP_ADDRESS=127.0.0.4 ORBIT_SWAMP_CA_PATH="$base/swamp.pem"
    export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
    read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
    read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"
    timeout 15 bash -c '
        until as_orbit curl --noproxy "*" --cacert "$ORBIT_SWAMP_CA_PATH" --resolve "swamp.orbit:443:$ORBIT_SWAMP_ADDRESS" -fsS -o /dev/null https://swamp.orbit/ready; do sleep .3; done
    ' >"$base/swamp-ready.log" 2>&1
    as_orbit php "$bundle/observe.php" swamp-ready "$base" >"$base/swamp-websocket.log" 2>&1
else
    export ORBIT_NATS_PORT=14222
    as_orbit php "$bundle/observe.php" executor-keys "$base" >"$base/executor-keys.log" 2>&1
    install -m 0600 "$base/keys/recipient.key" /etc/orbit/executor/database.key
    export ORBIT_NATS_SEED="$(<"$base/keys/account")" ORBIT_EXECUTOR_SIGNING_KEY="$(<"$base/keys/signing")"
    export ORBIT_EXECUTOR_PUBLIC_KEYS="$(<"$base/keys/public")"
    as_orbit php "$bundle/observe.php" nats-config "$base" >"$base/nats.conf" 2>"$base/nats-config.log"
    chown orbit:orbit "$base/nats.conf"
    as_orbit "$bundle/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>"/dev/tcp/$GATEWAY_ADDRESS/14222") 2>/dev/null; do sleep .2; done'
    printf '1\n' >/etc/orbit/executor/node
    printf 'docker\nfirewall\nhost\nproof\nroute\n' >/etc/orbit/executor/enabled
    printf '16\n' >/etc/orbit/executor/restore-threads
    install -m 0644 "$base/keys/public" /etc/orbit/executor/gateway.pub
    printf '{"url":"nats://%s:14222"}\n' "$GATEWAY_ADDRESS" >/etc/orbit/executor/nats.json
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine/worker.sock" ORBIT_RUST_RECEIPT_PLANS=metrics.enable,metrics.disable
    export SPIKE_NATS_URL="nats://$GATEWAY_ADDRESS:14222" SPIKE_NATS_SEED_FILE="$base/keys/gateway"
    export ORBIT_RUST_METRICS_PACKAGE_VERSIONS
    ORBIT_RUST_METRICS_PACKAGE_VERSIONS=$(python3 - <<'PYTHON'
import json
import subprocess

packages = ("docker.io", "openssl", "prometheus-node-exporter")
print(json.dumps({package: subprocess.check_output(
    ["dpkg-query", "-W", "-f", "${Version}", package], text=True
) for package in packages}))
PYTHON
    )
    as_orbit "$bundle/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .2; done'
    curl --noproxy '*' -fsS --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans \
        | python3 -c 'import json,sys; assert {"metrics.enable.r1", "metrics.disable.r1"}.issubset(json.load(sys.stdin)["plans"])' >"$base/plans.log"
    as_orbit php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .2; done' _ "$base/consumer.log"
    (
        # Match the deployed orbit-agent.service umask.
        umask 022
        exec "$bundle/agent" execute serve
    ) >"$base/executor.log" 2>&1 &
    as_orbit php "$bundle/observe.php" executor-ready "$base" >"$base/executor-ready.log" 2>&1
fi

cat >"$base/php-fpm.conf" <<FPM
[global]
daemonize = no
error_log = $base/php-fpm.log
[gateway]
user = orbit
group = orbit
access.log = $base/gateway-access.log
access.format = "%m %r %s"
listen = /run/php/orbit-gateway.sock
listen.owner = caddy
listen.group = caddy
listen.mode = 0660
pm = static
pm.max_children = 2
clear_env = no
FPM
/usr/sbin/php-fpm8.5 -y "$base/php-fpm.conf" -F >"$base/fpm-start.log" 2>&1 &
as_orbit php artisan queue:work gateway --queue=operation-starts,operations-prompt,operations --sleep=1 >"$base/queue.log" 2>&1 &
timeout 20 bash -c '
    until curl --noproxy "*" --cacert "$ORBIT_HOME/ca/root.pem" -fs -o /dev/null https://gateway.orbit/up; do sleep .3; done
'
if [[ $owner == stock-php ]]; then
    as_orbit timeout 10 deno eval '
        const client = Deno.createHttpClient({ caCerts: [await Deno.readTextFile(Deno.args[0])] });
        try {
            const response = await fetch("https://gateway.orbit/up", { client });
            if (!response.ok) Deno.exit(1);
        } finally {
            client.close();
        }
    ' "$ORBIT_HOME/ca/root.pem" >"$base/gateway-deno-ready.log" 2>&1
fi
# The observer needs root for Docker volume readback. Keep its logs off the
# Gateway queue's orbit-owned log file so either process can log first.
if ! LOG_CHANNEL=stderr php "$bundle/observe.php" lifecycle "$base" "$owner" >"$base/result.pending.json"; then
    {
        stat -c 'prometheus config mode %a' /etc/orbit/metrics/prometheus.yml 2>/dev/null || true
        for service in prometheus grafana; do
            container="orbit-metrics-$service"
            timeout 5 docker inspect --format "$service state {{.State.Status}} exit {{.State.ExitCode}} restarts {{.RestartCount}}" "$container" 2>/dev/null || true
            timeout 5 docker logs --tail 30 "$container" 2>&1 \
                | grep -Eio 'permission denied|address already in use|error loading config|failed to open|no such file or directory' || true
        done
    } >"$base/metrics-host-readiness.log"
    exit 1
fi
docker volume rm orbit-metrics-prometheus-data orbit-metrics-grafana-data >"$base/volume-cleanup.log" 2>&1
test -z "$(docker ps -aq)"
test -z "$(docker volume ls -q)"
systemctl stop docker.service
mv "$base/result.pending.json" "$base/result.json"

#!/usr/bin/env bash
set -euo pipefail
umask 077
bundle=$1 base=$2 owner=$3
if [[ $(id -u) == 0 ]]; then
    mount -t tmpfs -o mode=0755 tmpfs /etc/orbit
    install -d -o orbit -g orbit -m 0700 "$base/ssh"
    mount --bind "$base/ssh" /home/orbit/.ssh
    install -d -m 0755 /etc/orbit/swamp-role-worker
    install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
    exec runuser -u orbit -- bash "$0" "$@"
fi
checkpoint() { printf '%s\n' "$1" >"$base/checkpoint"; }
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" DENO_DIR="$base/swamp/deno-cache"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token"
export PATH="/opt/orbit/ansible/venv/bin:$PATH"
cd "$base/repo"
checkpoint private-swamp-serve
swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
    --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only >"$base/serve.log" 2>&1 &
timeout 25 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .2; done'
swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" \
    --cache-dir="$base/worker-cache" --concurrency 1 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
timeout 20 bash -c '
    until swamp worker list --server ws://127.0.0.1:9418 --token-file "$1/serve-driver.token" --json | grep -q "\"swamp\""; do sleep 1; done
' _ "$base" 2>"$base/list.log"
checkpoint gateway-database
mkdir -p "$base/orbit/ca" "$base/private" "$base/keys"
openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=relocation-fixture \
    -addext 'basicConstraints=critical,CA:TRUE' -keyout "$base/root.key" -out "$base/orbit/ca/root.pem" >"$base/ca.log" 2>&1
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
    -addext 'subjectAltName=DNS:swamp.orbit' -addext 'basicConstraints=critical,CA:FALSE' -out "$base/cert.pem" -keyout "$base/tls.key" >"$base/tls.log" 2>&1
cat >"$base/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://swamp.orbit {
    bind 127.0.0.1
    tls $base/cert.pem $base/tls.key
    handle /agent {
        root * $bundle
        file_server
    }
    handle {
        reverse_proxy 127.0.0.1:9418
    }
}
CADDY
XDG_DATA_HOME="$base/caddy-data" XDG_CONFIG_HOME="$base/caddy-config" caddy run --config "$base/Caddyfile" >"$base/caddy.log" 2>&1 &
timeout 10 bash -c '
    until curl --noproxy "*" --cacert "$1/cert.pem" --resolve swamp.orbit:443:127.0.0.1 \
        -fs -o /dev/null https://swamp.orbit/ready; do sleep .2; done
' _ "$base"
cd "$base/source/apps/gateway"
export ORBIT_HOME="$base/orbit" APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_AGENT_DELIVERY="$bundle/agent-manifest.json"
export ORBIT_SWAMP_ADDRESS=127.0.0.1 ORBIT_SWAMP_CA_PATH="$base/cert.pem"
export ORBIT_SWAMP_SSH_PUBLIC_KEY ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN APP_KEY
ORBIT_SWAMP_SSH_PUBLIC_KEY=$(cat "$base/id.pub")
ORBIT_SWAMP_RUN_TOKEN=$(cat "$base/user-run.token")
ORBIT_SWAMP_READ_TOKEN=$(cat "$base/user-read.token")
APP_KEY="base64:$(php -r 'echo base64_encode(random_bytes(32));')"
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php "$bundle/seed.php" seed "$base"
checkpoint gateway-machine-bus
php "$bundle/bus.php" keys "$base"
export ORBIT_NATS_PORT=14222 ORBIT_NATS_SEED SPIKE_NATS_URL=nats://10.77.0.1:14222 SPIKE_NATS_SEED_FILE="$base/keys/user"
ORBIT_NATS_SEED=$(cat "$base/keys/account")
export ORBIT_EXECUTOR_SIGNING_KEY ORBIT_EXECUTOR_PUBLIC_KEYS
ORBIT_EXECUTOR_SIGNING_KEY=$(cat "$base/signing.key")
ORBIT_EXECUTOR_PUBLIC_KEYS=$(cat "$base/keys/gateway.pub")
php "$bundle/seed.php" bus "$base"
"$bundle/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
timeout 10 bash -c 'until (exec 3<>/dev/tcp/10.77.0.1/14222) 2>/dev/null; do sleep .1; done'
if [[ $owner == rust ]]; then
    export ORBIT_RUST_ENGINE_SOCKET="$base/private/engine.sock" ORBIT_RUST_RECEIPT_PLANS=node.role_relocate
    "$bundle/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 10 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
fi
php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
timeout 20 bash -c 'until grep -q "consuming receipts" "$1/consumer.log"; do sleep .1; done' _ "$base"
php "$bundle/seed.php" ensure-consumers "$base"
checkpoint members-ssh
for node in 2 3 4; do
    printf '10.77.0.%s %s\n' "$node" "$(cat "$base/node-$node.pub")" >>"$base/known_hosts"
done
install -m 0600 "$base/known_hosts" /home/orbit/.ssh/known_hosts
export SSH_CONFIG="$base/ssh-config"
cat >"$SSH_CONFIG" <<SSH
Host 10.77.0.*
    User orbit
    IdentityFile $base/id
    IdentitiesOnly yes
    BatchMode yes
    UserKnownHostsFile $base/known_hosts
    GlobalKnownHostsFile /dev/null
    StrictHostKeyChecking yes
    ConnectTimeout 3
    ControlMaster auto
    ControlPersist 90
    ControlPath $base/ssh-%h
SSH
for node in 2 3 4; do
    ssh -F "$SSH_CONFIG" "10.77.0.$node" sudo -n true >>"$base/member-ssh.log" 2>&1
done
checkpoint member-dns
ssh -F "$SSH_CONFIG" 10.77.0.4 sudo -n bash -s "$base" <<'DNS'
set -eu
base=$1
ip addr add 127.0.0.55/32 dev lo
rm -f /etc/dnsmasq.d/*.conf
cat >/etc/dnsmasq.conf <<CONF
no-resolv
no-hosts
listen-address=127.0.0.55
bind-interfaces
conf-dir=/etc/dnsmasq.d
CONF
install -m 0644 "$base/records" /etc/dnsmasq.d/orbit-records.conf
install -m 0644 "$base/catalog" /var/lib/orbit/private-dns/catalog.json
cat >/etc/systemd/system/dnsmasq.service <<UNIT
[Unit]
DefaultDependencies=no
[Service]
Type=exec
ExecStart=/usr/sbin/dnsmasq --keep-in-foreground --conf-file=/etc/dnsmasq.conf
UNIT
for unit in orbit-private-dns.service orbit-private-dns.socket; do
    sed '/^\[Unit\]/a DefaultDependencies=no' "$base/$unit" >"/etc/systemd/system/$unit"
done
systemctl daemon-reload
systemctl start dnsmasq.service orbit-private-dns.socket
DNS
checkpoint member-executors
for node in 2 3 4; do
    ssh -F "$SSH_CONFIG" "10.77.0.$node" sudo -n bash -s "$base" "$bundle" "$node" <<'EXECUTOR'
set -eu
base=$1 bundle=$2 node=$3
printf '%s\n' "$node" >/etc/orbit/executor/node
printf 'host\nfirewall\nroute\ndns\n' >/etc/orbit/executor/enabled
printf '16\n' >/etc/orbit/executor/restore-threads
install -m 0600 "$base/keys/gateway.pub" /etc/orbit/executor/gateway.pub
install -m 0600 "$base/nats.json" /etc/orbit/executor/nats.json
nft -f "$base/bus-guard.nft"
cat >/etc/systemd/system/relocate-executor.service <<UNIT
[Unit]
DefaultDependencies=no
[Service]
Type=exec
ExecStart=$bundle/agent execute serve
StandardOutput=append:$base/executor-$node.log
StandardError=inherit
UNIT
systemctl daemon-reload
systemctl start relocate-executor.service
EXECUTOR
done
if [[ $owner == rust ]]; then
    php "$bundle/seed.php" wait-for-executors "$base"
fi
php -S 10.77.0.1:18431 -t public public/index.php >"$base/http.log" 2>&1 &
php artisan queue:work gateway --queue=operation-starts,operations --sleep=1 >"$base/queue.log" 2>&1 &
timeout 10 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://10.77.0.1:18431/up; do sleep .2; done'
php "$bundle/wire.php" "$base" >"$base/wire.log" 2>&1 &
timeout 10 bash -c 'until grep -q "^ready" "$1/wire.log"; do sleep .1; done' _ "$base"
checkpoint relocation-observe
python3 "$bundle/observe.py" "$bundle" "$base" "$owner"

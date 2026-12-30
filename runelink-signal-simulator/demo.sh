#!/usr/bin/env bash
# Runs a home host, a host with the Signal adapter, and a simulated Signal,
# with made-up people. `make signal-demo` builds them first. Everything starts
# from nothing each time, and Ctrl+C stops it.
set -euo pipefail
cd "$(dirname "$0")/.."

# An unusual host name and ports, so that it doesn't get in the way of others.
# The demo is only reachable from this machine.
home_port=${HOME_PORT:-7410}
adapter_port=${ADAPTER_PORT:-7411}
signal_cli_port=${SIGNAL_CLI_PORT:-7412}
simulator_port=${SIMULATOR_PORT:-7413}
password=demo-password

dir=$PWD/target/signal-demo
bin=$PWD/target/debug
export SIGNAL_SIMULATOR=http://127.0.0.1:$simulator_port

# The Postgres server that DATABASE_URL names, without its database
database_url=${DATABASE_URL:-$(sed -n 's/^DATABASE_URL=//p' runelink-server/.env)}
server_url=${database_url%/*}

rm -rf "$dir"
mkdir -p "$dir"
for name in home adapter; do
    url=$server_url/runelink_signal_demo_$name
    cargo sqlx database drop -y -f --database-url "$url"
    cargo sqlx database create --database-url "$url"
done

host_config() {
    cat <<EOF
[[hosts]]
public_host = "localhost"
public_port = $2
bind_host = "127.0.0.1"
secure = false
database_url = "$server_url/runelink_signal_demo_$1"
key_dir = "$dir/$1-keys"
asset_dir = "$dir/$1-assets"
EOF
}
host_config home "$home_port" >"$dir/home.toml"
{
    host_config adapter "$adapter_port"
    cat <<EOF
[hosts.signal]
user = "alex@localhost:$home_port"
command = "$bin/signal-simulator"
data_dir = "$dir/signal-cli"
port = $signal_cli_port
EOF
} >"$dir/adapter.toml"

trap 'kill $(jobs -p) 2>/dev/null; wait' EXIT

wait_for() {
    for _ in $(seq 150); do
        if curl -sf "$1" 2>/dev/null | grep -q "${2:-}"; then return; fi
        sleep 0.2
    done
    echo "Nothing useful came from $1 in time. See the logs in $dir" >&2
    exit 1
}

"$bin/signal-simulator" serve --port "$simulator_port" >"$dir/simulator.log" 2>&1 &
RUNELINK_CONFIG=$dir/home.toml "$bin/runelink-server" >"$dir/home.log" 2>&1 &
RUNELINK_CONFIG=$dir/adapter.toml "$bin/runelink-server" >"$dir/adapter.log" 2>&1 &
wait_for "http://localhost:$home_port/ping"
wait_for "http://localhost:$adapter_port/ping"

curl -sSf "http://localhost:$home_port/auth/signup" \
    -H 'content-type: application/json' \
    -H 'runelink-capability: auth.signup@2026.10.16' \
    -d "{\"name\": \"alex\", \"password\": \"$password\"}" >/dev/null

RUNELINK_CONFIG=$dir/adapter.toml "$bin/runelink-server" link-signal >"$dir/link.log" 2>&1 &
link=$!
wait_for "$SIGNAL_SIMULATOR/state" 'code_to_scan":"'
act() { "$bin/signal-simulator" act "$@"; }
act approve-link
wait $link
wait_for "$SIGNAL_SIMULATOR/state" 'is_linked":true'

act say ben "Hey, are you coming climbing tomorrow?"
act say me "Yes, what time?" --to ben
act say ben "Ten at the wall" --quote "Yes, what time?"
act say cara "Here's the topo" --attach image/jpeg
act say ben "Who's in for tomorrow?" --to Climbing
act say cara "Me!" --to Climbing --quote "Who's in for tomorrow?"
act say eve "Can someone lend me shoes? @" --to Climbing --mention cara
act say dan "I finished chapter 3" --to "Book club"

cat <<EOF

The demo is running, with its logs in $dir

Open a web client that is served over HTTP, such as http://localhost:5173 from
\`pnpm dev\` in runelink-demo-web, and log in as

    alex@localhost:$home_port with the password $password

The client asks whether to allow an unencrypted connection, which is fine here.

Then do things in the simulated Signal from another terminal:

    export SIGNAL_SIMULATOR=$SIGNAL_SIMULATOR
    target/debug/signal-simulator act say ben "Hi there"
    target/debug/signal-simulator act typing ben
    target/debug/signal-simulator act fault rate_limit
    target/debug/signal-simulator state

runelink-signal-simulator/README.md lists everything it can do. Press Ctrl+C to
stop.
EOF
wait -n
echo "Something stopped. See the logs in $dir" >&2
exit 1

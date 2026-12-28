#!/usr/bin/env bash
# Builds the fixture server, runs the Effect client against it, and stops the server.
# Run `npm install` in this directory once first.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/.."

cargo build --quiet --release --example conformance
log="$(mktemp)"
./target/release/examples/conformance >"$log" 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null; wait "$server" 2>/dev/null; rm -f "$log"' EXIT

for _ in $(seq 1 50); do
  grep -q '^listening ' "$log" && break
  sleep 0.1
done
port="$(awk '/^listening /{print $2}' "$log")"
[ -n "$port" ] || { echo "the fixture server did not start"; cat "$log"; exit 1; }

cd "$here"
# Extra query parameters go in $1, e.g. "ackWindow=3".
node client.mjs "ws://127.0.0.1:$port/ws?orchestrationProtocol=2${1:+&$1}"

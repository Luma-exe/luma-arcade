#!/bin/bash
# Starts the packed app and photographs the screen: smoke.sh <zip> <folder for pictures>
set -euo pipefail
mkdir -p "$2"
shots=$(cd "$2" && pwd)
zip=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
desktop=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
ditto -x -k "$zip" "$work"
app="$work/Luma Arcade.app"
lipo -archs "$app/Contents/MacOS/luma-arcade"
RUST_LOG=info "$app/Contents/MacOS/luma-arcade" > "$shots/app.log" 2>&1 &
pid=$!
sleep 12
screencapture -x "$shots/app.png" || true
kill -0 $pid
kill $pid
cat "$shots/app.log"

cd "$desktop"
cargo build --release --locked -p luma-arcade --example panel_check
"${CARGO_TARGET_DIR:-target}/release/examples/panel_check" 4 > "$shots/panel.log" 2>&1 &
pid=$!
for _ in $(seq 60); do grep -q "^STEP" "$shots/panel.log" && break; sleep 1; done
for i in 1 2 3 4; do sleep 2; screencapture -x "$shots/panel-$i.png" || true; sleep 2; done
code=0; wait $pid || code=$?
cat "$shots/panel.log"
exit $code

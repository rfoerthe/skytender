#!/usr/bin/env bash
# Manual sleep/wake test for the skytender agent (MacBook, no sudo).
#
#   tests/manual/sleepwake.sh setup    # create test data (1 GiB) + config
#   tests/manual/sleepwake.sh start    # start the agent in the background → backup starts right away
#   tests/manual/sleepwake.sh status   # show progress + power assertion
#   … close the lid, wait 3–5 min, open the lid …
#   tests/manual/sleepwake.sh report   # results (jobs, wake events, log)
#   tests/manual/sleepwake.sh clean    # stop the agent, delete everything
#
# Backs up locally (rclone :local), nothing goes to the cloud.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DIR="$ROOT/tests/manual/sleepwake-run"
BIN="$ROOT/target/release/skytender"
CFG="$DIR/agent.toml"
LOG="$DIR/agent.log"
PIDF="$DIR/agent.pid"

cb() { "$BIN" agent -c "$CFG" "$@"; }
running() { [ -f "$PIDF" ] && kill -0 "$(cat "$PIDF")" 2>/dev/null; }

case "${1:-}" in
setup)
  [ -x "$BIN" ] || (cd "$ROOT" && cargo build --release)
  rm -rf "$DIR"; mkdir -p "$DIR/data" "$DIR/repo"
  echo "Creating 1 GiB of test data …"
  dd if=/dev/urandom of="$DIR/data/blob.bin" bs=1m count=1024 2>/dev/null
  cb init --name sleepwake-test >/dev/null
  cat >> "$CFG" <<EOF

[[target]]
name = "local"
remote = ":local"
base_path = "$DIR/repo"

[[source]]
name = "data"
paths = ["$DIR/data"]

# ~2 MiB/s → the run takes about 9 minutes
[[plan]]
name = "sleepwake"
source = "data"
target = "local"
schedule = { every = "1h" }
conditions = { wake_delay = "1m" }
bandwidth = [{ upload_kib = 2000 }]
EOF
  sed -i '' 's/^retry_delay = "30m"/retry_delay = "2m"/' "$CFG"
  cb check | tail -n 3
  echo "Done. Next: $0 start"
  ;;
start)
  running && { echo "Agent is already running (PID $(cat "$PIDF"))"; exit 0; }
  nohup "$BIN" agent -c "$CFG" run >>"$LOG" 2>&1 &
  echo $! >"$PIDF"
  sleep 3
  echo "Agent started (PID $(cat "$PIDF")). The backup starts after the 1 min wake delay."
  echo "Check with: $0 status"
  ;;
status)
  date '+%H:%M:%S'
  pmset -g batt | head -1
  cb status | sed -n '3,$p'
  echo
  echo "Power assertion (should show 'caffeinate' during the run):"
  pmset -g assertions | grep -i -A1 'caffeinate' | grep -v '^--' || echo "  none"
  ;;
report)
  date '+%H:%M:%S'
  echo "== Jobs"; cb jobs
  echo; echo "== Wake events"
  cb events | grep -E '"kind":"(woke|job_started|job_finished)"' | cut -c1-220 || true
  echo; echo "== Log (wake, start/end, warnings)"
  grep -E 'Sleep detected|starting|finished|did not succeed|waiting|WARN|ERROR' "$LOG" | cut -c1-220 || true
  ;;
stop)
  if running; then
    kill -TERM "$(cat "$PIDF")"
    # The agent stops restic with SIGINT; wait up to 60 s for it to exit
    for _ in $(seq 1 60); do running || break; sleep 1; done
    running && echo "Agent is not responding – check manually" || echo "Agent stopped"
  else
    echo "Agent is not running"
  fi
  rm -f "$PIDF"
  ;;
clean)
  "$0" stop || true
  rm -rf "$DIR"
  echo "Test directory deleted"
  ;;
*)
  sed -n '2,10p' "$0"; exit 1
  ;;
esac

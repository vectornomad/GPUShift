#!/usr/bin/env bash
# Shows GPUShift failing honestly against workers that can't be reached.
# Safe to run anywhere: it only touches 127.0.0.1 and reserved test addresses.
# Exits nonzero if any scenario doesn't produce the expected exit code.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
(cd "$ROOT/backend" && cargo build -q) || exit 1
BIN="$ROOT/backend/target/debug/gpushift"

WORK="$(mktemp -d)"
trap 'kill "${SILENT_PID:-}" 2>/dev/null; rm -rf "$WORK"' EXIT

# A port with nothing listening.
CLOSED_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
# A "worker" that accepts TCP but never speaks SSH (booting / wedged instance).
SILENT_PORT_FILE="$WORK/silent.port"
python3 - "$SILENT_PORT_FILE" <<'PY' &
import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen()
open(sys.argv[1], "w").write(str(s.getsockname()[1]))
held = []
while True:
    c, _ = s.accept(); held.append(c)
PY
SILENT_PID=$!
for _ in $(seq 50); do [[ -s "$SILENT_PORT_FILE" ]] && break; sleep 0.1; done
SILENT_PORT="$(cat "$SILENT_PORT_FILE")"

T=$'\t'
cat > "$WORK/profiles.tsv" <<TSV
stopped${T}NVIDIA${T}Stopped instance${T}127.0.0.1${T}${CLOSED_PORT}${T}ubuntu${T}-${T}-
blackhole${T}NVIDIA${T}Firewalled instance${T}192.0.2.1${T}22${T}ubuntu${T}-${T}-
booting${T}NVIDIA${T}Booting instance${T}127.0.0.1${T}${SILENT_PORT}${T}ubuntu${T}-${T}-
typo${T}NVIDIA${T}Mistyped host${T}gpu.gpushift-demo.invalid${T}22${T}ubuntu${T}-${T}-
TSV
export GPUSHIFT_PROFILES="$WORK/profiles.tsv"
export GPUSHIFT_CONNECT_TIMEOUT=3

failures=0
scenario() {
  local title="$1" expected="$2"; shift 2
  printf '\n\033[1m== %s ==\033[0m\n$ gpushift %s\n' "$title" "$*"
  "$BIN" "$@"
  local code=$?
  printf '$ echo $?\n%s\n' "$code"
  if [[ "$code" -ne "$expected" ]]; then
    printf '\033[31mUNEXPECTED: wanted exit %s\033[0m\n' "$expected"; failures=$((failures+1))
  fi
}

scenario "Instance stopped (connection refused)" 2 status stopped
scenario "Instance firewalled (no reply; 3s timeout)" 2 status blackhole
scenario "Instance booting (TCP open, SSH silent)" 2 probe booting
scenario "Host name typo" 2 status typo

# Show how a script should use the exit code.
printf '\n\033[1m== In a pipeline ==\033[0m\n'
printf '$ gpushift status stopped && gpushift render ...\n'
if "$BIN" status stopped 2>/dev/null; then
  echo "render would start (WRONG)"; failures=$((failures+1))
else
  echo "render skipped: worker check failed (exit $?)"
fi

echo
if [[ $failures -eq 0 ]]; then echo "All demo scenarios produced the expected exit codes."; else echo "$failures scenario(s) misbehaved."; fi
exit "$failures"

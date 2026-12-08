#!/usr/bin/env bash
# Host-side end-to-end test:
#   1. put the shell commands in the guest image (C:\SHELLTEST.CMD),
#   2. build the NeoDOS image with the neodisk test hive,
#   3. boot QEMU with a second AHCI disk,
#   4. `neodisk /FORMATTEST` formats + mounts it and runs the real shell,
#   5. require the guest markers in the serial log.
#
# The write commands live here, in the host script; the guest shell executes
# the script through its normal parser/redirection.
#
# Usage: TIMEOUT=300 scripts/test-neodisk-shell.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NEODOS="${NEODOS_ROOT:-$ROOT/../neodos}"
NEODEV="$ROOT/target/release/neodev"
TIMEOUT="${TIMEOUT:-300}"
SERIAL="${NEODISK_SERIAL:-/tmp/neodisk-format.log}"
SCRIPT="$NEODOS/data/SHELLTEST.CMD"

if [[ ! -d "$NEODOS" ]]; then
  echo "NeoDOS tree not found at $NEODOS (set NEODOS_ROOT)" >&2
  exit 2
fi

cleanup() { rm -f "$SCRIPT"; }
trap cleanup EXIT

cat > "$SCRIPT" <<'CMD'
echo shell-write-ok > N:\SHELL.TXT
CMD

echo "[*] Building neodev"
cargo build --release --manifest-path "$ROOT/Cargo.toml"

echo "[*] Building the NeoDOS image (kernel, userbin, NEM drivers)"
(cd "$NEODOS" && "$NEODEV" build --image)

echo "[*] Running format + shell write test (timeout ${TIMEOUT}s)"
set +e
(cd "$NEODOS" && "$NEODEV" neodisk-test --timeout "$TIMEOUT")
RC=$?
set -e

fail=0
for marker in "SHELLTEST PASS" "FORMATTEST PASS"; do
  if grep -aq "$marker" "$SERIAL"; then
    echo "[PASS] $marker"
  else
    echo "[FAIL] missing marker: $marker" >&2
    fail=1
  fi
done

if [[ $RC -ne 0 || $fail -ne 0 ]]; then
  echo "---- last serial lines ----" >&2
  tail -n 40 "$SERIAL" >&2 || true
  exit 1
fi

echo "[PASS] new disk formatted and written through neoshell"

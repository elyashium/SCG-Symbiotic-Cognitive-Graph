#!/usr/bin/env bash
# Check the optional backends that the default workspace build never compiles.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
status=0
for f in api llama; do
  echo "=== feature: $f ==="
  cargo check -p scg-inference --all-targets --features "$f"
  code=$?
  echo "exit=$code"
  [ "$code" -eq 0 ] || status=1
done
exit "$status"

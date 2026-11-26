#!/usr/bin/env bash
# Run the test suites that the default workspace build skips because their feature is off.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
export LIBCLANG_PATH=/usr/lib/llvm-18/lib
status=0
for f in api llama; do
  echo "=== cargo test -p scg-inference --features $f ==="
  cargo test -p scg-inference --features "$f" 2>&1 | tail -25
  code=${PIPESTATUS[0]}
  echo "exit=$code"
  [ "$code" -eq 0 ] || status=1
done
exit "$status"

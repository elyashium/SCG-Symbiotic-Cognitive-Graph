#!/usr/bin/env bash
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
export LIBCLANG_PATH=/usr/lib/llvm-18/lib
cargo check -p scg-inference --all-targets --features llama > /tmp/llama-check.log 2>&1
code=$?
echo "EXIT=$code"
grep -nE '^error|error\[|Finished|could not' /tmp/llama-check.log | head -40
exit "$code"

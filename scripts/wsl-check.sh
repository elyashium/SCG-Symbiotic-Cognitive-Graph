#!/usr/bin/env bash
# Typecheck every target, including #[cfg(test)] code and the binary targets.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"

cargo check --workspace --all-targets > /tmp/check.log 2>&1
check=$?
echo "check exit=$check"
grep -nE '^error|Finished' /tmp/check.log | tail -5
exit "$check"

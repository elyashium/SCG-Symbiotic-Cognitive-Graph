#!/usr/bin/env bash
# Tier-1 CLI smoke test: the exact command sequence from BUILD.md.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
"$CARGO_TARGET_DIR/release/scg" <<'EOF'
ingest docs
docs
memories
search node reads another node's state
ask what stops one node from reading another node's state
trace
link user-1:user dev-9:device
link user-2:user dev-9:device
link user-3:user dev-9:device
signal user-1 chargeback
nodes
node dev-9 audit
stats
EOF

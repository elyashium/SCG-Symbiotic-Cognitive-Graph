#!/usr/bin/env bash
#
# Fetch a GGUF model into models/ for the `llama` backend.
#
# Nothing in the default build needs this. `cargo build --workspace` compiles without a
# model, `scg-eval` runs the rule scorer and the stub without one, and the demo scenarios
# — including the graceful-degradation one — need no weights at all. This script exists
# for the one comparison that does: the local-model column of the eval report.
#
#   ./scripts/fetch-models.sh              # the default model
#   ./scripts/fetch-models.sh small        # a smaller one, for a laptop
#   ./scripts/fetch-models.sh list         # what is on offer, and what is already here
#   ./scripts/fetch-models.sh --url URL --out NAME.gguf   # anything else
#
# ## What is pinned, and what is not
#
# Each entry below pins a repository, a filename, and a quantisation. It does **not** pin
# a git revision, because the upstream commit hashes were not verified when this script
# was written, and a hash copied from memory into a file called `fetch-models.sh` is worse
# than no hash: it would look like provenance.
#
# For the same reason there is no expected checksum baked in. What the script does instead
# is verifiable locally and does not require trusting this file:
#
#   * it checks the downloaded bytes actually start with the GGUF magic number, which is
#     what catches the common failure — a 404 or a login page saved under a `.gguf` name,
#     which then fails much later inside llama.cpp with an unhelpful error;
#   * it prints the SHA-256 so you can compare it against the model card yourself;
#   * it writes that hash to a sidecar and re-verifies on every later run, so a truncated
#     or half-overwritten file is caught here rather than showing up as bad scores in a
#     report.
#
# No embedding model is downloaded. The structural fingerprint the epistemic reorganizer
# indexes is 24 floats computed from a node's own topology (`scg_core::structural_embedding`),
# so there is no sentence-transformer in this system to fetch.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="$root/models"

# name|repo|file|template|approx size
#
# `template` is the suffix to pass in the spec. Both of these are ChatML models, which is
# also the crate default — but the spec says it explicitly anyway, because a silently
# wrong chat template still produces answers, just worse ones, and the eval report would
# attribute that to the model.
catalogue() {
  cat <<'EOF'
default|Qwen/Qwen2.5-3B-Instruct-GGUF|qwen2.5-3b-instruct-q4_k_m.gguf|chatml|~1.9 GB
small|Qwen/Qwen2.5-1.5B-Instruct-GGUF|qwen2.5-1.5b-instruct-q4_k_m.gguf|chatml|~1.0 GB
EOF
}

die() {
  printf 'fetch-models: %s\n' "$1" >&2
  exit 1
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    printf 'unavailable'
  fi
}

# The GGUF magic number, as four ASCII bytes at offset zero. A saved error page, a
# Git-LFS pointer, and an HTML login form all fail this; a valid model does not.
is_gguf() {
  local magic
  magic="$(head -c 4 "$1" 2>/dev/null || true)"
  [ "$magic" = "GGUF" ]
}

usage() {
  cat <<EOF
usage: ./scripts/fetch-models.sh [NAME | list]
       ./scripts/fetch-models.sh --url URL --out FILENAME.gguf

names:
EOF
  catalogue | while IFS='|' read -r name repo file template size; do
    printf '  %-8s %-9s %s\n' "$name" "$size" "$file"
    printf '           %s  (template: %s)\n' "$repo" "$template"
  done
}

list_local() {
  printf '\nin %s:\n' "$dest"
  local found=0
  for f in "$dest"/*.gguf; do
    [ -e "$f" ] || continue
    found=1
    printf '  %-52s %s\n' "$(basename "$f")" "$(du -h "$f" 2>/dev/null | cut -f1)"
  done
  [ "$found" -eq 1 ] || printf '  (nothing yet)\n'
}

download() {
  local url="$1" out="$2" template="$3"
  local path="$dest/$out"
  local part="$path.part"
  local hashfile="$path.sha256"

  mkdir -p "$dest"

  if [ -f "$path" ]; then
    printf 'already present: %s\n' "$path"
    if ! is_gguf "$path"; then
      die "$out exists but does not start with the GGUF magic number. It is not a model — delete it and re-run."
    fi
    local have
    have="$(sha256_of "$path")"
    if [ -f "$hashfile" ]; then
      local want
      want="$(cut -d' ' -f1 <"$hashfile")"
      if [ "$have" != "$want" ] && [ "$have" != "unavailable" ]; then
        die "$out does not match $hashfile — the file changed since it was fetched. Delete both and re-run."
      fi
      printf 'sha256 matches %s\n' "$(basename "$hashfile")"
    else
      printf '%s\n' "$have" >"$hashfile"
      printf 'sha256 %s (recorded)\n' "$have"
    fi
    spec_hint "$out" "$template"
    return 0
  fi

  command -v curl >/dev/null 2>&1 || die 'curl is required'

  printf 'downloading %s\n  from %s\n' "$out" "$url"
  # `-f` so an HTTP error is an error here instead of a file full of HTML. `-C -` resumes
  # a `.part` from an interrupted run, which for a two-gigabyte file over a hotel
  # connection is the difference between a retry and a re-download.
  curl -fL --retry 3 --retry-delay 2 -C - -o "$part" "$url" || {
    rm -f "$part"
    die "download failed. Check the file exists on the model card: $url"
  }

  if ! is_gguf "$part"; then
    rm -f "$part"
    die 'the downloaded bytes are not a GGUF file (probably a redirect to a login or error page)'
  fi

  # Only now does it get the real name, so an interrupted run never leaves something that
  # looks like a usable model.
  mv "$part" "$path"
  local sum
  sum="$(sha256_of "$path")"
  printf '%s\n' "$sum" >"$hashfile"

  printf '\nok: %s\n' "$path"
  printf 'sha256 %s\n' "$sum"
  printf 'Compare that against the checksum on the model card before you quote any number produced with it.\n'
  spec_hint "$out" "$template"
}

spec_hint() {
  local out="$1" template="$2"
  cat <<EOF

To use it — note the feature flag, which needs CMake and a C++ toolchain. Both crates
re-export it, so \`--features llama\` means the same thing whichever one you are running:

  cargo run --release -p scg-eval --features llama -- \\
      --scorer 'llama:models/$out#$template'

  cargo run --release -p scg-server --features llama -- \\
      --scorer 'llama:models/$out#$template'

Two workers by default, no GPU offload. Both of those are deliberate: the claim is that
local reasoning is affordable on ordinary hardware, and a figure that only holds with a
discrete GPU is a different claim.
EOF
}

main() {
  case "${1-default}" in
    -h | --help | help)
      usage
      list_local
      ;;
    list)
      usage
      list_local
      ;;
    --url)
      local url="${2-}" out=""
      [ -n "$url" ] || die '--url needs a value'
      shift 2 || true
      while [ $# -gt 0 ]; do
        case "$1" in
          --out)
            out="${2-}"
            shift 2 || true
            ;;
          *) die "unexpected argument: $1" ;;
        esac
      done
      [ -n "$out" ] || die '--url also needs --out FILENAME.gguf'
      case "$out" in
        */* | *..*) die '--out must be a bare filename, not a path' ;;
        *.gguf) ;;
        *) die '--out should end in .gguf' ;;
      esac
      # Template unknown for an arbitrary URL, so the hint says chatml and the operator
      # has to confirm it. Guessing from the filename would be the silently-wrong-template
      # failure this whole file warns about.
      download "$url" "$out" 'chatml'
      ;;
    *)
      local want="$1"
      local line
      line="$(catalogue | grep "^$want|" || true)"
      [ -n "$line" ] || {
        printf 'fetch-models: no such model: %s\n\n' "$want" >&2
        usage >&2
        exit 1
      }
      IFS='|' read -r _name repo file template _size <<<"$line"
      download "https://huggingface.co/$repo/resolve/main/$file?download=true" "$file" "$template"
      ;;
  esac
}

main "$@"

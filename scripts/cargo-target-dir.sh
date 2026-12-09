#!/usr/bin/env bash
# cargo-target-dir.sh — Print Cargo's REAL target directory for this checkout.
#
# Why this exists
# ---------------
# Scripts and the Taskfile used to hardcode `target/release`. Cargo does not
# always build there: it honours CARGO_TARGET_DIR and [build] target-dir in
# .cargo/config.toml. On a machine that redirects build output (to keep it off a
# small root disk, say), the hardcoded path silently points at a stale or
# nonexistent binary. Asking cargo instead of assuming costs one cheap
# --no-deps call and always agrees with what `cargo build` actually produced.
#
# Usage:  scripts/cargo-target-dir.sh
# Output: absolute path to the target directory (one line)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

DIR="$(
    cd "$ROOT" && cargo metadata --format-version 1 --no-deps 2>/dev/null \
        | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' \
        | head -1 || true
)"

if [ -z "$DIR" ]; then
    # cargo missing or metadata failed: honour the env var, then the default.
    case "${CARGO_TARGET_DIR:-}" in
        "") DIR="$ROOT/target" ;;
        /*) DIR="$CARGO_TARGET_DIR" ;;
        *) DIR="$ROOT/$CARGO_TARGET_DIR" ;;
    esac
fi

printf '%s\n' "$DIR"

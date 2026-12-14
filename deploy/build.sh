#!/usr/bin/env bash
# Build the ssh-wrapper binary into ./build/.
#
# Usage:
#   deploy/build.sh [--debug] [--target <triple>]
#
# Options:
#   --debug            Debug build (default: release)
#   --target <triple>  Cross-compile target passed to cargo --target
#   -h, --help         Show help

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build"
MODE="release"
TARGET=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug) MODE="debug"; shift ;;
        --target)
            TARGET="${2:-}"
            if [[ -z "$TARGET" ]]; then
                echo "Error: --target requires a value" >&2
                exit 1
            fi
            shift 2
            ;;
        -h|--help|help) sed -n '2,/^$/p' "$0" | sed 's/^# \?//'; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

mkdir -p "$OUT"

CARGO_ARGS=(build --bin ssh-wrapper)
if [[ "$MODE" == "release" ]]; then
    CARGO_ARGS+=(--release)
fi
if [[ -n "$TARGET" ]]; then
    CARGO_ARGS+=(--target "$TARGET")
fi

echo "==> Building ssh-wrapper ($MODE${TARGET:+, target=$TARGET}) ..."
(cd "$ROOT" && cargo "${CARGO_ARGS[@]}")

SRC="$ROOT/target${TARGET:+/$TARGET}/$MODE/ssh-wrapper"
if [[ ! -x "$SRC" ]]; then
    echo "Error: expected binary not found at $SRC" >&2
    exit 1
fi
install -m 755 "$SRC" "$OUT/ssh-wrapper"
echo "    -> $OUT/ssh-wrapper"
echo "==> Build complete: $OUT"

#!/usr/bin/env bash
# Assemble a release tarball: one binary plus install assets.
#
# Layout of the tarball:
#   ssh-wrapper-<version>-<os>-<arch>/
#     ssh-wrapper            # release binary
#     example.config.json
#     example.sync.json
#     LICENSE
#     install.sh             # copy of deploy/install.sh (tarball mode)
#     README.md              # copy of deploy/README.md
#
# Install from a tarball:
#   tar xzf ssh-wrapper-<version>-<os>-<arch>.tar.gz
#   cd ssh-wrapper-<version>-<os>-<arch>
#   ./install.sh
#
# Usage:
#   deploy/package.sh [--debug] [--target <triple>]
#
# Options:
#   --debug            Package a debug build (default: release)
#   --target <triple>  Cross-compile target, forwarded to deploy/build.sh
#   -h, --help         Show help

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST="$ROOT/dist"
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

VERSION="$(sed -n 's/^version *= *"\(.*\)".*/\1/p' "$ROOT/Cargo.toml" | head -1)"
if [[ -z "$VERSION" ]]; then
    echo "Error: cannot read version from $ROOT/Cargo.toml" >&2
    exit 1
fi

OS="$(uname -s 2>/dev/null || echo unknown)"
case "$OS" in
    Linux) OS="linux" ;;
    Darwin) OS="macos" ;;
    MINGW*|MSYS*|CYGWIN*|Windows_NT) OS="windows" ;;
    *) OS="$(printf '%s' "$OS" | tr '[:upper:]' '[:lower:]')" ;;
esac
ARCH="$(uname -m 2>/dev/null || echo unknown)"
case "$ARCH" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="aarch64" ;;
esac
if [[ -n "$TARGET" ]]; then
    case "$TARGET" in
        *windows*) OS="windows" ;;
        *apple*|*darwin*) OS="macos" ;;
        *linux*) OS="linux" ;;
    esac
    case "$TARGET" in
        *x86_64*) ARCH="x86_64" ;;
        *aarch64*) ARCH="aarch64" ;;
    esac
fi

EXE=""
case "$OS" in
    windows) EXE=".exe" ;;
esac

echo "==> Building ($MODE${TARGET:+, target=$TARGET}) ..."
if [[ -n "$TARGET" ]]; then
    bash "$ROOT/deploy/build.sh" $([[ "$MODE" == "debug" ]] && echo "--debug") --target "$TARGET"
else
    bash "$ROOT/deploy/build.sh" $([[ "$MODE" == "debug" ]] && echo "--debug")
fi
if [[ ! -x "$ROOT/build/ssh-wrapper" ]]; then
    echo "Error: missing binary $ROOT/build/ssh-wrapper" >&2
    exit 1
fi

NAME="ssh-wrapper-$VERSION-$OS-$ARCH"
STAGE="$DIST/$NAME"
ARCHIVE="$DIST/$NAME.tar.gz"

echo "==> Assembling $NAME ..."
rm -rf "$STAGE"
mkdir -p "$STAGE"
install -m 755 "$ROOT/build/ssh-wrapper" "$STAGE/ssh-wrapper$EXE"
install -m 644 "$ROOT/example.config.json" "$STAGE/example.config.json"
install -m 644 "$ROOT/example.sync.json" "$STAGE/example.sync.json"
install -m 644 "$ROOT/LICENSE" "$STAGE/LICENSE"
install -m 755 "$ROOT/deploy/install.sh" "$STAGE/install.sh"
install -m 644 "$ROOT/deploy/README.md" "$STAGE/README.md"

(cd "$DIST" && tar czf "$NAME.tar.gz" "$NAME")
rm -rf "$STAGE"

echo "==> Package ready: $ARCHIVE"
echo "    install: tar xzf $NAME.tar.gz && cd $NAME && ./install.sh"

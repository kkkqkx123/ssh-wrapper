#!/usr/bin/env bash
# Install the ssh-wrapper binary and initialize the default config.
#
# Works in two layouts:
#   repo:    deploy/install.sh            (builds ./build/ssh-wrapper first)
#   tarball: ./install.sh after unpacking (binary sits beside this script)
#
# The config template is owned by the binary itself; initialization runs
# `ssh-wrapper init-config` instead of copying example files, so the
# template cannot drift from what the binary expects.
#
# Usage:
#   install.sh [options]
#
# Options:
#   --build              Build before installing (default: auto)
#   --no-build           Skip build, use the existing binary
#   --prefix <dir>       Install prefix, binary goes to <dir>/bin
#   --bin-dir <dir>      Install binary directory directly
#   --system             System-wide install to /usr/local/bin (needs root)
#   --no-init-config     Skip `ssh-wrapper init-config`
#   --force, -f          Pass --force to `init-config` (overwrite config)
#   -h, --help           Show help

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "$SCRIPT_DIR/../Cargo.toml" ]]; then
    REPO="$SCRIPT_DIR/.."
else
    REPO=""
fi
BUILD_BIN="${REPO:+$REPO/build/ssh-wrapper}"

DO_BUILD="auto"
NO_INIT_CONFIG=0
FORCE=0
PREFIX=""
BIN_DIR=""
SYSTEM=0

usage() { sed -n '2,/^$/p' "$0" | sed 's/^# \?//'; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --build) DO_BUILD=1; shift ;;
        --no-build|--skip-build) DO_BUILD=0; shift ;;
        --prefix)
            PREFIX="${2:-}"
            if [[ -z "$PREFIX" ]]; then
                echo "Error: --prefix requires a value" >&2
                exit 1
            fi
            shift 2
            ;;
        --bin-dir)
            BIN_DIR="${2:-}"
            if [[ -z "$BIN_DIR" ]]; then
                echo "Error: --bin-dir requires a value" >&2
                exit 1
            fi
            shift 2
            ;;
        --system) SYSTEM=1; shift ;;
        --no-init-config) NO_INIT_CONFIG=1; shift ;;
        --force|-f) FORCE=1; shift ;;
        -h|--help|help) usage; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

if [[ -n "$BIN_DIR" && (-n "$PREFIX" || "$SYSTEM" -eq 1) ]]; then
    echo "Error: --bin-dir cannot be combined with --prefix or --system" >&2
    exit 1
fi
if [[ -n "$PREFIX" && "$SYSTEM" -eq 1 ]]; then
    echo "Error: --prefix cannot be combined with --system" >&2
    exit 1
fi

if [[ -z "$BIN_DIR" ]]; then
    if [[ "$SYSTEM" -eq 1 ]]; then
        BIN_DIR="/usr/local/bin"
    elif [[ -n "$PREFIX" ]]; then
        BIN_DIR="$PREFIX/bin"
    else
        BIN_DIR="$HOME/.local/bin"
    fi
fi

SUDO=""
if [[ "$SYSTEM" -eq 1 ]]; then
    if [[ "$(id -u)" -ne 0 ]]; then
        if ! command -v sudo >/dev/null 2>&1; then
            echo "Error: --system requires root or sudo" >&2
            exit 1
        fi
        SUDO="sudo"
    fi
fi

run_priv() {
    if [[ -n "$SUDO" ]]; then
        sudo "$@"
    else
        "$@"
    fi
}

find_binary() {
    for candidate in "$BUILD_BIN" "$SCRIPT_DIR/ssh-wrapper" "$SCRIPT_DIR/build/ssh-wrapper"; do
        if [[ -n "$candidate" && -x "$candidate" ]]; then
            printf '%s' "$candidate"
            return 0
        fi
    done
    return 1
}

if [[ "$DO_BUILD" == "auto" ]]; then
    if [[ -n "$REPO" ]] && ! find_binary >/dev/null 2>&1; then
        DO_BUILD=1
    else
        DO_BUILD=0
    fi
fi

if [[ "$DO_BUILD" -eq 1 ]]; then
    if [[ -z "$REPO" ]]; then
        echo "Error: --build needs the repository checkout (binary tarballs use --no-build)" >&2
        exit 1
    fi
    echo "==> Building..."
    bash "$REPO/deploy/build.sh"
fi

SRC_BIN="$(find_binary || true)"
if [[ -z "$SRC_BIN" ]]; then
    if [[ -n "$REPO" ]]; then
        echo "Error: missing binary (run with --build)" >&2
    else
        echo "Error: missing ssh-wrapper binary beside install.sh" >&2
    fi
    exit 1
fi

echo "==> Installing ssh-wrapper to $BIN_DIR ..."
run_priv mkdir -p "$BIN_DIR"
run_priv install -m 755 "$SRC_BIN" "$BIN_DIR/ssh-wrapper"
echo "    installed: $BIN_DIR/ssh-wrapper"

if [[ "$NO_INIT_CONFIG" -eq 0 ]]; then
    echo "==> Initializing default config ..."
    if [[ "$FORCE" -eq 1 ]]; then
        "$BIN_DIR/ssh-wrapper" init-config --force
    else
        if ! "$BIN_DIR/ssh-wrapper" init-config 2>/dev/null; then
            echo "    config already exists, skipping (use --force to overwrite)"
        fi
    fi
    echo "    config: ~/.agent-ssh-cli/config.json (override with --config or AGENT_SSH_CONFIG)"
else
    echo "==> Skipping config initialization (--no-init-config)"
fi

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *)
        echo "    note: $BIN_DIR is not in PATH; add it to use ssh-wrapper directly"
        ;;
esac

echo "==> Done. Verify with: ssh-wrapper --version"

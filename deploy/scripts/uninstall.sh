#!/usr/bin/env bash
# Uninstall the ssh-wrapper binary (keeps config by default).
#
# Usage:
#   deploy/scripts/uninstall.sh [--system] [--bin-dir <dir>] [--purge]
#
# Options:
#   --system         Remove from /usr/local/bin (needs root)
#   --bin-dir <dir>  Remove from <dir> instead of the default
#   --purge          Also remove ~/.agent-ssh-cli (config, secrets, host keys)
#   -h, --help       Show help

set -euo pipefail

SYSTEM=0
BIN_DIR=""
PURGE=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --system) SYSTEM=1; shift ;;
        --bin-dir)
            BIN_DIR="${2:-}"
            if [[ -z "$BIN_DIR" ]]; then
                echo "Error: --bin-dir requires a value" >&2
                exit 1
            fi
            shift 2
            ;;
        --purge) PURGE=1; shift ;;
        -h|--help|help) sed -n '2,/^$/p' "$0" | sed 's/^# \?//'; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

if [[ -n "$BIN_DIR" && "$SYSTEM" -eq 1 ]]; then
    echo "Error: --bin-dir cannot be combined with --system" >&2
    exit 1
fi
if [[ -z "$BIN_DIR" ]]; then
    if [[ "$SYSTEM" -eq 1 ]]; then
        BIN_DIR="/usr/local/bin"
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

if [[ -f "$BIN_DIR/ssh-wrapper" ]]; then
    run_priv rm -f "$BIN_DIR/ssh-wrapper"
    echo "Removed binary: $BIN_DIR/ssh-wrapper"
else
    echo "Binary not found: $BIN_DIR/ssh-wrapper (nothing to do)"
fi

CONFIG_DIR="$HOME/.agent-ssh-cli"
if [[ "$PURGE" -eq 1 ]]; then
    rm -rf "$CONFIG_DIR"
    echo "Purged config directory: $CONFIG_DIR"
else
    echo "Config preserved: $CONFIG_DIR (use --purge to remove)"
fi

#!/usr/bin/env bash
# Build and install the tree-sitter TSX grammar from a pinned tree-sitter-typescript commit.
# Works on Linux (x86_64/aarch64) and macOS (arm64/x86_64) using only git and a C compiler.
# Honours SENTRUX_PLUGINS_DIR when set and non-empty; otherwise installs under ~/.sentrux/plugins.
# Does nothing when the grammar binary is already installed for the pinned commit.

set -euo pipefail

REPO_URL="https://github.com/tree-sitter/tree-sitter-typescript.git"
PIN_COMMIT="f975a621f4e7f532fe322e13c4f79495e0a7b2e7" # v0.23.2 (ABI 14)

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Linux:x86_64)
    GRAMMAR_FILE="linux-x86_64.so"
    LINK_FLAG="-shared"
    ;;
  Linux:aarch64|Linux:arm64)
    GRAMMAR_FILE="linux-aarch64.so"
    LINK_FLAG="-shared"
    ;;
  Darwin:arm64|Darwin:aarch64)
    GRAMMAR_FILE="darwin-arm64.dylib"
    LINK_FLAG="-dynamiclib"
    ;;
  Darwin:x86_64)
    GRAMMAR_FILE="darwin-x86_64.dylib"
    LINK_FLAG="-dynamiclib"
    ;;
  *)
    echo "Unsupported platform for TSX grammar install: ${OS} ${ARCH}" >&2
    exit 1
    ;;
esac

# Match sentrux-core's plugins_dir(): use trimmed SENTRUX_PLUGINS_DIR if non-empty.
PLUGINS_DIR=""
if [ -n "${SENTRUX_PLUGINS_DIR:-}" ]; then
  PLUGINS_DIR="$(printf '%s' "$SENTRUX_PLUGINS_DIR" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
fi
if [ -z "$PLUGINS_DIR" ]; then
  PLUGINS_DIR="${HOME}/.sentrux/plugins"
fi

DEST_DIR="${PLUGINS_DIR}/tsx/grammars"
OUT_PATH="${DEST_DIR}/${GRAMMAR_FILE}"
PIN_PATH="${DEST_DIR}/${GRAMMAR_FILE}.pin"

if [ -f "$OUT_PATH" ] && [ -f "$PIN_PATH" ]; then
  INSTALLED_PIN="$(tr -d '[:space:]' < "$PIN_PATH")"
  if [ "$INSTALLED_PIN" = "$PIN_COMMIT" ]; then
    exit 0
  fi
fi

CC_BIN="${CC:-cc}"
if ! command -v git >/dev/null 2>&1; then
  echo "Error: git is required to build the TSX grammar" >&2
  exit 1
fi
if ! command -v "$CC_BIN" >/dev/null 2>&1; then
  echo "Error: C compiler (${CC_BIN}) is required to build the TSX grammar" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

git init -q "$TMP_DIR/repo"
git -C "$TMP_DIR/repo" remote add origin "$REPO_URL"
git -C "$TMP_DIR/repo" fetch -q --depth 1 origin "$PIN_COMMIT"
git -C "$TMP_DIR/repo" checkout -q FETCH_HEAD

SRC_DIR="${TMP_DIR}/repo/tsx/src"
"$CC_BIN" -O2 -fPIC "$LINK_FLAG" \
  -I"$SRC_DIR" \
  "${SRC_DIR}/parser.c" \
  "${SRC_DIR}/scanner.c" \
  -o "${TMP_DIR}/${GRAMMAR_FILE}"

mkdir -p "$DEST_DIR"
mv "${TMP_DIR}/${GRAMMAR_FILE}" "$OUT_PATH"
printf '%s\n' "$PIN_COMMIT" > "$PIN_PATH"

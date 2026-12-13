#!/usr/bin/env bash
set -euo pipefail

# One-time export of Cohere Transcribe 2.0 Nano (pre-quantized q8 encoder + q8 decoder,
# without unused word-timestamp alignment heads) for BradleyFarquharson/cohere-metal.
# Writes weights.bin, index.json, and vocab.json (~550 MB) into
# ~/.cache/cohere-metal/nano (or $COHERE_METAL_DIR if set).

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PACKAGE_SWIFT="$ROOT_DIR/swift/vibo-cohere-helper/Package.swift"

COHERE_METAL_REPO="https://github.com/BradleyFarquharson/cohere-metal.git"
if [[ -z "${COHERE_METAL_REV:-}" ]]; then
    if [[ ! -f "$PACKAGE_SWIFT" ]]; then
        echo "Error: Package manifest not found at $PACKAGE_SWIFT"
        exit 1
    fi
    COHERE_METAL_REV="$(awk '
        /cohere-metal\.git/ { in_pkg = 1 }
        in_pkg && /revision:/ {
            sub(/.*revision:[[:space:]]*"/, "")
            sub(/".*/, "")
            print
            exit
        }
        in_pkg && /\)/ { in_pkg = 0 }
    ' "$PACKAGE_SWIFT")"
fi
if [[ ! "$COHERE_METAL_REV" =~ ^[0-9a-fA-F]{40}$ ]]; then
    echo "Error: Could not determine pinned cohere-metal revision from $PACKAGE_SWIFT (got: '${COHERE_METAL_REV:-empty}')"
    exit 1
fi
OUT_DIR="${COHERE_METAL_DIR:-$HOME/.cache/cohere-metal/nano}"
FORCE=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --force)
            FORCE=1
            shift
            ;;
        --out)
            if [[ $# -lt 2 ]]; then
                echo "Error: --out requires a directory path"
                exit 1
            fi
            OUT_DIR="$2"
            shift 2
            ;;
        -h|--help)
            echo "Usage: $0 [--out DIR] [--force]"
            echo "Exports CohereLabs/cohere-transcribe-2.0-nano to DIR (default: ~/.cache/cohere-metal/nano)."
            exit 0
            ;;
        *)
            echo "Unknown argument: $1"
            exit 1
            ;;
    esac
done

if [[ "$FORCE" -eq 0 && -f "$OUT_DIR/weights.bin" && -f "$OUT_DIR/index.json" && -f "$OUT_DIR/vocab.json" ]]; then
    echo "==> Cohere Metal model already exported at $OUT_DIR"
    echo "    (Pass --force to re-export.)"
    exit 0
fi

# Prefer Python 3.12/3.13/3.11 if available (PyTorch wheels sometimes lag bleeding-edge Python).
PYTHON_BIN=""
for candidate in python3.12 python3.13 python3.11 python3; do
    if command -v "$candidate" >/dev/null 2>&1; then
        PYTHON_BIN="$(command -v "$candidate")"
        break
    fi
done

if [[ -z "$PYTHON_BIN" ]]; then
    echo "Error: python3 is required for the one-time Cohere Metal model export."
    exit 1
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

echo "==> Cloning BradleyFarquharson/cohere-metal ($COHERE_METAL_REV)..."
git clone --quiet --no-checkout "$COHERE_METAL_REPO" "$WORK_DIR/cohere-metal"
git -C "$WORK_DIR/cohere-metal" checkout --quiet "$COHERE_METAL_REV"

echo "==> Creating temporary Python venv with $PYTHON_BIN..."
"$PYTHON_BIN" -m venv "$WORK_DIR/venv"
"$WORK_DIR/venv/bin/pip" install --quiet --upgrade pip
"$WORK_DIR/venv/bin/pip" install -r "$WORK_DIR/cohere-metal/tools/requirements.txt"

echo "==> Exporting Cohere Transcribe 2.0 Nano to $OUT_DIR..."
mkdir -p "$(dirname "$OUT_DIR")"
STAGE_DIR="$(mktemp -d "$(dirname "$OUT_DIR")/.cohere-metal-staging.XXXXXX")"
trap 'rm -rf "$WORK_DIR" "$STAGE_DIR"' EXIT
"$WORK_DIR/venv/bin/python" "$WORK_DIR/cohere-metal/tools/export.py" \
    --encoder-quant q8 --decoder-quant q8 --skip-alignment --out "$STAGE_DIR"

if [[ ! -f "$STAGE_DIR/weights.bin" || ! -f "$STAGE_DIR/index.json" || ! -f "$STAGE_DIR/vocab.json" ]]; then
    echo "Error: Cohere Metal export did not produce weights.bin/index.json/vocab.json"
    exit 1
fi

mkdir -p "$OUT_DIR"
for f in "$STAGE_DIR"/*; do
    mv -f "$f" "$OUT_DIR/"
done

echo "==> Export complete: $OUT_DIR ($(du -sh "$OUT_DIR" | awk '{print $1}'))"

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

# Prefer Python 3.12/3.13/3.11/3.14/3.10 (Apple's /usr/bin/python3 3.9 and bleeding-edge 3.15+
# often fail PyTorch/NumPy/SciPy wheel resolution).
python_supports_export() {
    local bin="$1"
    "$bin" -c 'import sys, venv; sys.exit(0 if (sys.version_info.major == 3 and 10 <= sys.version_info.minor <= 14) else 1)' >/dev/null 2>&1
}

find_compatible_python() {
    local candidate path dir
    for candidate in python3.12 python3.13 python3.11 python3.14 python3.10 python3; do
        for dir in \
            /opt/homebrew/bin \
            /opt/homebrew/opt/python@3.12/bin \
            /opt/homebrew/opt/python@3.13/bin \
            /opt/homebrew/opt/python@3.11/bin \
            /opt/homebrew/opt/python@3.14/bin \
            /opt/homebrew/opt/python@3.10/bin \
            /usr/local/bin \
            /usr/local/opt/python@3.12/bin \
            /usr/local/opt/python@3.13/bin \
            /usr/local/opt/python@3.11/bin \
            /usr/local/opt/python@3.14/bin \
            /usr/local/opt/python@3.10/bin \
            /Library/Frameworks/Python.framework/Versions/3.12/bin \
            /Library/Frameworks/Python.framework/Versions/3.13/bin \
            /Library/Frameworks/Python.framework/Versions/3.11/bin \
            /Library/Frameworks/Python.framework/Versions/3.14/bin \
            /Library/Frameworks/Python.framework/Versions/3.10/bin \
            /Library/Frameworks/Python.framework/Versions/Current/bin; do
            path="$dir/$candidate"
            if [[ -x "$path" ]] && python_supports_export "$path"; then
                echo "$path"
                return 0
            fi
        done
        if path="$(command -v "$candidate" 2>/dev/null)" && python_supports_export "$path"; then
            echo "$path"
            return 0
        fi
    done
    return 1
}

PYTHON_BIN="$(find_compatible_python || true)"
if [[ -z "$PYTHON_BIN" ]]; then
    BREW_BIN="$(command -v brew 2>/dev/null || true)"
    if [[ -z "$BREW_BIN" && -x /opt/homebrew/bin/brew ]]; then
        BREW_BIN="/opt/homebrew/bin/brew"
    elif [[ -z "$BREW_BIN" && -x /usr/local/bin/brew ]]; then
        BREW_BIN="/usr/local/bin/brew"
    fi
    if [[ -n "$BREW_BIN" ]]; then
        echo "==> Installing Python 3.13 via Homebrew for Cohere Metal export..."
        HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ENV_HINTS=1 NONINTERACTIVE=1 "$BREW_BIN" install python@3.13
        PYTHON_BIN="$(find_compatible_python || true)"
    fi
fi

if [[ -z "$PYTHON_BIN" ]]; then
    echo "Error: Python 3.10–3.14 (with venv) is required for the one-time Cohere Metal model export."
    echo "       Install via Homebrew: brew install python@3.13"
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

#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="Vibo"
BUNDLE_ID="io.github.tharunreddy.vibo"
INSTALL_PATH="/Applications/${APP_NAME}.app"

RESET_TCC=1
while [[ $# -gt 0 ]]; do
    case "$1" in
        --keep-permissions)
            RESET_TCC=0
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--keep-permissions]"
            echo "Builds, signs, and installs /Applications/${APP_NAME}.app."
            exit 0
            ;;
        *)
            echo "Unknown argument: $1"
            exit 1
            ;;
    esac
done

export PATH="$HOME/.cargo/bin:$PATH"

echo "==> Building ${APP_NAME} (release)..."
cd "$ROOT_DIR"
cargo build --release

BIN_PATH="$ROOT_DIR/target/release/${APP_NAME}"
if [[ ! -f "$BIN_PATH" ]]; then
    echo "Error: Release binary not found at $BIN_PATH"
    exit 1
fi

HELPER_PKG="$ROOT_DIR/swift/vibo-cohere-helper"
HELPER_BIN=""
HELPER_BUNDLE=""
SDK_VER="$(xcrun --show-sdk-version 2>/dev/null || echo "0")"
SDK_MAJOR="${SDK_VER%%.*}"
if [[ -d "$HELPER_PKG" ]] && command -v swift >/dev/null 2>&1 && [[ "$(uname -m)" == "arm64" ]] && [[ "$SDK_MAJOR" =~ ^[0-9]+$ ]] && [[ "$SDK_MAJOR" -ge 26 ]]; then
    echo "==> Building vibo-cohere-helper (Swift Metal ASR helper, release)..."
    swift build --package-path "$HELPER_PKG" -c release
    SWIFT_BIN_DIR="$(swift build --package-path "$HELPER_PKG" -c release --show-bin-path)"
    if [[ -f "$SWIFT_BIN_DIR/vibo-cohere-helper" ]]; then
        HELPER_BIN="$SWIFT_BIN_DIR/vibo-cohere-helper"
    fi
    if [[ -d "$SWIFT_BIN_DIR/cohere-metal_CohereMetal.bundle" ]]; then
        HELPER_BUNDLE="$SWIFT_BIN_DIR/cohere-metal_CohereMetal.bundle"
    fi
else
    echo "==> Skipping vibo-cohere-helper build (Local Mode requires Apple Silicon + macOS 26+ SDK; detected SDK ${SDK_VER})"
fi

echo "==> Generating macOS app icon (${APP_NAME}.icns)..."
ICON_WORK="$(mktemp -d)"
trap 'rm -rf "$ICON_WORK"' EXIT
ICONSET="$ICON_WORK/${APP_NAME}.iconset"
mkdir -p "$ICONSET"

# Generate a clean 1024x1024 minimalist waveform PNG icon directly in pure Python (zero dependencies).
python3 - "$ICON_WORK/icon_1024.png" <<'PYEOF'
import math, struct, sys, zlib

out_path = sys.argv[1]
size = 1024
buf = bytearray(size * size * 4)

def blend(idx, r, g, b, a):
    if a <= 0:
        return
    inv = 1.0 - a
    buf[idx]     = min(255, int(r * a + buf[idx] * inv))
    buf[idx + 1] = min(255, int(g * a + buf[idx + 1] * inv))
    buf[idx + 2] = min(255, int(b * a + buf[idx + 2] * inv))
    buf[idx + 3] = min(255, int((a + (buf[idx + 3] / 255.0) * inv) * 255))

def sd_rounded_rect(px, py, cx, cy, hx, hy, rad):
    qx = abs(px - cx) - hx + rad
    qy = abs(py - cy) - hy + rad
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - rad

bars = [
    (-240, 140),
    (-120, 290),
    (   0, 420),
    ( 120, 290),
    ( 240, 140),
]

cx = cy = size / 2.0
for y in range(size):
    t = y / size
    bg_r = int(20 + 18 * t)
    bg_g = int(24 + 20 * t)
    bg_b = int(38 + 34 * t)
    for x in range(size):
        d = sd_rounded_rect(x + 0.5, y + 0.5, cx, cy, 430.0, 430.0, 196.0)
        if d > 1.5:
            continue
        idx = (y * size + x) * 4
        alpha = max(0.0, min(1.0, 0.5 - d))
        blend(idx, bg_r, bg_g, bg_b, alpha)
        # Subtle top highlight border
        if -5.0 < d < 0.0:
            blend(idx, 255, 255, 255, 0.14 * alpha)
        # Waveform pill bars
        for bx, bh in bars:
            bd = sd_rounded_rect(x + 0.5, y + 0.5, cx + bx, cy, 34.0, bh / 2.0, 34.0)
            if bd < 1.5:
                ba = max(0.0, min(1.0, 0.5 - bd)) * alpha
                # Subtle cyan-to-violet gradient across bars
                u = (bx + 240.0) / 480.0
                r = 120 + 115 * u
                g = 210 - 65 * u
                b = 255
                blend(idx, r, g, b, ba)

raw = bytearray()
stride = size * 4
for y in range(size):
    raw.append(0)
    raw.extend(buf[y * stride:(y + 1) * stride])

def chunk(tag, data):
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + chunk(b"IEND", b"")
with open(out_path, "wb") as f:
    f.write(png)
PYEOF

for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$ICON_WORK/icon_1024.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$ICON_WORK/icon_1024.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$ICON_WORK/${APP_NAME}.icns"

echo "==> Assembling ${APP_NAME}.app bundle..."
STAGE_APP="$ICON_WORK/${APP_NAME}.app"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"
cp "$BIN_PATH" "$STAGE_APP/Contents/MacOS/${APP_NAME}"
chmod +x "$STAGE_APP/Contents/MacOS/${APP_NAME}"
cp "$ROOT_DIR/macos/Info.plist" "$STAGE_APP/Contents/Info.plist"
cp "$ROOT_DIR/resources/"*.wav "$STAGE_APP/Contents/Resources/"
cp "$ICON_WORK/${APP_NAME}.icns" "$STAGE_APP/Contents/Resources/${APP_NAME}.icns"

if [[ -n "$HELPER_BIN" ]]; then
    HELPER_DEST="$STAGE_APP/Contents/Helpers/cohere-metal"
    mkdir -p "$HELPER_DEST"
    cp "$HELPER_BIN" "$HELPER_DEST/vibo-cohere-helper"
    chmod +x "$HELPER_DEST/vibo-cohere-helper"
    if [[ -n "$HELPER_BUNDLE" ]]; then
        cp -R "$HELPER_BUNDLE" "$HELPER_DEST/"
    fi
fi

echo "==> Signing ${APP_NAME}.app with Entitlements.plist..."
if [[ -n "$HELPER_BIN" ]]; then
    if [[ -n "$HELPER_BUNDLE" ]]; then
        codesign --force --sign - "$STAGE_APP/Contents/Helpers/cohere-metal/$(basename "$HELPER_BUNDLE")"
    fi
    codesign --force --sign - "$STAGE_APP/Contents/Helpers/cohere-metal/vibo-cohere-helper"
fi
codesign --force --sign - --entitlements "$ROOT_DIR/macos/Entitlements.plist" "$STAGE_APP"

echo "==> Stopping any running ${APP_NAME}..."
pkill -x "${APP_NAME}" 2>/dev/null || true
for _ in $(seq 1 50); do
    if ! pgrep -x "${APP_NAME}" >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done

if [[ -d "$INSTALL_PATH" ]]; then
    rm -rf "$INSTALL_PATH"
fi
mv "$STAGE_APP" "$INSTALL_PATH"

if [[ "$RESET_TCC" -eq 1 ]]; then
    echo "==> Resetting macOS TCC permissions for ${BUNDLE_ID}..."
    tccutil reset All "$BUNDLE_ID" 2>/dev/null || true
else
    echo "==> Keeping existing macOS TCC permissions (--keep-permissions)"
fi

echo "==> Installed to ${INSTALL_PATH} ($(du -sh "$INSTALL_PATH" | awk '{print $1}'))"
echo "==> Launching ${APP_NAME}..."
echo "    (Select Engine → Local in the menu bar to automatically set up Cohere Metal + Kapitsa.)"
open -a "$INSTALL_PATH"

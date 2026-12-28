#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="Vibo"
BUNDLE_ID="io.github.tharunreddy.vibo"
INSTALL_PATH="/Applications/${APP_NAME}.app"
MIN_RUST_MAJOR=1
MIN_RUST_MINOR=85

# Certificate to sign with (see README, "Keep permissions between builds"). Without it, the app is signed ad hoc.
DEFAULT_SIGN_NAME="Vibo Local Signing"
SIGN_NAME="${VIBO_SIGN_IDENTITY:-$DEFAULT_SIGN_NAME}"

CREATE_CERTIFICATE=0
KEEP_PERMISSIONS=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --create-certificate)
            CREATE_CERTIFICATE=1
            shift
            ;;
        --keep-permissions)
            KEEP_PERMISSIONS=1
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--create-certificate] [--keep-permissions]"
            echo "Builds, signs, and installs /Applications/${APP_NAME}.app."
            echo
            echo "macOS permissions are kept when the new build has the same signing requirement as the"
            echo "installed one, and reset otherwise. To keep them between builds, sign with a code signing"
            echo "certificate named '${DEFAULT_SIGN_NAME}' (or set VIBO_SIGN_IDENTITY to another name)."
            echo
            echo "  --create-certificate  Create that certificate without asking, if you don't have it."
            echo "  --keep-permissions    Warn if the permissions can't be kept."
            exit 0
            ;;
        *)
            echo "Unknown argument: $1"
            exit 1
            ;;
    esac
done

export PATH="$HOME/.cargo/bin:$PATH"

rust_version_ok() {
    local ver major minor
    ver="$(rustc --version 2>/dev/null | awk '{print $2}')"
    major="${ver%%.*}"
    minor="${ver#*.}"
    minor="${minor%%.*}"
    [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ ]] && \
        { [[ "$major" -gt "$MIN_RUST_MAJOR" ]] || { [[ "$major" -eq "$MIN_RUST_MAJOR" ]] && [[ "$minor" -ge "$MIN_RUST_MINOR" ]]; }; }
}

prompt_yes_no() {
    local prompt="$1"
    local reply=""
    if [[ ! -t 0 ]]; then
        return 1
    fi
    read -r -p "$prompt " reply || return 1
    [[ "$reply" =~ ^[Yy]([Ee][Ss])?$ ]]
}

# Prints the SHA-1 of the first code signing certificate named $1, or nothing. Self-signed certificates
# that aren't marked as trusted are listed only without `-v`, and codesign can still use them.
find_sign_identity() {
    security find-identity -p codesigning 2>/dev/null | NAME="$1" awk '
        !found && index($0, "\"" ENVIRON["NAME"] "\"") && $2 ~ /^[0-9A-Fa-f]+$/ { print $2; found = 1 }
    '
}

# Creates a self-signed code signing certificate named $1 (valid for 10 years) in the default keychain.
# Runs in a subshell so the private key's temporary files are removed however it ends. Each step checks for
# failure itself, because `set -e` is off inside a function called from a condition.
create_sign_identity() (
    dir="$(mktemp -d)" || exit 1
    trap 'rm -rf "$dir"' EXIT
    cat > "$dir/cert.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $1
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
    # Apple's openssl, because `security` can't read the .p12 files that OpenSSL 3 writes by default.
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$dir/cert.cnf" \
        -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null || exit 1
    /usr/bin/openssl pkcs12 -export -inkey "$dir/key.pem" -in "$dir/cert.pem" -name "$1" \
        -passout pass:vibo -out "$dir/identity.p12" || exit 1
    security import "$dir/identity.p12" -P vibo -T /usr/bin/codesign >/dev/null
)

# Asks whether to create the certificate; Enter means yes. Without a terminal to ask in, the answer is no.
confirm_create_certificate() {
    local reply=""
    [[ -t 0 ]] || return 1
    echo "macOS drops ${APP_NAME}'s permissions whenever a build changes, unless builds are signed with the same certificate."
    echo "This adds a self-signed certificate and its private key to your keychain."
    read -r -p "Create a local signing certificate so macOS keeps ${APP_NAME}'s permissions between builds? [Y/n] " reply || return 1
    [[ -z "$reply" || "$reply" =~ ^[Yy]([Ee][Ss])?$ ]]
}

# Prints the requirement macOS stores with each permission and checks the app against, or nothing.
# Signed ad hoc, it is the hash of that exact build, so any change to the app loses its permissions.
designated_requirement() {
    { codesign -d -r- "$1" 2>/dev/null || true; } | sed -n 's/^#* *designated => //p'
}

preflight_checks() {
    if [[ "$(uname -s)" != "Darwin" ]]; then
        echo "Error: ${APP_NAME} is a native macOS application and can only be installed on macOS."
        exit 1
    fi

    if ! xcode-select -p >/dev/null 2>&1 || ! xcrun --find codesign >/dev/null 2>&1; then
        echo "Error: Xcode Command Line Tools are required to build and sign ${APP_NAME}."
        if prompt_yes_no "Launch 'xcode-select --install' now? [y/N]"; then
            xcode-select --install || true
            echo "Finish the Xcode Command Line Tools installer, then re-run ./scripts/install-macos.sh."
        else
            echo "Install them with: xcode-select --install"
        fi
        exit 1
    fi

    for tool in codesign sips iconutil python3; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "Error: Required macOS tool '$tool' not found (install/repair Xcode Command Line Tools)."
            exit 1
        fi
    done

    if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
        echo "Rust (${MIN_RUST_MAJOR}.${MIN_RUST_MINOR}+) is required to build ${APP_NAME} (Rust Edition 2024)."
        if prompt_yes_no "Install Rust via rustup now? [y/N]"; then
            curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
            export PATH="$HOME/.cargo/bin:$PATH"
        else
            echo "Install Rust with:"
            echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
            exit 1
        fi
    fi

    if ! rust_version_ok; then
        local current_ver
        current_ver="$(rustc --version 2>/dev/null || echo "unknown")"
        echo "Rust ${MIN_RUST_MAJOR}.${MIN_RUST_MINOR}+ is required for Edition 2024 (found: ${current_ver})."
        if command -v rustup >/dev/null 2>&1 && prompt_yes_no "Run 'rustup update stable' now? [y/N]"; then
            rustup update stable
            if ! rust_version_ok; then
                echo "Error: Rust is still below ${MIN_RUST_MAJOR}.${MIN_RUST_MINOR} after update ($(rustc --version 2>/dev/null || echo "unknown"))."
                exit 1
            fi
        else
            echo "Update Rust with: rustup update stable"
            exit 1
        fi
    fi
}

preflight_checks

SIGN_ID="$(find_sign_identity "$SIGN_NAME")"
if [[ -z "$SIGN_ID" ]]; then
    if [[ -n "${VIBO_SIGN_IDENTITY:-}" ]]; then
        echo "Error: No code signing certificate named '$SIGN_NAME' found (VIBO_SIGN_IDENTITY)."
        exit 1
    fi
    if [[ "$CREATE_CERTIFICATE" -eq 1 ]] || confirm_create_certificate; then
        echo "==> Creating code signing certificate '$SIGN_NAME' in your keychain..."
        if create_sign_identity "$SIGN_NAME"; then
            SIGN_ID="$(find_sign_identity "$SIGN_NAME")"
        fi
        if [[ -n "$SIGN_ID" ]]; then
            echo "    If macOS asks whether codesign may use the key, choose Always Allow."
        elif [[ "$CREATE_CERTIFICATE" -eq 1 ]]; then
            echo "Error: Couldn't create the code signing certificate."
            exit 1
        else
            echo "WARNING: Couldn't create the certificate. Signing ad hoc instead." >&2
        fi
    fi
    SIGN_ID="${SIGN_ID:--}"
elif [[ "$CREATE_CERTIFICATE" -eq 1 ]]; then
    echo "==> Using your existing code signing certificate '$SIGN_NAME'"
fi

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
OS_VER="$(sw_vers -productVersion 2>/dev/null || echo "0")"
OS_MAJOR="${OS_VER%%.*}"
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
elif [[ "$(uname -m)" == "arm64" ]] && [[ "$OS_MAJOR" =~ ^[0-9]+$ ]] && [[ "$OS_MAJOR" -ge 26 ]]; then
    echo "WARNING: Skipping vibo-cohere-helper build (Local Mode will be unavailable)." >&2
    echo "         Your Mac runs macOS ${OS_VER}, but the active Xcode/CLT SDK is ${SDK_VER} (needs 26+) or 'swift' is missing." >&2
    echo "         Update Xcode / Command Line Tools (or check 'xcode-select -p'), then re-run ./scripts/install-macos.sh." >&2
else
    echo "==> Skipping vibo-cohere-helper build (Local Mode requires Apple Silicon + macOS 26+ SDK; detected $(uname -m), macOS ${OS_VER}, SDK ${SDK_VER})"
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
        # `swift build` emits a flat resource bundle (no Contents/Info.plist), which
        # codesign rejects as "bundle format unrecognized". Convert it to the standard
        # macOS layout; Bundle.module resource lookups resolve Contents/Resources.
        STAGED_BUNDLE="$HELPER_DEST/$(basename "$HELPER_BUNDLE")"
        if [[ ! -f "$STAGED_BUNDLE/Contents/Info.plist" ]]; then
            mkdir -p "$STAGED_BUNDLE/Contents/Resources"
            find "$STAGED_BUNDLE" -mindepth 1 -maxdepth 1 ! -name Contents -exec mv {} "$STAGED_BUNDLE/Contents/Resources/" \;
            cat > "$STAGED_BUNDLE/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>io.github.tharunreddy.vibo.cohere-metal-resources</string>
    <key>CFBundleName</key>
    <string>cohere-metal_CohereMetal</string>
    <key>CFBundlePackageType</key>
    <string>BNDL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
</dict>
</plist>
PLIST
        fi
    fi
fi

if [[ "$SIGN_ID" == "-" ]]; then
    echo "==> Signing ${APP_NAME}.app ad hoc with Entitlements.plist..."
else
    echo "==> Signing ${APP_NAME}.app as '$SIGN_NAME' with Entitlements.plist..."
fi
if [[ -n "$HELPER_BIN" ]]; then
    if [[ -n "$HELPER_BUNDLE" ]]; then
        codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/Helpers/cohere-metal/$(basename "$HELPER_BUNDLE")"
    fi
    codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/Helpers/cohere-metal/vibo-cohere-helper"
fi
codesign --force --sign "$SIGN_ID" --entitlements "$ROOT_DIR/macos/Entitlements.plist" "$STAGE_APP"

OLD_REQUIREMENT=""
if [[ -d "$INSTALL_PATH" ]]; then
    OLD_REQUIREMENT="$(designated_requirement "$INSTALL_PATH")"
fi
NEW_REQUIREMENT="$(designated_requirement "$STAGE_APP")"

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

if [[ -n "$NEW_REQUIREMENT" && "$NEW_REQUIREMENT" == "$OLD_REQUIREMENT" ]]; then
    echo "==> Keeping existing macOS TCC permissions (same signing requirement)"
else
    # macOS won't accept the old permissions for this build. Left in place, they would still look
    # switched on in System Settings, so clear them and let macOS ask again.
    if [[ "$KEEP_PERMISSIONS" -eq 1 ]]; then
        echo "WARNING: Can't keep permissions: macOS sees this build as a different app than the installed one." >&2
        if [[ "$SIGN_ID" == "-" ]]; then
            echo "         Run with --create-certificate once to keep them between later builds (see README)." >&2
        else
            echo "         Builds signed with '$SIGN_NAME' will keep them from now on." >&2
        fi
    fi
    echo "==> Resetting macOS TCC permissions for ${BUNDLE_ID} (grant them again in Vibo → Permissions…)..."
    tccutil reset All "$BUNDLE_ID" 2>/dev/null || true
fi

echo "==> Installed to ${INSTALL_PATH} ($(du -sh "$INSTALL_PATH" | awk '{print $1}'))"
echo "==> Launching ${APP_NAME}..."
if [[ -n "$HELPER_BIN" ]]; then
    echo "    (Select Engine → Local in the menu bar to automatically set up Cohere Metal + Splash.)"
else
    echo "    (Cloud Mode ready — click the Vibo menu bar icon and choose Set Gemini API Key…)"
fi
open -a "$INSTALL_PATH"

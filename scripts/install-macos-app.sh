#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APP_DEST="${ANYCU_APP_DEST:-/Applications/anyCu.app}"
BUILD_UI=false

for arg in "$@"; do
  case "$arg" in
    --build-ui)
      BUILD_UI=true
      ;;
    -h|--help)
      cat <<'EOF'
Usage: scripts/install-macos-app.sh [--build-ui]

Builds the release `anycu` binary, packages and signs `/Applications/anyCu.app`
(overridable via ANYCU_APP_DEST and ANYCU_CODESIGN_IDENTITY), stops any running
background/GUI `anycu` daemon, and launches the installed bundle in background.
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 1
      ;;
  esac
done

cd "$REPO_ROOT"

if [[ "$BUILD_UI" == "true" || ! -f "$REPO_ROOT/crates/anycu-ui/dist/index.html" ]]; then
  echo "[anycu] Building frontend UI bundle..."
  (
    cd "$REPO_ROOT/crates/anycu-ui/frontend"
    if [[ ! -d node_modules ]]; then
      npm ci
    fi
    npm run build
  )
fi

echo "[anycu] Building release binary..."
cargo build --release -p anycu

RELEASE_BIN="$REPO_ROOT/target/release/anycu"
ICON_FILE="$REPO_ROOT/crates/anycu-ui/icons/icon.icns"
if [[ ! -x "$RELEASE_BIN" ]]; then
  echo "Missing release binary at $RELEASE_BIN" >&2
  exit 1
fi
if [[ ! -f "$ICON_FILE" ]]; then
  echo "Missing icon file at $ICON_FILE" >&2
  exit 1
fi

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "$REPO_ROOT/Cargo.toml" || true)"
VERSION="${VERSION:-0.1.0}"

STAGING_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$STAGING_DIR"
}
trap cleanup EXIT

APP_NAME="$(basename "$APP_DEST")"
STAGED_APP="$STAGING_DIR/$APP_NAME"
mkdir -p "$STAGED_APP/Contents/MacOS" "$STAGED_APP/Contents/Resources"

cp "$RELEASE_BIN" "$STAGED_APP/Contents/MacOS/anycu"
chmod +x "$STAGED_APP/Contents/MacOS/anycu"
cp "$ICON_FILE" "$STAGED_APP/Contents/Resources/icon.icns"

cat > "$STAGED_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>anyCu</string>
  <key>CFBundleDisplayName</key>
  <string>anyCu</string>
  <key>CFBundleIdentifier</key>
  <string>com.anycu.app</string>
  <key>CFBundleExecutable</key>
  <string>anycu</string>
  <key>CFBundleIconFile</key>
  <string>icon.icns</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.3</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAccessibilityUsageDescription</key>
  <string>anyCu uses macOS Accessibility APIs to inspect UI trees and dispatch zero-hijack background actions without moving your physical mouse or stealing window focus.</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>anyCu uses ScreenCaptureKit to capture occlusion-safe window screenshots and run local OCR without bringing background windows to the foreground.</string>
</dict>
</plist>
EOF

SIGN_ID="${ANYCU_CODESIGN_IDENTITY:-}"
if [[ -z "$SIGN_ID" ]]; then
  SIGN_ID="$(security find-identity -v -p codesigning 2>/dev/null \
    | sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p' \
    | head -n 1 || true)"
fi

if [[ -n "$SIGN_ID" ]]; then
  echo "[anycu] Signing bundle with: $SIGN_ID"
  codesign --force --deep --options runtime --sign "$SIGN_ID" "$STAGED_APP"
else
  echo "[anycu] Warning: no Developer ID Application identity found; falling back to ad-hoc signing (-)"
  codesign --force --deep --sign - "$STAGED_APP"
fi

# Stop any running background/GUI daemon without touching `anycu mcp` or Chrome processes.
DAEMON_PATTERN="(/anycu --background|/target/(release|debug)/anycu( --background)?|${APP_DEST}/Contents/MacOS/anycu( --background)?)$"
if pgrep -f "$DAEMON_PATTERN" >/dev/null 2>&1; then
  echo "[anycu] Stopping existing anycu daemon..."
  pkill -f "$DAEMON_PATTERN" || true
  for _ in $(seq 1 30); do
    if ! pgrep -f "$DAEMON_PATTERN" >/dev/null 2>&1; then
      break
    fi
    sleep 0.1
  done
  if pgrep -f "$DAEMON_PATTERN" >/dev/null 2>&1; then
    pkill -9 -f "$DAEMON_PATTERN" || true
    sleep 0.2
  fi
fi

echo "[anycu] Installing bundle to $APP_DEST..."
mkdir -p "$(dirname "$APP_DEST")"
rm -rf "$APP_DEST"
mv "$STAGED_APP" "$APP_DEST"

echo "[anycu] Launching $APP_DEST in background..."
open -g -a "$APP_DEST" --args --background

for _ in $(seq 1 150); do
  if [[ -S "$HOME/.anycu/anycu.sock" ]]; then
    DOCTOR_OUT="$("$APP_DEST/Contents/MacOS/anycu" doctor 2>/dev/null || true)"
    if [[ "$DOCTOR_OUT" == *"(running)"* ]]; then
      echo "[anycu] Installed and running at $APP_DEST"
      exit 0
    fi
  fi
  sleep 0.2
done

echo "[anycu] Warning: $APP_DEST launched, but IPC socket was not reported running within 30s" >&2
exit 1

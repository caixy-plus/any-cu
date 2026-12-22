#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APP_DEST="${ANYCU_APP_DEST:-/Applications/anyCu.app}"
BUILD_UI=false
NOTARIZE=true
ALLOW_ADHOC=false
if [[ "${ANYCU_SKIP_NOTARIZE:-}" == "1" ]]; then
  NOTARIZE=false
fi

for arg in "$@"; do
  case "$arg" in
    --build-ui)
      BUILD_UI=true
      ;;
    --no-notarize)
      NOTARIZE=false
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=true
      ;;
    -h|--help)
      cat <<'EOF'
Usage: scripts/install-macos-app.sh [--build-ui] [--no-notarize] [--allow-adhoc]

Builds the release `anycu` binary, packages, Developer ID signs, Apple notarizes
and staples `/Applications/anyCu.app` (overridable via ANYCU_APP_DEST,
ANYCU_CODESIGN_IDENTITY, APPLE_KEYCHAIN_PROFILE, --no-notarize, or
--allow-adhoc for local throwaway builds only), stops any running background/GUI
`anycu` daemon, and launches the installed bundle.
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
      pnpm install --frozen-lockfile
    fi
    pnpm build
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
  codesign --force --deep --options runtime --timestamp --sign "$SIGN_ID" "$STAGED_APP"
  if [[ "$NOTARIZE" == "true" ]]; then
    NOTARY_CREDS=()
    if [[ -r "${APPLE_API_KEY:-}" && -n "${APPLE_API_KEY_ID:-}" && -n "${APPLE_API_ISSUER:-}" ]]; then
      NOTARY_CREDS=(--key "$APPLE_API_KEY" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER")
    else
      PROFILE="${APPLE_KEYCHAIN_PROFILE:-apple-notary}"
      NOTARY_CREDS=(--keychain-profile "$PROFILE")
      if [[ -n "${APPLE_KEYCHAIN:-}" ]]; then
        NOTARY_CREDS+=(--keychain "$APPLE_KEYCHAIN")
      fi
    fi

    echo "[anycu] Submitting $APP_NAME for Apple notarization..."
    NOTARY_ZIP="$STAGING_DIR/notarize.zip"
    NOTARY_JSON="$STAGING_DIR/notary.json"
    ditto -c -k --keepParent "$STAGED_APP" "$NOTARY_ZIP"
    xcrun notarytool submit "$NOTARY_ZIP" "${NOTARY_CREDS[@]}" \
      --wait --timeout 30m --output-format json > "$NOTARY_JSON"
    NOTARY_STATUS="$(plutil -extract status raw "$NOTARY_JSON" 2>/dev/null || true)"
    if [[ "$NOTARY_STATUS" != "Accepted" ]]; then
      SUBMISSION_ID="$(plutil -extract id raw "$NOTARY_JSON" 2>/dev/null || true)"
      echo "[anycu] Apple notarization failed: status=$NOTARY_STATUS id=$SUBMISSION_ID" >&2
      if [[ -n "$SUBMISSION_ID" ]]; then
        xcrun notarytool log "$SUBMISSION_ID" "${NOTARY_CREDS[@]}" >&2 || true
      fi
      exit 1
    fi
    echo "[anycu] Stapling & verifying Gatekeeper acceptance..."
    xcrun stapler staple "$STAGED_APP"
    xcrun stapler validate "$STAGED_APP"
    codesign --verify --deep --strict "$STAGED_APP"
    spctl --assess --type execute --verbose=4 "$STAGED_APP"
  else
    echo "[anycu] Skipping Apple notarization (--no-notarize / ANYCU_SKIP_NOTARIZE=1)"
  fi
else
  if [[ "$ALLOW_ADHOC" != "true" ]]; then
    echo "[anycu] Error: no Developer ID Application identity found. Refusing ad-hoc fallback to preserve macOS TCC permissions (pass --allow-adhoc only for throwaway local builds)." >&2
    exit 1
  fi
  echo "[anycu] Warning: no Developer ID Application identity found; falling back to ad-hoc signing (-) due to --allow-adhoc"
  codesign --force --deep --sign - "$STAGED_APP"
fi

if [[ "$ALLOW_ADHOC" != "true" && -d "$APP_DEST" ]]; then
  EXISTING_INFO="$(codesign -dvv "$APP_DEST" 2>&1 || true)"
  EXISTING_TEAM="$(printf '%s\n' "$EXISTING_INFO" | sed -n 's/^TeamIdentifier=//p' | head -n 1)"
  STAGED_INFO="$(codesign -dvv "$STAGED_APP" 2>&1 || true)"
  STAGED_ID="$(printf '%s\n' "$STAGED_INFO" | sed -n 's/^Identifier=//p' | head -n 1)"
  STAGED_TEAM="$(printf '%s\n' "$STAGED_INFO" | sed -n 's/^TeamIdentifier=//p' | head -n 1)"
  if [[ "$STAGED_ID" != "com.anycu.app" ]]; then
    echo "[anycu] Error: staged bundle identifier '$STAGED_ID' != 'com.anycu.app'; refusing overwrite." >&2
    exit 1
  fi
  if [[ -n "$EXISTING_TEAM" && "$EXISTING_TEAM" != "not set" && "$EXISTING_TEAM" != "$STAGED_TEAM" ]]; then
    echo "[anycu] Error: staged TeamIdentifier '$STAGED_TEAM' differs from installed '$EXISTING_TEAM'; refusing overwrite to preserve macOS TCC permissions." >&2
    exit 1
  fi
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

APP_DEST="${APP_DEST%/}"
if [[ -z "$APP_DEST" || "$APP_DEST" == "/" ]]; then
  echo "Refusing unsafe ANYCU_APP_DEST: '$APP_DEST'" >&2
  exit 1
fi

echo "[anycu] Installing bundle to $APP_DEST..."
mkdir -p "$(dirname "$APP_DEST")"
BACKUP_APP="${APP_DEST}.bak.$$"
rm -rf "$BACKUP_APP"
HAD_OLD_APP=false
if [[ -e "$APP_DEST" ]]; then
  mv "$APP_DEST" "$BACKUP_APP"
  HAD_OLD_APP=true
fi
if ! mv "$STAGED_APP" "$APP_DEST"; then
  if [[ "$HAD_OLD_APP" == "true" ]]; then
    mv "$BACKUP_APP" "$APP_DEST" || true
  fi
  echo "Failed to move staged bundle to $APP_DEST" >&2
  exit 1
fi
rm -rf "$BACKUP_APP"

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

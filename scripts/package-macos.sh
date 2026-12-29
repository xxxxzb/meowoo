#!/usr/bin/env bash
set -euo pipefail

# Build and package Meowoo as a native macOS .app bundle (`dist/Meowoo.app`),
# and by default install it into `/Applications/Meowoo.app` (or `~/Applications/Meowoo.app`).

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
# shellcheck source=scripts/cargo-worktree.sh
source "$ROOT_DIR/scripts/cargo-worktree.sh"
APP_NAME="Meowoo"
BIN_NAME="meowoo"
WINDOW_BIN_NAME="meowoo-window"
BUNDLE_ID="app.meowoo"
DIST_DIR="$ROOT_DIR/dist"
APP_BUNDLE="$DIST_DIR/${APP_NAME}.app"

PROFILE="release"
DO_INSTALL=1
INSTALL_DIR=""
DO_OPEN=0
DO_DMG=0
DO_ZIP=0
VERSION_OVERRIDE=""
ARCH_LABEL="arm64"
BUNDLE_CORE=1
trim_ws() {
  local v="$1"
  v="${v#"${v%%[![:space:]]*}"}"
  v="${v%"${v##*[![:space:]]}"}"
  printf '%s' "$v"
}

MEOWOO_CORE_BINARY_TRIMMED="$(trim_ws "${MEOWOO_CORE_BINARY:-}")"
MEOW_CORE_BINARY_TRIMMED="$(trim_ws "${MEOW_CORE_BINARY:-}")"
CORE_OVERRIDE="${MEOWOO_CORE_BINARY_TRIMMED:-${MEOW_CORE_BINARY_TRIMMED}}"
SIGN_ID="${MEOWOO_CODESIGN_IDENTITY:--}"

usage() {
  cat <<'EOF'
Usage: scripts/package-macos.sh [options]

Build Meowoo.app for Apple Silicon macOS (arm64), bundle the meow core binary and
app icon, ad-hoc sign it, and install to /Applications/Meowoo.app by default.

Options:
  --debug              Build debug binary instead of release (faster local iteration)
  --no-install         Only produce dist/Meowoo.app; do not install into Applications
  --install-dir <dir>  Install Meowoo.app into a custom directory
  --dmg                Also build a drag-to-Applications .dmg + .sha256 under dist/
  --zip                Also build a signed .zip archive + .sha256 under dist/
  --version <ver>      Override version label used in bundle & archive filenames
  --arch <arch>        Architecture label in archive filenames (only "arm64" is supported)
  --core <path>        Explicit path to the meow core binary to bundle
  --no-core            Skip bundling the meow core binary into Resources/core/meow
  --sign <identity>    codesign identity (default: "-", ad-hoc)
  --open               Launch Meowoo.app after packaging/installing
  -h, --help           Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --debug)
      PROFILE="debug"
      shift
      ;;
    --no-install)
      DO_INSTALL=0
      shift
      ;;
    --install-dir)
      [[ $# -ge 2 ]] || { echo "error: --install-dir requires a path" >&2; exit 2; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    --dmg)
      DO_DMG=1
      shift
      ;;
    --zip)
      DO_ZIP=1
      shift
      ;;
    --version)
      [[ $# -ge 2 ]] || { echo "error: --version requires a value" >&2; exit 2; }
      VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --arch)
      [[ $# -ge 2 ]] || { echo "error: --arch requires a value" >&2; exit 2; }
      ARCH_LABEL="$2"
      shift 2
      ;;
    --core)
      [[ $# -ge 2 ]] || { echo "error: --core requires a path" >&2; exit 2; }
      CORE_OVERRIDE="$2"
      shift 2
      ;;
    --no-core)
      BUNDLE_CORE=0
      shift
      ;;
    --sign)
      [[ $# -ge 2 ]] || { echo "error: --sign requires an identity" >&2; exit 2; }
      SIGN_ID="$2"
      shift 2
      ;;
    --open)
      DO_OPEN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: scripts/package-macos.sh only supports macOS" >&2
  exit 1
fi

HOST_ARCH="$(uname -m)"
if [[ "$HOST_ARCH" != "arm64" ]]; then
  echo "error: Meowoo only supports Apple Silicon macOS (arm64); Intel Mac (${HOST_ARCH}) is not supported" >&2
  exit 1
fi

if [[ "$ARCH_LABEL" != "arm64" ]]; then
  echo "error: unsupported --arch '${ARCH_LABEL}'; Meowoo only supports Apple Silicon (arm64)" >&2
  exit 2
fi

if [[ -z "${SDKROOT:-}" ]] && command -v xcrun >/dev/null 2>&1; then
  SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
  export SDKROOT
fi

if [[ -n "$VERSION_OVERRIDE" ]]; then
  APP_VERSION="${VERSION_OVERRIDE#v}"
else
  APP_VERSION="$(awk -F'"' '/^version[[:space:]]*=/{print $2; exit}' "$ROOT_DIR/Cargo.toml")"
  APP_VERSION="${APP_VERSION:-0.1.0}"
fi
BUILD_NUMBER="$APP_VERSION"
if git -C "$ROOT_DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  REV_COUNT="$(git -C "$ROOT_DIR" rev-list --count HEAD 2>/dev/null || true)"
  if [[ -n "$REV_COUNT" ]]; then
    BUILD_NUMBER="${APP_VERSION}.${REV_COUNT}"
  fi
fi

CORE_BIN=""
if [[ "$BUNDLE_CORE" -eq 1 ]]; then
  if [[ -n "$CORE_OVERRIDE" ]]; then
    CORE_BIN="$CORE_OVERRIDE"
  else
    for candidate in \
      "$ROOT_DIR/../meow-rs/target/release/meow" \
      "/opt/homebrew/bin/meow" \
      "/usr/local/bin/meow" \
      "$(command -v meow 2>/dev/null || true)"
    do
      if [[ -n "$candidate" && -f "$candidate" ]]; then
        CORE_BIN="$candidate"
        break
      fi
    done
  fi
  if [[ -z "$CORE_BIN" || ! -f "$CORE_BIN" ]]; then
    echo "error: meow core binary not found; pass --core <path> or --no-core" >&2
    exit 1
  fi
  if command -v lipo >/dev/null 2>&1; then
    CORE_ARCHS="$(lipo -archs "$CORE_BIN" 2>/dev/null || true)"
    if [[ -n "$CORE_ARCHS" && " ${CORE_ARCHS} " != *" arm64 "* ]]; then
      echo "error: meow core binary at ${CORE_BIN} has archs '${CORE_ARCHS}', expected arm64" >&2
      exit 1
    fi
  fi
  CORE_VER="$("$CORE_BIN" -v 2>/dev/null | head -n 1 || echo "unknown")"
fi

echo "==> Building ${BIN_NAME}, ${WINDOW_BIN_NAME}, and meowoo-helper (${PROFILE})..."
if [[ "$PROFILE" == "release" ]]; then
  cargo build --locked --manifest-path "$ROOT_DIR/Cargo.toml" --release -p "$BIN_NAME" -p "$WINDOW_BIN_NAME" -p meowoo-helper
  BIN_PATH="$ROOT_DIR/target/release/$BIN_NAME"
  WINDOW_BIN_PATH="$ROOT_DIR/target/release/$WINDOW_BIN_NAME"
  HELPER_BIN_PATH="$ROOT_DIR/target/release/meowoo-helper"
else
  cargo build --locked --manifest-path "$ROOT_DIR/Cargo.toml" -p "$BIN_NAME" -p "$WINDOW_BIN_NAME" -p meowoo-helper
  BIN_PATH="$ROOT_DIR/target/debug/$BIN_NAME"
  WINDOW_BIN_PATH="$ROOT_DIR/target/debug/$WINDOW_BIN_NAME"
  HELPER_BIN_PATH="$ROOT_DIR/target/debug/meowoo-helper"
fi

if [[ ! -x "$BIN_PATH" ]]; then
  echo "error: built binary missing at $BIN_PATH" >&2
  exit 1
fi
if [[ ! -x "$WINDOW_BIN_PATH" ]]; then
  echo "error: built window binary missing at $WINDOW_BIN_PATH" >&2
  exit 1
fi
if [[ ! -x "$HELPER_BIN_PATH" ]]; then
  echo "error: built helper binary missing at $HELPER_BIN_PATH" >&2
  exit 1
fi

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/meowoo-package.XXXXXX")"
cleanup() {
  rm -rf "$WORK_TMP"
}
trap cleanup EXIT

echo "==> Preparing macOS app icon (AppIcon.icns)..."
ICON_SOURCE_PNG="$ROOT_DIR/docs/screenshots/app-icon.png"
MASTER_PNG="$WORK_TMP/icon-1024.png"
ICONSET_DIR="$WORK_TMP/AppIcon.iconset"
ICNS_PATH="$WORK_TMP/AppIcon.icns"
mkdir -p "$ICONSET_DIR"
if [[ -f "$ICON_SOURCE_PNG" ]]; then
  cp "$ICON_SOURCE_PNG" "$MASTER_PNG"
else
  swift "$ROOT_DIR/scripts/render-icon.swift" "$MASTER_PNG"
fi

for spec in \
  "16 icon_16x16.png" \
  "32 icon_16x16@2x.png" \
  "32 icon_32x32.png" \
  "64 icon_32x32@2x.png" \
  "128 icon_128x128.png" \
  "256 icon_128x128@2x.png" \
  "256 icon_256x256.png" \
  "512 icon_256x256@2x.png" \
  "512 icon_512x512.png" \
  "1024 icon_512x512@2x.png"
do
  sz="${spec%% *}"
  name="${spec#* }"
  sips -z "$sz" "$sz" "$MASTER_PNG" --out "$ICONSET_DIR/$name" >/dev/null
done
iconutil -c icns "$ICONSET_DIR" -o "$ICNS_PATH"

echo "==> Assembling ${APP_BUNDLE}..."
STAGE_APP="$WORK_TMP/${APP_NAME}.app"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"
cp "$BIN_PATH" "$STAGE_APP/Contents/MacOS/$BIN_NAME"
chmod 0755 "$STAGE_APP/Contents/MacOS/$BIN_NAME"
cp "$WINDOW_BIN_PATH" "$STAGE_APP/Contents/MacOS/$WINDOW_BIN_NAME"
chmod 0755 "$STAGE_APP/Contents/MacOS/$WINDOW_BIN_NAME"
LOGIN_SRC="$ROOT_DIR/crates/meowoo-platform/macos"
LOGIN_DIR="$STAGE_APP/Contents/Library/LaunchAgents"
mkdir -p "$LOGIN_DIR"
cp "$LOGIN_SRC/$BUNDLE_ID.login.plist" "$LOGIN_DIR/"
plutil -lint "$LOGIN_DIR/$BUNDLE_ID.login.plist" >/dev/null
xcrun swiftc -target arm64-apple-macos13.0 -Osize -parse-as-library -module-name MeowooLogin \
  "$LOGIN_SRC/MeowooLogin.swift" -o "$STAGE_APP/Contents/MacOS/meowoo-login"
xcrun swiftc -target arm64-apple-macos13.0 -Osize -parse-as-library -module-name MeowooLauncher \
  "$LOGIN_SRC/MeowooLauncher.swift" -o "$STAGE_APP/Contents/MacOS/meowoo-launcher"
cp "$ICNS_PATH" "$STAGE_APP/Contents/Resources/AppIcon.icns"
cp "$ROOT_DIR/LICENSE" "$STAGE_APP/Contents/Resources/LICENSE"
printf 'APPL????' > "$STAGE_APP/Contents/PkgInfo"

mkdir -p "$STAGE_APP/Contents/Resources/helper"
cp -L "$HELPER_BIN_PATH" "$STAGE_APP/Contents/Resources/helper/meowoo-helper"
chmod 0755 "$STAGE_APP/Contents/Resources/helper/meowoo-helper"

if [[ "$BUNDLE_CORE" -eq 1 ]]; then
  mkdir -p "$STAGE_APP/Contents/Resources/core"
  cp -L "$CORE_BIN" "$STAGE_APP/Contents/Resources/core/meow"
  chmod 0755 "$STAGE_APP/Contents/Resources/core/meow"
fi

cat > "$STAGE_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>${BIN_NAME}</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${APP_VERSION}</string>
  <key>CFBundleSignature</key>
  <string>????</string>
  <key>CFBundleVersion</key>
  <string>${BUILD_NUMBER}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSPrincipalClass</key>
  <string>NSApplication</string>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
EOF

/usr/bin/plutil -lint "$STAGE_APP/Contents/Info.plist" >/dev/null

echo "==> Code signing (${SIGN_ID})..."
codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/MacOS/$WINDOW_BIN_NAME"
codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/MacOS/meowoo-login"
codesign --force --sign "$SIGN_ID" --identifier "$BUNDLE_ID.login" "$STAGE_APP/Contents/MacOS/meowoo-launcher"
codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/Resources/helper/meowoo-helper"
if [[ "$BUNDLE_CORE" -eq 1 ]]; then
  codesign --force --sign "$SIGN_ID" "$STAGE_APP/Contents/Resources/core/meow"
fi
codesign --force --sign "$SIGN_ID" "$STAGE_APP"
codesign --verify --deep --strict "$STAGE_APP"

mkdir -p "$DIST_DIR"
rm -rf "$APP_BUNDLE"
ditto "$STAGE_APP" "$APP_BUNDLE"

ARTIFACT_STEM="${APP_NAME}-${APP_VERSION}-macos-${ARCH_LABEL}"
DMG_PATH=""
ZIP_PATH=""

if [[ "$DO_DMG" -eq 1 ]]; then
  DMG_STAGE="$WORK_TMP/dmg-root"
  mkdir -p "$DMG_STAGE"
  ditto "$APP_BUNDLE" "$DMG_STAGE/${APP_NAME}.app"
  ln -s /Applications "$DMG_STAGE/Applications"
  DMG_PATH="$DIST_DIR/${ARTIFACT_STEM}.dmg"
  rm -f "$DMG_PATH" "${DMG_PATH}.sha256"
  echo "==> Creating DMG (${DMG_PATH})..."
  hdiutil create \
    -volname "$APP_NAME" \
    -srcfolder "$DMG_STAGE" \
    -ov \
    -format UDZO \
    "$DMG_PATH" >/dev/null
  (cd "$DIST_DIR" && shasum -a 256 "$(basename "$DMG_PATH")" > "$(basename "$DMG_PATH").sha256")
fi

if [[ "$DO_ZIP" -eq 1 ]]; then
  ZIP_PATH="$DIST_DIR/${ARTIFACT_STEM}.zip"
  rm -f "$ZIP_PATH" "${ZIP_PATH}.sha256"
  echo "==> Creating ZIP (${ZIP_PATH})..."
  ditto -c -k --sequesterRsrc --keepParent "$APP_BUNDLE" "$ZIP_PATH"
  (cd "$DIST_DIR" && shasum -a 256 "$(basename "$ZIP_PATH")" > "$(basename "$ZIP_PATH").sha256")
fi

FINAL_APP="$APP_BUNDLE"
if [[ "$DO_INSTALL" -eq 1 ]]; then
  if [[ -z "$INSTALL_DIR" ]]; then
    if [[ -w "/Applications" ]]; then
      INSTALL_DIR="/Applications"
    else
      INSTALL_DIR="$HOME/Applications"
    fi
  fi
  mkdir -p "$INSTALL_DIR"
  TARGET_APP="$INSTALL_DIR/${APP_NAME}.app"

  # Ask an already-running Meowoo.app to quit cleanly so system proxy, core, and meowoo-window tear down properly.
  if pgrep -f "/${APP_NAME}.app/Contents/MacOS/(${BIN_NAME}|${WINDOW_BIN_NAME})$" >/dev/null 2>&1; then
    echo "==> Quitting running ${APP_NAME}.app before replacing..."
    pkill -TERM -f "/${APP_NAME}.app/Contents/MacOS/${BIN_NAME}$" >/dev/null 2>&1 || true
    for _ in 1 2 3 4 5 6 7 8; do
      if ! pgrep -f "/${APP_NAME}.app/Contents/MacOS/(${BIN_NAME}|${WINDOW_BIN_NAME})$" >/dev/null 2>&1; then
        break
      fi
      sleep 0.5
    done
  fi

  echo "==> Installing to ${TARGET_APP}..."
  rm -rf "$TARGET_APP"
  ditto "$APP_BUNDLE" "$TARGET_APP"
  touch "$TARGET_APP"
  FINAL_APP="$TARGET_APP"
fi

echo ""
echo "Done!"
echo "  App:     ${FINAL_APP}"
echo "  Dist:    ${APP_BUNDLE}"
[[ -n "$DMG_PATH" ]] && echo "  DMG:     ${DMG_PATH}"
[[ -n "$ZIP_PATH" ]] && echo "  ZIP:     ${ZIP_PATH}"
echo "  Version: ${APP_VERSION} (${BUILD_NUMBER}, ${PROFILE})"
if [[ "$BUNDLE_CORE" -eq 1 ]]; then
  echo "  Core:    ${CORE_VER} (from ${CORE_BIN})"
else
  echo "  Core:    not bundled"
fi

if [[ "$DO_OPEN" -eq 1 ]]; then
  echo "==> Launching ${FINAL_APP}..."
  open "$FINAL_APP"
fi

#!/bin/zsh
# Builds stems-app/dist/AZ Stem.app from the release binary.
# Usage: source stems-app/build-env.sh && stems-app/bundle-app.sh
#
# Contents: Contents/MacOS/azstems (+ link to mlx.metallib), Contents/Resources/mlx.metallib
# (the MLX kernels used at build time), the f16 models, optionally the deck module set (MODS),
# Info.plist. Ad hoc signature by default: the app runs on the Mac that built it.
set -e
: "${STEMS_APP:?first: source stems-app/build-env.sh}"
(cd "$STEMS_APP" && cargo build --release -p azstems)
TARGET="${CARGO_TARGET_DIR:-$STEMS_APP/target}"

APP="$STEMS_APP/dist/AZ Stem.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$TARGET/release/azstems" "$APP/Contents/MacOS/azstems"
cp "$MLX_SHIM_METALLIB" "$APP/Contents/Resources/mlx.metallib"
ln -s ../Resources/mlx.metallib "$APP/Contents/MacOS/mlx.metallib"
cp "$STEMS_APP/resources/AZStem.icns" "$APP/Contents/Resources/AZStem.icns"

# Optional: the AZ-MODS set the app copies to <stick>/MODS (see README, "Deck module set").
if [ -f "$STEMS_APP/resources/MODS/azstem.so" ]; then
  cp -R "$STEMS_APP/resources/MODS" "$APP/Contents/Resources/MODS"
else
  echo "note: no resources/MODS: the app will copy stems only, not the deck module"
fi

# f16 models (fast: htdemucs 80 MB; quality: stemd_roformer 238 MB), same stems as f32.
# Made by: python3 stems-app/tools/models_f16.py <folder with Stemd's .safetensors>
M16="${AZSTEM_MODELS:-$STEMS_APP/models}"
[ -f "$M16/htdemucs.safetensors" ] || { echo "missing $M16/htdemucs.safetensors (see README, Models)"; exit 1; }
mkdir -p "$APP/Contents/Resources/models"
cp "$M16/htdemucs.safetensors" "$APP/Contents/Resources/models/"
[ -f "$M16/stemd_roformer.safetensors" ] && cp "$M16/stemd_roformer.safetensors" "$APP/Contents/Resources/models/" \
  || echo "note: no stemd_roformer.safetensors: the Quality profile will not work"
# Neural Engine model, made by stems-app/tools/ane_model.py; without it the app hides the Neural button
[ -d "$M16/htdemucs_ane.mlmodelc" ] && cp -R "$M16/htdemucs_ane.mlmodelc" "$APP/Contents/Resources/models/" \
  || echo "note: no htdemucs_ane.mlmodelc: no Neural profile"

VER=$(grep -m1 '^version' "$STEMS_APP/Cargo.toml" | cut -d'"' -f2)
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>AZ Stem</string>
  <key>CFBundleDisplayName</key><string>AZ Stem</string>
  <key>CFBundleIdentifier</key><string>local.xdj-az.azstem</string>
  <key>CFBundleExecutable</key><string>azstems</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VER</string>
  <key>CFBundleVersion</key><string>$VER</string>
  <key>CFBundleIconFile</key><string>AZStem</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
EOF
# Set AZSTEM_SIGN_ID to a code signing identity in your keychain to keep macOS from asking for
# the removable volume permission again after every build. Default: ad hoc.
codesign --force --deep -s "${AZSTEM_SIGN_ID:--}" "$APP"
# macOS caches the icon and Info.plist of earlier registrations: refresh and re-register.
touch "$APP" "$APP/Contents/Info.plist"
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f -R "$APP" || true
du -sh "$APP"
echo "ready: $APP"

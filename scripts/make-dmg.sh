#!/usr/bin/env bash
# Builds MNS.app from the release binary and packages it into a .dmg.
#
#   ./scripts/make-dmg.sh                  # ad-hoc signature, runs on this Mac
#   CODESIGN_ID="Developer ID Application: Name (TEAMID)" ./scripts/make-dmg.sh
#
# Ad-hoc signing is enough for local use and for handing the DMG to another Mac
# on the same team (they clear the quarantine flag once). Distributing outside
# the team requires a Developer ID plus notarisation — see docs/gui-release.md.
#
# The bundle ships all five executables, at the same version:
#   Contents/MacOS/mns-gui     desktop shell
#   Contents/MacOS/mns         CLI, the one an agent must call
#   Contents/MacOS/mns-help    standalone help viewer (tray menu opens it)
#   Contents/MacOS/mns-butler  butler CLI (audit: why did it speak today?)
#   Contents/MacOS/mns-butlerd butler daemon (keeps deciding after the window closes)
# Agents resolve the CLI from the installed app, never from a guessable path
# such as ~/mns or a stale copy on PATH. $HOME/QuickBins/mns has already drifted
# to 0.7.0 while the app was 0.8.0, so a PATH lookup is not a trustworthy
# version check; the bundle path below always matches the shipped GUI.
#
# Output:
#   target/dist/MNS.app
#   target/dist/MNS-<version>-<arch>.dmg

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

APP_NAME="MNS"
EXECUTABLE="mns-gui"
CLI="mns"
HELP="mns-help"
BUTLER="mns-butler"
BUTLERD="mns-butlerd"
BUNDLE_ID="${BUNDLE_ID:-com.sopaco.mns}"
VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' Cargo.toml | head -1)"
DIST="$ROOT/target/dist"

# 打包用 `release-package` 档：与 release 同优化，但保留调试映射（debug=1,
# strip=none），dsymutil 才能抽出 dSYM。最终二进制在拷贝进 .app 之后手工
# strip——`[profile.release] strip = true` 会把调试映射一起删掉，那样就再也
# 生成不出 dSYM 了（实测 dsymutil 会报 "no debug symbols in executable"）。
PROFILE="release-package"
PROFILE_DIR="release-package"

# Apple spells the architecture arm64, Rust spells it aarch64. The DMG name
# should use Apple's spelling so users know which build they downloaded.
arch_name() {
    case "$1" in
        aarch64*) echo "arm64" ;;
        x86_64*) echo "x86_64" ;;
        *) echo "$1" ;;
    esac
}

if [[ -n "${TARGET:-}" ]]; then
    ARCH="$(arch_name "${TARGET%%-apple-*}")"
else
    ARCH="$(arch_name "$(uname -m)")"
fi

APP="$DIST/$APP_NAME.app"
DMG="$DIST/$APP_NAME-$VERSION-$ARCH.dmg"

if [[ -z "$VERSION" ]]; then
    echo "cannot read version from Cargo.toml" >&2
    exit 1
fi

if [[ -n "${TARGET:-}" ]]; then
    echo "==> building $EXECUTABLE $VERSION ($ARCH, $PROFILE, $TARGET)"
    cargo build --profile "$PROFILE" --features gui --bin "$EXECUTABLE" --target "$TARGET"
    BIN="$ROOT/target/$TARGET/$PROFILE_DIR/$EXECUTABLE"
    echo "==> building $CLI $VERSION ($ARCH, $PROFILE, $TARGET)"
    cargo build --profile "$PROFILE" --bin "$CLI" --target "$TARGET"
    CLI_BIN="$ROOT/target/$TARGET/$PROFILE_DIR/$CLI"
    echo "==> building $HELP $VERSION ($ARCH, $PROFILE, $TARGET)"
    cargo build --profile "$PROFILE" --features gui --bin "$HELP" --target "$TARGET"
    HELP_BIN="$ROOT/target/$TARGET/$PROFILE_DIR/$HELP"
    echo "==> building $BUTLER $VERSION ($ARCH, $PROFILE, $TARGET)"
    cargo build --profile "$PROFILE" --bin "$BUTLER" --target "$TARGET"
    BUTLER_BIN="$ROOT/target/$TARGET/$PROFILE_DIR/$BUTLER"
    echo "==> building $BUTLERD $VERSION ($ARCH, $PROFILE, $TARGET)"
    cargo build --profile "$PROFILE" --features agent --bin "$BUTLERD" --target "$TARGET"
    BUTLERD_BIN="$ROOT/target/$TARGET/$PROFILE_DIR/$BUTLERD"
else
    echo "==> building $EXECUTABLE $VERSION ($ARCH, $PROFILE)"
    cargo build --profile "$PROFILE" --features gui --bin "$EXECUTABLE"
    BIN="$ROOT/target/$PROFILE_DIR/$EXECUTABLE"
    echo "==> building $CLI $VERSION ($ARCH, $PROFILE)"
    cargo build --profile "$PROFILE" --bin "$CLI"
    CLI_BIN="$ROOT/target/$PROFILE_DIR/$CLI"
    echo "==> building $HELP $VERSION ($ARCH, $PROFILE)"
    cargo build --profile "$PROFILE" --features gui --bin "$HELP"
    HELP_BIN="$ROOT/target/$PROFILE_DIR/$HELP"
    echo "==> building $BUTLER $VERSION ($ARCH, $PROFILE)"
    cargo build --profile "$PROFILE" --bin "$BUTLER"
    BUTLER_BIN="$ROOT/target/$PROFILE_DIR/$BUTLER"
    echo "==> building $BUTLERD $VERSION ($ARCH, $PROFILE)"
    cargo build --profile "$PROFILE" --features agent --bin "$BUTLERD"
    BUTLERD_BIN="$ROOT/target/$PROFILE_DIR/$BUTLERD"
fi

for artifact in "$BIN" "$CLI_BIN" "$HELP_BIN" "$BUTLER_BIN" "$BUTLERD_BIN"; do
    if [[ ! -x "$artifact" ]]; then
        echo "missing build artifact: $artifact" >&2
        exit 1
    fi
done

# The CLI is built with default features on purpose: it ships the same code as
# a standalone `cargo build --release --bin mns`, not a GUI-linked copy. The one
# difference is the final size pass: the bundled copy is stripped by hand so the
# dSYM above still matches it (Cargo's link-time strip would delete the debug
# map first). That costs one extra lib compile per packaging run.
#
# A cross-compiled CLI cannot be executed here, so the version gate only runs
# when the artifact matches the host architecture.
HOST_ARCH="$(arch_name "$(uname -m)")"
if [[ "$ARCH" == "$HOST_ARCH" ]]; then
    CLI_VERSION="$("$CLI_BIN" --version 2>/dev/null | head -1)"
    if [[ "$CLI_VERSION" != *"$VERSION"* ]]; then
        echo "CLI version mismatch: expected $VERSION, got '$CLI_VERSION'" >&2
        exit 1
    fi
else
    echo "==> skipping CLI version gate ($ARCH build on $HOST_ARCH host)"
fi

# dSYM 归档：和 DMG 同版本留档，**不放进包内**（调试资料不该给用户）。
#
# macOS 的崩溃报告（.ips）只带地址，靠 dSYM 才能还原函数名与行号；而发布
# 二进制在下面会被 strip，符号表不再可用。所以必须在 strip 之前抽取。
# 失败只警告：没有 dSYM 的版本照样能跑，只是崩溃栈只剩地址，发版不该被
# 调试资料挡住。
DSYM_DIR="$DIST/dSYM/$VERSION"
echo "==> 归档 dSYM（${DSYM_DIR}）"
mkdir -p "$DSYM_DIR"
for artifact in "$BIN" "$CLI_BIN" "$HELP_BIN" "$BUTLER_BIN" "$BUTLERD_BIN"; do
    name="$(basename "$artifact")"
    if dsymutil "$artifact" -o "$DSYM_DIR/$name.dSYM"; then
        echo "    ✓ $name.dSYM"
    else
        rm -rf "$DSYM_DIR/$name.dSYM"
        echo "    ⚠️  $name 的 dSYM 抽取失败：该版本崩溃栈只能看地址" >&2
    fi
done

# The deployment target actually baked into the binary is the only honest
# source for LSMinimumSystemVersion; a lower value crashes on launch, a higher
# one needlessly locks old Macs out.
MIN_MACOS="$(otool -l "$BIN" | awk '/LC_BUILD_VERSION/{found=1} found&&/minos/{print $2; exit}')"
MIN_MACOS="${MIN_MACOS:-12.0}"

echo "==> assembling $APP_NAME.app (min macOS $MIN_MACOS)"
rm -rf "$APP" "$DIST/dmg-root"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/$EXECUTABLE"
# The CLI lives next to the GUI so the installed path is stable and short:
#   /Applications/MNS.app/Contents/MacOS/mns
# Contents/MacOS is the one place macOS expects extra executables in a bundle,
# and it means agents never have to guess a home-directory path or trust PATH.
cp "$CLI_BIN" "$APP/Contents/MacOS/$CLI"
# Help viewer + its runtime screenshots. Screenshots go to Contents/Resources:
# Contents/MacOS must contain only Mach-O executables, otherwise codesign sees
# each PNG as an unsigned nested code object and `--verify --strict` fails.
cp "$HELP_BIN" "$APP/Contents/MacOS/$HELP"
# 管家：CLI 用于终端复算「今天为什么说话」，守护进程由 GUI 启动并常驻。
cp "$BUTLER_BIN" "$APP/Contents/MacOS/$BUTLER"
cp "$BUTLERD_BIN" "$APP/Contents/MacOS/$BUTLERD"
if [[ -d "$ROOT/help/images" ]]; then
    mkdir -p "$APP/Contents/Resources/help"
    cp -R "$ROOT/help/images" "$APP/Contents/Resources/help/images"
fi
cp "$ROOT/assets/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleExecutable</key>
    <string>$EXECUTABLE</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>MNS 投资助手</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.finance</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>© 2026 Sopaco. MIT licensed.</string>
</dict>
</plist>
PLIST

# 最终裁剪：打包档为了 dSYM 保留了调试映射，体积与未优化时接近；符号已经
# 抽成 dSYM，这里才删。`strip` 不改 LC_UUID，所以 dSYM 仍与发布二进制对应。
# 失败只警告：没裁剪的二进制更大但功能相同，不该挡住发版。
for artifact in "$EXECUTABLE" "$CLI" "$HELP" "$BUTLER" "$BUTLERD"; do
    strip "$APP/Contents/MacOS/$artifact" \
        || echo "⚠️  strip 失败（${artifact}）：产物偏大但可用" >&2
done

# Signing identity: ad-hoc by default. Hardened runtime is only meaningful with
# a real certificate, so it is enabled together with Developer ID.
#
# The embedded CLI is signed explicitly BEFORE the bundle. Signing a bundle does
# not reliably seal an extra Mach-O that is not the main executable, and a
# helper with a stale or absent signature fails Gatekeeper on a copied DMG.
if [[ -n "${CODESIGN_ID:-}" ]]; then
    echo "==> signing with $CODESIGN_ID"
    for helper in "$CLI" "$BUTLER" "$BUTLERD"; do
        codesign --force --options runtime --timestamp \
            --sign "$CODESIGN_ID" "$APP/Contents/MacOS/$helper"
    done
    codesign --force --options runtime --timestamp \
        --sign "$CODESIGN_ID" "$APP"
else
    echo "==> signing ad-hoc (local use)"
    for helper in "$CLI" "$BUTLER" "$BUTLERD"; do
        codesign --force --sign - "$APP/Contents/MacOS/$helper"
    done
    codesign --force --sign - "$APP"
fi
codesign --verify --strict --verbose=2 "$APP"

echo "==> building $DMG"
ROOT_STAGE="$DIST/dmg-root"
mkdir -p "$ROOT_STAGE"
cp -R "$APP" "$ROOT_STAGE/"
ln -s /Applications "$ROOT_STAGE/Applications"
rm -f "$DMG"
hdiutil create \
    -volname "$APP_NAME" \
    -srcfolder "$ROOT_STAGE" \
    -fs HFS+ \
    -format UDZO \
    -imagekey zlib-level=9 \
    -ov \
    "$DMG" >/dev/null

rm -rf "$ROOT_STAGE"

SIZE="$(du -h "$DMG" | cut -f1 | tr -d ' ')"
echo
echo "✅ $DMG"
echo "   $SIZE · $(shasum -a 256 "$DMG" | cut -d' ' -f1 | cut -c1-16)…"
echo
echo "   GUI  $APP/Contents/MacOS/$EXECUTABLE"
echo "   CLI  $APP/Contents/MacOS/$CLI  (${CLI_VERSION:-not executable on this host})"
echo "   管家 $APP/Contents/MacOS/$BUTLER / $BUTLERD"
echo "   装到 /Applications 后，agent 应调用："
echo "   /Applications/$APP_NAME.app/Contents/MacOS/$CLI"

#!/bin/bash
# 在 macOS 上构建 SXDffle iOS（未签名 IPA）。
# 用法：bash ios/scripts/build_ios.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IOS_DIR="$ROOT/ios"
RUST_DIR="$ROOT/sxdffle-ios"

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
if ! command -v xcodegen >/dev/null 2>&1; then
  echo "xcodegen not found (brew install xcodegen)" >&2
  exit 1
fi

# 注意：macOS Intel runner 上 Homebrew 装了 rustc/cargo（1.98.0），会遮蔽 rustup 管理的工具链，
# 直接用 `cargo` 会找不到 aarch64-apple-ios 的 core。统一用 `rustup run stable` 走正确的工具链。
RUSTUP_BIN="$(command -v rustup || true)"
if [ -z "$RUSTUP_BIN" ] && [ -x "$HOME/.cargo/bin/rustup" ]; then RUSTUP_BIN="$HOME/.cargo/bin/rustup"; fi
if [ -z "$RUSTUP_BIN" ]; then echo "rustup not found" >&2; exit 1; fi
echo "rustup: $RUSTUP_BIN"

"$RUSTUP_BIN" target add --toolchain stable aarch64-apple-ios
"$RUSTUP_BIN" run stable rustc --version
SYSROOT="$("$RUSTUP_BIN" run stable rustc --print sysroot)"
echo "sysroot: $SYSROOT"
ls "$SYSROOT/lib/rustlib" || true
"$RUSTUP_BIN" toolchain list || true

echo "==> cargo build (aarch64-apple-ios, release)"
cd "$RUST_DIR"
"$RUSTUP_BIN" run stable cargo build --release --target aarch64-apple-ios

mkdir -p "$IOS_DIR/RustLibs"
cp "target/aarch64-apple-ios/release/libsxdffle_ios.a" "$IOS_DIR/RustLibs/"

echo "==> xcodegen generate"
cd "$IOS_DIR"
xcodegen generate

echo "==> xcodebuild archive (unsigned)"
xcodebuild -project SXDffle.xcodeproj -scheme SXDffle -configuration Release \
  -sdk iphoneos -destination "generic/platform=iOS" \
  -archivePath build/SXDffle.xcarchive archive \
  CODE_SIGNING_ALLOWED=NO CODE_SIGN_IDENTITY="" CODE_SIGNING_REQUIRED=NO DEVELOPMENT_TEAM="" \
  STRIP_INSTALLED_PRODUCT=NO DEPLOYMENT_POSTPROCESSING=NO

echo "==> package unsigned IPA"
rm -rf Payload SXDffle-unsigned.ipa
mkdir -p Payload
cp -R build/SXDffle.xcarchive/Products/Applications/SXDffle.app Payload/
if [ ! -f Payload/SXDffle.app/sxdffle_inject.js ] || [ ! -f Payload/SXDffle.app/sxdffle_flash_spoof.js ]; then
  echo "ERROR: JS 资源未打进 app bundle" >&2
  ls -l Payload/SXDffle.app >&2
  exit 1
fi
zip -qry SXDffle-unsigned.ipa Payload
echo "IPA: $IOS_DIR/SXDffle-unsigned.ipa"

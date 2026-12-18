#!/bin/bash
# 在 macOS 上构建 SXDffle iOS（未签名 IPA）。
# 用法：bash ios/scripts/build_ios.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IOS_DIR="$ROOT/ios"
RUST_DIR="$ROOT/sxdffle-ios"

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo not found (install Rust: https://rustup.rs)" >&2
  exit 1
fi
if ! command -v xcodegen >/dev/null 2>&1; then
  echo "xcodegen not found (brew install xcodegen)" >&2
  exit 1
fi

rustup +stable target add aarch64-apple-ios
rustup +stable target list --installed
echo "rustc: $(rustc +stable --version)"
echo "sysroot: $(rustc +stable --print sysroot)"
echo "toolchains: $(rustup toolchain list | tr '\n' ' ')"
ls "$(rustc +stable --print sysroot)/lib/rustlib/" || true

echo "==> cargo build (aarch64-apple-ios, release)"
cd "$RUST_DIR"
cargo +stable build --release --target aarch64-apple-ios

mkdir -p "$IOS_DIR/RustLibs"
cp "target/aarch64-apple-ios/release/libsxdffle_ios.a" "$IOS_DIR/RustLibs/"

echo "==> xcodegen generate"
cd "$IOS_DIR"
xcodegen generate

echo "==> xcodebuild archive (unsigned)"
xcodebuild -project SXDffle.xcodeproj -scheme SXDffle -configuration Release \
  -sdk iphoneos -destination "generic/platform=iOS" \
  -archivePath build/SXDffle.xcarchive archive \
  CODE_SIGNING_ALLOWED=NO CODE_SIGN_IDENTITY="" CODE_SIGNING_REQUIRED=NO DEVELOPMENT_TEAM=""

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

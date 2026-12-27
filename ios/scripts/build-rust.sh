#!/bin/sh
# Builds the app's Rust library for the platform Xcode is building. Run as a
# pre-build script phase; also works standalone.
set -eu

cd "$(dirname "$0")/../.."

case "${PLATFORM_NAME:-iphoneos}" in
  iphonesimulator) target=aarch64-apple-ios-sim ;;
  *) target=aarch64-apple-ios ;;
esac

# Xcode exports SDKROOT and friends for the iOS SDK, which confuses cargo's own
# toolchain discovery and build scripts, so start from a clean environment.
# GitHub's macOS runners have Homebrew's rustup, which is keg-only.
env -i \
  HOME="$HOME" \
  PATH="$HOME/.cargo/bin:/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:/usr/bin:/bin" \
  IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-26.0}" \
  cargo build --locked --release -p tether-ios --lib --target "$target"

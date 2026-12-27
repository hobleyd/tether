#!/bin/sh
# Builds Tether.app, which has the terminal client inside to run this Mac's
# daemon. Needs Rust and Xcode's command line tools.
#
#   mac/build-app.sh [--install] [directory]
#
# The app goes to the directory, by default target/app. --install puts it in
# /Applications instead.
#
# TARGETS   Rust targets to build and join, by default only this Mac's.
# IDENTITY  Signing identity. The default is an ad-hoc signature, which only
#           runs without a warning on the Mac that made it.
set -eu
cd "$(dirname "$0")/.."

install=
if [ "${1:-}" = --install ]; then
  install=1
  shift
fi
out=${1:-target/app}
[ -z "$install" ] || out=target/app
app=$out/Tether.app
targets=${TARGETS:-$(rustc -vV | sed -n 's/^host: //p')}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
export MACOSX_DEPLOYMENT_TARGET=14.0

set --
for t in $targets; do
  cargo build --locked --release --target "$t" -p tether -p tether-mac
  set -- "$@" "$t"
done

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources"
join() { # <binary> <destination>
  name=$1 dest=$2 files=
  for t in $targets; do files="$files target/$t/release/$name"; done
  # shellcheck disable=SC2086 # Target names have no spaces.
  lipo -create -output "$dest" $files
}
join tether-mac "$app/Contents/MacOS/Tether"
# Not beside the app's own program: names there differ only in case.
join tether "$app/Contents/Helpers/tether"
sed "s/@VERSION@/$version/" mac/Info.plist > "$app/Contents/Info.plist"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/Tether.iconset"
for s in 16 32 128 256 512; do
  sips -z $s $s mac/icon-1024.png --out "$work/Tether.iconset/icon_${s}x$s.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) mac/icon-1024.png --out "$work/Tether.iconset/icon_${s}x$s@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/Tether.icns" "$work/Tether.iconset"

codesign --force --options runtime --sign "${IDENTITY:--}" "$app/Contents/Helpers/tether"
codesign --force --options runtime --sign "${IDENTITY:--}" "$app"
codesign --verify --strict --deep "$app"

if [ -n "$install" ]; then
  # Beside the old one first, so that a failed copy leaves that in place.
  new=/Applications/.Tether.app.new
  rm -rf "$new"
  ditto "$app" "$new"
  rm -rf /Applications/Tether.app
  mv "$new" /Applications/Tether.app
  app=/Applications/Tether.app
fi
echo "$app"

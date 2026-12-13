#!/usr/bin/env bash
# Builds the app bundle (target/release/bundle/macos/Hyperbeam Share.app): the app, the three tools beside it in
# Contents/MacOS (where it looks for them), the icon and Info.plist from app/macos, the third-party notices and license
# texts in Contents/Resources, every executable signed with the hardened runtime. The release workflow runs this, and so should anyone rebuilding a release, so both use exactly the
# same steps.
#
# Paths are remapped so the binary doesn't record where it was built: the checkout becomes /build and the cargo home
# (where crate sources live) becomes /cargo. Without this, panic messages and debug info embed paths like
# /Users/<name>/.cargo/registry/..., and a rebuild by anyone else, in any other folder, would differ.
#
# APPLE_SIGNING_IDENTITY picks the signature: "-" (the default) signs ad hoc; anything else names a Developer ID
# identity in the keychain (scripts/sign-release.sh sets that up and notarises the result). BIN_DIR is where the tools
# are, named with their target triple, e.g. ffmpeg-aarch64-apple-darwin (default: binaries/). Extra arguments go to
# `cargo build`.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd -P)
identity=${APPLE_SIGNING_IDENTITY:--}
bin_dir=${BIN_DIR:-$root/binaries}
# relative to where the script was run from, as the caller means it, not to the checkout it moves into below
case $bin_dir in /*) ;; *) bin_dir="$PWD/$bin_dir" ;; esac
triple=aarch64-apple-darwin

cargo_home=${CARGO_HOME:-$HOME/.cargo}
mkdir -p "$cargo_home" # so the path below resolves on a first build too
flags=("--remap-path-prefix=$cargo_home=/cargo")
# also the path with symlinks resolved, in case that's the one cargo passes to rustc. Never an empty prefix: it would
# match every path, and as the later flag it would win.
real_home=$(cd "$cargo_home" && pwd -P)
if [ -n "$real_home" ] && [ "$real_home" != "$cargo_home" ]; then flags+=("--remap-path-prefix=$real_home=/cargo"); fi
flags+=("--remap-path-prefix=$root=/build")
# the encoded form (separated by 0x1f) so a path with spaces stays one argument
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; printf '%s' "${flags[*]}")
export CARGO_ENCODED_RUSTFLAGS
unset RUSTFLAGS
# the oldest macOS the app runs on, matching Info.plist's LSMinimumSystemVersion
export MACOSX_DEPLOYMENT_TARGET=11.0

for tool in ffmpeg ffprobe cloudflared; do
  if [ ! -x "$bin_dir/$tool-$triple" ]; then
    echo "missing $bin_dir/$tool-$triple (see the README's Bundled tools section)" >&2
    exit 1
  fi
done

cd "$root"
cargo build --release --locked --target "$triple" -p hyperbeam-share "$@"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
app="$root/target/release/bundle/macos/Hyperbeam Share.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/__VERSION__/$version/g" app/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint -s "$app/Contents/Info.plist"
cp app/macos/icon.icns "$app/Contents/Resources/icon.icns"
# the licenses of everything in the app travel with it: the app's own, and the notices with the files they link to, at
# the same paths as in the repo so the links work in both
mkdir -p "$app/Contents/Resources/core/assets/jassub"
cp LICENSE THIRD_PARTY_NOTICES.md "$app/Contents/Resources/"
cp core/assets/jassub/LICENSE core/assets/jassub/default.woff2.OFL.txt "$app/Contents/Resources/core/assets/jassub/"
python3 -I scripts/third-party-licenses.py "$app/Contents/Resources/THIRD_PARTY_LICENSES.txt"
cp "target/$triple/release/hyperbeam-share" "$app/Contents/MacOS/hyperbeam-share"
for tool in ffmpeg ffprobe cloudflared; do
  cp "$bin_dir/$tool-$triple" "$app/Contents/MacOS/$tool"
done
chmod 755 "$app/Contents/MacOS/"*

# Nested code first, the bundle (and its main executable) last, since the bundle's signature covers the rest. A
# Developer ID signature carries a secure timestamp, which notarisation requires; an ad-hoc one can't.
sign=(codesign --force --options runtime --sign "$identity")
if [ "$identity" = - ]; then sign+=(--timestamp=none); else sign+=(--timestamp); fi
for tool in ffmpeg ffprobe cloudflared; do
  "${sign[@]}" "$app/Contents/MacOS/$tool"
done
"${sign[@]}" "$app"
codesign --verify --deep --strict "$app"
echo "$app (version $version, signed: $identity)"

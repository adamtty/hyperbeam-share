#!/usr/bin/env bash
# Builds the GPUI app and bundles it as target/release/bundle/macos/Hyperbeam Share.app: the app, the three tools beside
# it in Contents/MacOS (where it looks for them), the icon and Info.plist, every executable signed with the hardened
# runtime. This is the GPUI app's version of scripts/build-app.sh, and makes the same bundle layout.
#
# Paths are remapped as in build-app.sh, so the binary doesn't record where it was built.
#
# APPLE_SIGNING_IDENTITY picks the signature: "-" (the default) signs ad hoc; anything else names a Developer ID
# identity already in the keychain. BIN_DIR is where the tools are, named with their target triple as in
# src-tauri/binaries (the default). Extra arguments go to `cargo build`.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd -P)
identity=${APPLE_SIGNING_IDENTITY:--}
bin_dir=${BIN_DIR:-$root/src-tauri/binaries}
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
    echo "missing $bin_dir/$tool-$triple (see the README's Sidecars section)" >&2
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
cp src-tauri/icons/icon.icns "$app/Contents/Resources/icon.icns"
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

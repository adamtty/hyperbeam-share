#!/usr/bin/env bash
# Signs the app with a Developer ID and has Apple notarise it: what the release workflow's second pass runs, once
# scripts/build-app.sh has built everything (so cargo has nothing left to compile and no dependency code runs while
# the secrets are in the environment).
#
# It needs, as the release workflow passes them:
#   APPLE_CERTIFICATE           the Developer ID Application certificate and key, a base64 .p12
#   APPLE_CERTIFICATE_PASSWORD  its password
#   APPLE_SIGNING_IDENTITY      the identity's name, e.g. "Developer ID Application: Name (TEAMID)"
#   APPLE_API_ISSUER, APPLE_API_KEY (the key ID) and APPLE_API_KEY_PATH (the .p8 file): an App Store Connect API key
#
# The certificate goes into a throwaway keychain that's deleted afterwards, and the user's keychain search list is put
# back as it was.
set -euo pipefail
: "${APPLE_CERTIFICATE:?}" "${APPLE_CERTIFICATE_PASSWORD:?}" "${APPLE_SIGNING_IDENTITY:?}"
: "${APPLE_API_ISSUER:?}" "${APPLE_API_KEY:?}" "${APPLE_API_KEY_PATH:?}"
root=$(cd "$(dirname "$0")/.." && pwd -P)
app="$root/target/release/bundle/macos/Hyperbeam Share.app"
work=$(mktemp -d)
keychain="$work/signing.keychain-db"
keychain_password=$(openssl rand -hex 24)

# the search list as it is now, one keychain per line, to put back afterwards
saved_list=()
while IFS= read -r k; do
  k=${k#*\"}; k=${k%\"*}
  [ -n "$k" ] && saved_list+=("$k")
done < <(security list-keychains -d user)
cleanup() {
  security list-keychains -d user -s "${saved_list[@]}" || true
  security delete-keychain "$keychain" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

umask 077
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 3600 "$keychain" # locks itself after an hour, in case cleanup never runs
security unlock-keychain -p "$keychain_password" "$keychain"
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$work/certificate.p12"
security import "$work/certificate.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
rm -f "$work/certificate.p12"
# let codesign use the key without a prompt
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
security list-keychains -d user -s "$keychain" "${saved_list[@]}"
security find-identity -v -p codesigning "$keychain" | grep -qF "\"$APPLE_SIGNING_IDENTITY\"" ||
  { echo "the certificate doesn't hold the identity \"$APPLE_SIGNING_IDENTITY\"" >&2; exit 1; }

"$root/scripts/build-app.sh"

# Apple checks the signed app and issues a ticket, which is stapled to the bundle so Gatekeeper can check it offline.
ditto -c -k --keepParent "$app" "$work/notarise.zip"
xcrun notarytool submit "$work/notarise.zip" \
  --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER" \
  --wait --timeout 30m --output-format plist > "$work/notarisation.plist" || true # the status below decides
status=$(/usr/libexec/PlistBuddy -c 'Print :status' "$work/notarisation.plist" 2>/dev/null || echo unknown)
id=$(/usr/libexec/PlistBuddy -c 'Print :id' "$work/notarisation.plist" 2>/dev/null || echo unknown)
echo "notarisation $id: $status"
if [ "$status" != Accepted ]; then
  xcrun notarytool log "$id" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER" || true
  exit 1
fi
xcrun stapler staple "$app"
xcrun stapler validate "$app"

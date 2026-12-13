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
# back as it was. No password ever goes on a command line (see `secret` below).
set -euo pipefail
: "${APPLE_CERTIFICATE:?}" "${APPLE_CERTIFICATE_PASSWORD:?}" "${APPLE_SIGNING_IDENTITY:?}"
: "${APPLE_API_ISSUER:?}" "${APPLE_API_KEY:?}" "${APPLE_API_KEY_PATH:?}"
case $APPLE_CERTIFICATE_PASSWORD in *$'\n'*) echo "APPLE_CERTIFICATE_PASSWORD can't contain a newline" >&2; exit 1 ;; esac
root=$(cd "$(dirname "$0")/.." && pwd -P)
app="$root/target/release/bundle/macos/Hyperbeam Share.app"
work=$(mktemp -d)
keychain="$work/signing.keychain-db"
keychain_password=$(openssl rand -hex 24)

# `security` only takes passwords as arguments, which other processes can read. Its interactive mode reads the whole
# command from stdin instead, and printf is a shell builtin, so a password sent this way is never in any process's
# arguments. Each argument is double-quoted, with \ and " escaped, which is how that mode splits words.
quote() { local s=${1//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }
secret() {
  local line=$1 arg
  shift
  for arg; do line+=" $(quote "$arg")"; done
  printf '%s\n' "$line" | security -i
}

# The search list as it is now, one keychain per line, to put back afterwards. Read it in a plain assignment, so that if
# `security` fails the script stops here, before changing anything.
listed=$(security list-keychains -d user)
saved_list=()
while IFS= read -r k; do
  k=${k#*\"}; k=${k%\"*}
  [ -n "$k" ] && saved_list+=("$k")
done <<< "$listed"
[ "${#saved_list[@]}" -gt 0 ] || { echo "couldn't read the keychain search list" >&2; exit 1; }
cleanup() {
  security list-keychains -d user -s "${saved_list[@]}" || true
  security delete-keychain "$keychain" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

umask 077
secret create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 3600 "$keychain" # locks itself after an hour, in case cleanup never runs
secret unlock-keychain -p "$keychain_password" "$keychain"
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$work/certificate.p12"
secret import "$work/certificate.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
rm -f "$work/certificate.p12"
# let codesign use the key without a prompt
secret set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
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

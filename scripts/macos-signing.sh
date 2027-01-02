#!/usr/bin/env bash
# macos-signing.sh - Developer ID signing and notarization for a release.
#
#   scripts/macos-signing.sh import            print the signing identity
#   scripts/macos-signing.sh notarize <path>   a .app (stapled) or a binary
#   scripts/macos-signing.sh cleanup           remove the keychain again
#
# The release workflow calls it only when the signing secrets exist; without
# them the bundle stays signed ad hoc. Read from the environment:
#
#   MACOS_CERT_P12        Developer ID Application certificate, base64
#   MACOS_CERT_PASSWORD   its password
#   NOTARY_KEY_P8         App Store Connect API key, the .p8 file's text
#   NOTARY_KEY_ID, NOTARY_ISSUER_ID
#
# The certificate goes into a keychain of its own under $RUNNER_TEMP. That
# keychain joins the search list for the length of the job; the login keychain
# is never written to.
set -euo pipefail

state="${RUNNER_TEMP:?macos-signing: RUNNER_TEMP is not set}/spiral-signing"
keychain="$state/signing.keychain-db"

need() {
  local name
  for name in "$@"; do
    [ -n "${!name:-}" ] || { echo "macos-signing: $name is not set" >&2; exit 1; }
  done
}

# The user's keychain search list, one path per line, without ours.
search_list() {
  security list-keychains -d user | sed -e 's/^[[:space:]]*"//' -e 's/"$//' | grep -vF "$keychain" || true
}

set_search_list() { # set_search_list [<extra keychain>]
  local list=() line
  [ $# -eq 0 ] || list+=("$1")
  while IFS= read -r line; do
    [ -z "$line" ] || list+=("$line")
  done < <(search_list)
  [ "${#list[@]}" -eq 0 ] || security list-keychains -d user -s "${list[@]}"
}

case "${1:-}" in
  import)
    need MACOS_CERT_P12 MACOS_CERT_PASSWORD
    umask 077
    mkdir -p "$state"
    trap 'rm -f "$state/cert.p12"' EXIT
    password="$(openssl rand -hex 24)"
    printf '%s' "$MACOS_CERT_P12" | base64 --decode > "$state/cert.p12"
    security delete-keychain "$keychain" >/dev/null 2>&1 || true
    security create-keychain -p "$password" "$keychain"
    security set-keychain-settings -lut 3600 "$keychain"
    security unlock-keychain -p "$password" "$keychain"
    security import "$state/cert.p12" -k "$keychain" -P "$MACOS_CERT_PASSWORD" -T /usr/bin/codesign >/dev/null
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
    set_search_list "$keychain"
    identity="$(security find-identity -v -p codesigning "$keychain" | awk '/Developer ID Application/ {print $2; exit}')"
    [ -n "$identity" ] || { echo "macos-signing: the certificate is not a valid Developer ID Application identity" >&2; exit 1; }
    printf '%s\n' "$identity"
    ;;
  notarize)
    [ $# -eq 2 ] && [ -e "$2" ] || { echo "usage: macos-signing.sh notarize <path>" >&2; exit 2; }
    need NOTARY_KEY_P8 NOTARY_KEY_ID NOTARY_ISSUER_ID
    umask 077
    mkdir -p "$state"
    trap 'rm -f "$state/notary.p8" "$state/upload.zip"' EXIT
    printf '%s\n' "$NOTARY_KEY_P8" > "$state/notary.p8"
    ditto -c -k --keepParent "$2" "$state/upload.zip"
    answer="$(xcrun notarytool submit "$state/upload.zip" --key "$state/notary.p8" \
      --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID" --wait --timeout 30m --output-format json)"
    echo "$answer"
    # notarytool exits 0 for a submission Apple turned down.
    [ "$(plutil -extract status raw - <<<"$answer")" = "Accepted" ] \
      || { echo "macos-signing: Apple did not accept $2" >&2; exit 1; }
    case "$2" in
      # Only bundles can carry the ticket; a bare binary is looked up online.
      *.app) xcrun stapler staple "$2" && spctl --assess --type execute "$2" ;;
    esac
    ;;
  cleanup)
    set_search_list
    security delete-keychain "$keychain" >/dev/null 2>&1 || true
    rm -rf "$state"
    ;;
  *)
    echo "usage: macos-signing.sh import | notarize <path> | cleanup" >&2
    exit 2
    ;;
esac

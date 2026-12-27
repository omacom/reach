#!/usr/bin/env bash
set -euo pipefail

# Package Reach.app into a distributable macOS .dmg installer image.
#
# Environment variables (optional):
#   OUT_DIR            Output directory (default: <repo>/dist)
#   CODESIGN_IDENTITY  Signing identity for Reach.app and DMG (default: "-")
#   NOTARY_PROFILE     Keychain profile name for `xcrun notarytool submit --wait`

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist}"
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:--}"
ARCH="$(uname -m)"

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "${REPO_ROOT}/Cargo.toml" | head -n1)"
if [[ -z "${VERSION}" ]]; then
  echo "error: failed to extract version from Cargo.toml" >&2
  exit 1
fi

OUT_DIR="${OUT_DIR}" CODESIGN_IDENTITY="${CODESIGN_IDENTITY}" "${SCRIPT_DIR}/build-app.sh"

APP_DIR="${OUT_DIR}/Reach.app"
DMG_NAME="Reach-${VERSION}-macos-${ARCH}.dmg"
DMG_PATH="${OUT_DIR}/${DMG_NAME}"
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/reach-dmg.XXXXXX")"
cleanup() {
  rm -rf "${STAGE_DIR}"
}
trap cleanup EXIT

cp -R "${APP_DIR}" "${STAGE_DIR}/Reach.app"
ln -s /Applications "${STAGE_DIR}/Applications"

rm -f "${DMG_PATH}"
echo "==> Creating ${DMG_PATH}"
hdiutil create \
  -volname "Reach ${VERSION}" \
  -srcfolder "${STAGE_DIR}" \
  -ov \
  -format UDZO \
  "${DMG_PATH}"

if [[ "${CODESIGN_IDENTITY}" != "-" ]]; then
  echo "==> Signing DMG with '${CODESIGN_IDENTITY}'"
  codesign --force --timestamp --sign "${CODESIGN_IDENTITY}" "${DMG_PATH}"
fi

if [[ -n "${NOTARY_PROFILE:-}" ]]; then
  echo "==> Submitting ${DMG_PATH} for Apple notarization (profile=${NOTARY_PROFILE})"
  NOTARY_ARGS=(submit "${DMG_PATH}" --keychain-profile "${NOTARY_PROFILE}" --wait)
  if [[ -n "${SIGNING_KEYCHAIN:-}" ]]; then
    NOTARY_ARGS+=(--keychain "${SIGNING_KEYCHAIN}")
  fi
  xcrun notarytool "${NOTARY_ARGS[@]}"
  xcrun stapler staple "${DMG_PATH}"
fi

SHA256="$(shasum -a 256 "${DMG_PATH}" | awk '{print $1}')"
echo "==> Built ${DMG_PATH}"
echo "    sha256: ${SHA256}"

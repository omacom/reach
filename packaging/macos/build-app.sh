#!/usr/bin/env bash
set -euo pipefail

# Build and sign Reach.app for macOS (Apple Silicon arm64).
#
# Environment variables (optional):
#   OUT_DIR            Output directory (default: <repo>/dist)
#   CODESIGN_IDENTITY  Signing identity (default: "-" for ad-hoc signing)
#   SKIP_CARGO_BUILD   Set to 1 to reuse an existing target/release/reach binary

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist}"
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:--}"

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "${REPO_ROOT}/Cargo.toml" | head -n1)"
if [[ -z "${VERSION}" ]]; then
  echo "error: failed to extract version from Cargo.toml" >&2
  exit 1
fi

if [[ "${SKIP_CARGO_BUILD:-0}" != "1" ]]; then
  echo "==> Building release reach binary (v${VERSION})"
  (cd "${REPO_ROOT}" && cargo build --release --locked)
fi

BIN_PATH="${REPO_ROOT}/target/release/reach"
if [[ ! -x "${BIN_PATH}" ]]; then
  echo "error: release binary not found at ${BIN_PATH}" >&2
  exit 1
fi

APP_DIR="${OUT_DIR}/Reach.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

cp "${BIN_PATH}" "${APP_DIR}/Contents/MacOS/reach"
chmod 0755 "${APP_DIR}/Contents/MacOS/reach"
printf 'APPL????' > "${APP_DIR}/Contents/PkgInfo"

sed "s/__VERSION__/${VERSION}/g" "${SCRIPT_DIR}/Info.plist" > "${APP_DIR}/Contents/Info.plist"
cp "${SCRIPT_DIR}/org.omarchy.reach.plist" "${APP_DIR}/Contents/Resources/org.omarchy.reach.plist"

echo "==> Signing ${APP_DIR} with identity '${CODESIGN_IDENTITY}'"
if [[ "${CODESIGN_IDENTITY}" == "-" ]]; then
  codesign --force --deep --sign - "${APP_DIR}"
else
  codesign --force --deep --options runtime --timestamp --sign "${CODESIGN_IDENTITY}" "${APP_DIR}"
fi

codesign --verify --deep --strict "${APP_DIR}"
echo "==> Built ${APP_DIR} (v${VERSION})"

#!/usr/bin/env bash
set -euo pipefail

VERSION="0.5.1"
CLI_PATH=""
OUT_DIR="dist"
UNIVERSAL=0
MAKE_DMG=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --cli) CLI_PATH="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --universal) UNIVERSAL=1; shift ;;
    --dmg) MAKE_DMG=1; shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
APP_DIR="${OUT_DIR}/Unzippy.app"
CONTENTS="${APP_DIR}/Contents"

if [[ -z "${CLI_PATH}" || ! -x "${CLI_PATH}" ]]; then
  echo "error: --cli must point to an executable unzippy binary" >&2
  exit 2
fi

rm -rf "${APP_DIR}"
mkdir -p "${CONTENTS}/MacOS" "${CONTENTS}/Resources"

# Compile pure AppKit frontend (Universal or native arch).
if [[ "${UNIVERSAL}" -eq 1 ]]; then
  swiftc -O -target arm64-apple-macosx12.0 -framework AppKit -framework Foundation -framework UniformTypeIdentifiers \
    "${SCRIPT_DIR}/src/main.swift" -o "${OUT_DIR}/Unzippy-arm64"
  swiftc -O -target x86_64-apple-macosx12.0 -framework AppKit -framework Foundation -framework UniformTypeIdentifiers \
    "${SCRIPT_DIR}/src/main.swift" -o "${OUT_DIR}/Unzippy-x86_64"
  lipo -create -output "${CONTENTS}/MacOS/Unzippy" "${OUT_DIR}/Unzippy-arm64" "${OUT_DIR}/Unzippy-x86_64"
  rm -f "${OUT_DIR}/Unzippy-arm64" "${OUT_DIR}/Unzippy-x86_64"
else
  swiftc -O -framework AppKit -framework Foundation -framework UniformTypeIdentifiers \
    "${SCRIPT_DIR}/src/main.swift" -o "${CONTENTS}/MacOS/Unzippy"
fi

# Bundle CLI engine beside GUI executable with a distinct name (APFS is case-insensitive).
cp "${CLI_PATH}" "${CONTENTS}/MacOS/unzippy-cli"
chmod +x "${CONTENTS}/MacOS/Unzippy" "${CONTENTS}/MacOS/unzippy-cli"

# Generate Info.plist with exact version.
sed "s/__VERSION__/${VERSION}/g" "${SCRIPT_DIR}/Info.plist" > "${CONTENTS}/Info.plist"

# Generate Unzippy.icns from 1024px PNG asset.
ICONSET="${OUT_DIR}/Unzippy.iconset"
SRC_PNG="${ROOT_DIR}/packaging/assets/unzippy_1024.png"
if [[ -f "${SRC_PNG}" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  rm -rf "${ICONSET}"
  mkdir -p "${ICONSET}"
  for sz in 16 32 128 256 512; do
    sips -z "${sz}" "${sz}" "${SRC_PNG}" --out "${ICONSET}/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "${sz2}" "${sz2}" "${SRC_PNG}" --out "${ICONSET}/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "${ICONSET}" -o "${CONTENTS}/Resources/Unzippy.icns"
  rm -rf "${ICONSET}"
fi

# Ad-hoc code sign for Apple Silicon execution.
if command -v codesign >/dev/null 2>&1; then
  codesign --force --sign - "${CONTENTS}/MacOS/unzippy-cli"
  codesign --force --sign - "${APP_DIR}"
  codesign --verify --deep --strict "${APP_DIR}"
fi

# Guard against case-insensitive APFS collisions or corrupted bundles.
GUI_INODE="$(stat -f %i "${CONTENTS}/MacOS/Unzippy")"
CLI_INODE="$(stat -f %i "${CONTENTS}/MacOS/unzippy-cli")"
if [[ "${GUI_INODE}" == "${CLI_INODE}" ]]; then
  echo "error: Unzippy and unzippy-cli share inode ${GUI_INODE} (case collision!)" >&2
  exit 1
fi
if ! otool -L "${CONTENTS}/MacOS/Unzippy" | grep -q "AppKit"; then
  echo "error: Contents/MacOS/Unzippy does not link AppKit (GUI binary corrupted or overwritten)" >&2
  exit 1
fi
"${CONTENTS}/MacOS/unzippy-cli" --version

if [[ "${MAKE_DMG}" -eq 1 ]]; then
  DMG_STAGE="${OUT_DIR}/dmg-stage"
  rm -rf "${DMG_STAGE}"
  mkdir -p "${DMG_STAGE}"
  cp -R "${APP_DIR}" "${DMG_STAGE}/"
  ln -s /Applications "${DMG_STAGE}/Applications"
  SUFFIX="native"
  [[ "${UNIVERSAL}" -eq 1 ]] && SUFFIX="universal"
  DMG_NAME="Unzippy-v${VERSION}-${SUFFIX}.dmg"
  DMG_PATH="${OUT_DIR}/${DMG_NAME}"
  rm -f "${DMG_PATH}"
  hdiutil create -volname "Unzippy" -srcfolder "${DMG_STAGE}" -ov -format UDZO "${DMG_PATH}" >/dev/null
  (cd "${OUT_DIR}" && shasum -a 256 "${DMG_NAME}" > "${DMG_NAME}.sha256")
  rm -rf "${DMG_STAGE}"
  echo "Created ${DMG_PATH}"
fi

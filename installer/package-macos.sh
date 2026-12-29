#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 3 ]]; then
    echo "Usage: $0 VERSION ARM64_BINARY OUTPUT_DIRECTORY" >&2
    exit 2
fi

version=$1
arm_binary=$2
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Expected a numeric MAJOR.MINOR.PATCH version" >&2
    exit 2
fi

architectures=$("${LIPO:-lipo}" -archs "$arm_binary")
read -r architecture <<< "$architectures"
if [[ $architecture != arm64 ]]; then
    echo "Expected a Mach-O executable for Apple Silicon (arm64)" >&2
    exit 2
fi

mkdir -p "$3"
output=$(cd "$3" && pwd)
stage=$(mktemp -d "$output/.gydm-macos.XXXXXX")
trap 'rm -rf "$stage"' EXIT

bundle="$stage/GYDM.app"
executable="$bundle/Contents/MacOS/gydm"
mkdir -p "$bundle/Contents/"{MacOS,Resources}
cp "$arm_binary" "$executable"
chmod 755 "$executable"

repo=$(cd "$(dirname "$0")/.." && pwd)
python3 - "$version" "$bundle/Contents" "$repo" <<'PY'
import plistlib
import struct
import sys
from pathlib import Path

version, contents, repo = sys.argv[1:]
contents = Path(contents)
repo = Path(repo)
info = {
    "CFBundleDevelopmentRegion": "ru",
    "CFBundleDisplayName": "GYDM",
    "CFBundleExecutable": "gydm",
    "CFBundleIconFile": "GYDM.icns",
    "CFBundleIdentifier": "io.github.konrik.gydm",
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundleName": "GYDM",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": version,
    "LSMinimumSystemVersion": "13.0",
    "NSHighResolutionCapable": True,
}
with (contents / "Info.plist").open("wb") as file:
    plistlib.dump(info, file)

# A PNG of 256 x 256 pixels is a single ic08 element in an ICNS file.
png = (repo / "app/ui/icon.png").read_bytes()
element = struct.pack(">4sI", b"ic08", len(png) + 8) + png
(contents / "Resources/GYDM.icns").write_bytes(
    struct.pack(">4sI", b"icns", len(element) + 8) + element
)
(contents / "Resources/LICENSE-Inter.txt").write_bytes(
    (repo / "app/ui/fonts/LICENSE-Inter.txt").read_bytes()
)
PY

if [[ -n ${RCODESIGN:-} ]]; then
    "$RCODESIGN" sign "$bundle"
else
    codesign --force --sign - "$bundle"
    codesign --verify --strict "$bundle"
fi

archive="gydm-$version-macos-arm64.zip"
cp "$repo/docs/yandex-disk.txt" "$stage/Yandex-Disk.txt"
cp "$repo/app/ui/icon.png" "$stage/GYDM.png"
(cd "$stage" && zip -q -r "$archive" GYDM.app Yandex-Disk.txt GYDM.png)
mv "$stage/$archive" "$output/$archive"
printf '%s\n' "$output/$archive"

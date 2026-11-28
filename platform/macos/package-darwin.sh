#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 3 || ${3-} != *.tar.gz ]]; then
    printf 'Usage: %s BINARY ASSET_DIRECTORY OUTPUT.tar.gz\n' "$0" >&2
    exit 2
fi

script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
destination=$(cd -- "$(dirname -- "$3")" && pwd -P)
archive=$(basename -- "$3")
output="$destination/$archive"
for path in "$output" "$output.sha256"; do
    if [[ -e "$path" || -L "$path" ]]; then
        printf 'Output already exists: %s\n' "$path" >&2
        exit 1
    fi
done
for path in "$1" "$2/kernel" "$2/init-rootfs.tar.gz"; do
    if [[ ! -f "$path" || ! -s "$path" ]]; then
        printf 'Expected a nonempty input file: %s\n' "$path" >&2
        exit 1
    fi
done

scratch=$(mktemp -d "$destination/.nautilus-package.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
stage="$scratch/stage"
mkdir -p -- "$stage/bin" "$stage/share/nautilus" "$scratch/output"
binary="$stage/bin/nautilus-pod-probe"
install -m 0755 -- "$1" "$binary"
install -m 0644 -- "$2/kernel" "$2/init-rootfs.tar.gz" "$stage/share/nautilus"

if [[ $(xcrun lipo -archs "$binary") != arm64 ]] ||
    ! xcrun vtool -show-build "$binary" | awk '
        $1 == "platform" { platform = $2 }
        $1 == "minos" { minos = $2 }
        END { exit !(platform == "MACOS" && minos == "26.0") }
    '; then
    printf 'Expected an arm64 Mach-O binary targeting macOS 26.0\n' >&2
    exit 1
fi

codesign --force --sign - --entitlements "$script_dir/virtualization.entitlements" "$binary"
codesign --verify --strict "$binary"
entitlement=$(codesign --display --entitlements - --xml "$binary" |
    plutil -extract 'com\.apple\.security\.virtualization' raw -expect bool -o - -)
if [[ "$entitlement" != true ]]; then
    printf 'Expected the signed virtualization entitlement to be true\n' >&2
    exit 1
fi

staged_archive="$scratch/output/$archive"
tar -czf "$staged_archive" --format ustar --no-mac-metadata --no-xattrs -C "$stage" \
    bin/nautilus-pod-probe share/nautilus/kernel share/nautilus/init-rootfs.tar.gz
(cd -- "$scratch/output" && shasum -a 256 -- "$archive" > "$archive.sha256")
chmod 0644 "$staged_archive" "$staged_archive.sha256"

# Publish both files without overwriting a path created by another run.
python3 - "$staged_archive" "$output" <<'PY'
import os
import sys

archive, output = sys.argv[1:]
checksum = output + ".sha256"
os.link(archive + ".sha256", checksum)
try:
    os.link(archive, output)
except OSError:
    if os.path.samefile(archive + ".sha256", checksum):
        os.unlink(checksum)
    raise
PY

printf '%s\n' "$output" "$output.sha256"

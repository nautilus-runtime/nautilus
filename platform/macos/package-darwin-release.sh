#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
umask 077

if [[ $# != 5 || ${3-} != *.dmg || -z ${4-} || -z ${5-} ]]; then
    printf 'Usage: %s BINARY ASSET_DIRECTORY OUTPUT.dmg DEVELOPER_ID_APPLICATION_IDENTITY NOTARYTOOL_KEYCHAIN_PROFILE\n' "$0" >&2
    exit 2
fi

script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
destination=$(cd -- "$(dirname -- "$3")" && pwd -P)
image=$(basename -- "$3")
output="$destination/$image"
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

# Pass a unique certificate hash to codesign, even when the caller supplied a common name.
if ! identity=$(security find-identity -v -p codesigning | python3 -c '
import re
import sys

requested = sys.argv[1]
matches = set()
for line in sys.stdin:
    record = re.match(r"\s*\d+\)\s+([0-9A-Fa-f]{40})\s+\"(Developer ID Application: .+)\"\s*$", line)
    if record is None:
        continue
    fingerprint, name = record.groups()
    if requested.upper() == fingerprint.upper() or requested == name:
        matches.add(fingerprint.upper())
if len(matches) != 1:
    sys.exit(1)
print(matches.pop())
' "$4"); then
    printf 'A unique valid Developer ID Application signing identity with its private key is required. Supply its full name or SHA-1 fingerprint.\n' >&2
    exit 1
fi

xcrun --find notarytool >/dev/null
xcrun --find stapler >/dev/null
scratch=$(mktemp -d "$destination/.nautilus-release.XXXXXXXX")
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

# Apple TN3127 identifies the Developer ID issuer and Application leaf extensions.
requirement='anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists'
verify_signature() {
    local path=$1 require_runtime=$2 details team
    codesign --verify --strict --test-requirement "=$requirement" "$path" || return 1
    details=$(codesign --display --verbose=4 "$path" 2>&1) || return 1
    team=$(printf '%s\n' "$details" | sed -n 's/^TeamIdentifier=//p')
    if [[ ! $team =~ ^[A-Z0-9]{10}$ ]] ||
        ! grep -q '^Timestamp=.' <<< "$details" ||
        { [[ "$require_runtime" == true ]] && ! grep -Eq 'flags=0x[[:xdigit:]]+\([^)]*runtime' <<< "$details"; }; then
        printf 'Expected a Developer ID Team ID, secure timestamp and required runtime flags: %s\n' "$path" >&2
        return 1
    fi
    printf '%s\n' "$team"
}

codesign --force --sign "$identity" --timestamp --options runtime \
    --identifier org.nautilus-runtime.nautilus-pod-probe \
    --entitlements "$script_dir/virtualization.entitlements" "$binary"
binary_team=$(verify_signature "$binary" true)
entitlement=$(codesign --display --entitlements - --xml "$binary" |
    plutil -extract 'com\.apple\.security\.virtualization' raw -expect bool -o - -)
if [[ "$entitlement" != true ]]; then
    printf 'Expected the signed virtualization entitlement to be true\n' >&2
    exit 1
fi

staged_image="$scratch/output/$image"
hdiutil create -format UDZO -fs HFS+ -volname Nautilus -srcfolder "$stage" "$staged_image"
codesign --sign "$identity" --timestamp --identifier org.nautilus-runtime.nautilus-darwin "$staged_image"
image_team=$(verify_signature "$staged_image" false)
if [[ "$binary_team" != "$image_team" ]]; then
    printf 'The executable and disk image must belong to the same Developer ID team.\n' >&2
    exit 1
fi

response="$scratch/notary-result.json"
if ! xcrun notarytool submit "$staged_image" --keychain-profile "$5" --wait --output-format json > "$response"; then
    cat -- "$response" >&2
    printf 'Apple notarization submission failed.\n' >&2
    exit 1
fi
cat -- "$response" >&2
python3 - "$response" <<'PY'
import json
import sys
import uuid

with open(sys.argv[1], encoding="utf-8") as response:
    result = json.load(response)
if not isinstance(result, dict) or result.get("status") != "Accepted":
    sys.exit("Apple notarization did not return Accepted")
try:
    uuid.UUID(result.get("id", ""))
except (AttributeError, TypeError, ValueError):
    sys.exit("Apple notarization did not return a valid submission ID")
PY

xcrun stapler staple "$staged_image"
xcrun stapler validate "$staged_image"
hdiutil verify "$staged_image"
stapled_team=$(verify_signature "$staged_image" false)
if [[ "$image_team" != "$stapled_team" ]]; then
    printf 'The stapled image signature no longer matches its original Developer ID team.\n' >&2
    exit 1
fi

(cd -- "$scratch/output" && shasum -a 256 -- "$image" > "$image.sha256")
chmod 0644 "$staged_image" "$staged_image.sha256"

# Both paths must still be absent when published, including during concurrent packaging.
python3 - "$staged_image" "$output" <<'PY'
import os
import sys

image, output = sys.argv[1:]
staged_checksum = image + ".sha256"
checksum = output + ".sha256"
os.link(staged_checksum, checksum)
try:
    os.link(image, output)
except OSError:
    if os.path.lexists(checksum) and os.path.samefile(staged_checksum, checksum):
        os.unlink(checksum)
    raise
PY

printf '%s\n' "$output" "$output.sha256"

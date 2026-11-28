#!/bin/bash
set -euo pipefail
export LC_ALL=C
unset CDPATH
umask 077

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

if [[ $# != 3 || ${1-} != *.dmg || ! ${2-} =~ ^[A-Z0-9]{10}$ ]]; then
    printf 'Usage: %s RELEASE.dmg EXPECTED_TEAM_ID NEW_INSTALL_PREFIX\n' "$0" >&2
    exit 2
fi
[[ $(/usr/bin/uname -s) == Darwin && $(/usr/sbin/sysctl -n hw.optional.arm64) == 1 ]] ||
    fail 'The release requires Apple Silicon macOS.'
version=$(/usr/bin/sw_vers -productVersion)
[[ $version =~ ^([0-9]+)\. ]] && (( 10#${BASH_REMATCH[1]} >= 26 )) ||
    fail 'The release requires macOS 26.0 or later.'
(( EUID != 0 )) || fail 'Run this installer as the target user.'

artifact_directory=$(cd -- "$(/usr/bin/dirname -- "$1")" && pwd -P)
artifact_name=$(/usr/bin/basename -- "$1")
artifact="$artifact_directory/$artifact_name"
checksum="$artifact.sha256"
team_id=$2
destination=$(cd -- "$(/usr/bin/dirname -- "$3")" && pwd -P)
name=$(/usr/bin/basename -- "$3")
case "$name" in ''|.|..|/) fail 'Provide a new installation directory name.' ;; esac
prefix="$destination/$name"
for path in "$artifact" "$checksum"; do
    [[ -f $path && ! -L $path && -s $path ]] || fail "Expected a nonempty regular file: $path"
done
[[ ! -e $prefix && ! -L $prefix ]] || fail "Install prefix already exists: $prefix"
read -r owner mode < <(/usr/bin/stat -f '%u %Lp' "$destination")
[[ $owner == "$EUID" ]] && (( (8#$mode & 022) == 0 )) ||
    fail "Use an existing parent directory you own with no group or other write access: $destination"
python=$(/usr/bin/xcrun --find python3) || fail 'Apple Command Line Tools are required for Python 3.'
/usr/bin/xcrun --find stapler >/dev/null || fail 'Apple Command Line Tools are required for stapler.'

scratch=$(/usr/bin/mktemp -d "$destination/.nautilus-install.XXXXXXXX")
image="$scratch/release.dmg"
mount=''
stage="$scratch/payload"
attach_attempted=0
mounted=0

detach_image() {
    if (( mounted )) && /usr/bin/hdiutil detach "$mount"; then
        return 0
    fi
    # A failed attach can still leave a device. Match only the private staged image.
    local device
    /usr/bin/hdiutil info -plist > "$scratch/info.plist" || return 1
    device=$("$python" - "$scratch/info.plist" "$image" <<'PY'
import plistlib
import re
import sys

with open(sys.argv[1], "rb") as stream:
    images = [item for item in plistlib.load(stream)["images"] if item.get("image-path") == sys.argv[2]]
if not images:
    sys.exit(0)
if len(images) != 1:
    sys.exit("Multiple devices refer to the staged image")
device = images[0]["system-entities"][0].get("dev-entry", "")
if not re.fullmatch(r"/dev/disk[0-9]+", device):
    sys.exit("Could not identify the staged image device")
print(device)
PY
    ) || return 1
    [[ -z $device ]] || /usr/bin/hdiutil detach "$device"
}

cleanup() {
    local status=$?
    trap - EXIT
    if (( attach_attempted )) && ! detach_image; then
        printf 'Could not detach the staged image. Temporary files remain at %s and %s\n' "$scratch" "$mount" >&2
        exit 1
    fi
    if [[ -n $mount && -d $mount ]]; then
        /bin/rmdir -- "$mount" || printf 'Temporary mountpoint remains at %s\n' "$mount" >&2
    fi
    /bin/rm -rf -- "$scratch" || printf 'Temporary files remain at %s\n' "$scratch" >&2
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Verify the private copy so every trust and mount check refers to the same bytes.
/usr/bin/ditto --rsrc --extattr --noacl --qtn "$artifact" "$image"
"$python" - "$image" "$checksum" "$artifact_name" <<'PY'
import hashlib
import os
import re
import stat
import sys

image, sidecar, name = sys.argv[1:]
with os.fdopen(os.open(sidecar, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
    if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
        sys.exit("Expected a regular checksum file")
    line = stream.read(1024)
expected = re.fullmatch(rb"([0-9a-fA-F]{64})  " + re.escape(os.fsencode(name)) + rb"\n", line)
if not expected:
    sys.exit("Expected one SHA-256 checksum for the supplied DMG filename")
digest = hashlib.sha256()
with open(image, "rb") as stream:
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        digest.update(block)
if digest.hexdigest().encode() != expected[1].lower():
    sys.exit("DMG SHA-256 mismatch")
PY

requirement="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$team_id\""
/usr/bin/codesign --verify --strict -R "=$requirement and identifier \"org.nautilus-runtime.nautilus-darwin\"" "$image"
/usr/bin/xcrun stapler validate "$image"
/usr/sbin/spctl --assess --type open --context context:primary-signature --verbose "$image"

# Keep the mount local even if the install prefix (and its staging directory) is external.
mount=$(/usr/bin/mktemp -d /private/tmp/nautilus-release-mount.XXXXXXXX)
attach_attempted=1
/usr/bin/hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" -plist "$image" > "$scratch/attach.plist"
mounted=1
"$python" - "$scratch/attach.plist" "$mount" <<'PY'
import plistlib
import sys

with open(sys.argv[1], "rb") as stream:
    devices = plistlib.load(stream)["system-entities"]
if [item["mount-point"] for item in devices if "mount-point" in item] != [sys.argv[2]]:
    sys.exit("Expected one volume mounted at the private mountpoint")
PY

for directory in bin share share/nautilus; do
    [[ -d $mount/$directory && ! -L $mount/$directory ]] || fail "Invalid DMG directory: $directory"
done
probe=bin/nautilus-pod-probe
/bin/mkdir -p -- "$stage/bin" "$stage/share/nautilus"
for file in "$probe" share/nautilus/kernel share/nautilus/init-rootfs.tar.gz; do
    [[ -f $mount/$file && ! -L $mount/$file && -s $mount/$file ]] || fail "Invalid DMG file: $file"
    /usr/bin/ditto --rsrc --extattr --noacl --qtn "$mount/$file" "$stage/$file"
done
/bin/chmod 0755 "$stage/$probe"
/bin/chmod 0644 "$stage/share/nautilus/kernel" "$stage/share/nautilus/init-rootfs.tar.gz"
[[ $(/usr/bin/xcrun lipo -archs "$stage/$probe") == arm64 ]] || fail 'Expected an arm64 Mach-O executable.'
/usr/bin/codesign --verify --strict -R "=$requirement and identifier \"org.nautilus-runtime.nautilus-pod-probe\"" "$stage/$probe"
details=$(/usr/bin/codesign --display --verbose=4 "$stage/$probe" 2>&1)
/usr/bin/grep -Eq '^CodeDirectory .*flags=0x[[:xdigit:]]+\(([^)]*,)?runtime(,[^)]*)?\)' <<< "$details" ||
    fail 'The executable is missing the hardened runtime flag.'
entitlement=$(/usr/bin/codesign --display --entitlements - --xml "$stage/$probe" |
    /usr/bin/plutil -extract 'com\.apple\.security\.virtualization' raw -expect bool -o - -)
[[ $entitlement == true ]] || fail 'The executable is missing the virtualization entitlement.'

# Unmount before committing the staged install. An existing prefix wins a concurrent rename.
detach_image || fail 'Could not detach the release disk image.'
attach_attempted=0
if [[ -d $mount ]]; then
    /bin/rmdir -- "$mount"
fi
mount=''
"$python" - "$destination" "${stage#"$destination/"}" "$name" <<'PY'
import ctypes
import os
import sys

parent, stage, name = sys.argv[1:]
fd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    info = os.fstat(fd)
    if info.st_uid != os.geteuid() or info.st_mode & 0o022:
        sys.exit("The install parent must be owned by the caller with no group or other write access")
    rename = ctypes.CDLL(None, use_errno=True).renameatx_np
    rename.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
    rename.restype = ctypes.c_int
    if rename(fd, os.fsencode(stage), fd, os.fsencode(name), 0x00000004):  # RENAME_EXCL
        sys.exit(f"Could not publish the install prefix: {os.strerror(ctypes.get_errno())}")
finally:
    os.close(fd)
PY
printf 'Installed %s\n' "$prefix" || true

#!/usr/bin/env bash
# Build on Linux with headers for the C compiler and modules for the guest kernel.
set -euo pipefail
init_source=$1
shift
if (( $# < 1 || $# > 2 )); then
    echo "Usage: build-initramfs.sh OUTPUT.cpio.gz [GUEST_KERNEL_RELEASE]" >&2
    exit 2
fi
output=$1
release=${2:-$(uname -r)}
sources=$(cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d)
archive=
trap 'rm -rf -- "$work"; if [[ -n "$archive" ]]; then rm -f -- "$archive"; fi' EXIT
archive=$(mktemp -- "${output}.XXXXXX")
mkdir -p "$work/modules"
"${CC:-cc}" -std=c11 -D_GNU_SOURCE -Os -static -Wall -Wextra -Werror -o "$work/init" -I "$sources" "$init_source"

# Capture modprobe errors. A built-in driver contributes no module file.
drivers=(virtio_pci vmw_vsock_virtio_transport)
if [[ "$init_source" == "$sources/init.c" ]]; then
    drivers+=(virtio_net)
    mkdir -p "$work/bin"
    busybox=${NAUTILUS_GUEST_BUSYBOX:-$(command -v busybox)}
    if readelf -l "$busybox" | grep -q INTERP; then
        echo "Pod guest needs a static BusyBox (NAUTILUS_GUEST_BUSYBOX)" >&2
        exit 1
    fi
    install -m 0755 "$busybox" "$work/bin/busybox"
fi
if [[ ${WORKLOAD_GUEST:-0} == 1 ]]; then
    mkdir -p "$work/bin"
    install -m 0755 "$GUEST_AGENT_BIN" "$work/bin/nautilus-agent"
    install -m 0755 "$GUEST_RUNC_BIN" "$work/bin/runc"
    drivers+=(virtiofs)
    # Cloud Hypervisor exposes an ARM PL031 RTC. Load it before the agent starts.
    if [[ $(uname -m) == aarch64 ]]; then
        drivers+=(rtc-pl031)
    fi
fi
for driver in "${drivers[@]}"; do
    modprobe --set-version "$release" --show-depends "$driver" >>"$work/deps"
done
awk '$1 == "insmod" && !seen[$2]++ { print $2 }' "$work/deps" >"$work/files"
n=0
while IFS= read -r module; do
    case "$module" in
        *.ko) cp -- "$module" "$work/modules/$n.ko" ;;
        *.ko.xz) xz -dc -- "$module" >"$work/modules/$n.ko" ;;
        *.ko.zst) zstd -dc -- "$module" >"$work/modules/$n.ko" ;;
        *.ko.gz) gzip -dc -- "$module" >"$work/modules/$n.ko" ;;
        *) echo "Unrecognized kernel module: $module" >&2; exit 1 ;;
    esac
    n=$((n + 1))
done <"$work/files"
(cd "$work" && rm -f deps files && find . -exec touch -h -d @0 {} + && find . -print0 | LC_ALL=C sort -z | cpio --quiet --reproducible --null -o -H newc --owner=0:0 | gzip -n) >"$archive"
mv -- "$archive" "$output"

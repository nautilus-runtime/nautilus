#!/usr/bin/env bash
# Cargo target runner for trusted tests on a disposable Linux builder.
# Build and fetch as the current user. Only test programs need namespaces.
set -euo pipefail
exec sudo -n unshare --fork --pid --kill-child --mount --mount-proc --net --ipc --propagation private bash -ec '
    mount -t tmpfs -o mode=0755 tmpfs /run
    mount -t tmpfs -o mode=0755 tmpfs /var/lib
    ip link set lo up
    ip link add cni0 type bridge
    exec "$@"
' nautilus-tests "$@"

#!/bin/bash
# Test only. Install in a root-private directory on a disposable node.
set -eu
dir=$(dirname "$0")
if [[ $1 == checkpoint && -f "$dir/fault-group" ]]; then
    read -r mode first second <"$dir/fault-group"
    if [[ ${!#} == "$second" ]]; then
        for id in "$first" "$second"; do
            pid=$(/usr/sbin/runc state "$id" | python3 -c 'import sys,json; print(json.load(sys.stdin)["pid"])')
            scope=$(cut -d: -f3 /proc/"$pid"/cgroup)
            [[ "$scope" == */nautilus-"$id".scope || "$scope" == */runc-"$id".scope ]]
            grep -qx 'frozen 1' "/sys/fs/cgroup$scope/cgroup.events"
        done
        echo partial >"$4/inventory.img"
        echo "$first $second" >"$dir/frozen-group"
        if [[ "$mode" == failure ]]; then exit 42; fi
        exec sleep 40
    fi
fi
exec /usr/sbin/runc "$@"

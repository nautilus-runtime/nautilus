#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# != 4 ]]; then
    printf 'Usage: %s DMG EXPECTED_TEAM_ID WORK_PARENT NEW_REPORT_DIRECTORY\n' "$0" >&2
    exit 2
fi

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$here/../.." && pwd -P)
parent=$(cd -- "$3" && pwd -P)
mkdir -- "$4"
report=$(cd -- "$4" && pwd -P)
work=$(mktemp -d "$parent/nautilus-release-check.XXXXXXXX")
passed=false
finish() {
    if [[ "$passed" == true || ! -e "$work/install" ]]; then
        rm -rf -- "$work"
    else
        printf 'Retained the test installation and work at %s\n' "$work" >&2
    fi
}
trap finish EXIT

{
    sw_vers
    uname -rm
    sysctl -n machdep.cpu.brand_string
    plutil -extract CFBundleVersion raw /System/Library/Frameworks/Virtualization.framework/Resources/Info.plist
} | tee "$report/host.log"
bash "$here/install-darwin-release.sh" "$1" "$2" "$work/install" 2>&1 | tee "$report/install.log"

probe="$work/install/bin/nautilus-pod-probe"
assets="$work/install/share/nautilus"
mkdir -- "$work/lifecycle" "$work/policy" "$work/owner-exit" "$work/parity"
"$probe" verify-lifecycle "$assets" "$work/lifecycle" 2>&1 | tee "$report/lifecycle.log"
"$probe" verify-policy "$assets" "$work/policy" 2>&1 | tee "$report/policy.log"
python3 "$here/verify-owner-exit.py" "$probe" "$assets" "$work/owner-exit" 2>&1 | tee "$report/owner-exit.log"
sh "$repo/tests/podsandbox-parity/run-macos.sh" "$probe" "$assets" "$work/parity" 2>&1 | tee "$report/parity.log"

for check in lifecycle policy owner-exit parity; do
    leftovers=$(find "$work/$check" -mindepth 1 ! -path "$work/$check/.nautilus-sessions" -print)
    if [[ -n "$leftovers" ]]; then
        printf 'Runtime state after %s:\n%s\n' "$check" "$leftovers" >&2
        exit 1
    fi
done
passed=true
printf 'PASS: installed candidate passed lifecycle, policy, owner-exit and shared workloads\n' | tee "$report/result.log"

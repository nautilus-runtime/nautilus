#!/usr/bin/env bash
# Run on a disposable Linux builder. The runner needs passwordless sudo for
# test binaries only. Resolve the locked dependencies before disabling network.
set -euo pipefail
cd "$(dirname "$0")/.."
case "$(uname -m)" in
    x86_64|aarch64) target="$(uname -m)-unknown-linux-gnu" ;;
    *) echo "Unsupported native test architecture" >&2; exit 2 ;;
esac
export CARGO_BUILD_TARGET="$target"
runner="CARGO_TARGET_${target^^}_RUNNER"
export "${runner//-/_}=$PWD/scripts/test-linux-runner.sh"
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo test --locked -- --test-threads=1

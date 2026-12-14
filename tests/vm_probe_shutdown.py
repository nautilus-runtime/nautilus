#!/usr/bin/env python3
"""Interrupt VM readiness during CNI ADD on a dedicated disposable node."""
import argparse
import json
from pathlib import Path
import shlex
import shutil
import sys
import tempfile
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from verify_cri_node import configure, check_empty, check_resources, run


def wait_for(test):
    end = time.monotonic() + 45
    while not test():
        assert time.monotonic() < end, "condition timed out"
        time.sleep(.05)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--assets", type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    assets = args.assets.resolve()
    base = Path(tempfile.mkdtemp(dir="/var/lib", prefix="nt-probe-"))
    print("Probe state", base, flush=True)
    bridge = "pr" + uuid.uuid4().hex[:10]
    unit = "probe-" + bridge
    check_resources(base)
    configure(base, args.driver, bridge, "")
    sock = base / "cri.sock"
    ep = f"unix://{sock}"
    cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
    cfg = base / "config.toml"
    cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                           "vm_workloads_enabled = true") + f"""
[runtime.sandboxes.vm]
vmm = "{assets}/cloud-hypervisor-static"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest41.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
    marker = base / "in-add"
    plugin = base / "plugins/bridge"
    program = plugin.resolve(strict=True)
    plugin.unlink()
    plugin.write_text(f"""#!/bin/sh
if [ "$CNI_COMMAND" = ADD ] && [ ! -e {marker} ]; then
    touch {marker}
    sleep 1
fi
exec {shlex.quote(str(program))}
""")
    plugin.chmod(0o755)

    def start(suffix):
        run("systemd-run", "--unit", unit + suffix, "--collect", "-p", "Delegate=yes",
            "-p", "KillMode=process", args.daemon.resolve(), "--config", cfg)
        wait_for(sock.is_socket)

    start("-first")
    try:
        wait_for(marker.exists)
        assert any((base / "netns").iterdir())
        run(*cli, "version")
    finally:
        run("systemctl", "stop", unit + "-first")
    leaks = list((base / "netns").iterdir())
    # If interrupted with a live CNI child, let it release the operation lease.
    if leaks:
        time.sleep(1.5)
    start("-replay")
    try:
        wait_for(lambda: any(h.get("name") == "vm" for h in
                             json.loads(run(*cli, "info"))["runtimeHandlers"]))
        check_empty(base, cli, unit + "-replay")
    finally:
        run("systemctl", "stop", unit + "-replay")
        if Path("/sys/class/net", bridge).exists():
            run("ip", "link", "del", bridge)
    check_resources(base)
    shutil.rmtree(base)
    assert not leaks, f"resources left until restart: {leaks}"
    print("PASS stop during CNI ADD, VM readiness after restart and cleanup")


if __name__ == "__main__":
    main()

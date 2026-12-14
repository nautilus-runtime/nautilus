#!/usr/bin/env python3
"""Verify offline workspace snapshots and exclusive use across native OCI and Pod VMs."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "client", "assets", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    bridge = "ar" + uuid.uuid4().hex[:10]
    unit = "transfer-" + bridge
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-workspace-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cri = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        cli = [args.client.resolve(), "--socket", sock]
        ws = [*cli, "workspace"]
        archive = base / "workspace.tar"
        assets = args.assets.resolve()

        def reject(*command, reason=None):
            p = subprocess.run(command, capture_output=True, text=True, timeout=35)
            assert p.returncode and (not reason or reason in p.stderr), (command, p)

        def ready():
            end = time.monotonic() + 40
            while not sock.is_socket() or not any(
                    h.get("name") == "vm" for h in json.loads(run(*cri, "info"))["runtimeHandlers"]):
                assert time.monotonic() < end
                time.sleep(.2)

        def workload(name, runtime, command):
            return [*cli, "run", "-d", "--runtime", runtime, "--memory", "192m",
                    "--workspace", name, IMAGE, "sh", "-ec", command]

        def read(cid):
            return run(*cli, "exec", cid, "cat", "/workspace/data")

        def remove(cid):
            run(*cli, "rm", "-f", cid, timeout=45)

        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = inventory(args.cache, False)
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            cfg = base / "config.toml"
            cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                                   "vm_workloads_enabled = true") + f"""
[runtime.sandboxes.vm]
vmm = "{assets}/cloud-hypervisor-static"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest41.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                "-p", "KillMode=process", args.daemon.resolve(), "--config", cfg)
            try:
                ready()
                run(*cri, "pull", IMAGE)
                reject(*ws, "create", "../outside")
                run(*ws, "create", "source")
                reject(*ws, "create", "source")
                def compete(_):
                    return subprocess.run(workload("source", "runc", "sleep 90"),
                                          capture_output=True, text=True, timeout=30)

                with ThreadPoolExecutor(max_workers=2) as pool:
                    contenders = list(pool.map(compete, range(2)))
                winners = [p.stdout.strip() for p in contenders if p.returncode == 0]
                assert len(winners) == 1 and sum("in use" in p.stderr for p in contenders) == 1, contenders
                remove(winners[0])
                writer = run(*workload("source", "runc", "cd /workspace; mkdir sub; "
                                 "while :; do echo value >temp; mv temp data; sleep 0.1; done"))
                time.sleep(.4)
                assert read(writer) == "value"
                mount = run(*cli, "exec", writer, "cat", "/proc/mounts")
                assert any(" /workspace " in line and "nosuid" in line and "nodev" in line for line in mount.splitlines())
                reject(*ws, "snapshot", "source", "-o", archive, reason="in use")
                reject(*ws, "clone", "source", "copy", reason="in use")
                reject(*ws, "rm", "source", reason="in use")
                assert not archive.exists()
                run("systemctl", "restart", unit)
                ready()
                assert read(writer) == "value"
                reject(*workload("source", "runc", "sleep 120"), reason="in use")
                remove(writer)
                run(*ws, "clone", "source", "copy")
                run(*ws, "snapshot", "source", "-o", archive)
                reject(*ws, "snapshot", "source", "-o", archive)
                corrupt = base / "invalid.tar"
                data = bytearray(archive.read_bytes())
                data[len(data) // 2] ^= 1
                corrupt.write_bytes(data)
                reject(*ws, "restore", "restored", "-i", corrupt)
                run(*ws, "restore", "restored", "-i", archive)
                reject(*ws, "restore", "restored", "-i", archive)
                assert set(run(*ws, "ls").splitlines()) == {"source", "copy", "restored"}
                vm = run(*workload("copy", "vm", "test -d /workspace/sub; "
                                   "test $(cat /workspace/data) = value; "
                                   "echo changed >/workspace/data; exec sleep 180"))
                reject(*ws, "rm", "copy", reason="in use")
                assert read(vm) == "changed"
                original = run(*workload("source", "runc", "sleep 180"))
                recovered = run(*workload("restored", "runc", "sleep 180"))
                assert read(original) == read(recovered) == "value"
                for cid in (vm, original, recovered):
                    remove(cid)
                reopened = run(*workload("copy", "runc", "sleep 180"))
                assert read(reopened) == "changed"
                remove(reopened)
                for name in ("source", "copy", "restored"):
                    run(*ws, "rm", name)
                    run(*ws, "rm", name)
                assert not run(*ws, "ls")
                assert len(run(*cli, "ps", "-a").splitlines()) <= 1
                assert not any((base / "storage" / ".workspaces-v1").iterdir())
                check_empty(base, cri, unit)
                print("PASS single writer, restart, snapshot, clone, VM, restore and cleanup")
            finally:
                for line in run(*cli, "ps", "-a").splitlines()[1:]:
                    if line.strip():
                        remove(line.split()[0])
                run("systemctl", "stop", unit)
                server.shutdown()
                if Path("/sys/class/net", bridge).exists():
                    run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

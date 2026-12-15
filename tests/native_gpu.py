#!/usr/bin/env python3
"""Run the NT-17 CUDA fixture on a disposable, single-GPU Ubuntu worker."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from verify_cri_node import check_empty, check_resources, configure, run
from kubelet_cdi_acceptance import verify_schedule

IMAGE = "offline.example/digits:v1"


def direct(base, cli, unit):
    pod, container = base / "pod.json", base / "ctr.json"
    pod.write_text(json.dumps(dict(metadata=dict(name="gpu", namespace="test", uid=str(uuid.uuid4())),
                                   log_directory=str(base), linux={})))
    pid = run(*cli, "runp", pod)

    def create(device):
        cfg = dict(metadata=dict(name="classifier-" + uuid.uuid4().hex[:8]), image=dict(image=IMAGE),
                   command=["sh", "-ec", "exec sleep 120"],
                   CDI_devices=[dict(name=device)] if device else [])
        container.write_text(json.dumps(cfg))
        before = set((base / "containers").iterdir())
        if device == "nvidia.com/gpu=missing":
            result = subprocess.run([*cli, "create", pid, container, pod], timeout=20,
                                    capture_output=True, text=True)
            assert result.returncode and "CDI" in result.stderr, result
            assert before == set((base / "containers").iterdir())
            return
        cid = run(*cli, "create", pid, container, pod)
        run(*cli, "start", cid)
        return cid

    try:
        create("nvidia.com/gpu=missing")
        cid = create("nvidia.com/gpu=0")
        plain = create(None)
        dev = Path("/dev/nvidia0").stat().st_rdev
        assert run(*cli, "exec", "--sync", plain, "sh", "-ec",
                   "test ! -e /dev/nvidia0; test ! -e /usr/bin/nvidia-smi; "
                   f"mknod /dev/probe c {os.major(dev)} {os.minor(dev)}; "
                   "if (exec 4<>/dev/probe) 2>/dev/null; then exit 1; fi; echo denied") == "denied"
        result = run(*cli, "exec", "--sync", cid, "sh", "-ec", "/bin/digits < /digits.bin")
        assert "CPU_matches=397" in result, result
        print("direct", result, flush=True)
    finally:
        run(*cli, "stopp", pid)
        run(*cli, "rmp", pid)
    check_empty(base, cli, unit)
    print("PASS GPU inference, unassigned sibling denial, failed allocation and cleanup", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", choices=["exec", "libcontainer"], required=True)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--plugin", type=Path, help="also exercise the scheduler and kubelet")
    args = parser.parse_args()
    if not __debug__ or os.geteuid() or Path("/var/lib/kubelet").exists():
        parser.error("use root on a disposable node with no kubelet and enable assertions")
    if run("runc", "list", "-q") or run("ip", "route", "show", "10.238.91.0/24"):
        parser.error("requires an idle node and unused 10.238.91.0/24")
    if run("nvidia-smi", "--query-compute-apps=pid", "--format=csv,noheader"):
        parser.error("GPU already in use")
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-gpu-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        bridge = "gb" + uuid.uuid4().hex[:10]
        unit = "gpu-" + bridge
        configure(base, args.driver, bridge, "")
        cfg = base / "config.toml"
        with cfg.open("a") as f:
            f.write('\n[cdi]\nspec_dirs=["/etc/cdi"]\nallowed_hooks=["/usr/bin/nvidia-cdi-hook"]\n')
        run("nautilusd", "-c", cfg, "--doctor")
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
            "nautilusd", "--config", cfg)
        try:
            end = time.monotonic() + 15
            while not sock.is_socket():
                assert time.monotonic() < end, unit
                time.sleep(.1)
            run("nautilus", "--socket", sock, "load", "-i", args.image.resolve(), "--tag", IMAGE)
            direct(base, cli, unit)
            if args.plugin:
                verify_schedule(base, cli, unit, args.plugin, gpu_image=IMAGE)
        finally:
            run("systemctl", "stop", unit)
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Run on a disposable systemd Linux amd64 or arm64 VM with no other workloads."""
import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from critest_registry import Registry, inventory

ROOT = Path(__file__).resolve().parents[1]
IMAGE = "registry.k8s.io/e2e-test-images/busybox:1.29-2"


def run(*args, timeout=30):
    return subprocess.check_output(args, text=True, timeout=timeout).strip()


def configure(base, driver, bridge, registry):
    for name in ("images", "storage", "containers", "tmp", "netns", "runc", "state",
                 "cni", "plugins", "ipam"):
        (base / name).mkdir()
    for program in ("bridge", "host-local", "loopback"):
        source = (Path("/opt/cni/bin") / program).resolve(strict=True)
        (base / "plugins" / program).symlink_to(source)
    (base / "runtime").symlink_to(Path(shutil.which("runc")).resolve(strict=True))
    chain = dict(cniVersion="0.4.0", name=bridge, plugins=[
        dict(type="loopback"),
        dict(type="bridge", bridge=bridge, isGateway=True, ipam=dict(
            type="host-local", subnet="10.238.91.0/24", routes=[dict(dst="0.0.0.0/0")],
            dataDir=str(base / "ipam")))])
    (base / "cni/lab.conflist").write_text(json.dumps(chain))
    # Edit only keys from the shipped sample, including section-specific path.
    template = (ROOT / "nautilus.toml").read_text()
    values = {
        "runtime": dict(state_dir=base / "state", runc_path=base / "runtime"),
        "runtime.runc": dict(root=base / "runc", path=base / "runtime", driver=driver),
        "cri": dict(listen_address=f"unix://{base}/cri.sock"),
        "network": dict(netns_dir=base / "netns", cni_config_dir=base / "cni",
                        cni_bin_dir=base / "plugins", bridge_name=bridge,
                        subnet="10.238.91.0/24", gateway="10.238.91.1"),
        "storage": dict(registry_mirror=registry, root_dir=base / "storage",
                        image_dir=base / "images", container_dir=base / "containers",
                        tmp_dir=base / "tmp")}
    section = ""
    lines = []
    for line in template.splitlines():
        if line.startswith("["):
            section = line.strip("[]")
        key = line.partition("=")[0].strip()
        if key in values.get(section, {}):
            line = f"{key} = " + json.dumps(str(values[section].pop(key)))
        lines.append(line)
        if line == "[runtime.runc]":
            lines.append("userns_range = { start = 1000, length = 1048576 }")
        if line == "[cri]":
            lines.append(f'nri_socket = "{base}/nri.sock"')
    if any(values.values()):
        raise RuntimeError(f"missing sample keys {values}")
    (base / "config.toml").write_text("\n".join(lines) + "\n")


def check_resources(base):
    for directory in [base / "netns", *(Path("/run/nautilus") / name
                                         for name in ("pidns", "ipcns", "shm", "userns"))]:
        if directory.exists() and any(directory.iterdir()):
            raise RuntimeError(f"namespace or mount left in {directory}")
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            if b"--oci-supervisor" in path.read_bytes().split(b"\0"):
                raise RuntimeError(f"supervisor remains at {path.parent}")
        except FileNotFoundError:
            pass
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        if Path(line.split()[4]).is_relative_to(base):
            raise RuntimeError(f"mount remains under {base}")


def check_empty(base, cli, unit):
    for args in (["pods", "-q"], ["ps", "-a", "-q"]):
        if run(*cli, *args):
            raise RuntimeError(f"workloads remain after {args}")
    check_resources(base)
    if run("runc", "--root", base / "runc", "list", "-q"):
        raise RuntimeError("runtime entries remain")
    pid = run("systemctl", "show", "-p", "MainPID", "--value", unit)
    for children in Path("/proc", pid, "task").glob("*/children"):
        if children.read_text().strip():
            raise RuntimeError(f"daemon children remain in {children}")


def verify(args, base, bridge, unit, registry):
    report = args.results
    configure(base, args.driver, bridge, registry)
    # Mapped root must traverse the parent to reach the prepared bundle.
    base.chmod(0o711)
    sock = base / "cri.sock"
    endpoint = f"unix://{sock}"
    endpoints = ["--runtime-endpoint", endpoint, "--image-endpoint", endpoint]
    cli = ["crictl", "--config=/dev/null", *endpoints]
    version = run("critest", "--version")
    if "v1.37.0" not in version:
        raise RuntimeError("the verification matrix requires critest v1.37.0")
    meta = dict(driver=args.driver, kernel=platform.release(), critest=version,
                crictl=run("crictl", "--version"), runc=run("runc", "--version"),
                daemon=hashlib.sha256(args.daemon.read_bytes()).hexdigest())
    link = base / "daemon-under-test"
    link.symlink_to(args.daemon)
    upgrade = []
    if args.upgrade_to:
        upgrade = ["--upgrade-to", args.upgrade_to]
        meta["upgraded_daemon"] = hashlib.sha256(args.upgrade_to.read_bytes()).hexdigest()
    (report / "environment.json").write_text(json.dumps(meta, indent=2))
    # The restart tests deliberately cycle this isolated unit several times in ten seconds.
    run("systemd-run", "--unit", unit, "--collect", "-p", "StartLimitBurst=12",
        "-p", "TimeoutStopSec=10",
        "-p", "KillMode=process", "-p", "Restart=on-failure", "-p", "RestartSec=1",
        link, "--config", base / "config.toml")
    try:
        end = time.monotonic() + 15
        while not sock.is_socket():
            if time.monotonic() >= end:
                raise RuntimeError("daemon socket did not appear")
            time.sleep(0.1)
        for script, options in [
            ("native_pod_contract.py", ["--dir", base]),
            ("native_ipc_acceptance.py", ["--socket", sock, "--start", "100000",
                                          "--restart-unit", unit]),
            ("native_restart_acceptance.py", ["--socket", sock, "--unit", unit, *upgrade]),
        ]:
            output = run(sys.executable, ROOT / "tests" / script, "--image", IMAGE,
                         *options, timeout=180)
            print(output, flush=True)
            (report / (script + ".log")).write_text(output + "\n")
            check_empty(base, cli, unit)
        result = report / "critest.json"
        with (report / "critest.log").open("w") as log:
            subprocess.run(["critest", *endpoints, "--nri-socket", base / "nri.sock",
                            "--ginkgo.seed=41", "--ginkgo.no-color",
                            f"--ginkgo.json-report={result}"], stdout=log,
                           stderr=subprocess.STDOUT, timeout=420, check=True)
        specs = [s for s in json.loads(result.read_text())[0]["SpecReports"] if s["LeafNodeType"] == "It"]
        counts = {state: sum(s["State"] == state for s in specs) for state in ("passed", "failed", "skipped")}
        print(counts, flush=True)
        if len(specs) != 142 or counts != dict(passed=137, failed=0, skipped=5):
            raise RuntimeError("unexpected critest results")
        check_empty(base, cli, unit)
    finally:
        try:
            if sock.is_socket():
                for pod in run(*cli, "pods", "-q").splitlines():
                    run(*cli, "stopp", pod)
                    run(*cli, "rmp", pod)
        finally:
            run("systemctl", "stop", unit)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--upgrade-to", type=Path, help="replace the test executable on first pipe restart")
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--results", type=Path, required=True)
    args = parser.parse_args()
    args.daemon = args.daemon.resolve(strict=True)
    if os.geteuid() or platform.machine() not in ("x86_64", "aarch64"):
        parser.error("use root on a disposable amd64 or arm64 Linux VM")
    if not __debug__ or os.getenv("PYTHONOPTIMIZE"):
        parser.error("verification requires Python assertions")
    if run("runc", "list", "-q") or run("ip", "route", "show", "10.238.91.0/24"):
        parser.error("requires an idle node and unused 10.238.91.0/24")
    args.results = args.results.resolve()
    args.results.mkdir(parents=True)
    bridge = "nt" + uuid.uuid4().hex[:10]
    unit = f"nautilus-{bridge}"
    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as srv:
        srv.routes = inventory(args.cache, False)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        base = Path(tempfile.mkdtemp(prefix="nt-", dir="/var/lib"))
        print(f"Using {base} and unit {unit}", flush=True)
        try:
            check_resources(base)
            verify(args, base, bridge, unit, f"127.0.0.1:{srv.server_port}")
            check_resources(base)
            shutil.rmtree(base)
        finally:
            srv.shutdown()
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "delete", bridge)
    (args.results / "clean").touch()


if __name__ == "__main__":
    main()

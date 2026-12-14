#!/usr/bin/env python3
"""Scrape the daemon during isolated CRI workloads, including a real Pod VM."""
import argparse
import socket
import urllib.request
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
    for name in ("daemon", "assets", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    parser.add_argument("--trace", choices=["0.0", "1.0"], help="also check OTLP sampling")
    args = parser.parse_args()
    bridge = "ar" + uuid.uuid4().hex[:10]
    unit = "transfer-" + bridge
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-metrics-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cri = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            addr = "127.0.0.1:" + str(listener.getsockname()[1])
        assets = args.assets.resolve()
        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = inventory(args.cache, False)
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            cfg = base / "config.toml"
            cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                                   "vm_workloads_enabled = true").replace(
                "[metrics]", f'[metrics]\nlisten = "{addr}"') + f"""
[runtime.sandboxes.vm]
vmm = "{assets}/cloud-hypervisor-static"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest41.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
            collector = None
            if args.trace:
                from trace_collector import Collector
                collector = Collector(cfg, float(args.trace))
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                args.daemon.resolve(), "--config", cfg)
            try:
                end = time.monotonic() + 45
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)

                def scrape():
                    with urllib.request.urlopen("http://" + addr + "/metrics", timeout=4) as r:
                        assert r.status == 200 and r.headers.get_content_type() == "text/plain"
                        return r.read().decode()

                while not any(h.get("name") == "vm" for h in json.loads(run(*cri, "info"))["runtimeHandlers"]):
                    assert time.monotonic() < end
                    time.sleep(.25)
                scrape()
                run(*cri, "pull", IMAGE)
                misses = ["private-" + uuid.uuid4().hex for _ in range(12)]
                for token in misses:
                    result = subprocess.run([*cri, "pull", IMAGE.rsplit(":", 1)[0] + ":" + token],
                                            capture_output=True, timeout=15)
                    assert result.returncode
                ids = []
                for handler in ("runc", "vm"):
                    namespace = dict(network=0, pid=1, ipc=0)
                    linux = dict(security_context=dict(namespace_options=namespace))
                    if handler == "vm":
                        linux.update(resources=dict(memory_limit_in_bytes=192 << 20),
                                     overhead=dict(memory_limit_in_bytes=64 << 20))
                    pod = base / "pod.json"
                    pod.write_text(json.dumps(dict(metadata=dict(name="metrics", uid=str(uuid.uuid4()),
                        namespace="test"), linux=linux, log_directory=root)))
                    pid = run(*cri, "runp", "--runtime", handler, pod)
                    ids.append(pid)
                    try:
                        assert json.loads(run(*cri, "inspectp", pid))["status"]["state"] == "SANDBOX_READY"
                        assert pid not in scrape()
                    finally:
                        run(*cri, "stopp", pid)
                        run(*cri, "rmp", pid)
                run(*cri, "rmi", IMAGE)
                check_empty(base, cri, unit)
                data = scrape()
                assert all(v not in data for v in [IMAGE, root, *misses])
                counts = [line for line in data.splitlines() if line.startswith("nautilus_operation_duration_seconds_count{")]

                def count(component, operation, outcome="ok"):
                    rows = [line for line in counts if all(f'{k}="{v}"' in line for k, v in
                            (("component", component), ("operation", operation), ("outcome", outcome)))]
                    assert len(rows) == 1, (operation, counts)
                    return float(rows[0].split()[-1])

                assert count("cri", "RunPodSandbox") == 2
                assert count("cri", "PullImage", "error") == len(misses)
                assert count("network", "add") >= 1 and count("network", "del") >= 1
                assert count("storage", "pull") == 1 and count("storage", "pull", "error") == len(misses)
                assert count("vm", "launch") >= 1 and count("vm", "remove") >= 1
                if collector:
                    collector.check([IMAGE, root, *misses, *ids])
                    collector.close()
                    collector = None
                    begin = time.monotonic()
                    for _ in range(20):
                        run(*cri, "version")
                    assert time.monotonic() - begin < 5, "collector outage blocked CRI"
                    print("PASS OTLP ratio, trace relationships and offline collector", args.trace)
                print("PASS CRI, CNI, storage, VM, bounded labels and cleanup", len(counts))
            finally:
                if collector:
                    collector.close()
                run("systemctl", "stop", unit)
                server.shutdown()
                if Path("/sys/class/net", bridge).exists():
                    run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

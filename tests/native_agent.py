#!/usr/bin/env python3
"""Verify opt-in standalone agent policy on a disposable Linux node, using native OCI or a Pod VM."""
import argparse
import base64
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import shutil
import socket
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import ARCH, Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "client", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    parser.add_argument("--plugin", type=Path)
    parser.add_argument("--assets", type=Path, help="exercise the VM handler with these guest assets")
    args = parser.parse_args()
    if args.assets and args.plugin:
        parser.error("NRI plugin checks require native OCI")
    runtime = "vm" if args.assets else "runc"
    timeout = 30 if args.assets else 12
    bridge = "ar" + uuid.uuid4().hex[:10]
    unit = "transfer-" + bridge
    # Retain the full state for recovery if cleanup fails.
    base = Path(tempfile.mkdtemp(dir="/var/lib", prefix="nt-agent-"))
    try:
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cri = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        cli = [args.client.resolve(), "--socket", sock]
        repo = IMAGE.rsplit(":", 1)[0]
        routes = inventory(args.cache, False, image=IMAGE)
        index = routes[f"/v2/{repo}/manifests/{IMAGE.rsplit(':', 1)[1]}"][0]
        digest = next(m["digest"] for m in json.loads(index.read_bytes())["manifests"]
                      if m["platform"]["os"] == "linux" and m["platform"]["architecture"] == ARCH)
        pinned = repo + "@" + digest
        proofs = base / (digest.replace(":", "-") + ".jsonl")
        key = base / "trusted.pem"
        old, new = base / "old", base / "new"
        for private in (old, new):
            run("openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-out", private)

        def trust(private):
            run("openssl", "pkey", "-in", private, "-pubout", "-out", key)

        def sign(private, name=repo, claim=digest, corrupt=False):
            message = json.dumps({"critical": {"type": "cosign container image signature",
                                  "identity": {"docker-reference": name},
                                  "image": {"docker-manifest-digest": claim}}}).encode()
            signature = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", private],
                                                input=message)
            if corrupt:
                signature = signature[:-1] + bytes([signature[-1] ^ 1])
            return json.dumps({"Payload": base64.b64encode(message).decode(),
                               "Base64Signature": base64.b64encode(signature).decode()}) + "\n"

        def reject(reason, *cmd):
            result = subprocess.run(cmd, text=True, capture_output=True, timeout=20)
            assert result.returncode and reason in result.stderr.lower(), result

        def wait_empty(timeout):
            end = time.monotonic() + timeout
            while run(*cri, "pods", "-q") or any((base / "netns").iterdir()):
                assert time.monotonic() < end
                time.sleep(.2)

        trust(old)
        proofs.write_text(sign(old))
        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = routes
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            cfg = base / "config.toml"
            if args.assets:
                assets = args.assets.resolve()
                cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                                       "vm_workloads_enabled = true") + f"""
[runtime.sandboxes.vm]
vmm = "{assets}/cloud-hypervisor-static"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest41.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
            with cfg.open("a") as f:
                f.write(f'\n[registry.verification]\nsignature_dir = "{base}"\n'
                        f'[registry.verification.keys]\n"{repo}" = ["{key}"]\n'
                        f'\n[agent]\nallowed_images=["{pinned}"]\n'
                        f'cpu_millis=500\nmemory_bytes=100663296\ntimeout_secs={timeout}\n')
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                "-p", "KillMode=process", args.daemon.resolve(), "--config", cfg)
            try:
                def ready():
                    end = time.monotonic() + 45
                    while time.monotonic() < end:
                        result = subprocess.run([*cri, "info"], capture_output=True, timeout=5)
                        if result.returncode == 0 and (not args.assets or any(
                                h.get("name") == "vm" for h in json.loads(result.stdout).get("runtimeHandlers", []))):
                            return
                        time.sleep(.2)
                    raise TimeoutError(f"{runtime} unavailable: {result}")

                ready()
                run(*cri, "pull", IMAGE)
                run(*cli, "workspace", "create", "agent")
                common = [*cli, "run", "-d", "--runtime", runtime, "--workspace", "agent"]
                start = [*common, "--agent"]
                reject("agent", *cli, "run", "-d", "--runtime", "wasi",
                       "--agent", "--workspace", "agent", pinned, "true")
                reject("agent", *start, IMAGE, "true")
                reject("agent", *start, "--memory", "1g", pinned, "true")
                reject("agent", *start, "-p", "18085:80", pinned, "true")
                reject("agent", *cli, "run", "-d", "--agent", pinned, "true")
                proofs.unlink()
                reject("signature", *start, pinned, "true")
                proofs.write_text(sign(new))
                reject("signature", *start, pinned, "true")
                proofs.write_text(sign(old))
                wait_empty(5)
                # Alternate order and keep both CLI paths on the same pre-pulled image.
                normal = [*common, "--cpus", "0.5", "--memory", "224m" if args.assets else "96m"]
                for pair in [(normal, start), (start, normal), (normal, start)]:
                    for options in pair:
                        begin = time.monotonic()
                        cid = run(*options, pinned, "sleep", "120")
                        boot = run(*cli, "exec", cid, "cat", "/proc/sys/kernel/random/boot_id")
                        elapsed = time.monotonic() - begin
                        print(runtime, "agent" if options == start else "ordinary",
                              "first_exec_ms", round(elapsed * 1000, 2), "boot", uuid.UUID(boot), flush=True)
                        run(*cli, "rm", "-f", cid)
                        wait_empty(10)
                # VM readiness probing still requires the ordinary CNI configuration.
                if not args.assets:
                    (base / "plugins/bridge").unlink()
                if args.plugin:
                    from native_nri import plugin, send
                    with plugin(base, args.plugin.resolve(), "conflict"):
                        reject("nri", *start, pinned, "true")
                    wait_empty(5)
                begin = time.monotonic()
                cid = run(*start, "--env", "PRIVATE=AUDIT_SECRET_MARKER", pinned, "sh", "-ec",
                          "echo persists >/workspace/token; exec sleep 120")

                def execute(cmd):
                    return run(*cli, "exec", cid, "sh", "-ec", cmd)

                assert execute("cat /workspace/token") == "persists"
                execute("if touch /forbidden; then exit 1; fi; "
                        "grep -q '^NoNewPrivs:.*1' /proc/1/status; "
                        "grep -q '^CapEff:.*0000000000000000' /proc/1/status")
                assert execute("grep -c ' /workspace ' /proc/mounts") == "1"
                devices = execute("cat /proc/net/dev").splitlines()[2:]
                assert [d.split(":")[0].strip() for d in devices] == ["lo"], devices
                routes = execute("cat /proc/net/route")
                assert not [r for r in routes.splitlines()[1:] if r.split()[0] != "lo"]
                assert execute("ip route show") == ""
                with socket.socket() as listener:
                    # The ordinary control created this private CNI gateway on the host.
                    host = "10.238.91.1"
                    listener.bind((host, 0))
                    listener.listen(2)
                    with socket.create_connection(listener.getsockname(), timeout=2):
                        listener.accept()[0].close()
                    port = listener.getsockname()[1]
                    execute(f"command -v nc >/dev/null; if nc -w 1 {host} {port} </dev/null; then exit 1; fi")
                    listener.setblocking(False)
                    try:
                        listener.accept()[0].close()
                        raise AssertionError("session reached host listener")
                    except BlockingIOError:
                        pass
                if args.plugin:
                    with plugin(base, args.plugin.resolve(), "memory", sync=f"SYNC {cid} 100663296") as peer:
                        send(peer, "update", cid, "FAILED 1")
                        send(peer, "evict", cid, "ERROR")
                boot = execute("cat /proc/sys/kernel/random/boot_id")
                if args.assets:
                    assert uuid.UUID(boot) != uuid.UUID(Path("/proc/sys/kernel/random/boot_id").read_text().strip())
                    pod, = run(*cri, "pods", "-q").split()
                    info = json.loads(run(*cri, "inspectp", pod))
                    assert info["nautilus.vm"]["bootId"] == boot
                    assert not (info["status"].get("network") or {}).get("ip")
                    spec = json.loads(run(*cri, "inspect", cid))["status"]["resources"]["linux"]
                    assert int(spec["cpuQuota"]) == 50000 and int(spec["cpuPeriod"]) == 100000
                    assert int(spec["memoryLimitInBytes"]) == 96 << 20
                    stats = json.loads(run(*cri, "stats", "--id", cid, "-o", "json"))["stats"][0]
                    assert sum(int(stats["memory"][k]["value"])
                               for k in ("workingSetBytes", "availableBytes")) == 96 << 20
                    group, = Path("/sys/fs/cgroup").rglob(f"nautilus-vm-{pod}-*.service")
                    assert (group / "cpu.max").read_text().split() == ["50000", "100000"]
                    assert int((group / "memory.max").read_text()) == 288 << 20
                else:
                    assert execute("cat /sys/fs/cgroup/memory.max") == "100663296"
                    assert execute("cat /sys/fs/cgroup/cpu.max") == "50000 100000"
                reject("agent", *cri, "update", "--memory", "134217728", cid)
                time.sleep(3)
                run("systemctl", "restart", unit)
                ready()
                assert execute("cat /proc/sys/kernel/random/boot_id") == boot
                assert execute("cat /workspace/token") == "persists"
                wait_empty(timeout + 4)
                took = time.monotonic() - begin
                assert timeout - 1 <= took < timeout + 3, took
                reopened = run(*start, pinned, "sleep", "30")
                assert run(*cli, "exec", reopened, "cat", "/workspace/token") == "persists"
                run(*cli, "rm", "-f", reopened)
                wait_empty(10)
                run(*start, pinned, "true")
                wait_empty(10)
                run(*cli, "workspace", "rm", "agent")
                log = run("journalctl", "-u", unit, "--no-pager", "-o", "cat")
                audit = [line for line in log.splitlines() if "agent_session" in line]
                for action in ["admitted", "denied", "expired", "removed"]:
                    assert any(action in line for line in audit), (action, audit)
                assert "AUDIT_SECRET_MARKER" not in log
                check_empty(base, cri, unit)
                if args.assets:
                    assert not any((base / "state/vms").glob("*.json"))
                    assert not run("systemctl", "list-units", "--no-legend",
                                   "nautilus-vm-*.service", "nautilus-virtiofs-*.service")
                print("PASS agent admission, no egress, workspace, caps, cgroups, audit and expiry", round(took, 2))
            finally:
                for line in run(*cli, "ps", "-a").splitlines()[1:]:
                    if line.strip():
                        run(*cli, "rm", "-f", line.split()[0])
                run("systemctl", "stop", unit)
                server.shutdown()
                if Path("/sys/class/net", bridge).exists():
                    run("ip", "link", "del", bridge)
    finally:
        check_resources(base)
    shutil.rmtree(base)


if __name__ == "__main__":
    main()

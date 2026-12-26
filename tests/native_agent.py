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
    parser.add_argument("--faults", action="store_true", help="exercise expiry across downtime and retry after guest loss")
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

        expected_ids = set()
        expected_ns = set()

        def container_ids():
            return {line.split()[0] for line in run(*cli, "ps", "-a").splitlines()[1:]}

        def wait_empty(timeout):
            end = time.monotonic() + timeout
            while (container_ids() != expected_ids
                   or set((base / "netns").iterdir()) != expected_ns):
                assert time.monotonic() < end, (expected_ids, container_ids(), expected_ns)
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
            pause = base / "pause-once"
            daemon = [args.daemon.resolve()]
            if args.faults:
                # Delay only the next activation of this transient unit.
                daemon = ["/bin/sh", "-ec", 'if [ -f "$1" ]; then rm "$1"; sleep 6; fi; shift; exec "$@"',
                          "test-daemon", pause, *daemon]
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                "-p", "KillMode=process", *daemon, "--config", cfg)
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
                limits = ["--cpus", "0.5", "--memory", "224m" if args.assets else "96m"]
                normal = [*common, *limits]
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
                    (base / "plugins/bridge").rename(base / "saved-bridge")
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

                def guest_time():
                    before = time.time()
                    epoch = int(execute("date +%s"))
                    after = time.time()
                    assert before - 2 <= epoch <= after + 2, (before, epoch, after)
                    return epoch

                if args.assets:
                    initial_epoch = guest_time()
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
                pod = json.loads(run(*cli, "inspect", cid))["Sandbox"]["Id"]
                if args.assets:
                    assert uuid.UUID(boot) != uuid.UUID(Path("/proc/sys/kernel/random/boot_id").read_text().strip())
                    info = json.loads(run(*cri, "inspectp", pod))
                    assert info["nautilus.vm"]["bootId"] == boot
                    assert not (info["status"].get("network") or {}).get("ip")
                    spec = json.loads(run(*cri, "inspect", cid))["status"]["resources"]["linux"]
                    assert int(spec["cpuQuota"]) == 50000 and int(spec["cpuPeriod"]) == 100000
                    assert int(spec["memoryLimitInBytes"]) == 96 << 20
                    # Standalone containers are hidden from kubelet's ListContainerStats.
                    assert cid[:12] in run(*cli, "stats", cid)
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
                if args.assets:
                    assert guest_time() > initial_epoch
                assert execute("cat /workspace/token") == "persists"
                if args.faults:
                    reject("in use", *start, pinned, "sh", "-c", "echo collision >/workspace/token")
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
                if args.faults:
                    if not args.assets:
                        (base / "saved-bridge").rename(base / "plugins/bridge")
                    run(*cli, "workspace", "create", "peer")
                    peer_name = str(uuid.uuid4())
                    peer = run(*common[:-1], "peer", "--name", peer_name, *limits, pinned,
                               "sh", "-ec", "echo peer >/workspace/token; "
                               "while :; do echo x >>/workspace/progress; sleep 1; done")
                    expected_ids = container_ids()
                    only, = expected_ids
                    assert peer.startswith(only)
                    # A UUID can also be a name. Resolve before dispatching side effects.
                    for target in (peer, only, peer_name):
                        result = subprocess.run([*cli, "exec", target, "sh", "-c",
                                                 "echo x >>/workspace/once; exit 17"], timeout=10)
                        assert result.returncode == 17
                    assert run(*cli, "exec", peer, "cat", "/workspace/once") == "x\nx\nx"
                    expected_ns = set((base / "netns").iterdir())

                    def progress():
                        return int(run(*cli, "exec", peer, "sh", "-ec",
                                       "wc -l </workspace/progress"))

                    def fingerprint():
                        return run(*cli, "exec", peer, "sha256sum",
                                   "/proc/sys/kernel/random/boot_id", "/workspace/token")

                    original = fingerprint()
                    before = progress()

                    def identity(container):
                        return json.loads(run(*cli, "inspect", container))["Sandbox"]["Id"]

                    def retry_cleanup(owner):
                        # crictl rmp preflights PodSandboxStatus, which returns NotFound
                        # after expiry. Send the CRI requests directly (field 1 is the ID).
                        raw = str(uuid.UUID(owner)).encode()
                        payload = bytes([10, len(raw)]) + raw
                        frame = bytes([0]) + len(payload).to_bytes(4, "big") + payload
                        for method in ("StopPodSandbox", "RemovePodSandbox") * 2:
                            headers = subprocess.check_output([
                                "curl", "-sS", "--unix-socket", sock, "--http2-prior-knowledge",
                                "-H", "Content-Type: application/grpc", "-H", "te: trailers",
                                "-D", "-", "-o", "/dev/null", "--data-binary", "@-",
                                "http://localhost/runtime.v1.RuntimeService/" + method,
                            ], input=frame, timeout=30)
                            assert b"grpc-status: 0" in headers.splitlines(), (method, headers)
                        wait_empty(10)

                    started = time.monotonic()
                    task = run(*start, pinned, "sh", "-ec", "echo recovered >/workspace/token; exec sleep 120")
                    owner = identity(task)
                    assert run(*cli, "exec", task, "cat", "/workspace/token") == "recovered"
                    pause.touch()
                    time.sleep(max(0, started + timeout - 3 - time.monotonic()))
                    down = time.monotonic()
                    run("systemctl", "restart", unit)
                    ready()
                    up = time.monotonic()
                    assert down < started + timeout < up
                    wait_empty(8)
                    finished = time.monotonic()
                    print("restart_to_ready_s", round(up-down, 3), "cleanup_after_ready_s",
                          round(finished-up, 3), "cleanup_after_nominal_expiry_s",
                          round(finished-started-timeout, 3))
                    retry_cleanup(owner)
                    after = progress()
                    assert after > before and fingerprint() == original
                    if args.assets:
                        task = run(*start, pinned, "sleep", "120")
                        lost = identity(task)
                        service, = Path("/sys/fs/cgroup").rglob(f"nautilus-vm-{lost}-*.service")
                        # Block only final rmdir. A foreign file must survive the failed attempt.
                        obstacle = base / "state/vms" / lost / "unowned"
                        obstacle.touch(exist_ok=False)
                        try:
                            run("systemctl", "kill", "--signal=SIGKILL", service.name)
                            end = time.monotonic() + timeout + 10
                            while True:
                                journal = run("journalctl", "-u", unit, "--no-pager", "-o", "cat")
                                if any(lost in line and "agent_session cleanup retry" in line
                                       for line in journal.splitlines()):
                                    break
                                assert time.monotonic() < end, journal[-1500:]
                                time.sleep(.25)
                            assert obstacle.exists()
                        finally:
                            obstacle.unlink()
                        wait_empty(12)
                        retry_cleanup(lost)
                        assert progress() > after and fingerprint() == original
                    task = run(*start, pinned, "sleep", "120")
                    assert run(*cli, "exec", task, "cat", "/workspace/token") == "recovered"
                    run(*cli, "rm", "-f", task)
                    wait_empty(10)
                    print("peer progress", before, after, progress(), "boot and token unchanged")
                    run(*cli, "rm", "-f", peer)
                    expected_ids.clear()
                    expected_ns.clear()
                    wait_empty(10)
                    run(*cli, "workspace", "rm", "peer")
                run(*cli, "workspace", "rm", "agent")
                log = run("journalctl", "-u", unit, "--no-pager", "-o", "cat")
                audit = [line for line in log.splitlines() if "agent_session" in line]
                for action in ["admitted", "denied", "expired", "removed"]:
                    assert any(action in line for line in audit), (action, audit)
                if args.faults:
                    for action in ["admitted", "denied", "expired", "removed"]:
                        assert any(pod in line and "agent_session " + action in line for line in audit), audit
                    if args.assets:
                        assert any(lost in line and "agent_session removed" in line for line in audit), audit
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

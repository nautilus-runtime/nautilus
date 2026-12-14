#!/usr/bin/env python3
"""Verify opt-in standalone agent policy on disposable native OCI nodes."""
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
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "client", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    parser.add_argument("--plugin", type=Path)
    args = parser.parse_args()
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
        digest = "sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a"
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
            while len(run(*cli, "ps", "-a").splitlines()) > 1 or any((base / "netns").iterdir()):
                assert time.monotonic() < end
                time.sleep(.2)

        trust(old)
        proofs.write_text(sign(old))
        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = inventory(args.cache, False)
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            cfg = base / "config.toml"
            with cfg.open("a") as f:
                f.write(f'\n[registry.verification]\nsignature_dir = "{base}"\n'
                        f'[registry.verification.keys]\n"{repo}" = ["{key}"]\n'
                        f'\n[agent]\nallowed_images=["{pinned}"]\n'
                        'cpu_millis=500\nmemory_bytes=100663296\ntimeout_secs=12\n')
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                "-p", "KillMode=process", args.daemon.resolve(), "--config", cfg)
            try:
                end = time.monotonic() + 20
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)
                run(*cri, "pull", IMAGE)
                run(*cli, "workspace", "create", "agent")
                start = [*cli, "run", "-d", "--agent", "--workspace", "agent"]
                reject("agent", *start, IMAGE, "true")
                reject("agent", *start, "--memory", "1g", pinned, "true")
                reject("agent", *start, "-p", "18085:80", pinned, "true")
                reject("agent", *cli, "run", "-d", "--agent", pinned, "true")
                proofs.write_text(sign(new))
                reject("signature", *start, pinned, "true")
                proofs.write_text(sign(old))
                wait_empty(5)
                # No CNI dependency for a standalone session with no external network.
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
                assert execute("ls /sys/class/net") == "lo"
                routes = execute("cat /proc/net/route")
                assert not [r for r in routes.splitlines()[1:] if r.split()[0] != "lo"]
                assert execute("ip route show") == ""
                with socket.socket() as listener:
                    listener.bind(("192.0.2.41", 0))
                    listener.listen(2)
                    with socket.create_connection(listener.getsockname(), timeout=2):
                        listener.accept()[0].close()
                    port = listener.getsockname()[1]
                    execute(f"command -v nc >/dev/null; if nc -w 1 192.0.2.41 {port} </dev/null; then exit 1; fi")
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
                assert execute("cat /sys/fs/cgroup/memory.max") == "100663296"
                assert execute("cat /sys/fs/cgroup/cpu.max") == "50000 100000"
                reject("agent", *cri, "update", "--memory", "134217728", cid)
                time.sleep(3)
                run("systemctl", "restart", unit)
                end = time.monotonic() + 5
                while subprocess.run([*cri, "version"], capture_output=True, timeout=3).returncode:
                    assert time.monotonic() < end
                    time.sleep(.1)
                assert execute("cat /workspace/token") == "persists"
                wait_empty(16)
                took = time.monotonic() - begin
                assert 11 <= took < 15, took
                run(*start, pinned, "sh", "-ec", "test -f /workspace/token; exit 0")
                wait_empty(6)
                run(*cli, "workspace", "rm", "agent")
                log = run("journalctl", "-u", unit, "--no-pager", "-o", "cat")
                audit = [line for line in log.splitlines() if "agent_session" in line]
                for action in ["admitted", "denied", "expired", "removed"]:
                    assert any(action in line for line in audit), (action, audit)
                assert "AUDIT_SECRET_MARKER" not in log
                check_empty(base, cri, unit)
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

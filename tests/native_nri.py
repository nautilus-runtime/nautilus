#!/usr/bin/env python3
"""Exercise NRI admission, updates and eviction with a real upstream Go peer."""
import argparse
from contextlib import contextmanager
import select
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


def read(peer):
    assert select.select([peer.stdout], [], [], 12)[0], "NRI peer timeout"
    data = peer.stdout.readline().decode().strip()
    assert data, peer.poll()
    return data


@contextmanager
def plugin(base, binary, mode, index="01", sync=None):
    peer = subprocess.Popen([binary, base / "nri.sock", index, mode],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    try:
        if sync:
            got = read(peer)
            assert got == sync, (got, sync)
        assert read(peer) == "READY"
        yield peer
    finally:
        peer.stdin.close()
        peer.wait(timeout=5)
        peer.stdout.close()


def send(peer, method, cid, result="FAILED 0"):
    peer.stdin.write(f"{method} {cid}\n".encode())
    response = read(peer)
    assert response.startswith(result), (method, response, result)


def verify(base, cli, unit, binary):
    pod, container = base / "pod.json", base / "ctr.json"
    pod.write_text(json.dumps(dict(metadata=dict(name="test", namespace="test", uid=str(uuid.uuid4())),
                                   log_directory=str(base), linux={})))
    pid = run(*cli, "runp", pod)

    def create(reject=None):
        cfg = dict(metadata=dict(name="test-" + uuid.uuid4().hex[:8]),
                   image=dict(image=IMAGE), command=["sleep", "100"])
        container.write_text(json.dumps(cfg))
        before = set((base / "containers").iterdir())
        if reject:
            proc = subprocess.run([*cli, "create", pid, container, pod], capture_output=True,
                                  text=True, timeout=20)
            assert proc.returncode and reject.lower() in proc.stderr.lower(), proc
            after = set((base / "containers").iterdir())
            assert before == after, (before, after, proc.stderr)
            assert not run(*cli, "ps", "-a", "-q")
            return
        return run(*cli, "create", pid, container, pod)

    def limits(cid, memory, live=True):
        report = json.loads(run(*cli, "inspect", cid))["status"]
        linux = report["resources"]["linux"]
        assert int(linux["memoryLimitInBytes"]) == memory, report
        assert int(linux["cpuQuota"]) == 50000 and int(linux["cpuPeriod"]) == 100000
        if live:
            assert run(*cli, "exec", "--sync", cid, "cat", "/sys/fs/cgroup/memory.max") == str(memory)
            assert run(*cli, "exec", "--sync", cid, "cat", "/sys/fs/cgroup/cpu.max") == "50000 100000"

    try:
        with plugin(base, binary, "error"):
            create("NRI")
        with plugin(base, binary, "disconnect"):
            create("NRI")
        with plugin(base, binary, "invalid"):
            create("NRI")
        with plugin(base, binary, "memory") as peer:
            with plugin(base, binary, "conflict", "02"):
                create("NRI")
            with plugin(base, binary, "cpu", "03"):
                cid = create()
                limits(cid, 96 << 20, False)
                run(*cli, "start", cid)
                limits(cid, 96 << 20)
                send(peer, "bad", cid, "FAILED 1")
                send(peer, "tiny", cid, "FAILED 1")
                send(peer, "duplicate", cid, "ERROR")
                limits(cid, 96 << 20)
                send(peer, "update", cid)
                limits(cid, 128 << 20)
        with plugin(base, binary, "memory", sync=f"SYNC {cid} {128 << 20}") as peer:
            refused = subprocess.run([*cli, "update", "--memory", str(64 << 20), cid],
                                     text=True, capture_output=True, timeout=15)
            assert refused.returncode and "unexpected update" in refused.stderr, refused
            limits(cid, 128 << 20)
            run(*cli, "update", "--memory", str(113 << 20), cid)
            assert read(peer) == f"UPDATED {cid} {112 << 20}"
            limits(cid, 112 << 20)
            send(peer, "update", cid)
            limits(cid, 128 << 20)
            send(peer, "evict", cid)
            assert json.loads(run(*cli, "inspect", cid))["status"]["state"] == "CONTAINER_EXITED"
            send(peer, "evict", cid)
            send(peer, "update", cid, "FAILED 1")
            run(*cli, "rm", cid)
            send(peer, "update", cid, "FAILED 1")
    finally:
        run(*cli, "stopp", pid)
        run(*cli, "rmp", pid)
    check_empty(base, cli, unit)
    print("PASS NRI adjustment, rejection, conflict, retry, live updates, reconnect and eviction")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plugin", type=Path, required=True)
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    bridge = "cd" + uuid.uuid4().hex[:10]
    unit = "nri-" + bridge
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-nri-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = inventory(args.cache, False)
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                args.daemon.resolve(), "--config", base / "config.toml")
            try:
                end = time.monotonic() + 30
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)
                run(*cli, "pull", IMAGE)
                verify(base, cli, unit, args.plugin.resolve())
            finally:
                run("systemctl", "stop", unit)
                server.shutdown()
                if Path("/sys/class/net", bridge).exists():
                    run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

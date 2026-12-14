#!/usr/bin/env python3
"""Exercise process ownership on a disposable systemd/cgroup v2 external-runc node."""
import argparse
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import time
import uuid


def eventually(condition):
    for _ in range(150):
        if condition():
            return
        time.sleep(0.02)
    raise AssertionError("timed out waiting for " + condition.__doc__)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--daemon-pid", type=int, required=True)
    parser.add_argument("--image", required=True, help="Pulled BusyBox with setsid")
    args = parser.parse_args()
    endpoint = "unix://" + args.socket
    cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", endpoint,
           "--image-endpoint", endpoint]

    def cri(*command):
        return subprocess.check_output([*cli, *command], text=True, timeout=30).strip()

    @contextmanager
    def workload(command, host_pid=False):
        name = "external-" + uuid.uuid4().hex[:10]
        linux = {"security_context": {"namespace_options": {"pid": 2 if host_pid else 1}}}
        with tempfile.TemporaryDirectory() as tmp:
            pod = Path(tmp) / "pod.json"
            app = Path(tmp) / "app.json"
            pod.write_text(json.dumps({"metadata": {"name": name, "uid": name,
                                                     "namespace": "default"}, "linux": linux}))
            app.write_text(json.dumps({"metadata": {"name": name}, "linux": linux,
                                       "image": {"image": args.image}, "command": command}))
            sandbox = cri("runp", "--runtime", "runc", str(pod))
            try:
                cid = cri("create", sandbox, str(app), str(pod))
                cri("start", cid)
                yield cid
            finally:
                cri("stopp", sandbox)
                cri("rmp", sandbox)

    def processes(cid):
        state = json.loads(subprocess.check_output(["runc", "state", cid], timeout=10))
        init = state["pid"]
        status = Path(f"/proc/{init}/status").read_text().splitlines()
        assert f"PPid:\t{args.daemon_pid}" in status, "init was not adopted by this daemon"
        relative = Path(f"/proc/{init}/cgroup").read_text().strip().split("::", 1)[1]
        assert relative.endswith((f"/runc-{cid}.scope", f"/nautilus-{cid}.scope"))
        group = Path("/sys/fs/cgroup" + relative) / "cgroup.procs"
        return lambda: set(group.read_text().split()) - {str(init)}

    with workload(["/bin/sh", "-c", "exit 37"]) as cid:
        def exited():
            """the actual init exit code"""
            status = json.loads(cri("inspect", cid))["status"]
            return status["state"] == "CONTAINER_EXITED" and status["exitCode"] == 37

        eventually(exited)
        print("PASS init exited with 37")

    with workload(["/bin/sleep", "300"]) as cid:
        tenants = processes(cid)
        def alone():
            """tenant cleanup without terminating init"""
            return not tenants()

        # A successful protocol upgrade alone cannot tell a PTY from pipes.
        master, slave = pty.openpty()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            script = "test -t 0 && test -t 1 && test -t 2 && echo tty-ok >&2"
            result = subprocess.run([*cli, "exec", "-i", "-t", cid, "sh", "-c", script],
                                    stdin=slave, stdout=slave, stderr=subprocess.PIPE, timeout=10)
            assert result.returncode == 0 and b"tty-ok" not in result.stderr, result
            assert select.select([master], [], [], 2)[0] and b"tty-ok" in os.read(master, 4096)
            eventually(alone)

            def started_tty():
                """the sleeping exec tenant on its own PTY"""
                current = tenants()
                if len(current) != 1:
                    return False
                try:
                    return os.readlink(f"/proc/{next(iter(current))}/fd/0").startswith("/dev/pts/")
                except FileNotFoundError:
                    return False

            with subprocess.Popen([*cli, "exec", "-i", "-t", cid, "sleep", "120"],
                                  stdin=slave, stdout=slave) as client:
                try:
                    eventually(started_tty)
                    tenant = next(iter(tenants()))
                finally:
                    client.kill()
            eventually(alone)
            assert not Path("/proc", tenant).exists(), "unreaped terminal exec tenant"
        finally:
            os.close(slave)
            os.close(master)
        print("PASS exec PTY on all descriptors, merged stderr and disconnect cleanup")

        for mode in (["--sync"], []):
            with subprocess.Popen([*cli, "exec", *mode, cid, "sleep", "120"]) as client:
                try:
                    def started():
                        """a single live exec tenant"""
                        return len(tenants()) == 1

                    eventually(started)
                    pid = next(iter(tenants()))
                finally:
                    client.kill()
            eventually(alone)
            assert not Path("/proc", pid).exists(), "unreaped exec tenant"
        failed = subprocess.run([*cli, "exec", "--sync", "--timeout", "1", cid, "sleep", "120"],
                                capture_output=True, timeout=10)
        assert failed.returncode and b"timed out" in failed.stderr
        assert alone()
        assert cri("exec", "--sync", cid, "echo", "alive") == "alive"
        print("PASS stream disconnect, sync disconnect, timeout and exec retry")

    # Host PID processes can be adopted even when they started a new session.
    with workload(["/bin/sh", "-c", "sleep 180 & setsid sleep 190 & wait"], host_pid=True) as cid:
        children = processes(cid)

        def workers_ready():
            """both host PID workers"""
            return len(children()) == 2

        eventually(workers_ready)
        workers = children()
    assert all(not Path("/proc", pid).exists() for pid in workers), "unreaped host PID workers"
    print("PASS host PID workers reaped after sandbox removal")


if __name__ == "__main__":
    main()

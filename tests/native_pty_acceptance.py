#!/usr/bin/env python3
"""Verify that a non-TTY native OCI workload can allocate and use a private PTY."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


PROBE = """\
import os
import select
import stat

assert os.getuid() == 1001 and not os.isatty(0)
with open("/proc/self/status") as status:
    fields = dict(line.split(":", 1) for line in status if ":" in line)
assert int(fields["CapBnd"], 16) == 0 and fields["NoNewPrivs"].strip() == "1"
pid, master = os.forkpty()
if pid == 0:
    assert os.isatty(0)
    assert os.read(0, 64) == b"input\\n"
    os.write(1, b"pty-ok\\n")
    os._exit(0)
os.write(master, b"input\\n")
output = b""
while b"pty-ok" not in output:
    assert select.select([master], [], [], 5)[0], output
    output += os.read(master, 4096)
assert os.waitpid(pid, 0)[1] == 0
assert stat.S_IMODE(os.stat("/dev/ptmx").st_mode) == 0o666
print("native non-TTY forkpty: input and output OK")
"""

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--socket", required=True)
parser.add_argument("--crictl", default="crictl")
parser.add_argument("--image", default="docker.io/library/python:3.12-alpine")
args = parser.parse_args()
endpoint = args.socket if args.socket.startswith("unix://") else f"unix://{args.socket}"
command = [args.crictl, "--timeout", "30s", "--runtime-endpoint", endpoint,
           "--image-endpoint", endpoint]


def cri(*argv):
    return subprocess.check_output([*command, *argv], text=True, timeout=120).strip()


with tempfile.TemporaryDirectory(prefix="nt-pty-") as directory:
    pod_spec = Path(directory) / "pod.json"
    pod_spec.write_text(json.dumps({
        "metadata": {"name": "native-pty", "namespace": "default", "uid": str(uuid.uuid4())},
        "log_directory": directory,
    }))
    container_spec = Path(directory) / "container.json"
    container_spec.write_text(json.dumps({
        "metadata": {"name": "pty"},
        "image": {"image": args.image},
        "command": ["python3", "-c", PROBE],
        "log_path": "pty.log",
        "tty": False,
        "linux": {"security_context": {
            "run_as_user": {"value": 1001},
            "run_as_group": {"value": 1001},
            "capabilities": {"drop_capabilities": ["ALL"]},
            "no_new_privs": True,
        }},
    }))
    cri("pull", args.image)
    pod = cri("runp", "--runtime", "runc", str(pod_spec))
    container = None
    try:
        container = cri("create", pod, str(container_spec), str(pod_spec))
        cri("start", container)
        end = time.monotonic() + 20
        while True:
            status = json.loads(cri("inspect", container))["status"]
            if status["state"] == "CONTAINER_EXITED":
                break
            assert time.monotonic() < end, status
            time.sleep(0.25)
        logs = cri("logs", container)
        assert status.get("exitCode", 0) == 0 and "forkpty: input and output OK" in logs, (status, logs)
        print(logs)
    finally:
        cri("stopp", pod)
        if container:
            cri("rm", container)
        cri("rmp", pod)

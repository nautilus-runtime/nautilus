#!/usr/bin/env python3
"""Verify CRI Exec and ExecSync with the init in a delegated systemd sub-cgroup."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
import pty
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--crictl", default="crictl")
    parser.add_argument("--image", required=True, help="BusyBox image already pulled")
    args = parser.parse_args()
    endpoint = args.socket if args.socket.startswith("unix://") else f"unix://{args.socket}"
    command = [args.crictl, "--config=/dev/null", "--timeout", "30s", "--runtime-endpoint", endpoint]

    def cri(*argv):
        return subprocess.check_output([*command, *argv], text=True, timeout=35).strip()

    with tempfile.TemporaryDirectory(prefix="nt-exec-cgroup-") as directory:
        pod_spec = Path(directory) / "pod.json"
        pod_spec.write_text(json.dumps({
            "metadata": {"name": "native-exec-cgroup", "namespace": "default", "uid": str(uuid.uuid4())},
            "log_directory": directory,
            "linux": {"security_context": {"namespace_options": {"network": 2}}},
        }))
        container_spec = Path(directory) / "container.json"
        container_spec.write_text(json.dumps({
            "metadata": {"name": "exec-scope"},
            "envs": [{"key": "WORKLOAD_MARK", "value": "native-exec"}],
            "image": {"image": args.image},
            "log_path": "init.log",
            "command": ["/bin/sh", "-ec", """
cd /sys/fs/cgroup
mkdir -p work/controller
echo $$ > work/controller/cgroup.procs
echo +memory > cgroup.subtree_control
cat /proc/self/cgroup
exec sleep 120
"""],
        }))
        pod = cri("runp", "--runtime", "runc", str(pod_spec))
        container = None
        try:
            container = cri("create", pod, str(container_spec), str(pod_spec))
            cri("start", container)
            log = Path(directory) / "init.log"
            end = time.monotonic() + 15
            while True:
                lines = log.read_text().splitlines() if log.exists() else []
                groups = [line.split(" F ", 1)[1] for line in lines if " F 0::" in line]
                if groups:
                    break
                assert time.monotonic() < end, lines
                time.sleep(0.1)
            group = groups[0]
            assert group.endswith("/work/controller"), group
            results = [
                subprocess.run([*command, "exec", *mode, container, "cat", "/proc/self/cgroup"],
                               capture_output=True, text=True, timeout=35)
                for mode in ([], ["--sync"])
            ]
            for name, result in zip(("Exec", "ExecSync"), results):
                print(f"{name} rc={result.returncode}: {result.stdout.strip() or result.stderr.strip()}",
                      flush=True)
            assert all(result.returncode == 0 and result.stdout.strip() == group
                       for result in results), group

            # The child must receive only its own environment.
            assert cri("exec", "--sync", container, "sh", "-c", 'echo "$WORKLOAD_MARK"; test -z "$DAEMON_MARK"') == "native-exec"

            def check_output(index):
                # Both lines belong to the command, including the timestamp.
                token = f"2026-12-14T00:00:00Z job-{index}"
                script = 'echo "$1-out"; sleep 0.2; echo "$1-err" >&2'
                result = subprocess.run(
                    [*command, "exec", "--sync", container, "sh", "-c", script, "sh", token],
                    capture_output=True, text=True, timeout=35,
                )
                assert result.returncode == 0, result.stderr
                # crictl --sync prints both response fields on stdout.
                assert [line for line in result.stdout.splitlines() if line] == [token + "-out", token + "-err"], result.stdout

            with ThreadPoolExecutor(max_workers=4) as pool:
                list(pool.map(check_output, range(8)))
            print("ExecSync preserved separate timestamped output for eight requests at concurrency four")

            # Pre-ready terminal failures must release the two child processes
            # and their channel FDs. Pod removal below also exercises PID cleanup.
            master, slave = pty.openpty()
            try:
                for _ in range(8):
                    rejected = subprocess.run(
                        [*command, "exec", "-it", container, "/missing-tty-command"],
                        stdin=slave, stdout=slave, stderr=subprocess.PIPE, timeout=15,
                    )
                    assert rejected.returncode, "missing executable reported success"
            finally:
                os.close(master)
                os.close(slave)
        finally:
            if container:
                cri("rm", "-f", container)
            cri("stopp", pod)
            cri("rmp", pod)


if __name__ == "__main__":
    main()

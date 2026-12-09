#!/usr/bin/env python3
"""Verify CRI Exec and ExecSync with the init in a delegated systemd sub-cgroup."""

import argparse
import json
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
    command = [args.crictl, "--timeout", "30s", "--runtime-endpoint", endpoint]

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
        finally:
            if container:
                cri("rm", "-f", container)
            cri("stopp", pod)
            cri("rmp", pod)


if __name__ == "__main__":
    main()

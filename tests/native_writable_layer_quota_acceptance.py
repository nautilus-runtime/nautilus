#!/usr/bin/env python3
"""Exercise the native writable layer limit over CRI on a project-quota filesystem."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--container-dir", type=Path, required=True)
    parser.add_argument("--limit-mib", type=int, required=True)
    parser.add_argument("--crictl", default="crictl")
    parser.add_argument("--image", default="docker.io/library/busybox:latest")
    args = parser.parse_args()
    if args.limit_mib < 4:
        parser.error("use a limit of at least 4 MiB to leave room for runtime metadata")
    limit = args.limit_mib << 20

    endpoint = f"unix://{args.socket}"
    command = [args.crictl, "--runtime-endpoint", endpoint, "--image-endpoint", endpoint]

    def run(*argv):
        return subprocess.run([*command, *argv], text=True, capture_output=True,
                              check=False, timeout=40)

    def cri(*argv):
        result = run(*argv)
        if result.returncode:
            raise RuntimeError(f"{argv}: {result.stderr}")
        return result.stdout.strip()

    with tempfile.TemporaryDirectory(prefix="nt-project-quota-") as tmp:
        directory = Path(tmp)
        pod_spec = directory / "pod.json"
        pod_spec.write_text(json.dumps({
            "metadata": {"name": "native-writable-quota", "namespace": "default",
                         "uid": str(uuid.uuid4())},
            "linux": {"security_context": {"namespace_options": {"network": 2}}},
        }))
        pod = cri("runp", "--runtime", "runc", str(pod_spec))
        containers = []
        try:
            for name in ("writer", "sibling"):
                spec = directory / f"{name}.json"
                spec.write_text(json.dumps({
                    "metadata": {"name": name}, "image": {"image": args.image},
                    "command": ["/bin/sleep", "180"],
                }))
                container = cri("create", pod, str(spec), str(pod_spec))
                containers.append(container)
                cri("start", container)
            writer, sibling = containers
            host_fs = os.statvfs(args.container_dir)
            assert host_fs.f_bavail * host_fs.f_frsize > 4 * limit, "insufficient backing space"

            def write(container, count, dest):
                return run("exec", "--sync", "--timeout", "20", container, "dd",
                           "if=/dev/zero", f"of={dest}", "bs=1048576",
                           f"count={count}", "conv=fsync")

            cri("exec", "--sync", writer, "mkdir", "/quota-load")
            dest = "/quota-load/data"
            result = write(writer, args.limit_mib + 2, dest)
            output = (result.stdout + result.stderr).lower()
            # XFS can report a project quota limit as ENOSPC.
            capacity_errors = ("disk quota exceeded", "no space left on device")
            capacity_error = next((error for error in capacity_errors if error in output), None)
            assert result.returncode != 0 and capacity_error, (
                result.returncode, result.stdout, result.stderr)
            size = int(cri("exec", "--sync", writer, "stat", "-c", "%s", dest))
            assert limit - (2 << 20) <= size <= limit, (size, limit)
            result = write(sibling, args.limit_mib // 2, "/other")
            assert result.returncode == 0, result.stderr
            with tempfile.NamedTemporaryFile(dir=args.container_dir) as host_file:
                host_file.write(b"host filesystem is still writable")
                host_file.flush()
                os.fsync(host_file.fileno())
            cri("exec", "--sync", writer, "rm", dest)
            result = write(writer, 1, dest)
            assert result.returncode == 0, result.stderr
            print(f"CRI write stopped at {size} bytes under {limit} with '{capacity_error}'. "
                  "Sibling and host writes succeeded. Deleting the file restored write capacity.")
        finally:
            for container in containers:
                cri("stop", "--timeout", "1", container)
                cri("rm", container)
            cri("stopp", pod)
            cri("rmp", pod)


if __name__ == "__main__":
    main()

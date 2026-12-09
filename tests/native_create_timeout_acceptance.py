#!/usr/bin/env python3
"""Exercise CreateContainer against a fresh snapshot store and cached OCI layers."""

import argparse
import fcntl
import hashlib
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
    parser.add_argument("--image", required=True, help="the cached OCI digest reference")
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--container-dir", required=True, type=Path)
    parser.add_argument("--server-timeout", type=float, default=30)
    parser.add_argument("--case", required=True, choices=("ready", "server", "client"))
    args = parser.parse_args()
    socket = args.socket if args.socket.startswith("unix://") else f"unix://{args.socket}"
    client_timeout = 2 if args.case == "client" else int(args.server_timeout) + 15

    def command(*argv, timeout=45):
        return [args.crictl, "--runtime-endpoint", socket, "--timeout", f"{timeout}s", *argv]

    def cri(*argv):
        return subprocess.check_output(command(*argv), text=True, timeout=50).strip()

    manifest = json.loads(args.manifest.read_text())
    digest = manifest["manifest_digest"]
    assert args.image.endswith(f"@{digest}"), args.image
    for layer in manifest["manifest"]["layers"]:
        blob = args.manifest.parent.parent / "layers" / (layer["digest"].replace(":", "-") + ".blob")
        assert blob.stat().st_size == layer["size"], blob

    store = args.container_dir / ".snapshots-v1"
    store.mkdir(parents=True, exist_ok=True)
    key = "-".join(hashlib.sha256(value.encode()).hexdigest()
                   for value in (manifest["image_id"], digest))
    tree = store / key
    assert not tree.exists(), f"the test needs a cold snapshot: {tree}"

    def bundles():
        return {marker.parent for marker in args.container_dir.glob("*/.nautilus-bundle-v1")}

    original_bundles = bundles()
    with tempfile.TemporaryDirectory(prefix="nt-cri-deadline-") as temp:
        directory = Path(temp)
        pod_file = directory / "pod.json"
        pod_file.write_text(json.dumps({
            "metadata": {"name": "create-deadline", "namespace": "default", "uid": str(uuid.uuid4())},
            "log_directory": temp,
            "linux": {"security_context": {"namespace_options": {"network": 2, "pid": 2, "ipc": 2}}},
        }))
        container_file = directory / "container.json"
        container_file.write_text(json.dumps({
            "metadata": {"name": "create-deadline"},
            "image": {"image": args.image},
            "command": ["/bin/sleep", "120"],
            "log_path": "deadline.log",
            "linux": {"security_context": {"namespace_options": {"pid": 1}}},
        }))
        pod = cri("runp", "--runtime", "runc", str(pod_file))
        create = ("create", pod, str(container_file), str(pod_file))
        try:
            with (store / f".lock-{key[:2]}").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                started = time.monotonic()
                with subprocess.Popen(command(*create, timeout=client_timeout), text=True,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as pending:
                    wait_until = started + 1.5
                    while time.monotonic() < wait_until:
                        if any((bundle / "rootfs").is_dir() for bundle in bundles() - original_bundles):
                            break
                        time.sleep(0.02)
                    else:
                        raise AssertionError("CreateContainer did not reach rootfs preparation")
                    assert pending.poll() is None and not tree.exists()
                    print("OCI layers are cached; rootfs preparation is pending", flush=True)
                    if args.case == "ready":
                        time.sleep(max(0, started + 3.2 - time.monotonic()))
                        fcntl.flock(lock, fcntl.LOCK_UN)
                    budget = args.server_timeout if args.case == "server" else client_timeout
                    try:
                        # Keep the shard locked through both deadline cases.
                        stdout, stderr = pending.communicate(timeout=budget + 4)
                    except subprocess.TimeoutExpired:
                        fcntl.flock(lock, fcntl.LOCK_UN)
                        pending.communicate(timeout=client_timeout + 2)
                        elapsed = time.monotonic() - started
                        print(f"lock released after the expected deadline; rc={pending.returncode} "
                              f"at {elapsed:.3f}s", flush=True)
                        raise AssertionError(f"{args.case}: CreateContainer exceeded the expected deadline")
                    elapsed = time.monotonic() - started
                    if args.case == "ready":
                        assert pending.returncode == 0, stderr
                        assert 3 <= elapsed < args.server_timeout, elapsed
                        container = stdout.strip()
                    else:
                        assert pending.returncode != 0 and "DeadlineExceeded" in stderr, stderr
                        assert ("cri.request_timeout" in stderr) == (args.case == "server"), stderr
                        assert budget - 0.4 <= elapsed <= budget + 3, (budget, elapsed)
                        assert not tree.exists()
                    result = "OK" if args.case == "ready" else "DeadlineExceeded"
                    print(f"{args.case}: CreateContainer returned {result} in {elapsed:.3f}s", flush=True)

            if args.case != "ready":
                cleanup_deadline = time.monotonic() + 30
                while time.monotonic() < cleanup_deadline:
                    if bundles() == original_bundles and cri("ps", "-aq", "--pod", pod) == "":
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("timed-out container or bundle was retained")
                print("timeout cleanup left no container or bundle", flush=True)
                container = cri(*create)
            assert cri("ps", "-aq", "--pod", pod).splitlines() == [container]
            assert bundles() - original_bundles == {args.container_dir / container}
            assert (args.container_dir / container / "snapshot.v1").read_text() == key
            cri("start", container)
            output = cri("exec", "--sync", container, "/bin/sh", "-c", "printf rootfs-ready")
            assert output == "rootfs-ready", output
            print("one container and one bundle remain after create; started and verified through CRI")
        finally:
            for container in cri("ps", "-aq", "--pod", pod).splitlines():
                cri("rm", "-f", container)
            cri("stopp", pod)
            cri("rmp", pod)
    assert bundles() == original_bundles


if __name__ == "__main__":
    main()

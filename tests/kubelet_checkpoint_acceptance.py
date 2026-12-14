#!/usr/bin/env python3
"""Run on a disposable exec-runc node with kubectl, crictl and a cached BusyBox."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import tarfile
import time
import uuid


def command(*args, data=None):
    return subprocess.check_output(args, input=data, text=True, timeout=90)


def verify_archive(path, cid):
    mode = path.lstat().st_mode
    assert stat.S_ISREG(mode) and stat.S_IMODE(mode) == 0o600
    with tarfile.open(path) as archive:
        meta = json.load(archive.extractfile("manifest.json"))
        assert meta["format"] == "nautilus.process.v1"
        assert meta["containerId"] == cid and meta["imageId"].startswith("sha256:")
        assert meta["runc"] and meta["criu"] and meta["rootfsIncluded"] is False
        for name in ("spec.dump", "checkpoint/inventory.img", "checkpoint/pstree.img",
                     "checkpoint/core-1.img", "checkpoint/pages-1.img"):
            assert archive.getmember(name).size > 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--directory", type=Path, default=Path("/var/lib/kubelet/checkpoints"))
    args = parser.parse_args()
    name = "checkpoint-" + uuid.uuid4().hex[:10]
    pod = {
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {"nodeName": args.node, "automountServiceAccountToken": False,
                 "terminationGracePeriodSeconds": 1, "containers": [{
                     "name": "app", "image": args.image, "imagePullPolicy": "Never",
                     "command": ["/bin/busybox", "sh", "-c",
                                 "i=0; while :; do i=$((i+1)); echo $i >/tmp/tick; sleep 1; done"],
                     "resources": {"requests": {"cpu": "250m", "memory": "128Mi"},
                                   "limits": {"cpu": "250m", "memory": "128Mi"}},
                 }]},
    }
    kubectl = ["kubectl", "-n", "default"]
    command(*kubectl, "create", "-f", "-", data=json.dumps(pod))
    try:
        command(*kubectl, "wait", "--for=condition=Ready", "pod/" + name, "--timeout=60s")
        status = json.loads(command(*kubectl, "get", "pod", name, "-o", "json"))["status"]
        cid = status["containerStatuses"][0]["containerID"].split("://", 1)[1]
        pid = json.loads(command("runc", "state", cid))["pid"]
        tick = Path(f"/proc/{pid}/root/tmp/tick")
        before = int(tick.read_text())
        url = f"/api/v1/nodes/{args.node}/proxy/checkpoint/default/{name}/app"
        response = json.loads(command(*kubectl, "create", "--raw", url, "-f", os.devnull))
        path = Path(response["items"][0])
        assert path.parent == args.directory and path.name.startswith("checkpoint-" + name + "_")
        try:
            verify_archive(path, cid)
            digest = hashlib.sha256(path.read_bytes()).digest()
            duplicate = subprocess.run(
                ["crictl", "--runtime-endpoint=unix://" + args.socket, "checkpoint",
                 "--export=" + str(path), cid], capture_output=True, text=True, timeout=20)
            assert duplicate.returncode != 0 and "AlreadyExists" in duplicate.stderr
            assert hashlib.sha256(path.read_bytes()).digest() == digest
            time.sleep(2)
            assert int(tick.read_text()) > before
            assert json.loads(command("runc", "state", cid))["pid"] == pid
            print("PASS", cid, "pid", pid, "archive mode 0600, no overwrite, progress resumed")
        finally:
            path.unlink(missing_ok=True)
    finally:
        command(*kubectl, "delete", "pod", name, "--wait=true", "--timeout=60s")


if __name__ == "__main__":
    main()

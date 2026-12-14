#!/usr/bin/env python3
"""Check a disposable systemd CRI unit with max_containers=2 and a 728781-byte image budget.

Use the pinned amd64 critest v1.37.0 registry fixture. The script restarts
this unit. Use an empty, private daemon directory and no other workloads.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

SMALL = "registry.k8s.io/e2e-test-images/busybox:1.29-2"
LARGE = "registry.k8s.io/e2e-test-images/nginx:1.14-2"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", required=True, type=Path)
    parser.add_argument("--restart-unit", required=True)
    args = parser.parse_args()
    sock = args.dir / "cri.sock"
    ep = f"unix://{sock}"
    cmd = ["crictl", "--config=/dev/null", "--timeout=20s",
           "--runtime-endpoint", ep, "--image-endpoint", ep]

    def cri(*argv, reject=None):
        proc = subprocess.run([*cmd, *argv], capture_output=True, text=True, timeout=35)
        if reject:
            assert proc.returncode and reject in proc.stderr, proc
        elif proc.returncode:
            raise RuntimeError(proc.stderr)
        return proc.stdout.strip()

    assert not cri("pods", "-q") and not cri("ps", "-a", "-q")
    cri("pull", SMALL)
    initial = cri("images", "-q")
    images = args.dir / "images"
    cached = set(images.rglob("*"))
    with ThreadPoolExecutor(6) as pool:
        list(pool.map(lambda _: cri("pull", LARGE, reject="ResourceExhausted"), range(6)))
    assert cri("images", "-q") == initial
    assert set(images.rglob("*")) == cached
    pods = []
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        try:
            for i in range(6):
                path = base / f"pod{i}.json"
                path.write_text(json.dumps(dict(
                    metadata=dict(name=f"limits-{i}", namespace="test", uid=str(uuid.uuid4())),
                    log_directory=tmp,
                    linux=dict(security_context=dict(namespace_options=dict(pid=1))))))
                pods.append((cri("runp", "--runtime", "runc", path), path))

            def create(index, image=SMALL, reject=None):
                pid, path = pods[index]
                cfg = base / f"member{index}.json"
                cfg.write_text(json.dumps(dict(
                    metadata=dict(name=f"member-{index}"), image=dict(image=image),
                    command=["sleep", "120"])))
                return cri("create", pid, cfg, path, reject=reject)

            before = set((args.dir / "containers").iterdir())
            create(0, LARGE, reject="ResourceExhausted")
            assert set((args.dir / "containers").iterdir()) == before

            def compete(i):
                try:
                    return i, create(i)
                except RuntimeError as error:
                    assert "ResourceExhausted" in str(error) and "max_containers" in str(error), error
                    return i, None

            with ThreadPoolExecutor(6) as pool:
                results = list(pool.map(compete, range(6)))
            accepted = [cid for _, cid in results if cid]
            denied = [i for i, cid in results if not cid]
            assert len(accepted) == 2 and len(denied) == 4, results
            assert set(cri("ps", "-a", "-q").split()) == set(accepted)
            subprocess.run(["systemctl", "restart", args.restart_unit], check=True, timeout=30)
            end = time.monotonic() + 15
            while not sock.is_socket():
                assert time.monotonic() < end
                time.sleep(0.1)
            create(denied[0], reject="ResourceExhausted")
            cri("start", accepted[0])
            cri("stop", accepted[0])
            create(denied[0], reject="ResourceExhausted")
            cri("rm", accepted[0])
            create(denied[0])
            create(denied[1], reject="ResourceExhausted")
        finally:
            for pid, _ in pods:
                cri("stopp", pid)
                cri("rmp", pid)
    assert not cri("pods", "-q") and not cri("ps", "-a", "-q")
    print("PASS image boundary, failed preparation cleanup, 2/6 accepted, restart and slot reuse")


if __name__ == "__main__":
    main()

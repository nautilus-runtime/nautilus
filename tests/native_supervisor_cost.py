#!/usr/bin/env python3
"""Sample proportional memory and threads on a dedicated idle test daemon."""
import argparse
import json
from pathlib import Path
import statistics
import subprocess
import tempfile
import time
import uuid


def sample(daemon):
    workers = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            if b"--oci-supervisor" in path.read_bytes().split(b"\0"):
                workers.append(int(path.parent.name))
        except FileNotFoundError:
            pass

    def usage(pid):
        proc = Path("/proc", str(pid))
        pss = next(int(line.split()[1]) for line in (proc / "smaps_rollup").read_text().splitlines()
                   if line.startswith("Pss:"))
        return pss, len(list((proc / "task").iterdir()))

    memory, threads = usage(daemon)
    entries = [usage(pid) for pid in workers]
    return dict(owners=len(entries), total_pss_kib=memory + sum(m for m, _ in entries),
                threads=threads + sum(t for _, t in entries),
                worker_pss_kib=sum(m for m, _ in entries))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--unit", required=True)
    args = parser.parse_args()
    ep = f"unix://{args.socket}"
    daemon = int(subprocess.check_output(["systemctl", "show", "-p", "MainPID", "--value", args.unit]))

    def cri(*argv):
        return subprocess.check_output(["crictl", "--config=/dev/null", "--timeout=20s",
                                        "--runtime-endpoint", ep, "--image-endpoint", ep,
                                        *argv], timeout=40, text=True).strip()

    cri("pull", args.image)
    with tempfile.TemporaryDirectory() as tmp:
        spec = Path(tmp) / "pod.json"
        spec.write_text(json.dumps(dict(
            metadata=dict(name="cost", namespace="test", uid=str(uuid.uuid4())), log_directory=tmp,
            linux=dict(security_context=dict(namespace_options=dict(pid=1))))))
        pod = cri("runp", "--runtime", "runc", spec)
        try:
            cfg = Path(tmp) / "container.json"
            for index in range(16):
                cfg.write_text(json.dumps(dict(
                    metadata=dict(name=f"member-{index}"), image=dict(image=args.image),
                    command=["sleep", "240"], log_path=f"{index}.log")))
                cid = cri("create", pod, cfg, spec)
                cri("start", cid)
                if index in [0, 15]:
                    time.sleep(1)
                    readings = [sample(daemon) for _ in range(3)]
                    print(json.dumps(dict(containers=index+1, **{
                        key: statistics.median(s[key] for s in readings) for key in readings[0]
                    })), flush=True)
        finally:
            cri("stopp", pod)
            cri("rmp", pod)
    time.sleep(1)
    assert sample(daemon)["owners"] == 0


if __name__ == "__main__":
    main()

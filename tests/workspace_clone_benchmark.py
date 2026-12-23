"""Run against an empty test daemon with .workspaces-v1 on a dedicated ext4 volume."""
import argparse
import json
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from vm_agent_loop_benchmark import measure


def run(args):
    root = args.root.resolve(strict=True)

    def ws(*argv):
        return subprocess.check_output([args.client, "--socket", args.socket, "workspace", *argv],
                                       text=True, stderr=subprocess.PIPE, timeout=180).strip()

    def tree(name):
        path, = (root / name).iterdir()
        return path

    def free():
        return shutil.disk_usage(root).free

    def allocated(path):
        return int(subprocess.check_output(["du", "-s", "-B1", path]).split()[0])

    if ws("ls") or not root.is_mount() or subprocess.check_output(
            ["stat", "-f", "-c", "%T", root], text=True).strip() != "ext2/ext3":
        raise RuntimeError("requires empty dedicated ext4 workspace mount")
    device = subprocess.check_output(["findmnt", "-n", "-o", "SOURCE", "-M", root], text=True).strip()
    if (not device.startswith("/dev/loop") or shutil.disk_usage(root).total > 9 << 30
            or any(p.name != "lost+found" for p in root.iterdir())):
        raise RuntimeError("use a fresh disposable 8 GiB loop filesystem")
    ws("create", "fixture")
    ws("create", "probe")
    source = tree("fixture")
    # Ext4 cannot share file extents. Count allocated blocks after writeback.
    for kind, count, size in (("large", 1, 1 << 30), ("small", 10000, 4096)):
        block = b"x" * min(size, 1 << 20)
        for index in range(count):
            with (source / str(index)).open("xb") as out:
                for _ in range(size // len(block)):
                    out.write(block)
        subprocess.run(["sync", "-f", root], check=True)
        if kind == "large":
            # Leave too little room for even one clone. Only fill the private mount.
            with tempfile.TemporaryFile(dir=root) as filler:
                os.posix_fallocate(filler.fileno(), 0, free() - (128 << 20))
                try:
                    ws("clone", "fixture", "failed")
                except subprocess.CalledProcessError as exc:
                    assert "No space left" in exc.stderr, exc.stderr
                    assert not (root / "failed").exists() and not list(root.glob(".stage-*")), exc
                else:
                    raise AssertionError("expected ENOSPC")
        for level in (1, 4):
            names = [f"clone{i}" for i in range(level)]
            with ThreadPoolExecutor(level + 1) as pool:
                for wave in range(20 // level):
                    initial = low = free()
                    jobs = [pool.submit(measure, ws, "clone", "fixture", name) for name in names]
                    time.sleep(.01)
                    probe = pool.submit(measure, ws, "ls")
                    while not all(job.done() for job in jobs):
                        low = min(low, free())
                        time.sleep(.005)
                    delays = [job.result()[1] for job in jobs]
                    wait = probe.result()[1]
                    subprocess.run(["sync", "-f", root], check=True)
                    before = [allocated(root / name) for name in names]
                    for name in names:
                        dest = tree(name)
                        for i in range(max(1, count // 10)):
                            with (dest / str(i)).open("r+b") as out:
                                assert out.read(1) == b"x"
                                out.seek(0)
                                left = size // 10 if count == 1 else size
                                while left:
                                    left -= out.write(b"y" * min(left, 1 << 20))
                        with (source / "0").open("rb") as f:
                            assert f.read(1) == b"x"
                    subprocess.run(["sync", "-f", root], check=True)
                    after = [allocated(root / name) for name in names]
                    print(json.dumps(dict(fixture=kind, level=level, wave=wave, ms=delays,
                                          wait_ms=wait, peak_bytes=max(initial-low, sum(before)),
                                          before=before, after=after)), flush=True)
                    for name in names:
                        ws("rm", name)
        ws("rm", "fixture")
        if kind == "large":
            ws("create", "fixture")
            source = tree("fixture")
    ws("rm", "probe")
    assert not ws("ls")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("client", "socket", "root"):
        parser.add_argument("--" + arg, type=Path, required=True)
    run(parser.parse_args())

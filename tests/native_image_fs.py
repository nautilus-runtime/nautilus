#!/usr/bin/env python3
"""Check ImageFsInfo on a private CRI daemon with a fresh data directory.

Run once with the stores on one filesystem, then with containers/ mounted
on a different filesystem. The test temporarily renames images/ and must
never run against a live node or with images/ itself a mountpoint.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess


def usage(root, seen):
    size = count = 0
    for item in [root, *root.rglob("*")]:
        stat = item.lstat()
        key = stat.st_dev, stat.st_ino
        if key not in seen:
            seen.add(key)
            size += stat.st_blocks * 512
            count += 1
    return size, count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--image", required=True)
    args = parser.parse_args()
    base = args.dir
    ep = f"unix://{base}/cri.sock"
    images, containers = base / "images", base / "containers"
    split = images.stat().st_dev != containers.stat().st_dev
    trees = containers / ".snapshots-v1"
    cmd = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]

    def report():
        data = json.loads(subprocess.check_output(cmd + ["imagefsinfo", "-o", "json"], timeout=20))["status"]
        rows = []
        for key in ("imageFilesystems", "containerFilesystems"):
            result = {}
            for fs in data.get(key) or []:
                assert int(fs["timestamp"]) > 0
                values = []
                for field in ("usedBytes", "inodesUsed"):
                    value = fs.get(field)
                    if isinstance(value, dict):
                        value = value["value"]
                    values.append(None if value is None else int(value))
                result[Path(fs["fsId"]["mountpoint"])] = tuple(values)
            rows.append(result)
        return rows

    assert not images.is_mount()
    subprocess.run(cmd + ["pull", args.image], timeout=30, check=True)
    trees.mkdir(exist_ok=True)
    with (images / "sparse").open("xb") as stream:
        stream.seek(64 << 20)
        stream.write(b"x")
    os.link(images / "sparse", images / "alias")
    (images / "outside").symlink_to("/usr")
    pin = trees / "test-pin"
    pin.write_bytes(b"pin")
    os.link(pin, containers / "alias")
    (containers / "writable").write_bytes(b"x" * 8192)
    seen = set()
    cache, snapshots, writable = (usage(path, seen) for path in (images, trees, containers))
    expected = [{images: cache, trees: snapshots}, {containers: writable}] if split else [
        {images: tuple(a + b for a, b in zip(cache, snapshots))}, {}]
    actual = report()
    assert actual == expected, (actual, expected)
    held = base / "held-images"
    assert not held.exists()
    images.rename(held)
    try:
        assert report()[0][images] == (None, None)
    finally:
        held.rename(images)
    assert report() == expected
    print("PASS", "split" if split else "shared", cache, snapshots, writable, "missing and recovered")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Measure resident Pod density on a disposable NT-09 node with /24 host-local IPAM."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import platform
import shutil
import uuid

from soak_cri_node import Node, p95


def exercise(node, driver):
    node.driver = driver
    batch = 16 if driver == "runc" else 4
    items = []
    before = node.clean()
    node.log("begin", driver=driver, before=before)
    with ThreadPoolExecutor(max_workers=batch) as pool:
        def allocate(n):
            fresh = [dict(id=uuid.uuid4().hex) for _ in range(n)]
            items.extend(fresh)
            node.batch(pool, node.launch, fresh)
            return fresh

        try:
            while len(items) < 253:
                # Reserve 2 GiB for the node. Budget the next batch at the
                # guest ceiling + overhead, even if idle guests use less.
                if node.resources()["available_mib"] < 2048 + batch * (256 if driver == "vm" else 32):
                    node.log("memory_guard", driver=driver, level=len(items), live=node.resources())
                    break
                fresh = allocate(min(batch, 253 - len(items)))
                node.log("step", driver=driver, level=len(items), live=node.resources(),
                         batch_ready_p95_ms=p95([row["ready"] for row in fresh]))
            if not items:
                raise RuntimeError("insufficient memory for first batch")
            if len(items) == 253:
                try:
                    allocate(1)
                except RuntimeError as error:
                    if "pod" in items[-1] or "no IP addresses available" not in str(error):
                        raise
                    rejected = items.pop()
                    shutil.rmtree(node.report / rejected["id"])
                    node.log("ipam_exhausted", driver=driver, level=len(items))
                else:
                    raise RuntimeError("unexpected spare IP")
                node.remove(items[0])
                shutil.rmtree(node.report / items.pop(0)["id"])
                allocate(1)
                node.log("ipam_reused", driver=driver, level=len(items))
            if len(node.cri("pods", "-q").splitlines()) != len(items):
                raise RuntimeError("unexpected Pod count")
            boots = node.batch(pool, node.verify, items)
            if boots != [row["boot"] for row in items] or (driver == "vm" and len(set(boots)) != len(items)):
                raise RuntimeError("workload identity changed")
            node.log("verified", driver=driver, level=len(items), live=node.resources(),
                     ready_p95_ms=p95([row["ready"] for row in items]))
        finally:
            node.batch(pool, node.remove, items)
            (node.report / f"{driver}.json").write_text(json.dumps(items, indent=2))
    after = node.clean()
    for item in items:
        shutil.rmtree(node.report / item["id"])
    node.log("clean", driver=driver, after=after)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("base", "daemon", "results"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--unit", required=True)
    parser.add_argument("--driver", choices=["runc", "vm"], help="run only this CRI handler")
    args = parser.parse_args()
    node = Node(args)
    if not node.ready():
        raise RuntimeError("VM handler or node unavailable")
    node.log("start", kernel=platform.release(), daemon=hashlib.sha256(node.daemon.read_bytes()).hexdigest())
    for driver in [args.driver] if args.driver else ("runc", "vm"):
        exercise(node, driver)
    node.log("complete")


if __name__ == "__main__":
    main()

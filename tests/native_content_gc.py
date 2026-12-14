#!/usr/bin/env python3
"""Run on a disposable daemon with no mirror, the private critest cache and a restartable unit."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry

# Pinned BusyBox linux/amd64 platform manifest from the critest fixture.
BASE = "f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a"
hold = threading.Event()
release = threading.Event()


class PausingRegistry(Registry):
    def do_GET(self):
        if self.path.endswith("/manifests/next"):
            hold.set()
            assert release.wait(30)
        super().do_GET()


def wait_for(predicate):
    end = time.monotonic() + 12
    while not predicate():
        assert time.monotonic() < end, predicate
        time.sleep(0.1)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--dir", type=Path, required=True)
    p.add_argument("--cache", type=Path, required=True)
    p.add_argument("--unit", required=True)
    p.add_argument("--client", type=Path, help="also verify the image-usage preview")
    args = p.parse_args()
    images = args.dir / "images"
    sock = args.dir / "cri.sock"
    ep = f"unix://{sock}"
    cmd = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep,
           "--image-endpoint", ep, "--timeout=30s"]

    def cri(*argv):
        return subprocess.check_output([*cmd, *argv], text=True, timeout=35).strip()

    def remove(ref):
        # Send RemoveImage with the exact tag. crictl rmi resolves it to an ID.
        raw = ref.encode()
        assert len(raw) < 124
        spec = bytes([10, len(raw)]) + raw
        body = bytes([10, len(spec)]) + spec
        result = subprocess.run(["curl", "-sS", "--unix-socket", sock, "--http2-prior-knowledge",
                                  "-H", "Content-Type: application/grpc", "-H", "te: trailers",
                                  "-D", "-", "-o", "/dev/null", "--data-binary", "@-",
                                  "http://localhost/runtime.v1.ImageService/RemoveImage"],
                                 input=struct.pack(">BI", 0, len(body)) + body,
                                 timeout=20, capture_output=True, check=True)
        assert b"grpc-status: 0" in result.stdout, result.stdout

    def inventory():
        return {str(path.relative_to(images)): (s.st_ino, s.st_size, s.st_mtime_ns, s.st_blocks * 512)
                for path in images.rglob("*") if path.is_file() for s in [path.stat()]}

    def preview(ref):
        before = inventory()
        report = json.loads(subprocess.check_output([
            args.client, "--socket", sock, "image-usage", "--json", ref], timeout=10))
        assert inventory() == before, "preview changed image content or metadata"
        assert report["exclusive_bytes"] > 0
        return report

    def accounted():
        return sum(record[-1] for record in inventory().values())

    def used():
        data = json.loads(cri("imagefsinfo", "-o", "json"))
        return int(data["status"]["imageFilesystems"][0]["usedBytes"]["value"])

    def cached(digest):
        return args.cache / digest.removeprefix("sha256:")

    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), PausingRegistry) as srv:
        root = Path(tmp)
        prefix = f"127.0.0.1:{srv.server_port}/test/gc:"
        routes = srv.routes = {}
        base = json.loads((args.cache / BASE).read_bytes())
        layer = base["layers"][0]
        routes["/v2/test/gc/blobs/" + layer["digest"]] = (
            cached(layer["digest"]), layer["digest"], layer["mediaType"])
        blob = images / "layers" / (layer["digest"].replace(":", "-") + ".blob")
        assert not blob.exists()

        def add(kind, data, media):
            payload = json.dumps(data).encode()
            digest = "sha256:" + hashlib.sha256(payload).hexdigest()
            path = root / digest
            path.write_bytes(payload)
            routes[f"/v2/test/gc/{kind}/{digest}"] = (path, digest, media)
            return dict(size=len(payload), digest=digest, mediaType=media)

        def publish(tag):
            config = json.loads(cached(base["config"]["digest"]).read_bytes())
            config["config"]["Env"] = ["TEST=" + tag, "PATH=/bin:/usr/bin"]
            cfg = add("blobs", config, base["config"]["mediaType"])
            manifest = add("manifests", {**base, "config": cfg}, base["mediaType"])
            routes["/v2/test/gc/manifests/" + tag] = routes["/v2/test/gc/manifests/" + manifest["digest"]]
            return cfg["digest"]

        first, second, third = map(publish, ["one", "two", "next"])
        routes["/v2/test/gc/manifests/alias"] = routes["/v2/test/gc/manifests/one"]
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        markers = images / ".retired-images-v1"

        def manifests(image):
            return [f for f in (images / "manifests").glob("*.json")
                    if json.loads(f.read_bytes()).get("image_id") == image]

        assert not cri("pods", "-q")
        for tag in ("one", "alias"):
            cri("pull", prefix + tag)
        if args.client:
            alias = preview(prefix + "one")
            assert alias["reason"] == "untag" and alias["reclaimable_bytes"] == 0, alias
        remove(prefix + "one")
        assert cri("inspecti", prefix + "alias") and blob.exists()
        assert not (markers / first).exists()
        cri("pull", prefix + "two")
        if args.client:
            plan = preview(prefix + "alias")
            assert plan["shared_bytes"] == blob.stat().st_blocks * 512, plan
            assert plan["reclaimable_bytes"] == plan["exclusive_bytes"], plan
            initial = accounted()
        remove(prefix + "alias")
        wait_for(lambda: not (markers / first).exists())
        assert not manifests(first) and manifests(second) and blob.exists()
        if args.client:
            assert initial - accounted() == plan["reclaimable_bytes"], plan
            print("shared removal matched", plan, flush=True)
            last = preview(second)
            assert not last["shared_bytes"] and last["reclaimable_bytes"] > layer["size"], last
        with ThreadPoolExecutor(1) as pool:
            pending = pool.submit(cri, "pull", prefix + "next")
            try:
                assert hold.wait(10)
                remove(prefix + "two")
                time.sleep(1.2)
                assert blob.exists() and (markers / second).exists()
            finally:
                release.set()
            pending.result()
        wait_for(lambda: not (markers / second).exists())
        assert not manifests(second) and manifests(third) and blob.exists()

        cri("pull", prefix + "one")
        pod = root / "pod.json"
        pod.write_text(json.dumps(dict(metadata=dict(
            name="gc", namespace="test", uid=str(uuid.uuid4())), log_directory=tmp)))
        pid = cri("runp", pod)
        blocked = images / "manifests/fault.json"
        try:
            cfg = root / "container.json"
            cfg.write_text(json.dumps(dict(metadata=dict(name="gc"), image=dict(image=third),
                command=["/bin/sleep", "180"], mounts=[dict(container_path="/data", readonly=True,
                    image=dict(image=first, user_specified_image=prefix + "one"))])))
            cid = cri("create", pid, cfg, pod)
            cri("start", cid)
            if args.client:
                for ref in (first, third):
                    pinned = preview(ref)
                    assert pinned["reason"] == "in-use" and pinned["reclaimable_bytes"] < layer["size"]
            remove(first)
            remove(third)
            time.sleep(1.2)
            assert manifests(first) and manifests(third) and blob.exists()
            assert cri("exec", "--sync", cid, "/bin/cat", "/data/etc/passwd")
            blocked.write_text("{")
        finally:
            cri("stopp", pid)
            cri("rmp", pid)
        time.sleep(1.2)
        assert blob.exists() and (markers / third).exists()
        before = used()
        blocked.unlink()
        subprocess.run(["systemctl", "restart", args.unit], check=True, timeout=25)
        wait_for(sock.is_socket)
        wait_for(lambda: not list(markers.iterdir()))
        assert not manifests(first) and not manifests(third) and not blob.exists()
        after = used()
        assert before - after >= layer["size"], (before, after)
        remove(third)
        assert not cri("pods", "-q") and not cri("ps", "-a", "-q")
        print("PASS tags, shared layer, in-flight pull, workload and volume pins, retry, released", before-after)
        if args.client:
            cri("pull", prefix + "one")
            plan = preview(first)
            assert plan["reclaimable_bytes"] > layer["size"] and not plan["shared_bytes"], plan
            initial = accounted()
            subprocess.check_call([args.client, "--socket", sock, "rmi", first], timeout=10)
            wait_for(lambda: not list(markers.iterdir()))
            assert initial - accounted() == plan["reclaimable_bytes"], plan
            print("exclusive removal matched", plan)
        srv.shutdown()


if __name__ == "__main__":
    main()

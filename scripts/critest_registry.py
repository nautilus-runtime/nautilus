#!/usr/bin/env python3
"""Fetch and serve the pinned Linux amd64 and arm64 images for critest v1.37.0."""

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import platform
import re
from pathlib import Path
import shutil
import subprocess
import tempfile

ARCH = "arm64" if platform.machine() == "aarch64" else "amd64"
IMAGES = Path(__file__).with_name("critest-images-v1.37.0.txt")
ACCEPT = ", ".join([
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.docker.distribution.manifest.v2+json",
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.oci.image.manifest.v1+json",
])


def check(path, digest):
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(chunk)
    if f"sha256:{sha.hexdigest()}" != digest:
        raise ValueError(f"digest mismatch for {path}, expected {digest}")


def inventory(cache, fetch, arch=ARCH, image=None):
    routes = {}
    verified = set()

    def add(repo, kind, digest, size=None):
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError(f"invalid digest {digest}")
        path = cache / digest.removeprefix("sha256:")
        key = f"/v2/{repo}/{kind}/{digest}"
        if fetch and not path.exists():
            host, name = repo.split("/", 1)
            url = f"https://{host}/v2/{name}/{kind}/{digest}"
            with tempfile.TemporaryDirectory(dir=cache) as work:
                tmp = Path(work) / "download"
                subprocess.run([
                    "curl", "--proto", "=https", "-fsSL", "--retry", "2",
                    "--connect-timeout", "15", "--max-time", "300",
                    "-H", f"Accept: {ACCEPT if kind == 'manifests' else '*/*'}",
                    "-o", str(tmp), url,
                ], check=True)
                check(tmp, digest)
                tmp.replace(path)
                verified.add(digest)
        elif digest not in verified:
            check(path, digest)
            verified.add(digest)
        if size is not None and path.stat().st_size != size:
            raise ValueError(f"size mismatch for {path}")
        manifest = json.loads(path.read_bytes()) if kind == "manifests" else None
        routes[key] = (path, digest, manifest["mediaType"] if manifest else "application/octet-stream")
        return manifest

    for line in IMAGES.read_text().splitlines():
        repo, ref, digest = line.split()
        if image and f"{repo}:{ref}" != image:
            continue
        # cri-tools selects the single-platform hostnet image by GOARCH.
        if "/hostnet-nginx-" in repo and not repo.endswith("-" + arch):
            continue
        manifest = add(repo, "manifests", digest)
        routes[f"/v2/{repo}/manifests/{ref}"] = routes[f"/v2/{repo}/manifests/{digest}"]
        if "manifests" in manifest:
            linux = next(d for d in manifest["manifests"]
                         if d["platform"]["os"] == "linux" and d["platform"]["architecture"] == arch)
            manifest = add(repo, "manifests", linux["digest"], linux["size"])
        for desc in [manifest["config"], *manifest["layers"]]:
            add(repo, "blobs", desc["digest"], desc["size"])
    if not verified:
        raise ValueError(f"no matching image for {image} on {arch}")
    print(f"Verified {len(verified)} objects from {IMAGES.name}", flush=True)
    return routes


class Registry(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/v2/":
            self.send_response(200)
            self.send_header("Docker-Distribution-Api-Version", "registry/2.0")
            self.end_headers()
            return
        entry = self.server.routes.get(self.path)
        if entry is None:
            self.send_error(404)
            return
        path, digest, media_type = entry
        self.send_response(200)
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(path.stat().st_size))
        self.send_header("Docker-Content-Digest", digest)
        self.end_headers()
        if self.command == "GET":
            with path.open("rb") as stream:
                shutil.copyfileobj(stream, self.wfile)

    do_HEAD = do_GET


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["fetch", "check", "serve"])
    parser.add_argument("cache", type=Path)
    parser.add_argument("--arch", choices=["amd64", "arm64"], default=ARCH)
    parser.add_argument("--image", help="fetch or check just one pinned repo:tag")
    parser.add_argument("--port", type=int, default=5151)
    args = parser.parse_args()
    if args.action == "fetch":
        args.cache.mkdir(parents=True, exist_ok=True)
    routes = inventory(args.cache, args.action == "fetch", args.arch, args.image)
    if args.action == "serve":
        with ThreadingHTTPServer(("127.0.0.1", args.port), Registry) as server:
            server.routes = routes
            print(f"Serving on 127.0.0.1:{server.server_port}", flush=True)
            server.serve_forever()


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Verify per-registry trust and failover on a disposable Linux test node."""
import argparse
import base64
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import inventory
from verify_cri_node import configure, check_empty, check_resources, run

REPO = "/v2/registry.k8s.io/e2e-test-images/busybox/"
BASIC = "Basic " + base64.b64encode(b"user:fixture").decode()


class Source(BaseHTTPRequestHandler):
    def do_GET(self):
        role = self.server.role
        auth = self.headers.get("Authorization")
        self.server.requests.append((self.path, auth))
        if role == "unavailable":
            return self.send_error(503)
        if role == "origin":
            if self.path.startswith("/token?"):
                if auth != BASIC or "repository%3Atest%2Fimage%3Apull" not in self.path:
                    return self.send_error(403)
                data = b'{"token":"fixture-token"}'
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if auth != "Bearer fixture-token":
                self.send_response(401)
                self.send_header("WWW-Authenticate", f'Bearer realm="{self.server.realm}",service="test"')
                self.end_headers()
                return
        key = self.path.removeprefix("/v2/test/image/")
        if REPO + key not in self.server.routes:
            return self.send_error(404)
        path, digest, mime = self.server.routes[REPO + key]
        data = path.read_bytes()
        if role == "cache" and self.server.corrupt and key.startswith("manifests/"):
            data = data[:-1] + b"!"
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Docker-Content-Digest", digest)
        self.end_headers()
        self.wfile.write(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", required=True, type=Path)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    routes = inventory(args.cache, False)
    base = Path(tempfile.mkdtemp(dir="/var/lib", prefix="nt-reg-"))
    base.chmod(0o711)
    check_resources(base)
    bridge = "rt" + uuid.uuid4().hex[:10]
    configure(base, args.driver, bridge, "")
    unit = "registry-" + bridge
    sock = base / "cri.sock"
    ep = f"unix://{sock}"
    cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
    cfg = base / "config.toml"
    initial = cfg.read_text()
    cert, key = base / "cert.pem", base / "key.pem"
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
        "-nodes", "-days", "1", "-subj", "/CN=localhost", "-addext",
        "subjectAltName=IP:127.0.0.1", "-addext", "basicConstraints=critical,CA:FALSE",
        "-keyout", key, "-out", cert)
    with ExitStack() as stack:
        def serve(role):
            srv = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Source))
            srv.role, srv.routes, srv.requests, srv.corrupt = role, routes, [], False
            srv.host = f"127.0.0.1:{srv.server_port}"
            if role == "origin":
                ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                ctx.load_cert_chain(cert, key)
                srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
                srv.realm = "https://" + srv.host + "/token"
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            stack.callback(srv.shutdown)
            return srv

        origin, down, cache = map(serve, ["origin", "unavailable", "cache"])
        source = origin.host
        image = source + "/test/image:1.29-2"
        cfg.write_text(initial + f"""
[[registry.hosts."{source}"]]
server = "http://{down.host}"
capabilities = ["resolve", "pull"]
[[registry.hosts."{source}"]]
server = "https://{source}"
capabilities = ["resolve"]
auth = "cri"
ca_file = "{cert}"
[[registry.hosts."{source}"]]
server = "http://{cache.host}"
capabilities = ["pull"]
[[registry.hosts."127.0.0.1:1"]]
server = "https://{source}"
capabilities = ["resolve", "pull"]
""")
        run("systemd-run", "--unit", unit, "--collect", args.daemon.resolve(), "--config", cfg)
        try:
            end = time.monotonic() + 15
            while not sock.is_socket():
                assert time.monotonic() < end
                time.sleep(.1)

            def pull(ref, reject=False):
                result = subprocess.run([*cli, "pull", "--creds=user:fixture", ref],
                                        text=True, capture_output=True, timeout=30)
                assert (result.returncode != 0) == reject, (ref, result.stderr[-500:])
                assert "user:fixture" not in result.stderr and "fixture-token" not in result.stderr

            pull(image)
            status = json.loads(run(*cli, "inspecti", image))["status"]
            assert image in status["repoTags"], status
            assert status["id"] == "sha256:84eebb9ca17342f9a6e5e5a1435eb2c139c3c20d63178ee2cd04390dd85ba4e7"
            assert down.requests and any(p.startswith("/token?") for p, _ in origin.requests)
            assert all("/blobs/" not in p for p, _ in origin.requests)
            assert any("/blobs/" in p for p, _ in cache.requests)
            assert all(not p.endswith("1.29-2") for p, _ in cache.requests)
            before = len(origin.requests)
            pull(image.replace(source, "127.0.0.1:1"), reject=True)
            assert len(origin.requests) == before, "private CA escaped its endpoint"
            cache.corrupt = True
            pull(image, reject=True)
            cache.corrupt = False
            assert json.loads(run(*cli, "inspecti", image))["status"]["id"] == status["id"]
            origin.realm = "http://" + down.host + "/token"
            pull(image, reject=True)
            assert all(not auth and "/token" not in p for p, auth in down.requests + cache.requests)
            run(*cli, "rmi", image)
            check_empty(base, cli, unit)
            print("PASS TLS trust, scoped Bearer, resolver and blob failover, integrity and credential isolation")
        finally:
            run("systemctl", "stop", unit)
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
    check_resources(base)
    shutil.rmtree(base)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Exercise the archive CLI on a disposable node. Close the registry before loading."""
import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "client", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    bridge = "ar" + uuid.uuid4().hex[:10]
    unit = "transfer-" + bridge
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-archive-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cri = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        cli = [args.client.resolve(), "--socket", sock]
        archive = base / "image.tar"
        target = "offline.example/busybox:restored"
        try:
            with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
                server.routes = inventory(args.cache, False)
                configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
                threading.Thread(target=server.serve_forever, daemon=True).start()
                run("systemd-run", "--unit", unit, "--collect", args.daemon.resolve(),
                    "--config", base / "config.toml")
                end = time.monotonic() + 15
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)
                run(*cri, "pull", IMAGE)
                original = json.loads(run(*cri, "inspecti", IMAGE))["status"]
                run(*cli, "save", "-o", archive, IMAGE)
                before = archive.read_bytes()
                result = subprocess.run([*cli, "save", "-o", archive, IMAGE],
                                        text=True, capture_output=True, timeout=15)
                assert result.returncode and before == archive.read_bytes()
                run(*cri, "rmi", original["id"])
                server.shutdown()

            def layers():
                return {p.name: (p.stat().st_ino, p.stat().st_mtime_ns)
                        for p in (base / "images/layers").glob("*.blob")}

            end = time.monotonic() + 10
            while layers():
                assert time.monotonic() < end, layers()
                time.sleep(.1)
            with tarfile.open(archive) as tar:
                assert json.load(tar.extractfile("oci-layout"))["imageLayoutVersion"] == "1.0.0"
                desc, = json.load(tar.extractfile("index.json"))["manifests"]
                assert any(d.endswith("@" + desc["digest"]) for d in original["repoDigests"])
                entries = [e for e in tar if e.isfile() and e.name.startswith("blobs/sha256/")]
                assert len(entries) >= 3
                for entry in entries:
                    assert hashlib.sha256(tar.extractfile(entry).read()).hexdigest() == Path(entry.name).name
            broken = base / "broken.tar"
            for entry in entries:
                shutil.copyfile(archive, broken)
                with broken.open("r+b") as stream:
                    stream.seek(entry.offset_data)
                    byte = stream.read(1)[0]
                    stream.seek(entry.offset_data)
                    stream.write(bytes([byte ^ 1]))
                result = subprocess.run([*cli, "load", "-i", broken, "--tag", target],
                                        text=True, capture_output=True, timeout=15)
                assert result.returncode and "digest" in result.stderr.lower(), result
                assert not run(*cri, "images", "-q") and not layers()
            for attempt in range(2):
                assert original["id"] in run(*cli, "load", "-i", archive, "--tag", target)
                restored = json.loads(run(*cri, "inspecti", target))["status"]
                assert restored["id"] == original["id"]
                if not attempt:
                    first = layers()
                assert first and first == layers()
            output = run(*cli, "run", "--rm", "--entrypoint", "/bin/sh", target,
                         "--", "-c", "echo offline-ok")
            assert "offline-ok" in output, output
            run(*cri, "rmi", original["id"])
            check_empty(base, cri, unit)
            print("PASS offline save, corruption rejection, cache reuse, container execution and cleanup")
        finally:
            subprocess.run(["systemctl", "stop", unit], check=False, timeout=20)
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

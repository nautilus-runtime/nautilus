#!/usr/bin/env python3
"""Exercise image admission with independent P-256 keys on a disposable node."""
import argparse
import base64
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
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
        repo = IMAGE.rsplit(":", 1)[0]
        digest = "sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a"
        pinned = repo + "@" + digest
        proofs = base / (digest.replace(":", "-") + ".jsonl")
        key = base / "trusted.pem"
        old, new = base / "old", base / "new"
        for private in (old, new):
            run("openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-out", private)

        def trust(private):
            run("openssl", "pkey", "-in", private, "-pubout", "-out", key)

        def sign(private, name=repo, claim=digest, corrupt=False):
            message = json.dumps({"critical": {"type": "cosign container image signature",
                                  "identity": {"docker-reference": name},
                                  "image": {"docker-manifest-digest": claim}}}).encode()
            signature = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", private],
                                                input=message)
            if corrupt:
                signature = signature[:-1] + bytes([signature[-1] ^ 1])
            return json.dumps({"Payload": base64.b64encode(message).decode(),
                               "Base64Signature": base64.b64encode(signature).decode()}) + "\n"

        def reject(*cmd):
            result = subprocess.run(cmd, text=True, capture_output=True, timeout=20)
            assert result.returncode and "signature" in result.stderr.lower(), result

        trust(old)
        load = [*cli, "load", "-i", archive, "--tag", IMAGE]
        try:
            with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
                server.routes = inventory(args.cache, False)
                configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
                cfg = base / "config.toml"
                with cfg.open("a") as f:
                    f.write(f'\n[registry.verification]\nsignature_dir = "{base}"\n'
                            f'[registry.verification.keys]\n"{repo}" = ["{key}"]\n')
                threading.Thread(target=server.serve_forever, daemon=True).start()
                journal = base / "images/pull.pending"
                journal.write_text(json.dumps(dict(image_ref=IMAGE, requested=IMAGE,
                                                   pinned=pinned, prepare_snapshot=True)))
                run("systemd-run", "--unit", unit, "--collect", args.daemon.resolve(),
                    "--config", cfg)
                end = time.monotonic() + 15
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)
                assert not journal.exists() and len(list(journal.parent.glob("pull.rejected-*"))) == 1
                reject(*cri, "pull", IMAGE)
                for proof in (sign(old, corrupt=True), sign(old, name="elsewhere.example/test"),
                              sign(old, claim="sha256:" + "0" * 64), sign(new)):
                    proofs.write_text(proof)
                    reject(*cri, "pull", IMAGE)
                assert not run(*cri, "images", "-q")
                proofs.write_text(sign(old))
                run(*cri, "pull", IMAGE)
                run(*cli, "save", "-o", archive, IMAGE)
                original = json.loads(run(*cri, "inspecti", IMAGE))["status"]
                trust(new)
                reject(*cri, "pull", pinned)
                run(*cri, "rmi", original["id"])
                server.shutdown()

            reject(*load)
            proofs.unlink()
            reject(*load)
            proofs.write_text(sign(new, corrupt=True))
            reject(*load)
            proofs.write_text(sign(old) + sign(new))
            reject(*load[:-1], "elsewhere.example/demo:other")
            assert not run(*cri, "images", "-q")
            assert original["id"] in run(*load)
            run(*cri, "pull", pinned)
            layer, = (base / "images/layers").glob("*.blob")
            data = layer.read_bytes()
            layer.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
            bad = subprocess.run([*cri, "pull", pinned], text=True, capture_output=True, timeout=15)
            assert bad.returncode and "layer digest" in bad.stderr.lower(), bad
            layer.write_bytes(data)
            proofs.write_text(sign(old))
            reject(*cli, "run", "--rm", IMAGE, "echo", "must-not-run")
            proofs.write_text(sign(new))
            assert "verified-ok" in run(*cli, "run", "--rm", IMAGE, "echo", "verified-ok")
            run(*cri, "rmi", original["id"])
            check_empty(base, cri, unit)
            print("PASS registry, cache, offline import, signed identity, digest, key rotation and cleanup")
        finally:
            subprocess.run(["systemctl", "stop", unit], check=False, timeout=20)
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()

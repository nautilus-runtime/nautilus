#!/usr/bin/env python3
"""Check offline diagnostics on a disposable Linux node without starting a daemon."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from verify_cri_node import configure


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        configure(root, args.driver, "test-doctor", "")
        cfg = root / "config.toml"
        secret = "DOCTOR_SECRET_MARKER"
        text = cfg.read_text().replace('http_proxy = ""', f'http_proxy = "http://user:{secret}@localhost"')
        text += f'\n[tracing]\nendpoint="https://collector.example/{secret}"\nsample_ratio=0.4\n'
        assert text.count(secret) >= 2
        cfg.write_text(text)
        socket = root / "override.sock"
        socket.write_text("sentinel")
        plugin = root / "plugins/host-local"
        plugin.unlink()
        plugin.write_text("#!/bin/sh\ntouch " + str(root / "executed") + "\n")
        plugin.chmod(0o755)

        def inventory():
            return {str(p): (m.st_ino, m.st_size, m.st_mtime_ns)
                    for p in root.rglob("*") for m in [p.lstat()]}

        def check(flag, expected):
            before = inventory()
            response = subprocess.run([args.daemon, flag, "--config", cfg, "--socket", socket],
                                      capture_output=True, text=True, timeout=10)
            assert before == inventory(), "offline check modified node state"
            assert secret not in response.stdout + response.stderr
            assert (response.returncode == 0) == expected, response
            data = json.loads(response.stdout)
            assert data["ok"] == expected
            return data

        data = check("--doctor", True)
        assert data["effective"]["runtime"]["driver"] == args.driver
        assert data["effective"]["cri"]["socket_override"] is True
        assert data["effective"]["tracing"]["sample_ratio"] == .4
        plugin.unlink()
        check("--check-config", True)
        assert "network.cni_bin_dir.host-local" in check("--doctor", False)["failures"]
        cfg.write_text(text.replace("max_containers = 1000", "max_containers = 0"))
        assert "runtime.max_containers" in check("--check-config", False)["failures"]
        cfg.write_text(text.replace("vm_workloads_enabled = false", "vm_workloads_enabled = true"))
        assert "runtime.sandboxes.vm" in check("--doctor", False)["failures"]
        cfg.write_text(f'[runtime]\nsecret = "{secret}')
        assert "config.parse" in check("--check-config", False)["failures"]
        assert socket.read_text() == "sentinel"
        print("PASS offline validation, redaction, dependency diagnosis, no side effects")


if __name__ == "__main__":
    main()

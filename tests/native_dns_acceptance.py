#!/usr/bin/env python3
"""Check the native CRI DNS defaults and override precedence."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--crictl", default="crictl")
    parser.add_argument("--image", required=True, help="BusyBox image already pulled")
    parser.add_argument("--expected", required=True, type=Path, help="expected default resolv.conf")
    parser.add_argument("--pod-expected", type=Path, help="expected default for an isolated network")
    parser.add_argument("--query", nargs=2, metavar=("NAME", "ADDRESS"))
    args = parser.parse_args()
    socket = args.socket if args.socket.startswith("unix://") else f"unix://{args.socket}"
    base = [args.crictl, "--timeout", "30s", "--runtime-endpoint", socket]

    def cri(*argv):
        return subprocess.check_output([*base, *argv], text=True, timeout=35).strip()

    default = args.expected.read_text()
    pod_default = args.pod_expected.read_text() if args.pod_expected else default
    explicit = "search explicit.test\nnameserver 203.0.113.53\noptions ndots:2"
    mounted = "nameserver 192.0.2.53\n"
    with tempfile.TemporaryDirectory(prefix="nt-dns-") as directory:
        directory = Path(directory)
        override = directory / "mounted-resolv.conf"
        override.write_text(mounted)
        for network, case, expected in [
            (2, "host-default", default),
            (0, "pod-default", pod_default),
            (2, "explicit", explicit),
            (2, "bind", mounted),
        ]:
            pod = container = None
            pod_spec = {
                "metadata": {"name": f"native-dns-{case}", "namespace": "default", "uid": str(uuid.uuid4())},
                "log_directory": str(directory),
                "linux": {"security_context": {"namespace_options": {"network": network}}},
            }
            container_spec = {
                "metadata": {"name": case},
                "image": {"image": args.image},
                "log_path": f"{case}.log",
                "command": ["/bin/sleep", "120"],
            }
            if case == "explicit":
                pod_spec["dns_config"] = {
                    "servers": ["203.0.113.53"], "searches": ["explicit.test"], "options": ["ndots:2"],
                }
            if case == "bind":
                container_spec["mounts"] = [{
                    "host_path": str(override), "container_path": "/etc/resolv.conf", "readonly": True,
                }]
            pod_file = directory / "pod.json"
            pod_file.write_text(json.dumps(pod_spec))
            container_file = directory / "container.json"
            container_file.write_text(json.dumps(container_spec))
            try:
                pod = cri("runp", "--runtime", "runc", str(pod_file))
                container = cri("create", pod, str(container_file), str(pod_file))
                cri("start", container)
                resolver = cri("exec", "--sync", container, "cat", "/etc/resolv.conf")
                assert resolver == expected.strip(), (case, expected, resolver)
                hosts = cri("exec", "--sync", container, "cat", "/etc/hosts")
                assert "localhost" in hosts.split(), (case, hosts)
                if args.query and case.endswith("default"):
                    name, address = args.query
                    response = cri("exec", "--sync", container, "nslookup", name)
                    assert address in response, response
                print(f"{case}: resolver verified", flush=True)
            finally:
                if container:
                    cri("rm", "-f", container)
                if pod:
                    cri("stopp", pod)
                    cri("rmp", pod)


if __name__ == "__main__":
    main()

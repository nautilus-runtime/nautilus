#!/usr/bin/env python3
"""Disposable KVM node only. Compare Agent Sandbox warm and cold claims."""
from http.server import ThreadingHTTPServer
import argparse
import json
import math
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run

GROUP = "extensions.agents.x-k8s.io/v1beta1"


def wait_for(fn, reason, seconds=60):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = fn()
        if value:
            return value
        time.sleep(.10)
    raise RuntimeError(reason)


def ready(obj):
    return any(c["type"] == "Ready" and c["status"] == "True"
               for c in obj.get("status", {}).get("conditions", []))


def exercise(base, cli, unit, args, addr):
    directory = Path("/var/lib/kubelet/device-plugins")
    if directory.parent.exists():
        raise RuntimeError("existing kubelet directory")
    kubeconfig = base / "kubeconfig"
    ctl = ["kubectl", "--kubeconfig", kubeconfig, "--request-timeout=5s"]
    services = []
    address = "192.0.2.41"
    node = socket.gethostname().lower()

    def start(role, *cmd):
        name = unit + "-" + role
        run("systemd-run", "--collect", "--unit", name, "-p", "Delegate=yes", *cmd)
        services.append(name)

    def create(obj):
        return json.loads(subprocess.check_output([*ctl, "create", "-f", "-", "-o", "json"],
                                                  input=json.dumps(obj), text=True, timeout=20))

    def get(*argv):
        result = subprocess.run([*ctl, "get", *argv, "-o", "json"], timeout=10, capture_output=True)
        return {} if result.returncode else json.loads(result.stdout)

    def pods():
        return run(*cli, "pods", "-q", "--state", "Ready").splitlines()

    def metrics():
        with urllib.request.urlopen("http://" + addr + "/metrics", timeout=4) as r:
            data = r.read().decode().splitlines()
        result = {}
        for key in ("RunPodSandbox", "CreateContainer", "StartContainer", "launch", "add"):
            values = [float(line.split()[-1]) for line in data
                      if line.startswith("nautilus_operation_duration_seconds_sum{")
                      and f'operation="{key}"' in line and 'outcome="ok"' in line]
            assert len(values) <= 1
            result[key] = sum(values)
        return result

    def costs():
        rows = run("systemctl", "list-units", "--plain", "--no-legend", "--state=running",
                   "nautilus-vm-*.service", "nautilus-virtiofs-*.service").splitlines()
        assert len(rows) == 2, rows
        pss, cpu = 0, 0
        for row in rows:
            name = row.split()[0]
            pid = int(run("systemctl", "show", name, "-p", "MainPID", "--value"))
            pss += next(int(line.split()[1]) for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
                        if line.startswith("Pss:"))
            cpu += int(run("systemctl", "show", name, "-p", "CPUUsageNSec", "--value"))
        return pss, cpu

    def standby():
        return get("sandboxwarmpool", "warm").get("status", {}).get("readyReplicas") == 1 and len(pods()) == 1

    def report(obj):
        print(json.dumps(obj), flush=True)

    config = base / "kubelet.yaml"
    config.write_text(f"""apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
address: {address}
cgroupDriver: systemd
containerRuntimeEndpoint: unix://{base}/cri.sock
failSwapOn: false
clusterDomain: cluster.local
resolvConf: /etc/resolv.conf
""")
    try:
        start("control", "k3s", "server", "--disable-agent", "--egress-selector-mode=disabled",
              "--flannel-backend=none", "--disable-network-policy", "--disable-kube-proxy",
              "--disable=traefik,servicelb,coredns,local-storage,metrics-server,gateway-api-crd",
              "--disable-cloud-controller", "--node-ip=" + address, "--advertise-address=" + address,
              "--data-dir", base / "k3s", "--write-kubeconfig", kubeconfig)
        wait_for(lambda: kubeconfig.exists() and get("namespace", "default"), "control plane")
        start("kubelet", "kubelet", "--config", config, "--kubeconfig", kubeconfig, "--node-ip=" + address)
        wait_for(lambda: (directory / "kubelet.sock").is_socket(), "kubelet")
        wait_for(lambda: ready(get("node", node)) and get("serviceaccount", "default"), "ready node")
        with args.manifest.open() as stream:
            crds = [d for d in yaml.safe_load_all(stream) if d and d["kind"] == "CustomResourceDefinition"]
        assert len(crds) == 4
        for crd in crds:
            create(crd)
        run(*ctl, "wait", "--for=condition=Established", "crd", "--all", "--timeout=30s")
        start("asc", args.controller.resolve(), "--kubeconfig", kubeconfig, "--extensions",
              "--leader-elect=false", "--metrics-bind-address=0", "--health-probe-bind-address=0")
        create(dict(apiVersion="node.k8s.io/v1", kind="RuntimeClass", metadata=dict(name="ntvm"),
                    handler="vm", overhead=dict(podFixed=dict(memory="128Mi"))))
        pod_spec = dict(runtimeClassName="ntvm", automountServiceAccountToken=False, dnsPolicy="Default",
                        restartPolicy="Never", terminationGracePeriodSeconds=1,
                        containers=[dict(name="main", image=IMAGE, imagePullPolicy="Never",
                                         resources=dict(limits=dict(memory="384Mi", cpu="1")),
                                         command=["sh", "-ec", "exec sleep 3600"])])
        create(dict(apiVersion=GROUP, kind="SandboxTemplate", metadata=dict(name="vm"),
                    spec=dict(podTemplate=dict(spec=pod_spec))))
        for pool, replicas in [("cold", 0), ("warm", 1)]:
            create(dict(apiVersion=GROUP, kind="SandboxWarmPool", metadata=dict(name=pool),
                        spec=dict(replicas=replicas, sandboxTemplateRef=dict(name="vm"))))
        wait_for(standby, "prewarm", 90)
        pss, cpu = costs()
        begin = time.monotonic()
        time.sleep(args.idle)
        pss_end, cpu_end = costs()
        report(dict(idle_pss_kib=[pss, pss_end], idle_millicores=round(
            (cpu_end-cpu)/1e6/(time.monotonic()-begin), 2)))
        samples = []
        identities = set()
        for turn in range(args.rounds):
            order = ["cold", "warm"] if (turn % 2 == 0) != args.warm_first else ["warm", "cold"]
            for mode in order:
                wait_for(standby, "replenish")
                before = pods()
                assert len(before) == 1
                name = f"nt-{turn}-{mode}"
                prior = metrics()
                begin = time.monotonic()
                claim = create(dict(apiVersion=GROUP, kind="SandboxClaim", metadata=dict(name=name),
                                    spec=dict(warmPoolRef=dict(name=mode), lifecycle=dict(shutdownPolicy="Delete"))))
                uid = claim["metadata"]["uid"]
                wait_for(lambda: ready(get("sandboxclaim", name)), "claim ready")
                claimed = time.monotonic()
                leased = wait_for(lambda: next((p for p in get("pods").get("items", [])
                                                 if p["metadata"].get("labels", {}).get("agents.x-k8s.io/claim-uid") == uid
                                                 and ready(p)), None), "assigned Pod")
                cid = leased["status"]["containerStatuses"][0]["containerID"].split("://")[1]
                proof = run(*cli, "exec", "--sync", cid, "sh", "-ec",
                            f"test ! -e /tmp/tenant; echo {uid} >/tmp/tenant; cat /tmp/tenant /proc/sys/kernel/random/boot_id").splitlines()
                end = time.monotonic()
                assert proof[0] == uid and len(proof) == 2
                boot = str(uuid.UUID(proof[1]))
                assert boot not in identities
                identities.add(boot)
                pid = next(c["podSandboxId"] for c in json.loads(run(*cli, "ps", "-o", "json"))["containers"]
                           if c["id"] == cid)
                assert (pid == before[0]) == (mode == "warm"), (mode, pid, before)
                assert leased["spec"]["runtimeClassName"] == "ntvm" and leased["spec"]["nodeName"] == node
                current = metrics()
                sample = dict(mode=mode, turn=turn, ready_ms=round(1000*(claimed-begin), 1),
                              exec_ms=round(1000*(end-begin), 1), pod=pid, boot=boot, claim=uid)
                if mode == "cold":
                    sample["cold_ms"] = {k: round(1000*(current[k]-v), 2) for k, v in prior.items()}
                release = time.monotonic()
                run(*ctl, "delete", "sandboxclaim", name, "--wait=false")
                wait_for(lambda: pid not in pods() and not (base / "state/vms" / pid).exists()
                         and not (base / "state/vm-network" / (pid + ".json")).exists(), "release", 90)
                sample["release_ms"] = round(1000*(time.monotonic()-release), 1)
                wait_for(standby, "replenish after release")
                assert (pods() == before) == (mode == "cold"), "unexpected standby replacement"
                report(sample)
                samples.append(sample)
        for mode in ["cold", "warm"]:
            subset = [r for r in samples if r["mode"] == mode]
            summary = {}
            for key in ["ready_ms", "exec_ms", "release_ms"]:
                values = sorted(r[key] for r in subset)
                summary[key] = [values[math.ceil(q*len(values))-1] for q in (.5, .95)]
            report(dict(summary=mode, n=len(subset), p50_p95=summary))
    except Exception:
        if kubeconfig.exists():
            subprocess.run([*ctl, "get", "pod,sandbox,sandboxclaim,sandboxwarmpool", "-o", "wide"], timeout=10)
            subprocess.run([*ctl, "get", "events"], timeout=10)
        raise
    finally:
        if kubeconfig.exists():
            subprocess.run([*ctl, "delete", "sandboxclaim,sandboxwarmpool,sandbox", "--all", "--wait=false"], timeout=15)
            for _ in range(40):
                if not pods() and not any((directory.parent / "pods").glob("*")):
                    break
                time.sleep(1)
        for name in reversed(services):
            subprocess.run(["systemctl", "stop", name], timeout=60)
        for pid in run(*cli, "pods", "-q").splitlines():
            run(*cli, "stopp", pid)
            run(*cli, "rmp", pid)
        check_empty(base, cli, unit)
        assert not run("systemctl", "list-units", "--plain", "--no-legend",
                       "nautilus-vm-*.service", "nautilus-virtiofs-*.service")
        assert not list((base / "state/vm-network").glob("*.json"))
        assert not list((base / "state/vms").glob("*-*-*"))
        assert "/var/lib/kubelet/" not in Path("/proc/self/mountinfo").read_text()
        if directory.parent.exists():
            directory.parent.rename(base / "kubelet-state")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "assets", "cache", "manifest", "controller"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--idle", type=int, default=30)
    parser.add_argument("--warm-first", action="store_true")
    args = parser.parse_args()
    if args.rounds < 1 or args.idle < 1:
        parser.error("rounds and idle must be positive")
    if any(shutil.which(name) is None for name in ["k3s", "kubelet", "kubectl", "crictl"]):
        parser.error("need k3s, kubelet, kubectl and crictl")
    if Path("/var/lib/kubelet").exists():
        raise RuntimeError("disposable node only")
    bridge = "as" + uuid.uuid4().hex[:10]
    unit = "claims-" + bridge
    base = Path(tempfile.mkdtemp(dir="/var/lib", prefix="nt-as-"))
    print(base, unit, flush=True)
    base.chmod(0o711)
    check_resources(base)
    ep = f"unix://{base}/cri.sock"
    cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
    assets = args.assets.resolve()
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:" + str(listener.getsockname()[1])
    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        server.routes = inventory(args.cache, False)
        configure(base, "libcontainer", bridge, f"127.0.0.1:{server.server_port}")
        cfg = base / "config.toml"
        cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                               "vm_workloads_enabled = true").replace(
            "[metrics]", f'[metrics]\nlisten = "{addr}"') + f"""
[runtime.sandboxes.vm]
vmm = "{assets}/cloud-hypervisor-static"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest22.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
            "-p", "KillMode=process", args.daemon.resolve(), "--config", cfg)
        try:
            wait_for(lambda: (base / "cri.sock").is_socket(), "socket")
            wait_for(lambda: any(h.get("name") == "vm" for h in json.loads(run(*cli, "info"))["runtimeHandlers"]),
                     "vm handler")
            run(*cli, "pull", IMAGE)
            exercise(base, cli, unit, args, addr)
        finally:
            run("systemctl", "stop", unit)
            server.shutdown()
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
    check_resources(base)
    shutil.rmtree(base)
    print("clean", flush=True)


if __name__ == "__main__":
    main()

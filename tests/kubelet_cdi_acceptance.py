#!/usr/bin/env python3
"""Disposable VM only. Run through native_cdi.py --plugin with k3s and kubelet on PATH."""
import json
from pathlib import Path
import socket
import subprocess
import time

from verify_cri_node import IMAGE, check_empty, run


def wait_for(check, label, seconds=90):
    until = time.monotonic() + seconds
    while not check():
        assert time.monotonic() < until, label
        time.sleep(1)


def verify_schedule(base, cli, unit, plugin, *, gpu_image=None):
    # Device plugin registration uses the kubelet well-known path.
    directory = Path("/var/lib/kubelet/device-plugins")
    endpoint = directory / "nt17-test.sock"
    if directory.parent.exists():
        raise RuntimeError("disposable node only, existing kubelet directory")
    kubeconfig = base / "kubeconfig"
    ctl = ["kubectl", "--kubeconfig", kubeconfig, "--request-timeout=5s"]
    services = []
    address = "192.0.2.41"
    node = socket.gethostname().lower()
    resource = "nvidia.com/gpu" if gpu_image else "lab.example/accel"

    def start(role, *args):
        name = unit + "-" + role
        run("systemd-run", "--collect", "--unit", name, "-p", "Delegate=yes", *args)
        services.append(name)

    def get(*args):
        result = subprocess.run([*ctl, "get", *args, "-o", "json"], timeout=10, capture_output=True)
        return {} if result.returncode else json.loads(result.stdout)

    def launch(name):
        script = ('/bin/digits < /digits.bin > /tmp/result; exec sleep 300' if gpu_image else
                  'test "$LAB_MODE" = assigned; test -c /dev/assigned; exec 3<>/dev/assigned; '
                  'test "$(cat /etc/lab-marker)" = marker; exec sleep 300')
        pod = dict(apiVersion="v1", kind="Pod", metadata=dict(name=name),
                   spec=dict(automountServiceAccountToken=False, dnsPolicy="Default", restartPolicy="Never", terminationGracePeriodSeconds=1,
                             containers=[dict(name="main", image=gpu_image or IMAGE, imagePullPolicy="Never",
                                 resources=dict(limits={resource: "1"}),
                                 command=["sh", "-ec", script])]))
        subprocess.run([*ctl, "create", "-f", "-"], input=json.dumps(pod), text=True,
                       timeout=15, check=True)

    def ready(name):
        wait_for(lambda: any(c["type"] == "Ready" and c["status"] == "True"
                             for c in get("pod", name).get("status", {}).get("conditions", [])), name)
        obj = get("pod", name)
        assert obj["spec"]["nodeName"] == node
        if gpu_image:
            cid = obj["status"]["containerStatuses"][0]["containerID"].split("://")[-1]
            # Ready can precede the completion of the CUDA workload.
            wait_for(lambda: subprocess.run(
                [*cli, "exec", "--sync", cid, "sh", "-c", "test -s /tmp/result"],
                timeout=10, capture_output=True).returncode == 0, "GPU result", seconds=30)
            result = run(*cli, "exec", "--sync", cid, "cat", "/tmp/result")
            assert "CPU_matches=397" in result, result
            print(name, result, flush=True)

    def pending():
        obj = get("pod", "second")
        return not obj.get("spec", {}).get("nodeName") and any(
            c.get("reason") == "Unschedulable" and resource in c.get("message", "")
            for c in obj.get("status", {}).get("conditions", []))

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
              "--flannel-backend=none", "--cluster-cidr=10.238.91.0/24", "--disable-network-policy", "--disable-kube-proxy",
              "--disable=traefik,servicelb,coredns,local-storage,metrics-server,gateway-api-crd",
              "--disable-cloud-controller", "--node-ip=" + address, "--advertise-address=" + address,
              "--data-dir", base / "k3s", "--write-kubeconfig", kubeconfig)
        wait_for(lambda: kubeconfig.exists() and get("namespace", "default"), "control plane")
        start("kubelet", "kubelet", "--config", config, "--kubeconfig", kubeconfig, "--node-ip=" + address)
        wait_for(lambda: (directory / "kubelet.sock").is_socket(), "kubelet")
        start("plugin", plugin.resolve(), *(["--gpu"] if gpu_image else []))
        wait_for(lambda: get("node", node).get("status", {}).get("allocatable", {}).get(resource) == "1",
                 "single allocatable device")
        wait_for(lambda: get("serviceaccount", "default"), "service account")
        launch("first")
        ready("first")
        launch("second")
        wait_for(pending, "scheduler must respect allocation")
        run(*ctl, "delete", "pod", "first", "--wait=false")
        ready("second")
        if not gpu_image:
            assert (base / "calls").read_text().splitlines() == ["hook", "hook"]
        print("PASS kubelet plugin, scheduler admission, device exhaustion and reallocation")
    except Exception:
        if kubeconfig.exists():
            subprocess.run([*ctl, "get", "pod", "-o", "wide"], timeout=10)
            subprocess.run([*ctl, "get", "events"], timeout=10)
        raise
    finally:
        if kubeconfig.exists():
            subprocess.run([*ctl, "delete", "pod", "first", "second", "--ignore-not-found", "--wait=false"], timeout=15)
            for _ in range(45):
                if not run(*cli, "pods", "-q", "--state", "Ready") and not any(
                        (directory.parent / "pods").glob("*")):
                    break
                time.sleep(1)
        for name in reversed(services):
            subprocess.run(["systemctl", "stop", name], timeout=60)
        if len(services) == 3:
            endpoint.unlink(missing_ok=True)
        for pid in run(*cli, "pods", "-q").splitlines():
            run(*cli, "stopp", pid)
            run(*cli, "rmp", pid)
        check_empty(base, cli, unit)
        mounts = [line.split()[4] for line in Path("/proc/self/mountinfo").read_text().splitlines()]
        assert not any(m.startswith("/var/lib/kubelet/") for m in mounts)
        # Kubelet may have made its newly created root a shared self-bind.
        if str(directory.parent) in mounts:
            run("umount", directory.parent)
        if directory.parent.exists():
            directory.parent.rename(base / "kubelet-state")

#!/usr/bin/env python3
"""Run on a disposable systemd/cgroup v2 node with Nautilus and a cached BusyBox."""
import argparse
import json
from pathlib import Path
import subprocess
import time
import uuid


def run(*args, payload=None):
    return subprocess.check_output(args, text=True, timeout=60, input=payload).strip()


def resources(cpu, mem, request_cpu=None, request_mem=None):
    return {
        "limits": {"cpu": f"{cpu}m", "memory": f"{mem}Mi"},
        "requests": {"cpu": f"{request_cpu or cpu}m", "memory": f"{request_mem or mem}Mi"},
    }


def exercise(args, qos, initial, target_limits):
    name = "resize-" + uuid.uuid4().hex[:12]
    kube = [args.kubectl, "-n", args.namespace]
    cri = [args.crictl, "--runtime-endpoint", args.socket]
    pod = {
        "apiVersion": "v1", "kind": "Pod", "metadata": {"name": name},
        "spec": {
            "nodeName": args.node, "automountServiceAccountToken": False,
            "terminationGracePeriodSeconds": 1,
            "containers": [{
                "name": "app", "image": args.image, "imagePullPolicy": "Never",
                "command": ["/bin/busybox", "sleep", "600"], "resources": initial,
            }],
        },
    }

    if args.vm_runtime_class:
        pod["spec"]["runtimeClassName"] = args.vm_runtime_class
        pod["spec"]["dnsPolicy"] = "Default"

    def observe(expected):
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            current = json.loads(run(*kube, "get", "pod", name, "-o", "json"))
            status = current["status"]
            containers = status.get("containerStatuses", [])
            pending = any(c["type"].startswith("PodResize") and c["status"] == "True"
                          for c in status.get("conditions", []))
            if (containers and containers[0].get("ready") and not pending
                    and containers[0].get("resources") == expected):
                break
            time.sleep(1)
        else:
            raise TimeoutError(status)

        uid = current["metadata"]["uid"]
        app = containers[0]
        cid = app["containerID"].split("://", 1)[1]
        sandbox, = run(*cri, "pods", "-q", "--state", "Ready", "--name", f"^{name}$").split()
        info = json.loads(run(*cri, "inspectp", sandbox))
        container = json.loads(run(*cri, "inspect", cid))["status"]
        assert status["qosClass"] == qos and info["status"]["metadata"]["uid"] == uid
        assert app["restartCount"] == 0 and container["state"] == "CONTAINER_RUNNING"
        quota = int(expected["limits"]["cpu"][:-1]) * 100
        memory = int(expected["limits"]["memory"][:-2]) << 20
        shares = int(expected["requests"]["cpu"][:-1]) * 1024 // 1000
        for spec in [info["nautilus.podResources"]["resources"], container["resources"]["linux"]]:
            assert int(spec["cpuQuota"]) == quota and int(spec["cpuPeriod"]) == 100000, spec
            assert int(spec["memoryLimitInBytes"]) == memory and int(spec["cpuShares"]) == shares, spec

        root = Path("/sys/fs/cgroup/kubepods.slice")
        if args.vm_runtime_class:
            unit, = root.rglob(f"nautilus-vm-{sandbox}-*.service")
            assert unit.parent.name.endswith(f"-pod{uid.replace('-', '_')}.slice"), unit
            vm = info["nautilus.vm"]
            assert vm["guestReachable"]
            boot = run(*cri, "exec", "--sync", cid, "/bin/busybox", "cat",
                       "/proc/sys/kernel/random/boot_id")
            assert boot == vm["bootId"]
            stats = json.loads(run(*cri, "stats", "--id", cid, "-o", "json"))
            usage = stats["stats"][0]["memory"]
            assert sum(int(usage[k]["value"]) for k in ("workingSetBytes", "availableBytes")) == memory
            overhead = 128 << 20
            for group, cpu_max, mem_max in [(unit, 80000, 512 << 20), (unit.parent, quota, memory)]:
                assert (group / "cpu.max").read_text().split() == [str(cpu_max), "100000"], group
                assert int((group / "memory.max").read_text()) == mem_max + overhead, group
            pid, = (unit / "cgroup.procs").read_text().split()
            print(qos, uid, cid, pid, boot, expected, flush=True)
            return uid, sandbox, cid, pid, boot, container["startedAt"]

        scope, = root.rglob(f"nautilus-{cid}.scope")
        assert scope.parent.name.endswith(f"-pod{uid.replace('-', '_')}.slice"), scope
        for group in [scope, scope.parent]:
            assert (group / "cpu.max").read_text().split() == [str(quota), "100000"], group
            assert int((group / "memory.max").read_text()) == memory, group
        visible = run(*cri, "exec", "--sync", cid, "/bin/busybox", "cat",
                      "/sys/fs/cgroup/cpu.max", "/sys/fs/cgroup/memory.max")
        assert visible.split() == [str(quota), "100000", str(memory)], visible
        pid, = (scope / "cgroup.procs").read_text().split()
        print(qos, uid, cid, pid, expected, flush=True)
        return uid, sandbox, cid, pid, container["startedAt"]

    run(*kube, "create", "-f", "-", payload=json.dumps(pod))
    try:
        identity = observe(initial)
        for target in [target_limits, initial]:
            patch = {"spec": {"containers": [{"name": "app", "resources": target}]}}
            run(*kube, "patch", "pod", name, "--subresource=resize", "-p", json.dumps(patch))
            observed = observe(target)
            assert observed == identity, (identity, observed)
    finally:
        run(*kube, "delete", "pod", name, "--ignore-not-found", "--timeout=45s")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--namespace", default="default")
    parser.add_argument("--socket", default="unix:///run/nautilus/nautilus.sock")
    parser.add_argument("--crictl", default="crictl")
    parser.add_argument("--kubectl", default="kubectl")
    parser.add_argument("--vm-runtime-class", help="VM RuntimeClass with 128Mi memory overhead only")
    options = parser.parse_args()
    if options.vm_runtime_class:
        exercise(options, "Guaranteed", resources(800, 512), resources(400, 384))
    else:
        exercise(options, "Guaranteed", resources(250, 128), resources(500, 192))
        exercise(options, "Burstable", resources(250, 128, 100, 64), resources(600, 224, 200, 96))

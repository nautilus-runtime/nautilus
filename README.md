<h1 align="center"><a href="docs/assets/README.md"><img src="docs/assets/nautilus-logo-horizontal.png" width="318" alt="Nautilus"></a></h1>

<p align="center"><a href="https://nautilus-runtime.github.io/nautilus/">Project website</a></p>

Nautilus is a Linux container runtime written in Rust. It implements the Kubernetes Container Runtime Interface (CRI v1) and runs OCI containers, WebAssembly commands, and OCI containers inside a Pod-level VM. Kubelet and the bundled CLI use the same Unix socket, so you can run a workload locally before deploying it through Kubernetes.

## What you can run

| Workload | Runtime handler | Input |
| --- | --- | --- |
| Linux container | `runc` (default) | An OCI image from a registry. Nautilus pulls and caches the layers and runs the container with libcontainer. |
| WebAssembly command | `wasi` or `wasm` | A WASI Preview 1 module exporting `_start`, supplied as a local file or an OCI image. Wasmtime runs it inside the daemon. |
| Pod VM | `vm` (experimental, opt-in) | OCI images run inside one Linux guest per Pod. Requires KVM, Cloud Hypervisor and virtiofsd. |

OCI containers support CNI pod networking, host port mappings, resource limits, logs and exec. You can also load a Wasm policy to allow or deny pod creation, container creation or container start. The [example policy](examples/policy-deny-label) rejects workloads carrying the `nautilus.policy/deny` label.

## Why Nautilus

- **One runtime from local development to Kubernetes.** `nautilusd` implements CRI v1 directly. The bundled CLI and kubelet use the same socket, so you can try an OCI image locally with the same runtime handler you plan to use in Kubernetes.
- **VM isolation for existing OCI workloads.** Run an agent tool workspace in a dedicated Linux guest per Pod. Containers within a Pod share the guest kernel and Pod network. Repeated tool calls can use the same workspace for the life of the container.
- **Reuse image data across launches.** On supported hosts, Pod VM containers share a read-only OCI image snapshot and keep their own writable layers. Concurrent launches can reuse the unpacked image while keeping writes separate.

### Detached workspace clones

On ARM64 with a dedicated ext4 volume, cloning a 1 GiB file directly into private staging reduced P95 from **5.24 s to 150 ms** for a single clone and **21.29 s to 1.08 s** for four concurrent requests. For 10,000 small files, single-clone P95 fell from 407 ms to 192 ms. Peak additional space for one large clone fell from 2 GiB to 1 GiB. Each finished copy still owns its data. [Paired measurements and limitations](docs/PERFORMANCE.md#detached-workspace-clones)

## Pod VM support

The experimental `vm` handler is disabled by default. To enable it, prepare a Linux KVM node with systemd, cgroup v2, Cloud Hypervisor, virtiofsd, and a guest kernel with a Nautilus workload initramfs. Follow the [node setup and RuntimeClass guide](docs/VM_RUNTIMECLASS.md) to select `runtimeClassName: nautilus-vm` in Kubernetes, or [run an OCI image locally with `--runtime vm`](#run-a-container-in-a-pod-vm).

On a real Kubernetes node, Pod VMs were tested with `kubectl exec`, `attach`, `logs`, and `port-forward`. The tests also checked that running guests retained their boot IDs and Pod IPs across a `nautilusd` restart. [Kubelet acceptance results](docs/CRITEST_RESULTS.md#2026-11-24-真实-kubelet-和-runtimeclass) · [VM lifecycle design](docs/VM_RUNTIME.md)

In a single-node benchmark with a pre-pulled Node.js image and 16 concurrent Pods, OCI snapshot reuse reduced the P95 time from starting a new Pod sandbox to the first successful exec from **9.90 s to 5.62 s**. [VM benchmarks and methodology](docs/VM_AGENT_LOOP.md#oci-rootfs-快照复用-ab)

### Repeated tool calls

On one ARM64 DGX Spark, 16 concurrent Pods ran two bursts of five stateful calls per session. Each session had a one-core, 384 MiB workload budget. VM Pods also reserved 128 MiB for host overhead. Values below are medians of six runs of the same release build (`60c7092`), including the CRI client.

| Handler | Cold to first exec P95 | Hot exec P95 | Hot exec P99 | Burst calls/s P50 | Whole-wave cleanup P95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Native OCI (libcontainer) | 743 ms | 370 ms | 397 ms | 47.61 | 197 ms |
| Pod VM | 2,624 ms | 275 ms | 288 ms | 62.57 | 676 ms |

The VM took longer to launch and reclaim. In these short bursts it completed more calls per second. The two handlers ran separately. The earlier snapshot comparison used a different setup. [Full 1/4/16 results and variability](docs/VM_AGENT_LOOP.md) · [Raw statistics](docs/benchmarks/burst-arm64.csv)

### Integrated release replay

Three paired runs on the same node compared `60c7092` with `2b21449` and its updated guest. At 16 sessions the default configuration produced the following medians. Changes are medians of paired percentages.

| Metric | Native OCI, before → after | Pod VM, before → after |
| --- | ---: | ---: |
| Cold to valid exec P95 | 692 → 652 ms (−7.6%) | 2,306 → 1,918 ms (−18.4%) |
| Stateful exec P95 | 347 → 289 ms (−16.6%) | 270 → 221 ms (−19.6%) |
| Burst throughput | 50.16 → 59.68/s (+19.3%) | 63.56 → 78.01/s (+22.9%) |
| Whole-wave cleanup P95 | 193 → 193 ms (−2.0%) | 610 → 487 ms (−18.9%) |

Both handlers sustained **at least 16 sessions** under the 16-core allocation in three 30-minute holds each. All 18,000 calls passed. Compared with the earlier density run, P95 fell from 336 to 283 ms for OCI and 216 to 183 ms for VM. VM burst CPU rose from 25% to 31% while host CPU time stayed near 62 ms per call.

Separately, enabling `free_page_reporting` reduced VM and virtiofsd PSS from **175.20 to 132.89 MiB per Pod** after freeing 48 MiB and waiting 300 seconds. [All tiers, resource costs and acceptance results](docs/INTEGRATED_REPLAY.md) · [Density protocol](docs/SOAK.md#157-有状态突发与持续并发)

### Returning after a long idle period

After 900 seconds with four concurrent sessions, keeping a VM alive used **176 MiB per session** and returned to a verified command in **85 ms P95**. Opt-in free page reporting used **135 MiB** and took **86 ms**. Removing the VM released its process memory, but rebuilding from the workspace took **1,108 ms** and preserved files only.

Those original P95s were maxima of 12 observations. The original ARM64 guest clock started near the Unix epoch. [Rebuild the workload initramfs](docs/VM_RUNTIME.md#arm64-guest-clock) to initialize new VMs from the virtual RTC. Keep deadlines on the host. [Original measurements and recovery tradeoffs](docs/VM_RUNTIME.md#long-idle-decision)

With the corrected guest on dspark-53, four sessions each released 48 MiB and waited **300 seconds**. Each cell below covers 108 first commands across 27 batches. Full-ID `nautilus exec` now checks just the requested container.

| CLI lookup | Default P50 / P95 | Reporting P50 / P95 | Default / reporting PSS per VM |
|---|---:|---:|---:|
| List all containers | 74.78 / 89.47 ms | 78.94 / 88.91 ms | 176.43 / 135.04 MiB |
| Check target ID | 71.25 / 84.46 ms | 67.60 / 83.72 ms | 176.39 / 134.45 MiB |

Reporting saved **23.8%** of VMM and virtiofsd PSS with the new CLI. The earlier 86 vs 95 ms tail gap did not recur. Reporting remains opt-in because its latency effect is uncertain. [Paired results, controls and raw samples](docs/VM_RESUME.md)

### Paired VM measurements

Each row compares matched builds on DGX Spark. The change is the median of paired percentages. The control and candidate columns show medians of run statistics. These independent experiments do not measure a combined release.

| 16 concurrent sessions | Control | Candidate | Change | Evidence |
| --- | ---: | ---: | ---: | --- |
| Cold start to first valid boot ID P95 | 2,282.58 ms | 1,942.30 ms | −14.54% | [Launch phases and guards](docs/VM_RUNTIME.md#cold-vm-launch) |
| Hot ExecSync P95 | 274.02 ms | 220.72 ms | −20.85% | [18,240 calls at 1/4/16](docs/VM_AGENT_LOOP.md#hot-execsync) |
| Hot ExecSync throughput | 64.68/s | 78.42/s | +24.90% | [CPU per call fell 4.41%](docs/VM_AGENT_LOOP.md#hot-execsync) |
| Idle PSS per VM after freeing 48 MiB, 300 s | 175.19 MiB | 131.19 MiB | −25.10% | [Opt-in free page reporting, VMM + virtiofsd](docs/VM_RUNTIME.md#idle-vm-memory) |
| Whole-wave cleanup P95 | 625.36 ms | 507.07 ms | −17.14% | [360 waves, including release checks](docs/VM_RUNTIME.md#vm-cleanup-under-churn) |

## Quick start

### Install from GitHub Releases

On a Linux x86-64 or ARM64 machine with systemd and glibc 2.35 or newer, run:

```sh
curl -fsSL https://raw.githubusercontent.com/nautilus-runtime/nautilus/main/scripts/install.sh | bash
```

The installer downloads the matching archive from [GitHub Releases](https://github.com/nautilus-runtime/nautilus/releases), checks its SHA-256 checksum, installs both binaries and starts the systemd service on a fresh install. It installs missing networking tools and CNI plugins on Debian and Ubuntu through apt. On other distributions, install `ip`, `iptables` and the `bridge`, `loopback` and `host-local` CNI plugins before running it. The Pod VM handler has [separate node requirements](docs/VM_RUNTIMECLASS.md).

To install a specific release, add the tag after `bash -s --`. For example:

```sh
curl -fsSL https://raw.githubusercontent.com/nautilus-runtime/nautilus/v0.1.0/scripts/install.sh | bash -s -- v0.1.0
```

Rerun the installer to update the binaries. It preserves existing configuration and systemd unit files. After draining workloads, run `sudo systemctl restart nautilusd` to load the updated daemon. Check the installed service with `sudo nautilus version`.

### Install from source

Use a Linux machine with systemd and a current stable Rust toolchain with Cargo. On Debian or Ubuntu, install the build and runtime dependencies and check that your Protocol Buffers compiler can read the vendored CRI schema.

```sh
sudo apt-get update
sudo apt-get install -y git curl ca-certificates python3 build-essential pkg-config protobuf-compiler libelf-dev zlib1g-dev libseccomp-dev libsystemd-dev runc iproute2 iptables containernetworking-plugins

git clone https://github.com/nautilus-runtime/nautilus.git
cd nautilus
make check-protoc
```

The schema uses the Protobuf `debug_redact` field option. Debian 13 ships `protoc` 3.21.12, which fails this check. If the compiler is missing or incompatible, install the pinned upstream 29.3 compiler for your user and select it for the build. The helper supports x86_64 and arm64 Linux.

```sh
bash scripts/setup_remote_env.sh --protoc-only
export PROTOC="$HOME/.local/share/nautilus/protoc-29.3/bin/protoc"
make check-protoc
```

Build and install the daemon, CLI and systemd service.

```sh
make install-service
```

This installs `nautilus`, the CLI, and `nautilusd`, the daemon. It also installs the systemd unit and a [default configuration](nautilus.toml) at `/etc/nautilus/config.toml`. Reinstalling preserves your existing configuration. See [configuration coverage](docs/CONFIGURATION.md) for enforced limits and compatibility settings.

Before starting the service, check the paths in that file. Set `runtime.runc.path` to the output of `command -v runc`. Set `network.cni_bin_dir` to the directory containing the `bridge`, `loopback` and `host-local` plugins. The default is `/opt/cni/bin`. Debian packages commonly install them under `/usr/lib/cni`; you can locate them with `dpkg -L containernetworking-plugins`.

```sh
sudo systemctl start nautilusd
sudo nautilus version
```

### Run your first container

```sh
sudo nautilus run --rm busybox:1.36 echo 'Hello from Nautilus'
```

Nautilus pulls the image on first use and follows the command output. With `--rm`, the CLI waits for the command to finish and removes both the container and the sandbox it created. With `-d --rm`, the CLI prints the container ID and the daemon removes the workload and sandbox after exit. The image stays cached for the next run.

The CLI follows workload output and returns the workload exit code by default. Pass `-d` to start in the background and print the container ID.

Foreground OCI and VM runs can use `-i` to forward stdin, `-t` to allocate a
pseudo-terminal, or `-it` for an interactive shell. OCI attaches through the
default libcontainer driver. VM runs use the guest agent's init streams.
The first Attach can replay up to 16 KiB per output stream produced before
the connection opens. For VM startup output, use an updated guest agent.

```bash
printf 'hello\n' | sudo nautilus run -i --rm busybox:1.36 cat
sudo nautilus run -it --rm --runtime vm busybox:1.36 sh
```

```sh
sudo nautilus run -d --name demo busybox:1.36 sh -c 'while true; do echo tick; sleep 2; done'
sudo nautilus ps
sudo nautilus logs --tail 5 demo
sudo nautilus exec demo uname -m
sudo nautilus stop demo
sudo nautilus rm demo
```

### Transfer a Linux image offline

Use matching CLI and daemon builds on each node. Transfer the resulting tar to a node with the same CPU architecture, then run the last two commands there.

```sh
sudo nautilus pull busybox:1.36
sudo nautilus save -o busybox.tar busybox:1.36
sudo nautilus load -i busybox.tar --tag offline.example/busybox:1.36
sudo nautilus run --rm offline.example/busybox:1.36 echo offline
```

The archive uses the [OCI image layout](https://github.com/opencontainers/image-spec/blob/v1.1.1/image-layout.md) with one resolved platform manifest and SHA-256 layers. The daemon supports Linux amd64 and arm64 for this operation. Re-pull legacy images by tag to retain the original manifest and config bytes. Save refuses to overwrite an existing file. Load requires a local name and can update an existing tag. It verifies content before publishing and reuses matching layers. The temporary tar needs space in the daemon image directory. The image size limit still applies, with up to 40 MiB of additional archive overhead. Use trusted sources. Digest checks alone do not identify the publisher.

### Preview image removal

```sh
sudo nautilus image-usage busybox:1.36
sudo nautilus image-usage --json busybox:1.36
```

This read-only command estimates the effect of `nautilus rmi` for exactly the supplied reference. It measures allocated bytes of regular files in the image store. Shared files include layers retained by other images and files with multiple hard links. Exclusive bytes include the image index and cached metadata. Snapshots, writable layers and directory blocks are outside the estimate.

An action of `untag` keeps the image and reports zero reclaimable bytes. With `in-use`, `gc-disabled` or `unknown-reference`, only the removable index file counts. A busy store may require a retry. A preview does not reserve content or guarantee a later result if references change.

### Run a WebAssembly command

If you have a WASI Preview 1 command compiled as `hello.wasm`, run it from the directory containing the module.

```sh
sudo nautilus run --rm --runtime wasi "file://$PWD/hello.wasm"
```

The daemon reads local modules from its own filesystem, and the CLI displays their stdout and stderr. OCI-packaged WASI commands write CRI log records. Use `-i` to pipe standard input to a foreground Preview 1 command. Use `-d` for background execution and add `--rm` to reclaim the workload when it exits.

For Kubernetes, package the module in an OCI image and use its absolute path as the entrypoint. Build for the Linux node platform. In this example, set `IMAGE` to a registry tag that your node can pull.

```sh
docker buildx build --platform linux/amd64 --push -t "$IMAGE" examples/wasi-command
kubectl apply -f examples/wasi-command/runtimeclass.yaml
kubectl run wasi-hello --image="$IMAGE" --restart=Never \
  --overrides='{"spec":{"runtimeClassName":"nautilus-wasi","automountServiceAccountToken":false}}'
kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/wasi-hello --timeout=90s
kubectl logs wasi-hello
```

### Run a container in a Pod VM

On a node with the VM handler enabled, run a Linux image inside a new VM.

```sh
sudo nautilus run --rm --runtime vm --memory 512m --cpus 1 busybox:1.36 uname -r
```

Kubernetes workloads select the same handler using [RuntimeClass](docs/VM_RUNTIMECLASS.md).

## Use CRI tools

The default CRI endpoint is `unix:///run/nautilus/nautilus.sock`. With `crictl` installed, you can list the pod sandboxes on the same daemon.

```sh
sudo crictl --runtime-endpoint unix:///run/nautilus/nautilus.sock pods
```

For the Nautilus CLI, use the global `--socket` option or the `NAUTILUS_SOCKET` environment variable to select a different socket.

## Development

On a disposable Linux builder, install the Rust toolchain, the `wasm32-unknown-unknown` target and the [test dependencies](scripts/README.md). The test runner uses passwordless sudo to create isolated namespaces. Unit and integration tests use a local registry fixture. Fetching build dependencies may require network access.

```sh
scripts/test-linux.sh
```

On December 15, 2026, the [unfiltered `critest` v1.37.0 runs](docs/CRITEST_RESULTS.md#nt-22-验证) with NRI and Pod user namespaces enabled reported **137 passed, 0 failed and 5 optional benchmarks skipped** per driver (libcontainer and external runc). Kubernetes v1.37.2 has also exercised the VM RuntimeClass and native OCI CPU and memory resizing on a live node. On a KVM test node, new Pod VM exec and attach sessions succeeded on the first attempt after the guest connection recovered, and six consecutive 16-way agent-loop waves completed with no Pods or containers left. See the [conformance results](docs/CRITEST_RESULTS.md), [architecture guide](docs/ARCHITECTURE.md) and [roadmap](docs/DEVELOPMENT_ROADMAP.md) for coverage and remaining work.

The [evolution tracker](docs/EVOLUTION.md) lists dependencies, acceptance criteria and evidence for each milestone. See the [capacity and soak tests](docs/SOAK.md) and [Agent Sandbox warm pool measurements](docs/VM_RUNTIME.md#nt-18-vm-冷启动与预热领取) for node sizing and latency data.

The [containerd comparison](docs/PERFORMANCE.md) measures OCI pod sandbox creation, container creation, startup and workload readiness. It includes the test procedure and per-workload timings.

Contributions are welcome. To report a bug, include the output of `nautilus version`, the runtime handler and a minimal command that reproduces the behavior. [Open an issue](https://github.com/nautilus-runtime/nautilus/issues).

## License

Nautilus is licensed under the [Apache License 2.0](LICENSE).

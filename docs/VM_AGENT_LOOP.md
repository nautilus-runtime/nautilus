# CPU agent 在 Pod VM 中执行工具

本轮使用 `pro6000` 的独立嵌套 KVM 节点。每个会话通过 Nautilus 的 CRI socket 创建一个新的 `vm` PodSandbox、一套独立 rootfs 和一个工具容器，连续工具调用沿用同一容器的文件系统。宿主控制器通过模型的实际回答选择工具，工具在 guest 中读取测试结果、修改配置并重新测试。[基准程序](../tests/vm_agent_loop_benchmark.py) [agent 与工具定义](../tests/vm_agent_loop_workload.py)

## 测试环境

| 项目 | 配置 |
|---|---|
| 物理机 | AMD Ryzen Threadripper 9970X，32 核 64 线程，188 GiB RAM，Linux 5.15.0-191-generic |
| 运行 Nautilus 的独立节点 | Debian 13，Linux 6.12.118+deb13-amd64，12 vCPU，内核报告 11.7 GiB 总内存，45 GiB virtio 磁盘，ext4 |
| daemon | Nautilus `12e7d5c`，Linux x86_64，`cargo build --locked --release --bin nautilusd`，运行中进程的 SHA-256 为 `25d16af1eae45fdee0633128136881933a1ac967e9bc8140d8e9338a6d8896a1` |
| VM 和工具 | Cloud Hypervisor v55.0，virtiofsd 1.13.2，guest Linux 5.15.0-191-generic，runc 1.5.3，crictl v1.37.0 |
| 每个会话 | 1 vCPU，384 MiB guest RAM，额外 128 MiB 开销。VMM 的 `cpu.max` 为 `100000 100000`，`memory.max` 为 512 MiB |
| OCI 工具镜像 | 21 层实际 Pi harness，manifest `sha256:2b02dca554ac764e1264ac242cebebbf6eecf6fbe64c503383b6bc486f7ec453`，镜像配置 `sha256:b78c1fd9096918f80cf62e10d045df613b2b7513ff5e36b3bf6e43d2e07cb8a0` |

源镜像和控制面的临时状态均位于独立节点。约 257 MiB 的压缩层已按内容摘要预置。在新的存储目录中，第一次 CRI PullImage 解包耗时 4.395 秒，立即对同一摘要再次 PullImage 耗时 11.631 毫秒，各测一次。节点的页缓存沿用前面的测试。后续每次采样都新建并最终删除一个 Pod VM。独立拉取公开 BusyBox 的单次耗时为 7.263 秒。

模型由物理机上的 llama.cpp b12676（`d35dc4d9e`）以 CPU 模式运行。Qwen2.5-1.5B-Instruct-GGUF 使用 revision `91cad51170dc346986eccefdc2dd33a9da36ead9` 的 Q4_K_M 权重，SHA-256 为 `6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e`。服务参数为 `-ngl 0 -t 4 -tb 4 -np 4 -c 32768 --jinja --alias nautilus-bench`。控制器在 Nautilus 节点发起推理请求，模型读到实际 guest 工具的输出，并在四个并行推理槽上做下一步选择。每个会话随机要求升序、降序或排序去重。首步固定为运行失败的测试，模型从尚未试过的修复中选择，编辑后再次测试；失败的修复从下一轮候选中剔除。成功率表示在给定工具集内完成一次会话，首次修复命中率单独统计。[模型版本](https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF/tree/91cad51170dc346986eccefdc2dd33a9da36ead9) [llama.cpp 版本](https://github.com/ggml-org/llama.cpp/releases/tag/b12676)

## 测量方法

- 冷启动从 `crictl runp` 前开始，经过 CreateContainer、StartContainer，直至首条 ExecSync 返回合法的 guest boot ID。这个口径使用已拉取的镜像，包含每次建容器准备独立 rootfs 的时间。每个并发波次校验 sandbox ID、容器 ID、Pod IP 和 boot ID 各不相同。本节的历史基线在快照复用前采集，每次 VM CreateContainer 都把缓存镜像层解包到独立目录。[VM 容器创建](../src/sandbox/vm_backend.rs) [镜像物化](../src/storage/pull.rs)
- 热调用在同一容器内顺序读上次写入的值，再写入本次结果。每个耗时包含启动本地 crictl、CRI、vsock、guest runc 和工具进程，以及将输出读回客户端。首轮要求状态文件尚不存在，之后每轮必须读取并核对上一轮的值。所有 P50 和 P95 使用样本排序后的最近秩。同一波的每个会话顺序做 10 次调用，会话之间并行。聚合吞吐量由每波总调用数除以该波热调用阶段墙钟时间得出。
- 会话启动并完成该波安排的模型工作后，空闲 1 秒，再按 VMM 和 virtiofsd 各自的 systemd ControlGroup 枚举进程，从 `/proc/PID/smaps_rollup` 读取并汇总 PSS。每项原始记录含对应 PID、cgroup `memory.current` 和约束值，PSS 单位换算为 MiB。它衡量运行 Pod VM 的节点上这两项服务的实际驻留物理内存份额，节点上的 daemon 和镜像文件缓存另计。
- 取消通过主动关闭一条已在 guest 启动子进程的 ExecSync 客户端触发。记录子进程的 Linux 状态和同一 guest 继续执行的结果，再由 CRI 停止和删除会话。每波结束都对照测试前的 VMM/virtiofsd 服务、owner、网络记录、netns、IPAM 租约，以及节点 mountinfo 中配置的运行、容器、存储、临时和网络目录内的挂载。结束时还按运行标签查验剩余 CRI 容器和 sandbox 数。

## Release 实测

共运行 32 波、110 个新 Pod 与 1,100 次热 ExecSync。每一行给出该并发下会话耗时与同一会话空闲 PSS 的 P50 / P95，吞吐列为每波聚合吞吐的中位数。

| 并发会话 | 波数 / Pod 数 / 热调用数 | 冷至首个 exec（秒） | 热 exec（毫秒） | 每个 VM 的 VMM + virtiofsd PSS（MiB） | 热调用/秒 |
|---:|---:|---:|---:|---:|---:|
| 1 | 20 / 20 / 200 | 5.724 / 6.066 | 39.85 / 67.37 | 164.38 / 167.25 | 25.6 |
| 2 | 3 / 6 / 60 | 6.436 / 6.529 | 31.79 / 56.51 | 161.56 / 162.71 | 60.7 |
| 4 | 3 / 12 / 120 | 7.409 / 7.730 | 27.77 / 50.38 | 159.66 / 161.77 | 124.0 |
| 8 | 3 / 24 / 240 | 9.954 / 10.152 | 31.40 / 66.34 | 158.75 / 160.76 | 212.2 |
| 16 | 3 / 48 / 480 | 19.464 / 20.504 | 52.72 / 83.29 | 158.27 / 160.26 | 271.6 |

单会话下，RunPodSandbox、CreateContainer、StartContainer、首个 ExecSync 的 P50 分别为 1.337、4.306、0.019、0.044 秒。另用同一提交的开发构建测了 20 个单会话，冷启动 P50 / P95 为 17.234 / 17.372 秒，200 次热 exec 为 33.55 / 61.56 毫秒。这组对照单独采集。

模型波次使用同一组 Pod 中的会话，按各自的创建起点计时。首条模型工具包含创建 VM、容器、校验 boot ID、准备工作区、模型端等待与执行首个 guest 测试的时间。agent 总耗时从容器就绪后准备工作区起算。每次模型请求及其选中的 guest 工具各算一个样本。

| 并发会话 | 成功 / 失败 | 首次修复正确 | 工具轮数 | 冷至首条模型工具（秒） | agent 总耗时（秒） | 模型单轮（毫秒） | 对应 guest 工具（毫秒） |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 7 / 0 | 1/7 | 43 | 5.945 / 6.252 | 2.023 / 2.097 | 210.25 / 275.14 | 55.57 / 84.68 |
| 2 | 2 / 0 | 1/2 | 8 | 6.622 / 7.071 | 1.242 / 1.781 | 280.47 / 429.15 | 64.05 / 75.25 |
| 4 | 4 / 0 | 2/4 | 16 | 7.832 / 8.533 | 2.085 / 3.016 | 454.39 / 893.09 | 62.87 / 83.51 |
| 8 | 8 / 0 | 0/8 | 46 | 10.763 / 11.397 | 8.069 / 9.434 | 1437.78 / 2299.07 | 56.04 / 88.92 |
| 16 | 16 / 0 | 2/16 | 94 | 20.481 / 22.165 | 12.203 / 13.067 | 1619.36 / 2630.98 | 63.58 / 90.07 |

37 个会话共完成 207 轮推理和工具调用，0 个会话运行失败，6 个会话首次修复正确。三个随机目标各抽到升序 6、降序 14、去重 17 次。每个会话用了 3 至 7 轮。模型端有 4 个并行槽，16 个并行会话包含排队等待。并发 2 和 4 的模型样本分别只有 2 和 4 个，这两行的 P95 即观测最大值。

## 容量与回收

16 并发时，16 个 VMM 和配套 virtiofsd 合计 PSS 的三波中位数为 2,525.85 MiB，实测每个 VM 的 VMM 配额均为 1 核、512 MiB。运行节点有 12 个 vCPU。并发从 8 增到 16 时，热调用中位吞吐从 212.2 增到 271.6 次/秒，冷启动 P95 从 10.152 增到 20.504 秒。16 是此次实测的最高并发，工作负载只使用少量 guest 内存。每 20 秒采样一次的节点可用内存最低为 7.24 GiB，磁盘可用空间最低为 32.67 GiB。

同一个 daemon 全程未重启。它在各档开始前的 PSS 分别为 81、86、284、347、763 MiB。全部容量波次与后续单次 Pi 验收结束后，确认 CRI 中 Pod 和容器各为 0 时，daemon PSS 为 1.15 GiB。上述每 VM 的 PSS 只计 VMM 与 virtiofsd，做节点预算时还需单独计入 daemon。随后用同规模 OCI 镜像复现并修复了这类解包驻留，见下方复验。

五个档位各取消一条正在执行的工具命令。49.53–64.82 毫秒内检测到同一 PID 与启动时间的 sleep 已退出，并成功在原 guest 再执行命令。测试容器以长期 sleep 作 PID 1，五例的子进程状态均为 `Z`，直至移除该容器的 PID 命名空间才释放。其他 0、1、3、7、15 个并行会话均保留原 boot ID 与先前写入的工作区内容。32 波均清除本波的 VM 与 virtiofsd 服务、owner 记录、范围内挂载、网络命名空间及 IP 租约。最终剩余带测试标签的 workload 和 sandbox 均为 0。单会话与 16 并发整波 Stop/Remove 的 P50 分别为 1.130 和 4.143 秒。

### daemon 解包内存复验

在 pro6000 的独立 Debian 13 节点上，用约 250 MiB、21 个压缩层的测试镜像，经真实 CRI 依次运行 4、8、16 个并发 Pod VM，每波各运行两条热调用并完成清理。对比 Release 版 `40dc126` 与修复版 `b5f9af9`，两轮均使用默认 glibc 分配器配置。

| daemon | 测试开始 PSS | 清理 28 个 Pod 后 PSS | 清理后匿名 PSS |
| --- | ---: | ---: | ---: |
| 原整层读取 | 62.0 MiB | 447.4 MiB | 433.3 MiB |
| 流式读取 | 31.9 MiB | 62.9 MiB | 48.8 MiB |

原版的阻塞线程退出后，PSS 仍约 447 MiB。独立的分配器诊断轮在清理后观察到约 293 MiB 的空闲 arena 内存和约 39 MiB 的在用 arena 内存。只固定 glibc 的 mmap 阈值再跑同一组负载，原版清理后降到 69.0 MiB。解包此前为每个层分配文件大小的堆缓冲。修复后从同一个已打开的缓存文件分段读取并回卷，保留先处理 whiteout、再应用层的顺序。[层解包](../src/storage/unpack.rs) · [glibc 分配器参数](https://sourceware.org/glibc/manual/latest/html_node/Memory-Allocation-Tunables.html) · [跟踪任务 #63](https://github.com/nautilus-runtime/nautilus/issues/63)

基准报告记录清理后的 daemon PSS 与增长量。给 `--daemon-unit` 同时传入 `--max-daemon-pss-growth-mib` 可启用回归预算。单波 8 并发用同一镜像和 96 MiB 预算验证，旧版增长 206.8 MiB，修复版增长 33.1 MiB。此数据来自 OCI 层与 CRI 生命周期对照，容量上限和长稳验证仍待单独测量。[回归基准](../tests/vm_agent_loop_benchmark.py)

进一步在同一镜像上重复原有规模，两版各完成 32 波、110 个 Pod 和 1,100 次热 ExecSync。一次旧版的 16 路同时清理出现长时间阻塞，经重启测试 daemon 后回收了残留 Pod。完成的配对复验仍以最多 16 路并发启动，将两版的清理并发统一为 4。清场后 daemon PSS 从旧版的 705.0 MiB 降到修复版的 71.9 MiB，两轮均无残留 Pod 或容器。

### 16 路并发回收复验

同一 CRI 连接同时停止 16 个真实 VM Pod 时，修复前首波在 6 秒期限内未完成。daemon 的 7 个 sled I/O 线程全部在 `Tree::flush_async` 中等待日志落盘，负责落盘的任务也排在这个线程池。Pod 状态保存和删除改用 Tokio 的阻塞线程等待 `Db::flush`，成功响应时记录已持久化。[Pod 状态提交](../src/core/state.rs) · [持久化回归用例](../tests/pod_cleanup_retry_test.rs)

修复版在 pro6000 的 Linux 6.12.118+deb13-cloud-amd64、Cloud Hypervisor v55.0 节点通过同一并发请求，首波耗时 397 毫秒。随后重复 Stop，并验证删除后的 Stop 和再次 Remove 均成功。原始基准另以 16 路同时启动和回收连续完成 6 波，共 96 个 Pod、960 次热 ExecSync，整波回收 P50 为 735 毫秒、P95 为 812 毫秒。测试 daemon 全程在线，结束时 CRI Pod、容器及本轮 VM 服务、挂载、网络命名空间和 IP 租约均已清空。[基准程序](../tests/vm_agent_loop_benchmark.py) · [问题 #66](https://github.com/nautilus-runtime/nautilus/issues/66)

## 镜像内的 Pi CLI

同一个 21 层 harness 镜像包含 Node.js v22.22.0 和 Pi v1.5.2。镜像内脚本在首次会话让 Pi 使用 `read` 读取刚生成的随机标识，再用同一会话的历史让 Pi 使用 `write` 将标识写入另一文件。脚本核对两个文件的内容、两次工具成功事件与两轮最终 assistant 状态。Release 构建从创建 PodSandbox 到观察到 Pi 容器以退出码 0 结束耗时 11.45 秒。两轮均收到了成功的最终 assistant 状态，并读写了正确的随机值。开发构建上先前的独立实测为 20.87 秒，两种构建各测一次。[Pi 会话脚本](../tests/vm_agent_loop_pi.sh)

把脚本放入镜像或通过只读卷挂入后，在 Pod 内执行。此轮测试的模型从 guest 的 CNI 网关 `10.233.30.1:42313` 提供，复现时传入自己 Pod 可达的模型地址。

```sh
export MODEL_URL="http://10.233.30.1:42313/v1"
export PI_BIN=/opt/teamster/internal/runtime/harness/pi/node/node_modules/.bin/pi
sh tests/vm_agent_loop_pi.sh
```

## 复现

在启用了 Pod VM 的专用 Linux 节点执行。需要有读取 `/proc/PID/smaps_rollup`、systemd 和 CNI 私有目录的权限，Python 3.11+，以及能连接测试 daemon 的 crictl。将 `IMAGE` 设为已拉取的实际工具镜像摘要。可公开拉取的替代镜像为 `registry.k8s.io/e2e-test-images/busybox@sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a`。若改用该镜像或其他含 POSIX shell、cat、sort、cmp、mktemp 与 sleep 的工具镜像，记录实际摘要，以便解释 rootfs 准备时间。[节点配置](VM_RUNTIMECLASS.md)

```sh
for level in 1 2 4 8 16; do
  model_waves=1
  if [ "$level" = 1 ]; then model_waves=7; fi
  sudo python3 tests/vm_agent_loop_benchmark.py \
    --config /etc/nautilus/nautilus.toml --ipam-dir /var/lib/cni/networks/nautilus \
    --daemon-unit nautilus.service --image "$IMAGE" --report "capacity-$level.jsonl" \
    --levels "$level" --singles 20 --waves 3 --execs 10 \
    --model-url "$MODEL_URL" --model nautilus-bench --agent-waves "$model_waves"
  python3 tests/vm_agent_loop_benchmark.py --summarize --report "capacity-$level.jsonl"
done
```

将上面的 unit、配置与 IPAM 目录替换为测试节点的实际值。模型端点提供兼容的 `/v1/chat/completions` 与 JSON Schema 响应约束，`MODEL_URL` 以 `/v1` 结尾。省略 `--model-url` 可仅测试 CRI 生命周期、热调用和驻留内存。每个会话在自己的容器启动后立即进入 agent。原始 JSON Lines 按波记录推理和 guest 工具的耗时、实际动作、冷启动分段和 PSS。汇总要求预期波数、逐个会话样本、回收成功与最终完成记录全部齐全，若有模型会话失败则返回非零状态。

## OCI rootfs 快照复用 A/B

2026-11-26 在 pro6000 的隔离 Debian 13 KVM 节点复测。使用 Nautilus Release 构建 `8526792` 和 Kata Containers 4.4.0 Rust shim（containerd v2.4.2）。两端均使用同一个 Cloud Hypervisor v55.0 二进制、virtiofsd 1.13.2、crictl v1.37.0 和已预拉取的 `docker.io/library/node@sha256:7cc56ef285a8568121537d17b05e72128f01b89c54607b51acf084a50ef483f3`。宿主内核为 `6.12.118+deb13-cloud-amd64`，测试节点有 12 个 vCPU。每个 VM 有 1 vCPU 和 384 MiB guest 内存，每 Pod 的宿主 cgroup 上限为 1 CPU 和 512 MiB。guest 内核沿用各自的版本，Nautilus 为 `5.15.0-191-generic`，Kata 为 `6.18.62`。[Issue #76](https://github.com/nautilus-runtime/nautilus/issues/76)

每端在 1、4、16 并发下分别运行 20、6、6 波，共 140 个新 Pod、1,400 次热 ExecSync。每对交替运行顺序。所有 Nautilus 样本都固定同一个镜像快照，同时每波内的 upper 互相独立。每波验证了热调用状态、Pod 与容器回收，以及 VM 进程、IPAM 分配消失。

下表各格为 **Nautilus / Kata** 的 P95，单位为毫秒。冷启动覆盖从发出 RunPodSandbox 到首条 ExecSync 返回合法的 boot ID。分段 P95 分别计算。

| 并发 | RunPodSandbox | CreateContainer | StartContainer | 首次 ExecSync | 冷启动总耗时 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,369.0 / 2,170.7 | 138.2 / 38.6 | 38.0 / 94.4 | 53.2 / 68.3 | 1,565.6 / 2,324.1 |
| 4 | 1,777.8 / 2,701.6 | 141.0 / 27.7 | 28.2 / 68.4 | 46.9 / 51.8 | 1,943.2 / 2,820.8 |
| 16 | 5,488.9 / 5,438.9 | 385.9 / 39.2 | 53.5 / 124.6 | 155.6 / 107.7 | 5,621.4 / 5,564.8 |

内存为热调用结束后空闲一秒的每 Pod PSS 中位数，计入 VMM、virtiofsd 及 Kata 每 Pod shim。吞吐为每波的聚合 ExecSync 吞吐中位数。整波回收包含 Stop/RemoveContainer 和 Stop/RemovePodSandbox。

| 并发 | 热 ExecSync P95（ms） | 吞吐（次/s） | 每 Pod PSS（MiB） | 整波回收 P95（ms） |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 56.1 / 62.4 | 29.3 / 25.0 | 135.0 / 163.5 | 659.0 / 842.8 |
| 4 | 34.0 / 41.2 | 138.6 / 123.5 | 129.4 / 141.3 | 802.1 / 1,230.1 |
| 16 | 74.4 / 85.6 | 289.2 / 254.9 | 127.9 / 136.2 | 1,650.1 / 2,847.6 |

与优化前使用相同镜像和配额的 Nautilus 构建 `4e5c076` 相比，1、4、16 并发的 CreateContainer P95 从 1,579、1,664、4,822 毫秒降到 138、141、386 毫秒。16 并发的冷启动 P95 从 9.90 秒降到 5.62 秒，同轮 Kata 为 5.56 秒。该档位冷启动时间主要用在 RunPodSandbox。

## 间歇型工具负载的配对基线（#151）

在专用 Linux 节点使用已启动的测试 daemon 和预拉取的镜像。测量阶段不访问模型或镜像仓库。固定同一台节点、CPU 和内存预算、文件系统、CNI、客户端及 guest 资产。使用不同发行二进制时，在每次测量前切到对应的构建并重新确认 readiness。先在同一发行构建上冻结各档噪声，再开始候选版本测试。

以下 Bash 命令为一个后端生成六份原始 JSONL，每份 32 波、140 个新 Pod、1,400 次热调用。在同一节点将 `HANDLER` 分别设为 `runc` 和 `vm`，各执行一次。环境变量 `RELEASE` 为被测 daemon 的完整提交号，实际二进制 SHA-256 从 systemd 主进程采集。`IMAGE` 必须是已缓存的平台摘要，`IPAM` 指向本网络的 host-local 租约目录。

```bash
set -euo pipefail
mkdir -p "$OUT"
for trial in 1A 1B 2B 2A 3A 3B; do
  sudo env GOMAXPROCS=2 python3 -B tests/vm_agent_loop_benchmark.py \
    --config "$CONFIG" --ipam-dir "$IPAM" --daemon-unit "$UNIT" \
    --release "$RELEASE" --runtime "$HANDLER" --image "$IMAGE" \
    --levels 1 4 16 --singles 20 --waves 6 --execs 10 --idle-seconds 1 \
    --report "$OUT/$HANDLER-$trial.jsonl"
done
python3 -B tests/vm_agent_loop_compare.py \
  "$OUT/$HANDLER-"{1A,1B,2B,2A,3A,3B}.jsonl > "$OUT/$HANDLER-noise.json"
python3 -B tests/vm_agent_loop_benchmark.py --summarize --report "$OUT/$HANDLER-1A.jsonl"
python3 -B tests/vm_agent_loop_report_test.py
```

- `--release` 启用固定负载。每个容器限 1 核和 384 MiB，VM 使用同额 guest 预算，额外给宿主 128 MiB。首次 ExecSync 读取 boot ID，整波就绪后空闲 1 秒并采样。接着并发执行 5 次有状态调用，等待 1 秒，再执行 5 次。第六次必须读到第五次的值。吞吐量只计两段调用的墙钟时间。省略 `--release` 保留原有连续调用模式。
- 记录各阶段及端到端时延的最近秩分位数。每份报告在 1、4、16 路分别有 200、240、960 个热调用样本。P99 只作该样本规模下的观察。空闲 PSS 分列 VMM 与 virtiofsd 合计、daemon 服务组。节点 CPU 为整波主机忙碌 ticks 占比，内存为 MemAvailable，磁盘为存储目录所在卷剩余空间，均受同机活动影响。
- 比较器按时间顺序读取 A/B、B/A、A/B。每项变化率按 `100 × (B / A - 1)` 计算，保留六个原值、三对变化及中位数。两侧提交和二进制均相同时，三对变化绝对值的中位数为 `noise_pct`。该值是经验波动范围，只有三对样本，不作统计显著性结论。候选指标应达到各 Issue 目标，改善超过同档噪声，且至少两对改善。其他指标若重复劣化超过 5% 且超过噪声，按 [#143](https://github.com/nautilus-runtime/nautilus/issues/143) 处理。
- 原始报告采用排他创建。环境不一致、波次缺失、状态校验失败、回收失败或进程重启的报告不能纳入比较。保留失败报告并以新路径重测。用 [NT-09 容量和清场记录](SOAK.md) 检查资源瓶颈，用 [NT-18 预热领取实测](benchmarks/vm-claims-amd64.csv) 单独分析已有待命 Pod。预热领取包含控制器与客户端开销，不与本节冷启动合并。

### ARM64 同版本波动基线（2026-12-23）

在一台 DGX Spark 上运行 Release `60c7092`（Rust 1.100.1），基准脚本为 `4114f0d`。20 个逻辑 CPU，内存 121.69 GiB，ext4，宿主与 guest 内核均为 `7.0.0-1019-nvidia`，Cloud Hypervisor v55.0、virtiofsd 1.10.0、crictl v1.37.0、guest runc 1.5.3。host-local 与 bridge 使用独立的 /24 网络，客户端 `GOMAXPROCS=2`。预拉取的 ARM64 镜像为 `docker.io/library/node@sha256:5e22e6fb4448236070fdb260662e49fd58779876855baf95388534475c3dcd11`。daemon SHA-256 为 `5891b3be58ddd5a135c69f2fb8bee3226f70a9cb2029100301790ffbd805680f`。

先跑原生 OCI（`runc` handler，libcontainer 驱动），再跑 VM。每种后端各三对，A 和 B 使用同一二进制。12 份报告共 384 波、1,680 个独立 Pod、16,800 次热调用，840 个 VM boot ID 各不相同。全部报告完整，错误数、清场后遗留 CRI 对象和资源差异均为零。保留[原始 JSONL 的 SHA-256](benchmarks/burst-arm64.sha256)与[分档结果和波动基线](benchmarks/burst-arm64.csv)。原始样本在验证节点归档，包含节点路径及标识。

每格为六轮对应统计量的中位数，括号内为三对相对变化绝对值的中位数。延迟单位为 ms，内存单位为 MiB。单 VM PSS 只含 VMM 和 virtiofsd。daemon 一列是整个服务 cgroup 的 PSS，原生后端需计入该组内的辅助进程。

| 后端 | 并发 | 冷至首个 exec P95 | 热 exec P95 | 热 exec P99 | 热调用/s P50 | 单 VM 空闲 PSS P50 | daemon 组 PSS P50 | 整波回收 P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| runc | 1 | 223.78 (1.24%) | 77.28 (2.19%) | 80.39 (4.18%) | 14.58 (0.26%) | — | 168.38 (2.12%) | 161.08 (5.70%) |
| runc | 4 | 301.57 (4.20%) | 113.85 (5.83%) | 132.38 (6.70%) | 43.72 (3.19%) | — | 189.41 (2.20%) | 166.21 (0.64%) |
| runc | 16 | 743.21 (3.64%) | 370.11 (0.94%) | 396.64 (0.74%) | 47.61 (2.54%) | — | 295.63 (2.46%) | 197.35 (1.59%) |
| vm | 1 | 949.31 (3.17%) | 83.58 (4.56%) | 92.90 (4.25%) | 15.99 (7.91%) | 136.84 (0.01%) | 193.29 (1.26%) | 345.34 (0.93%) |
| vm | 4 | 1208.54 (4.85%) | 96.12 (2.57%) | 109.74 (4.27%) | 52.79 (2.65%) | 132.09 (0.02%) | 193.41 (1.11%) | 445.61 (2.97%) |
| vm | 16 | 2623.84 (3.22%) | 274.53 (2.29%) | 288.37 (1.62%) | 62.57 (1.09%) | 130.85 (0.01%) | 193.82 (0.75%) | 675.78 (1.51%) |

16 并发下，VM 冷启动 P95 的配对波动为 3.22%，热调用 P95 为 2.29%，整波回收 P95 为 1.51%。后续候选版本应与同机同配置的对照构建重新交替运行。这里的 PSS 只覆盖 1 秒空闲期，不能推断长空闲回收量或节点容量。两种后端按顺序分开测量，不能据此将耗时差异归因于单一组件。

### Hot ExecSync

[#153](https://github.com/nautilus-runtime/nautilus/issues/153) 沿用上节 DGX Spark ARM64 的镜像、CPU 和内存预算。每个档位保持一组 VM，首次读取 boot ID 后，每隔一秒空闲期并发运行五次连续的读、校验、写入。每次调用重新启动 crictl 并在 guest 创建进程。每轮每档分别有 1,000、1,000、1,040 个热调用。每档吞吐为调用数除以所有突发时长之和，不含空闲期。延迟采用最近秩分位数，表内每侧取三轮中位数，变化先配对再取中位数。

| 并发 | 版本 | P50 ms | P95 ms | P99 ms | 次/s | 节点 CPU ms/次 |
|---|---|---:|---:|---:|---:|---:|
| 1 | 对照 | 59.36 | 81.52 | 92.62 | 16.32 | 68.24 |
| 1 | 候选 | 53.99 | 85.38 | 95.74 | 16.94 | 62.15 |
| 4 | 对照 | 66.26 | 94.41 | 109.57 | 54.16 | 63.27 |
| 4 | 候选 | 58.81 | 83.22 | 95.61 | 59.99 | 58.62 |
| 16 | 对照 | 233.46 | 274.02 | 285.50 | 64.68 | 64.26 |
| 16 | 候选 | 194.31 | 220.72 | 233.17 | 78.42 | 61.42 |

16 路 P95 三对变化为 −22.92%、−20.85%、−17.47%，均超过 2.29% 波动带。P99 −19.38%，吞吐 +24.90%，节点 CPU −4.41%。单路 P95 变化 +4.74%、−4.68%、+9.42%，一次超过 5%，没有稳定改善。四路 P95 −11.23%。节点 CPU 用 /proc/stat 忙碌 ticks，包含同机活动。另用子进程资源统计和服务 cgroup 的 cpu.stat 交叉检查。16 路每次调用 crictl、daemon、VMM、virtiofsd 的 CPU ms 分别从 11.58、16.51、32.83、2.97 变为 11.54、13.67、33.43、2.85。

独立插桩诊断的 320 次 16 路热调用中，客户端总时长中位数 220.74 ms，扣除 ExecSync 服务处理后为 188.67 ms，后者包括客户端初始化和其他 RPC。ExecSync 内部为 33.25 ms，含 vsock 建连 0.86 ms、传输及协议处理 0.27 ms、guest 执行 32.17 ms。各自取中位数。[crictl 1.37.0 exec](https://github.com/kubernetes-sigs/cri-tools/blob/v1.37.0/cmd/crictl/exec.go#L153-L161) 初始化镜像服务，[CRI 客户端](https://github.com/kubernetes/cri-client/blob/v0.37.2/pkg/remote_image.go) 用 ImageFsInfo 校验连接。直接复用打开的目录描述符遍历，每次仍独立计量，保留设备边界、硬链接去重、禁止跟随符号链接、目录身份复核和超时语义。常驻客户端可能不会每次请求 ImageFsInfo，本表无法推断其收益。

小消息合并写入未见明显收益。共享扫描结果给所有已排队请求或仅一个请求的两次实验使 16 路 P95 下降 39.95% 和 39.50%，每次 CPU 却增加 81.39% 和 12.11%，两版均弃用。[三组统计及原始校验值](benchmarks/exec-arm64.csv) 的 candidate 标明每组 B 版，A 均为 `8e5fa06`。最终 B 为 `caf2fdf`，两侧 guest SHA-256 前缀均为 `9d862c91987c`。一次预检发现其他测试未退出的 virtiofsd，已保留失败样本并在清场后重新开始完整三对。使用如下命令按 AB BA AB 运行，每轮重启独立 daemon，确认 CPU cgroup 可读且没有其他 VM 服务。

```sh
sudo env PATH="$PATH" GOMAXPROCS=2 python3 tests/vm_exec_benchmark.py \
  --config "$CONFIG" --ipam "$LEASES" --daemon-unit "$UNIT" --image "$IMAGE" \
  --release "$COMMIT" --bursts 200 > "$REPORT"
```

六轮共 18,240 次热调用，状态顺序和清场通过，daemon 文件描述符每轮从 11 回到 11。断线时 VM 状态可能已被记录为 Unknown，重连后首次 ExecSync 会先重新确认 guest 状态。正常运行的容器不增加状态查询。回退 daemon 无需迁移数据。

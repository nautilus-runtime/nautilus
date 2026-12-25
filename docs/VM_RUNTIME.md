# Pod 级虚机运行时

设计跟踪于 [#1](https://github.com/nautilus-runtime/nautilus/issues/1)。目标是在 Kubernetes 中为工作负载选择 `RuntimeClass.handler: vm`，让一次 PodSandbox attempt 拥有一台 Linux VM。同一沙箱内的容器在该 guest 中运行，重复 exec 和工具调用沿用原容器的工作区。显式启用实验 VM 的节点支持通过 CRI 创建 Pod、运行 guest OCI 容器、执行 ExecSync 及恢复日志和网络。交互式 Exec、Attach 和 PortForward 连接到目标 guest。启用并通过探测的节点会向 kubelet 发布 `vm` handler，受信任的宿主文件和目录可挂载到对应的 guest 容器。[节点启用与真实 kubelet 验收](VM_RUNTIMECLASS.md) [CRI v1 契约与本地差异](CRI_VM_CONTRACT.md)

## 所有权与协议

| 边界 | 职责 |
| --- | --- |
| kubelet → nautilusd | 使用标准 CRI v1。以 sandbox ID 寻址每次 attempt，以 container ID 寻址容器，保持默认 OCI/WASI 路由。 |
| nautilusd → Cloud Hypervisor | 每个 sandbox 拥有独立的 VMM 进程、控制 socket、vsock 端点和可写存储。VMM 引导、停止、资源配置与恢复由宿主管理。 |
| nautilusd → Nautilus guest agent | 通过 vsock 进行协议版本和能力协商。团队选择自研 guest agent，负责 guest 内的 OCI 容器、进程、挂载、日志及 exec，可在 guest 内复用 runc。Kata 的 Pod/shim 分工可用作参考。 |
| guest → 工作负载 | 不同容器持有独立 rootfs 和容器级资源约束，按 CRI 的 namespace、卷和 Pod 网络语义共享相应资源。工作负载无需访问 VMM 控制 socket。 |

生产协议按 sandbox、container 和请求 ID 寻址。对创建与删除等可重试操作保存结果；流式操作区分 stdout、stderr、结束状态和取消。guest 启动时校验宿主协商的协议与能力。设计需覆盖消息长度、请求超时、重连、并发以及消息与目标 VM 的绑定。节点探针的单次固定握手只用于检查宿主、内核和传输链路。[Kata Pod 模型](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/design/architecture_4.0/architecture.md) · [Cloud Hypervisor vsock](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v55.0/docs/vsock.md)

### guest 启动身份

`guest/build-initramfs.sh OUTPUT [KERNEL_RELEASE]` 构建自研 guest agent 的 initramfs。该程序作为 PID 1，在端口 4082 接受来自宿主 CID 2 的 `IDENTIFY 1` 请求。它从内核命令行读取 sandbox ID 与每次启动的 nonce，从 guest 的 procfs 读取 boot ID。宿主核对 sandbox ID 和 nonce，校验 boot ID 的格式并将它返回。生命周期管理器在首次成功握手时持久化 boot ID，之后每次接管都与该值比对。探针使用的示例 initramfs 与此镜像分别构建。

| 输入或事件 | 可观察结果 |
| --- | --- |
| 合法 sandbox ID 与 nonce | 返回 `IDENTITY 1 <sandbox-id> <nonce> <boot-id>`。 |
| 版本、sandbox ID 或 nonce 不匹配，boot ID 格式无效，或应答超长、被截断 | 宿主拒绝把这条连接认作该 sandbox 的 guest。 |
| 同一 guest 上多次查询 | boot ID 保持一致；宿主据此识别 guest 是否在两次调用之间重新引导。 |

## 就绪探针与优雅停机

VM 探针有独立的沙箱记录。收到 SIGTERM 或 SIGINT 后，daemon 取消下一轮探测和退避等待，允许正在执行的探针走完创建与回滚，最多等待 8 秒。这样给验证节点 10 秒的停止期限留出余量。达到上限或直接被 SIGKILL 时，仍由下一次启动按已有 journal 恢复。业务 VM 不参与这一步清理，继续由 systemd 持有。

[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/sandbox.go#L2055-L2106) 的沙箱停止路径显式停止 VM，再移除网络并保存状态。[Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/getting-started.md#L305-L312) 描述了由 guest reboot 触发 VMM 退出的路径。Nautilus 探针在 guest 启动前就可能持有 CNI 资源，因此由宿主等待既有回滚路径。等待时间有上限，避免节点停止依赖无期限的插件响应。

[中断回归](../tests/vm_probe_shutdown.py) 在测试节点延迟 CNI ADD，经 CRI Version 确认 daemon 已服务，停止 daemon，检查重启前网络命名空间为空。重启后通过 CRI Status 再次确认 vm handler 就绪，检查沙箱和容器清场。

## Guest seccomp

Kata Containers 4.4.0 通过 guest agent 将容器的 seccomp profile 应用在 guest 内。Firecracker v1.18.0 的 seccomp 则约束宿主上的 VMM 线程。Nautilus 将 CRI 的 `RuntimeDefault` 映射为 guest bundle 的 profile 选择标记，guest agent 使用与原生 OCI 共用的内置 profile，由 guest runc 应用。节点需更新 workload initramfs。旧 agent 收到该标记会拒绝创建，`Localhost` profile 目前也会被 VM 后端拒绝。[Kata guest seccomp](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime-rs/config/configuration-clh-runtime-rs.toml.in) · [Firecracker seccomp](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/seccomp.md)

验收用例经真实 kubelet 将带 `seccompProfile.type: RuntimeDefault` 的 Pod 路由到 `vm` handler。检查 guest 内 init 和 `kubectl exec` 进程的 `Seccomp: 2` 和正数 `Seccomp_filters`，并在 daemon 接管后复查。[kubelet 验收脚本](../tests/kubelet_vm_acceptance.py)

## 创建、恢复与删除

1. `RunPodSandbox` 先解析 handler、策略和所请求的 namespace、资源、网络配置。以原子方式登记 Pending attempt，再分配该 attempt 的资源。拒绝无法满足的请求，禁止回退到宿主容器执行。
2. 建立网络与 VM，等待 guest agent 握手，确认能够创建工作负载、Pod 所需的网络已经可用，再持久化 READY 并返回 ID。guest 启动失败或 CRI 取消时按已完成步骤反向回收。
3. `CreateContainer` 在同一 VM 内准备 OCI rootfs 和配置。`StartContainer` 才启动容器进程。`ExecSync`、streaming、状态和日志操作均定位该 guest 中的目标容器。容器停止后保存真实退出码、时间和日志。
4. daemon 重启时，用持久化的 sandbox ID、受管理的私有 socket、进程身份及 guest 标识重新确认所有权。仅凭 PID 可能命中已被复用的进程。身份不匹配或 guest 失联时报告 NOTREADY，并保留能够安全回收的记录。
5. `StopPodSandbox` 终止工作负载并释放网络；`RemovePodSandbox` 还要移除剩余容器及 VM 存储。以 sandbox 为粒度串行化状态变更。清理途中失败时保留重试信息，资源释放完毕后才删除持久化记录。

### VM 操作锁的交接

[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/sandbox.go#L963-L970) 由持久化驱动按 sandbox ID 加写锁。[Firecracker v1.18.0 jailer](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md#L107-L111) 在启动前关闭额外描述符。Nautilus 需要在 daemon 请求取消后保护可能尚未提交完的 systemd 操作，故显式让提交程序继承该 Pod 的 Linux OFD 区间锁。每次操作独立打开 `.operations`，仅锁定该 ID 对应的一字节。

[OFD 锁](https://man7.org/linux/man-pages/man2/fcntl_locking.2.html) 可跨 fork 继承，自动解锁需要最后一个副本关闭。高并发时，即使设置了 CLOEXEC，其他子进程在 exec 前也能延长锁的寿命。一个已完成的启动可能因此阻塞自己的网络验收。持有者在所有提交程序返回后主动解锁自己的区间。若提交被取消、超时或结果未确认，则保留最后关闭时解锁的行为，后续成功回滚也不抵消早前未确认的提交。状态查询仍只等待 200 毫秒。

[真实 CRI 回归](../tests/vm_devices.py) 使用 `--mode lease-handoff`，仅为测试 daemon 在 PATH 前添加一次性 systemd-run 包装程序。启动工作负载的 VMM 时额外持有一个操作描述符 5 秒。要求 RunPodSandbox 返回时副本仍打开，随后创建、启动、ExecSync 成功，重启 daemon 后身份不变，停止和删除后无残留。[复现与验收记录](CRITEST_RESULTS.md#nt-09-vm-操作锁复验)

### 首版使用系统级 systemd 托管 VMM

启用实验性 VM 生命周期需要可使用 KVM 的 Linux 节点、运行中的系统级 systemd、可用的 `systemd-run` 和 `systemctl`，以及有权创建和停止临时服务的 nautilusd。普通 OCI 和 WASI 节点可沿用原配置。

每个 sandbox attempt 使用独立的临时服务。systemd 在 nautilusd 退出后继续持有 VMM 的进程组。Nautilus 在 `runtime.state_dir/vms` 记录 sandbox ID、启动 nonce、systemd InvocationID、私有目录及 socket 的文件身份和 guest boot ID。启动恢复时，匹配已登记的 VM 后重新连接，继续回收中断的创建或删除。遇到身份冲突时保留记录，在 CRI 中报告 NOTREADY，避免停止其他工作负载。

Cloud Hypervisor v55 在 HTTP 服务期间持有 `api.sock.lock` 的整文件 OFD 写锁。为每次新启动，Nautilus 在私有目录预先登记该锁的设备号、inode 和 nonce。VMM 被强制终止后，清理流程取得同类写锁并核对身份，再释放文件。升级时，运行中旧 VMM 的 systemd 身份、MainPID 打开的 inode 和持有的写锁可以补全记录。如果旧 VMM 已经退出，Nautilus 会将符合私有文件条件的未登记锁原子移至 `runtime.state_dir/vms/.api-lock-recovery/`，原 inode 和可追溯名称均保留。文件身份冲突或尚有进程持锁时，清理保留沙箱记录供重试。[Cloud Hypervisor v55 锁的实现](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v55.0/vmm/src/locked_unix_listener.rs#L41-L80)

实验入口为 `PodManager::start_pod`，镜像路径配置见 [nautilus.toml](../nautilus.toml) 的 `[runtime.sandboxes.vm]`。可通过 daemon 的 `PodSandboxStatus(verbose=true)` 读取 `info["nautilus.vm"]` 中的 `guestReachable` 和 `bootId`。成功验证时 `guestReachable` 为 true，确认缺失时为 false。状态查询发生错误时该字段为 null，`error` 给出原因。仅具备身份握手的开发用 Pod 保持 NOTREADY，启用 VM 工作负载时，通过完整网络和工作负载握手的 Pod 报告 READY，`StopPodSandbox` 和 `RemovePodSandbox` 可重试。开发机可用以下命令运行真实 VM 验证：

```sh
NAUTILUS_VM_VMM=/opt/cloud-hypervisor/bin/cloud-hypervisor \
NAUTILUS_VM_KERNEL=/opt/nautilus/guest/vmlinuz \
NAUTILUS_VM_INITRAMFS=/opt/nautilus/guest/agent.cpio.gz \
cargo test --locked --test vm_pod_lifecycle_test two_pods_survive_owner_restart -- --ignored --nocapture
```

在 Linux 5.15.0-191 + Cloud Hypervisor v54.1 和 Linux 6.12.118 + v55.0 两种宿主上，已用提交 `af327ce` 跑通上述生命周期测试。通过 PodManager 创建两台 VM，再从真实 `nautilusd` 的 CRI socket 核对两个 boot ID。强制终止和重启 daemon 后，两个 ID 均保持一致。并发停止、删除第一个 Pod 后，第二台 VM 仍可访问；独立关闭第二个 VMM 后，CRI 观察到退出，重复删除回收了私有目录和端点。运行时与镜像服务的回归结果见 [CRI 验证记录](CRITEST_RESULTS.md)。

### 每个 Pod 的 virtio-fs 导出

在 `[runtime.sandboxes.vm]` 设置 Rust `virtiofsd` 的绝对路径后，宿主先以独立的 systemd 临时服务创建 vhost-user socket，再以共享内存和标签 `podfs` 启动 VMM。每个 Pod 都有独立的导出根 `runtime.state_dir/vms/<sandbox-id>/podfs`。两个服务的 socket、PID 文件、启动令牌、所有权记录及镜像缓存均位于导出之外。未设置该选项时仍支持原先的 guest 身份验证。

宿主在同一文件系统的私有目录准备目录型 OCI bundle，包括 `config.json` 和 `rootfs/`。调用 `PodVmStore::publish_bundle` 后，guest 可以在挂载点下的 `containers/<container-uuid>/` 访问它。宿主固定目录文件描述符、核对目录身份并以不可覆盖的原子重命名发布；`remove_bundle` 可以重复调用。数据目录归 Pod 所有，宿主创建后不解析 guest 可写目录内的链接来寻址宿主资源。

受信任的节点 CRI 客户端通过每次 `CreateContainer.mounts` 指定宿主上的普通文件或目录。节点按 CRI 约定解析源符号链接，用文件描述符固定该次请求的 inode，并为每个容器挂载分配独立 UUID。路径被重命名或替换后，已有卷仍绑定原对象。guest 只收到 `volumes/<uuid>`。容器可按指定的只读或读写权限访问卷。宿主上的文件内容变化、目录内新增文件和 kubelet AtomicWriter 的 `..data` 切换可在 guest 中重新打开路径后观察。应用若依赖本机 inotify 事件，当前实现不保证跨 VM 通知。Kata 对需要通知的 Kubernetes 卷使用专门的 watchable bind。[上游 CRI Mount](https://github.com/kubernetes/cri-api/blob/v0.37.2/pkg/apis/runtime/v1/api.proto#L335-L382) · [Kata 卷监视](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/container.go#L519-L548)

节点保留 virtiofsd 默认的挂载命名空间和 `pivot_root` 沙箱。启动 VMM 前，节点将该服务中的 `volumes/` 目录设为只读。随后通过 `open_tree` 固定请求时已存在的挂载树，在未发布的树上设置 `private`、`nosuid,nodev,noexec` 和读写属性，再用 `move_mount` 一次性接入该服务。节点本身的导出目录只包含空占位。每个卷的 Pod、容器、挂载 ID 和文件身份写入受保护的 owner 记录。删除容器会核对并卸载其卷；服务退出后内核释放整个私有挂载树。宿主源文件和目录由 CRI 调用方管理。旧版运行中的 Pod 可继续原有工作负载，重新创建 Pod 后即可申请宿主卷。[virtiofsd 沙箱](https://gitlab.com/virtio-fs/virtiofsd/-/blob/v1.13.2/src/sandbox.rs) · [Kata 在发布前设置只读](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/fs_share_linux.go#L428-L468) · [Firecracker 的挂载命名空间与 jail](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md)

请求宿主到容器或双向传播、CRI 递归只读、UID/GID 映射、SELinux 重标记、镜像卷或其他未实现的挂载选项会得到明确错误。节点需要 Linux 的 `mount_setattr`（5.12 起）以及加入该服务挂载命名空间的权限。

Firecracker v1.18.0 的 drives 接口对整个镜像文件或块设备设置只读属性。Nautilus 的 CRI 卷需要按单个文件和目录请求交付，使用 virtio-fs 保留这一级边界。[Firecracker 块设备](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/block.md)

恢复和状态查询核对两个服务的 InvocationID、端点和导出目录身份。Stop/Remove 先停止 VMM，再停止 virtiofsd 并回收数据。身份校验失败时保留记录供重试。系统级 systemd 和 KVM 节点可用以下命令运行双 guest 验证：

```sh
export NAUTILUS_VM_VMM=/opt/cloud-hypervisor/bin/cloud-hypervisor
export NAUTILUS_VM_KERNEL="/boot/vmlinuz-$(uname -r)"
export NAUTILUS_VM_VIRTIOFSD=/usr/libexec/virtiofsd
export NAUTILUS_VM_INITRAMFS=/tmp/nautilus-share-test.cpio.gz
tests/fixtures/vm_share/build.sh "$NAUTILUS_VM_INITRAMFS"
cargo test --locked --test vm_pod_lifecycle_test two_pods_survive_owner_restart -- --ignored --exact --nocapture
```

2026-11-24 在 x86_64 Linux 5.15.0-191、Cloud Hypervisor v54.1、virtiofsd 1.13.2 上运行了该测试。两个 guest 同时使用 `podfs`，各自读到本 Pod 的随机标记并回写自己的 boot ID，另一个 Pod 的目录返回 ENOENT。通过 CRI 验证了 nautilusd 被 SIGKILL 后的接管、单个 virtiofsd 意外退出、另一个 VMM 退出和重复 Stop/Remove。缺失 virtiofsd、virtiofsd 启动即退出、VMM 启动即退出均完成回滚。另起未配置 virtiofsd 的两个 Pod 也完成了原身份测试。

### Pod 的初始资源

`linux.resources` 中的 CPU quota 和 period 决定 guest 的 vCPU 数量，向上取整。VMM 服务的 `cpu.max` 同时计入 `linux.overhead` 的带宽。CPU shares 映射为 cgroup v2 的 `cpu.weight`。内存限制向下对齐到 2 MiB 作为 guest RAM，VMM 服务的 `memory.max` 为请求字节数加上 Pod 开销。未指定 CPU 和内存限制时，guest 默认使用 1 个 vCPU、384 MiB RAM，服务继承所在 slice 的限制。目前接受 systemd slice 名或对应层级路径，cgroupfs 布局的父路径会在分配前返回错误。`RuntimeConfig` 返回与原生 OCI 后端一致的 cgroup 驱动。VM handler 使用 systemd 驱动运行。运行中容器可在已有容量内调整限制。

使用 `bash guest/pack-initramfs.sh tests/fixtures/vm_resources_init.c /tmp/resources.cpio.gz` 构建资源测试 guest。将 `NAUTILUS_VM_RESOURCE_TEST_INITRAMFS` 指向该镜像后执行 `cargo test --locked --test vm_resources_test -- --ignored`，同时设置 VMM 和内核路径。guest 会核对在线 CPU 和可用物理内存，宿主测试会检查 VMM 配置及所在 cgroup。Linux 5.15.0-191、systemd 249、Cloud Hypervisor v54.1 上，1.5 CPU、448 MiB 内存加 0.1 CPU、64 MiB 开销，实测得到 2 个 vCPU、448 MiB guest RAM、`cpu.max=160000 100000` 和 `memory.max=536870912`。


### VM 内的原地资源调整（#41）

`RunPodSandbox` 将初始资源和开销保存在 `VmPodAttempt.boot_resources`。这是该次启动的容量依据，kubelet 后续的 Pod 通知只替换 `PodState.sandbox_resources`。原始记录缺少启动容量时，热更新返回 `Unimplemented`，旧 Pod 仍可查询、停止和删除。

- `UpdatePodSandboxResources` 检查新预算及开销，接受 kubelet 的重试和旧配置回滚。宿主 Pod 父 cgroup 由 kubelet 写入。超出初始 CPU 带宽或 guest RAM、改变 VM 开销的请求返回 `FailedPrecondition`。CPU 比较使用配额与周期的比例，避免把向上取整的 vCPU 数当成实际带宽。
- `UpdateContainerResources` 在 Pod 操作锁和容器观察锁内，向该次启动的 agent 发送 [resize 请求](GUEST_OCI_PROTOCOL.md)。仅调整目标容器的 CPU 权重、周期、配额与内存上限。CPUSet、非零 hugepage 限制、swap 和 OOM 设置的变更尚不支持。agent 拥有运行中容器的提交结果。宿主读取状态时合并该结果，丢失应答或 daemon 重启后可恢复。资源上限按容器检查，多个容器共享实际容量。
- VM 的启动参数和 systemd 服务配额保持不变。父 cgroup 降配可能收紧整个 VMM 的有效限制，需为 VMM 与 guest 内核留足开销。超出 VM 容量的扩容需要独立的设备配置、guest 上线与失败恢复方案。

[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/libs/protocols/protos/agent.proto) 的 `UpdateContainer` 以容器 ID 和 LinuxResources 定位 guest 中的工作负载。[Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml) 分别提供 balloon 和 virtio-mem 热插拔设备接口。Nautilus 采用 guest 容器更新粒度，沿用已有的 Cloud Hypervisor 与认证通道。本阶段不调整虚拟设备容量。

CRI 验收使用 `vm_cri_workloads_test` 的双 Pod 场景。先在目标容器创建 16 MiB tmpfs 文件，重复设置 750m、192 MiB，再同时提交 CPU 变更和 8 MiB 内存上限，验证拒绝、回滚及同 Pod 邻居状态。随后调整为 250m、96 MiB，重启 daemon 后核对 guest 的内存统计与 CRI 状态。真实 kubelet 另以 128 MiB 内存开销的 VM RuntimeClass 验证往返调整，详见[测试记录](CRITEST_RESULTS.md)。

### NT-18 VM 冷启动与预热领取

2026-12-15，在隔离的 x86_64 Linux `6.8.0-149-generic` 节点，以 `38439c2` 的 Release daemon、Cloud Hypervisor v54.1、Agent Sandbox v1.0.14 和 kubelet v1.37.2 复验单实例预热池。连续三轮各并发提交两个领取请求。每轮恰有一个拿到初始待命实例，两者的 Pod、容器和 guest boot ID 各自独立。两侧均从空的租户标记开始，保留各自写入。释放一个之后另一侧仍可执行且标记保持。每轮都恢复为一个待命实例，删除池后核对 VM、CRI、网络与挂载清场。

三轮初始待命实例的首次 ExecSync 观察时间依次为 402.6、356.0、385.0 ms，第二个实例为 1626.0、1440.9、1564.8 ms。样本量为每组 3 个，观测顺序也会影响计时。NT-18 的正式验收仍依赖 NT-09。


**选择**　高频、同模板且能接受常驻资源开销的任务可先在 Kubernetes 使用 [Agent Sandbox 预热池](https://agent-sandbox.sigs.k8s.io/docs/use-cases/examples/warmpool-quickstart/)。由控制器管理库存并分配尚未使用的 Pod，每次领取只服务一个租户，释放后删除。Nautilus 继续按 Pod attempt 持有 VM，不在 daemon 增设另一层池。低频任务优先冷启动。v1.0.14 在 claim 指定 [env 或 volumeClaimTemplates](https://github.com/kubernetes-sigs/agent-sandbox/blob/v1.0.14/extensions/api/v1beta1/sandboxclaim_types.go#L132-L149) 时要求冷启动。

[Kata Containers 4.4.0 的 VM factory](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/factory/factory.go#L21-L32) 提供模板和缓存选项。[Firecracker v1.18.0 的快照恢复](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#snapshot-security-and-uniqueness) 需要另行处理克隆身份和连接。选择预创建完整 Pod 可保留 Nautilus 原有的启动 nonce、boot ID、网络和卷归属。代价是预留调度资源，且突发领取可能耗尽库存。

#### 2026-12-15 配对试验

pro6000 上两台 4 vCPU、6 GiB 的隔离节点，Linux 6.8.0-149-generic，嵌套 KVM，Cloud Hypervisor v54.1、virtiofsd 1.11.1，[NT-22 的 guest](CRITEST_RESULTS.md#nt-22-验证)，主线 `a72ccf7` 的 release daemon，SHA-256 为 `fa02395626c00a2e967bc39ae9dd8a5a7247d0ee1aa5ccd67e21e66179dc99f2`。使用 k3s v1.37.2+k3s1 控制面、kubelet v1.37.2 和 [Agent Sandbox v1.0.14](https://github.com/kubernetes-sigs/agent-sandbox/releases/tag/v1.0.14) 的 controller 和四个 CRD。两个池共用同一个 SandboxTemplate，分别设 0 和 1 个副本。每个 Pod 使用 vm handler、1 CPU、384 MiB 和 128 MiB 内存开销。BusyBox 1.29-2 已缓存。

每节点 12 对，首对顺序相反，逐对交换次序，等库存恢复后才发下一请求。下表合并两节点，每种模式 24 次，按最近秩计算 P50 / P95，单位 ms。[逐次计时](benchmarks/vm-claims-amd64.csv)

| 从提交 claim 起 | 冷启动 | 预热领取 |
|---|---:|---:|
| 观察到 Ready | 1400.2 / 1603.3 | 211.6 / 264.5 |
| 首次 ExecSync 校验成功 | 1523.4 / 1761.4 | 353.0 / 446.0 |
| 另计，从删除请求到原 Pod 离开 Ready 且 VM 和网络记录消失 | 3357.1 / 3959.5 | 2583.1 / 3637.1 |

计时包括 kubectl 子进程和每隔 100 ms 的轮询，首次执行另含查找 Pod、crictl 和 guest 文件检查。冷启动阶段从 daemon 成功操作累计耗时取差。RunPodSandbox 为 1013.94 / 1156.17 ms，其中 VM launch 为 925.23 / 1029.72 ms，CNI ADD 为 20.31 / 36.43 ms。CreateContainer 为 93.45 / 107.75 ms，StartContainer 为 8.39 / 11.27 ms。子阶段有嵌套，各分位数不能相加。预热会并行补货，不能把此时的后台启动计入当前领取。

在相同节点和轮次内逐对比较，24 对预热领取的首次 ExecSync 均早于冷启动，每对节省 998.7 至 1510.4 ms，中位数 1154.3 ms。只有 14 对预热领取的释放更快，不能推断预热会稳定缩短回收时间。

热领取均命中领取前唯一的待命 sandbox，释放后补充新实例。冷领取始终使用新 sandbox，原待命实例不变。48 个 claim UID、sandbox ID 和 boot ID 各自唯一。ExecSync 先检查不存在上一租户标记，再写入并读回本次 UID。结束时核对 CRI、VM 服务、网络记录、挂载和命名空间清场。

空闲 35 秒，两台节点单个待命 VM 的 VMM 与 virtiofsd 主进程合计 PSS 终值分别为 130359 和 130401 KiB，两服务平均占 11.4 和 12.64 毫核。该数值不含控制面和 kubelet，也不等同于调度预留。此轮仅测串行领取且有库存的情况。大镜像、并发耗尽、租户自定义卷和长时间闲置需要按实际负载复测。

#### 复验

仅用按[回归指南](../scripts/README.md)准备的空白、可销毁节点。额外准备 KVM、PyYAML、k3s、kubectl、kubelet 和本机地址 `192.0.2.41`。资产目录含 `cloud-hypervisor-static`、`virtiofsd`、`vmlinux` 与 `guest22.cpio.gz`。用 v1.0.14 源码和发布清单 `sandbox-with-extensions.yaml`，本次清单 SHA-256 为 `7cabe92916d420097f3f540f4b7e8b5bd93fcd38ed9a159e00e8b8a5f9489a40`。在源码目录构建控制器，再回到 Nautilus 仓库执行[测试](../tests/vm_claims.py)。第二台节点加 `--warm-first`。

```sh
(cd "$AGENT_SANDBOX_SRC" && GOOS=linux GOARCH=amd64 CGO_ENABLED=0 \
  go build -mod=readonly -trimpath -ldflags='-w -s' -o "$CONTROLLER" ./cmd/agent-sandbox-controller)
sudo python3 tests/vm_claims.py --controller "$CONTROLLER" --manifest "$MANIFEST" \
  --assets "$ASSETS" --daemon "$DAEMON" --cache "$CACHE" --rounds 12 --idle 35
```

### NT-22 Pod 共享资源调整

在 VM Pod 的 CRI `PodSandboxConfig.annotations` 中指定 `nautilus.io/vm-pod-limits = "true"`，并显式传入正的 `cpu_quota`、`cpu_period` 和按 guest 页对齐的 `memory_limit_in_bytes`。该选择记录在每次 VM 启动的元数据里，旧记录按未启用处理。只有支持 [podResize 和 podLimits](GUEST_OCI_PROTOCOL.md) 的 agent 能启动此类 Pod。旧 guest 或无法设置控制项时，回滚整个创建。无此注解仍沿用 #41 的通知行为。

启用后，在 READY 之前将预算应用到 guest 的 `/sys/fs/cgroup/nautilus`。运行中的 `UpdatePodSandboxResources` 可改变这三项，其余资源字段、开销和启动容量保持不变。父 cgroup 约束所有工作负载，不修改容器自身的限额。内存更新冻结该子树并检查使用量，失败时按逆序还原控制项。agent、宿主 VMM 和系统管理进程都在此子树之外。宿主不修改 kubelet 的 cgroup。

guest 内核是运行中 Pod 限额的依据。宿主读回确认后持久化本次通知，`PodSandboxStatus(verbose=true)` 的 `nautilus.vm.guestPodLimits` 返回实时读数，`nautilus.podResources` 为已登记配置。若 guest 已提交且宿主丢失应答或未完成落盘，两者可能暂时不同。重复提交完整预算可重试，daemon 恢复时读取同一启动身份的 guest 来修正宿主记录。无法确认时不报告就绪。

#### 设备热插拔的取舍

[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/clh.go#L1238-L1315) 的 Cloud Hypervisor 实现将内存请求按块对齐并调用 VMM 的 resize API。[Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml#L679-L731) 提供单独的内存热插拔设备接口。[Cloud Hypervisor v54.1](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v54.1/docs/hotplug.md) 需在启动时指定 hotplug 空间，guest 还需使 CPU 和内存上线。ACPI 缩容要等下一次启动。

[设备试验](../tests/vm_devices.py) 先经 CRI 创建隔离 Pod，再直接调用该测试 VMM 的控制接口并经 ExecSync 读取 guest。仅测试时临时改变 VMM 启动参数。实测 CPU、ACPI 与 virtio-mem 的应答均不足以确认双向生效。balloon 可收回和归还部分内存，但不会增加预留的物理容量。当前保留固定的启动容量，在 guest 中调整可回滚的总预算。若要扩大设备容量，还需验证 guest 驱动、在线与下线协议、宿主预留、内存压力和异常重启。见 [CRI 与设备实测](CRITEST_RESULTS.md#nt-22-验证)。

### 主线跨版本复验

2026-12-15 在 pro6000 另一台隔离的 Linux 6.8.0-149-generic 节点对照主线 `fe74598`。daemon SHA-256 为 `9dbe7167bc14f544c75160433f3cbbe074dafc028ff5e5173b2c6eefc1aa9fa4`。Cloud Hypervisor v54.1、virtiofsd 1.11.1 和 crictl v1.37.0。使用与[长稳](SOAK.md)相同的旧 guest 和 [NT-22 新 guest](CRITEST_RESULTS.md#nt-22-验证)分别运行[双 Pod CRI 用例](../tests/vm_cri_workloads_test.rs)。

- 两个 guest 均通过容器限额调整、回滚、同 Pod 其他容器不受影响、SPDY、端口转发和 daemon 重启接管。仅新 guest 启用 `NAUTILUS_TEST_POD_LIMITS=1`，通过 Pod 总预算调整、失败回滚与重启恢复。旧 guest 拒绝启用总预算并清场。
- 使用新 guest 运行 [vm_devices.py](../tests/vm_devices.py) 的 `lease-handoff` 和 `pause` 模式。继承的操作描述符仍打开时 VM 可以就绪。暂停时 CRI 为 NOTREADY，暂停用时 5.1 ms，读取状态和生成快照 63.2 ms，恢复至首次 ExecSync 成功 49.9 ms。工作负载身份、内存标记、重启接管和清场均通过。此次为原地恢复的单次复验，未从文件重建 VM。

上述短测覆盖新旧 guest 与操作锁修复的组合。NT-22 和 NT-24 的长稳依赖保持开放。

### NT-23 VM GPU 归属与验收

**当前行为**　VM 的 `CreateContainer` 拒绝 CDI 和普通宿主设备请求。原生 OCI 的 CDI 钩子和设备路径只在原生容器中生效。设备插件给容器分配的设备在 `CreateContainer` 中提交，此时 `RunPodSandbox` 已经创建 VM。仅凭 Pod 的资源数量不能确定分配到的 PCI 设备。

[Linux 6.8 VFIO](https://docs.kernel.org/6.8/driver-api/vfio.html) 以 IOMMU 组作为设备隔离和所有权的最小单位。[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/clh.go#L1085-L1150) 对 Cloud Hypervisor 区分冷插和热插 VFIO 设备。[Cloud Hypervisor v54.1](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v54.1/docs/vfio.md) 可使用宿主预先交给 VFIO 的设备。在 [Firecracker v1.18.0 API](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml) 中未找到对应的通用 VFIO 直通接口。

**取舍**　保留显式拒绝。未来在独占节点先验证 Cloud Hypervisor 热插，要求宿主提前预留整个组。禁止 daemon 自动解绑业务设备、透传宿主钩子或仅凭 PCI 地址猜测归属。若设备不能可靠热插，需先有可在创建 Pod 前验证分配身份的调度契约，再评估冷插。当前没有开放这些接口。

2026-12-15 在 pro6000 上运行 [vm_devices.py](../tests/vm_devices.py) 的 `--mode device-rejection`。节点 Linux 6.8.0-149-generic，Cloud Hypervisor v54.1，daemon 对应 `6ca41ad`。通过 CRI 在同一 VM 请求 `nvidia.com/gpu=0` 和映射到 `/dev/test` 的宿主设备，分别被拒绝，容器列表为空。随后无设备请求创建成功，ExecSync 证实两个路径均不可见。重启 daemon 后工作负载身份保持一致，停止和删除后清场通过。两台 6.8 测试节点均无 NVIDIA 设备和可用的 IOMMU 组。宿主使用 5.15，GPU 与音频功能同组且已有业务使用，未改变设备归属。

2026-12-15 追加核实，[原生 CDI 实卡节点](CRITEST_RESULTS.md#nt-17-gb10-实卡验收)为 ARM64，Linux 7.0.0-1027-nvidia。唯一的 GB10 是启动显卡，桌面仍在使用。虽然其 IOMMU 组中只有该 GPU，但没有独占预留，未做解绑、复位或直通。NT-23 保持开放。

实卡验收仍需满足以下条件。

1. 在专用 6.8 节点用 kubelet 调度。按 sandbox attempt、容器 ID、设备 UUID 和完整组成员登记独占租约。并发请求同一组时只有一个成功，未分配的相邻 Pod 和容器无法访问设备。
2. 核对实际 VMM 设备、guest 驱动和设备 UUID。在 guest 经 ExecSync 运行固定输入的 GPU 推理，核对结果与设备使用，排除 CPU 回退。
3. 分别在接入中途、guest 初始化失败、daemon 强制重启时核对租约和真实设备身份。不能确认时保持隔离。重复停止和删除后验证设备复位、无残留并可重新分配。

### NT-24 同节点暂停与迁移评估

2026-12-15，在隔离的 x86_64 Linux `6.8.0-149-generic` 节点，以 `38439c2` 的 Release daemon 和 Cloud Hypervisor v54.1 复验调整 guest Pod 预算后的快照失败。暂停期间 CRI 报告 NOTREADY。将普通文件作为快照目标，VMM 返回 HTTP 500 并明确报告目标不是目录。恢复原 VMM 后，容器 init 的启动时钟、可写层标记、tmpfs 标记和调整后的资源预算保持。成功路径另跑一次，生成 384 MiB 内存快照。随后重启测试 daemon，验证原 Pod、容器、guest 身份和预算继续可用，并确认清场。结论限于同一 VMM 暂停与恢复。


在 [VM 设备试验](../tests/vm_devices.py) 的 `--mode pause` 路径中，经 CRI 创建 Pod 和工作负载，向该次启动独有的 Cloud Hypervisor v54.1 控制 socket 请求暂停、快照和恢复。暂停时 VMM 为 Paused，CRI 为 NOTREADY。即使快照调用失败，也会尝试恢复原 VMM。两轮恢复后核对 CRI Ready、运行中状态、容器启动时间、guest boot ID、init 进程启动时钟、可写层标记和 tmpfs 内容。再重启 daemon 核对 Pod 和容器身份，最后通过 CRI 停止并删除。

两台测试节点暂停分别用时 6.4 和 6.3 ms，读取状态和生成快照合计 75.7 和 76.5 ms，恢复到首次 ExecSync 成功用时 49.7 和 69.1 ms。每次产生 384 MiB 的内存文件、约 37 KiB 的状态和 1313 字节的配置。以上是本地调用耗时，未等待磁盘刷写，样本不足以推导 P95。文件含 guest 内存，在私有目录读取验证后删除。两轮都恢复原进程，未从快照重建 VMM。CRI 没有新增暂停接口。

**结论**　暂不对外提供 VM 快照恢复或跨节点迁移。原地暂停足以保留当前进程状态，但暂停期间 kubelet 会看到 NOTREADY。快照中的内存和设备配置不能单独重建私有 virtio-fs 导出、可写层、工作区租约、网络及远端连接。[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/clh.go#L1369-L1445) 对模板快照单独处理共享内存配置。[Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#vsock-device-reset) 在快照恢复时重置 vsock。[Cloud Hypervisor v54.1 迁移说明](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v54.1/docs/live_migration.md) 限制了带 vhost-user 设备的 postcopy。当前 Pod VM 通过 virtiofsd 共享文件，不能假设这些资源在另一台机器上自动可用。

推荐先用 NT-19 的离线工作区快照在新节点重建 Pod，保留文件，重新分配身份。只有确需保留进程内存且重建耗时超过业务中断预算时，才投入双机迁移验证。届时必须测量脏页速率、可用带宽、停机窗口和远端恢复时间。需要单写者切换、持久卷与网络交接、源端故障回滚、目标端重新认证及防止旧实例继续执行的机制。恢复验收必须覆盖目标节点从文件启动、Exec 和日志重连、身份隔离、故障演练与双端清场。

### Pod VM 网络

`PodNet::reserve_vm` 为每个 sandbox attempt 持久化 CNI 配置、插件目录和网络命名空间的设备号及 inode。该 namespace 由 bind mount 持有。`attach_vm` 执行 CNI ADD，从实际 veth 读取 MAC、MTU 和 IPv4 路由，在同一 namespace 内创建 `nttap0`，用 tc 的 ingress redirect 将 veth 与 TAP 双向连接。VMM 服务通过 `NetworkNamespacePath` 进入该 namespace，以 `--net tap=nttap0,mac=<CNI MAC>` 打开 TAP。IP 由 guest 持有，宿主 veth 上不保留该地址。

当前支持显式配置的 CNI bridge、host-local IPAM、可选前置 loopback、单个 IPv4 地址及普通直连/网关路由。guest resolver 优先使用 CRI 的 DNS 配置，其次为 CNI result 中的 DNS，缺省时使用 `[network.dns]`。guest 构建需静态 BusyBox（可用 `NAUTILUS_GUEST_BUSYBOX` 指定）及匹配内核的 virtio_net 驱动，节点需要 iproute2 的 ip、tc 和 util-linux 的 nsenter。guest PID 1 应用地址、路由、MTU、loopback 和 resolver 后开始受理身份和网络握手。宿主调用 `VmNetwork::verify_guest`，核对本次 boot ID 和完整的已应用配置，再发布 READY。拒绝的配置包括多地址、IPv6 以及带高级属性的路由。

停止 VMM 后按 sandbox ID 调用 `teardown_vm`。启动失败、重启恢复或重复删除也走同一路径，即使 Pod 状态还未记录 namespace 路径。网络日志保留原始配置以供 CNI DEL 重试。绑定的 namespace 身份不符时保留记录，防止误拆其他 Pod。两台 guest 的网络验收在独立的 Linux mount 和 network namespace 中运行，环境变量 `NAUTILUS_CNI_BIN_DIR`、`NAUTILUS_VM_VMM`、`NAUTILUS_VM_KERNEL`、`NAUTILUS_VM_INITRAMFS` 分别指定 CNI 插件和 VM 资产。测试使用 dnsmasq、cpio、gzip，命令如下：

```sh
sudo --preserve-env=NAUTILUS_CNI_BIN_DIR,NAUTILUS_VM_VMM,NAUTILUS_VM_KERNEL,NAUTILUS_VM_INITRAMFS \
  unshare -mn --propagation private cargo test --locked --test vm_network_test -- --include-ignored --nocapture
```

### 实验性 CRI Pod VM

配置 `[runtime.sandboxes] vm_workloads_enabled = true` 以及 `[runtime.sandboxes.vm]` 的 VMM、kernel、工作负载 initramfs、virtiofsd 四个路径。默认关闭。显式发送 `RunPodSandbox(runtime_handler="vm")` 时，使用 bridge + host-local CNI、Pod 网络/IPC 和每容器私有 PID（`namespace_options.pid=CONTAINER`）。自定义 sysctl、hostPort、节点 namespace 和特定宿主安全配置会在分配资源前被拒绝。Pod 可指定 Linux hostname 和 DNS。

守护进程确认本次启动的身份、完整网络配置和工作负载 agent 的 4083 握手后才发布 READY，并返回该次 attempt 的 Pod IP。运行中 guest 失联会反映在状态及列表；独立的身份探针仍用于旧的开发用 VM。停止时先回收 guest 容器和 VMM，再以已记录的 CNI 配置删除网络。中断的启动或停止可在 daemon 重启时继续清理。

网络恢复测试使用带工作负载 agent 的 initramfs 和 `NAUTILUS_CNI_BIN_DIR`。请在独立网络命名空间中启动测试，启用 loopback 并保持网络命名空间的绑定挂载对节点 systemd 可见。测试在中断 daemon 或移除 CNI 插件之前等待 CRI Status 公布 vm handler，确保后台就绪探针已经回收。

`tests/vm_pod_lifecycle_test.rs` 的 `cri_pod_network_survives_daemon_restart_and_releases_on_stop` 通过真实 CRI socket 验证两台 Pod VM、地址可达、daemon SIGKILL 后 IP 与 boot ID 保持、DEL 失败重试、VMM 意外退出、重复停止与删除。配置 `NAUTILUS_VM_IDENTITY_INITRAMFS` 可额外检查仅具有身份握手的 guest 启动失败后完整回收。通过同一测试的节点使用 Debian Linux 6.12.118，Cloud Hypervisor v54.1 和 v55.0 分别运行通过，guest 内核为 Ubuntu 5.15.0-191。

用 `guest/build-workload-initramfs.sh` 构建工作负载镜像。每个容器独立持有 OCI rootfs、PID namespace 和 guest runc 实例，通过认证的 vsock 连接进行生命周期和 ExecSync 操作。宿主按 guest 提供的日志偏移写入 kubelet 日志。日志文件系统需支持 `O_TMPFILE` 和用户扩展属性，宿主先持久化匿名 inode 的身份，再发布 kubelet 使用的文件名。[guest 协议](GUEST_OCI_PROTOCOL.md)

`tests/vm_cri_workloads_test.rs` 在独立网络命名空间启动真实 daemon，使用带摘要的本地 OCI 镜像测试两个 Pod、同 Pod 的两个容器、十次连续 exec、日志、超时、断连、daemon 重启和重复删除。运行时设置 `NAUTILUS_VM_VMM`、`NAUTILUS_VM_KERNEL`、`NAUTILUS_VM_INITRAMFS`、`NAUTILUS_VM_VIRTIOFSD`、`NAUTILUS_CNI_BIN_DIR` 和指向静态 BusyBox 的 `NAUTILUS_TEST_BUSYBOX`，再执行 `cargo test --locked --test vm_cri_workloads_test -- --ignored --nocapture`。在支持 OverlayFS 的节点同时设置 `NAUTILUS_VM_TEST_REQUIRE_SNAPSHOT=1`，可强制验证两个容器固定同一快照、upper 各自独立、写入与删除互相隔离、只读 rootfs 拒绝写入，以及重启后内容与清理结果。

在上述测试环境中设置 `NAUTILUS_TEST_CRICTL` 指向上游 crictl v1.37.0，即可同时运行真实客户端的 SPDY 验收。测试先读取一行 stdout，再写入 stdin，检查单独的 stderr 和退出码 35。它还验证终端尺寸变化、两次 attach 连到同一 init PID 1、断连后取消 exec、guest 回环端口的成功连接与拒绝，以及一次性 URL 的重用拒绝。

Kata 4.4.0 将执行、等待进程、读写 stdio 和调整终端尺寸作为 guest agent 操作。Firecracker v1.18.0 的 vsock 为宿主应用和 guest 应用提供双向字节通道。Nautilus 保留 kubelet 的标准 remotecommand 和 port-forward 接口，在已核对启动身份的 vsock 连接内由 guest agent 执行这些操作，转发端口从该 guest 的网络命名空间拨号。[Kata agent 接口](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/libs/protocols/protos/agent.proto#L32-L48) · [Firecracker vsock](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md) · [Kubernetes remotecommand v4](https://github.com/kubernetes/client-go/blob/v0.37.2/tools/remotecommand/v4.go)

## 节点探针

本地执行 `nautilus vm probe` 会启动一台使用 1 个 vCPU、384 MiB 内存的临时 VM，经 guest 端口 4081 交换 `PING 1` 和 `PONG 1`，然后回收子进程和 socket。它可以在 nautilusd 启动之前运行。测试 guest 仅应答就绪请求，无网络、持久磁盘或执行任意命令的接口。

在 x86_64 Linux 验证机上准备已校验的 Cloud Hypervisor 可执行文件、可读的 guest 内核，以及与该内核版本匹配的模块。示例脚本使用静态 C 工具链、kmod、GNU cpio 和 gzip；压缩模块需要对应的解压工具。运行探针的账号需要能够读写 `/dev/kvm`。
若系统为 `TMPDIR` 设置了很深的目录，可用 `TMPDIR=/tmp` 运行探针，让生成的 Unix socket 路径满足 Linux 的长度限制。

```sh
./examples/vm-probe/build-initramfs.sh /tmp/nautilus-probe.cpio.gz "$(uname -r)"
nautilus vm probe --vmm /opt/cloud-hypervisor/bin/cloud-hypervisor \
  --kernel "/boot/vmlinuz-$(uname -r)" --initramfs /tmp/nautilus-probe.cpio.gz
```

主线使用 Cloud Hypervisor **v55.0**，其最低宿主 Linux 版本为 6.8，x86 要求 KVM 暴露 XSAVE2。Linux 5.15 机器使用 **v54.1** 作兼容性验证。运行探针时可显式传入另一个版本的 VMM 与 guest 镜像。后续发布记录分别列出宿主内核、VMM、guest 镜像和实际覆盖的 CRI 路径。[v55.0 宿主条件](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v55.0/README.md#host-os) · [v54.1 宿主条件](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v54.1/README.md#host-os)

2026-11-24 用完整的 Linux x86_64 CLI 和本仓库构造的 initramfs 做了两次 KVM 验证。原生宿主 Linux 5.15.0-191 + VMM v54.1 返回 `PONG 1`；同机启动的临时 Debian Linux 6.12.118 嵌套 KVM 宿主 + VMM v55.0 也返回 `PONG 1`。两次探测的目标 guest 均使用 Linux 5.15.0-191。无效 VMM 可用 `--vmm /bin/false` 验证：命令应快速报告 VMM 已退出，返回非零状态。错误应答与未应答的回归测试可用 `cargo test --locked --lib vm::tests` 运行。

### Apple Silicon PodSandbox 探针

macOS 的 M0 探针以 Apple Containerization `0.57.0` 的 `LinuxPod` 管理组内的 OCI 容器，直接用 Virtualization.framework 启动 guest。宿主引导和生命周期参考 Lima 的 VZ 后端、Colima 的 Lima 配置和 Kiri 的宿主与 guest 分工。PodSandbox 的 VM 归属参考 Kata Containers 4.4.0 的 Kubernetes Pod 模型。Firecracker v1.18.0 以 Linux KVM 和宿主 UNIX socket 提供虚拟化与 vsock，Mac 探针使用 Apple 的 VZ 设备接口。[探针与复现命令](../platform/macos/README.md) · [Kata 架构](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/design/architecture/README.md) · [Firecracker vsock](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md) · [Apple Virtualization](https://developer.apple.com/documentation/virtualization)

探针核对同组两个不同 OCI 镜像的独立可写 rootfs、同一 guest boot ID、组内 loopback、进程退出码、seccomp 和 VM 停止状态。对应的 Linux CRI 验收是通过 `RunPodSandbox` 创建 sandbox，再在其中分别用 `CreateContainer` 和 `StartContainer` 启动两个镜像，核对容器归属、执行结果和私有文件，最后通过 `StopPodSandbox` 和 `RemovePodSandbox` 验证回收。两端的跨组用例还需同时运行两个 sandbox，检查不同 boot ID，并验证停止其中一组时另一组仍能执行。M0 在 Mac 节点直接运行探针，后续里程碑通过 [Linux CRI 工作负载测试](../tests/vm_cri_workloads_test.rs)复验两端语义。

M1 的本地进程持有 VZ 对象。每次创建生成独立 sandbox ID 和工作目录，容器启动前准备各自的 OCI 根盘。单容器入口创建隐式 sandbox，显式清单在同一个 sandbox 中声明多个成员。组内提供 guest loopback 和共用的 tmpfs，每个容器有独立 PID namespace。采用 Kata 4.4.0 的 sandbox 归属方式，停止某个 attempt 不影响其他 attempt。Firecracker v1.18.0 的 jailer 为每个实例建沙箱目录，Mac 采用本地进程持有 VZ 和独立的根盘目录。CRI 对照用例是在两个 Ready 的 sandbox 中同时执行 `ExecSync`，调用 `StopPodSandbox` 停止第一个后再次执行第二个的命令，最后重复 `RemovePodSandbox`。[M1 复现](../platform/macos/README.md#run-workloads) · [Kata Pod 模型](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/design/architecture_4.0/architecture.md) · [Firecracker jailer](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md)

M2 的 VZ sandbox 默认没有 guest 网卡或宿主目录挂载。每个 sandbox 独立分配资源和 guest tmpfs，宿主显式提供的单个输入文件通过只读 virtiofs 副本传入，产物通过前台容器的有界 stdout 导出。Kata 4.4.0 在发布卷前设置只读标记，Firecracker v1.18.0 由宿主 jailer 约束 VMM 的文件与命名空间。Mac 用 VZ 设备配置限定 guest 可见的宿主资源，用进程生命周期与工作目录锁确定回收归属。取消命令时停止专用容器的私有 PID namespace。对应的 CRI 验收用例为同一 Pod 内让两个容器读取授权的只读文件，确认写入失败，再通过 `StopContainer` 停止其中一个容器，在另一容器中执行 `ExecSync` 核实服务可用。另建 sandbox 验证文件不可见。[M2 复现](../platform/macos/README.md#workload-policy) · [Kata 卷只读设置](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/fs_share_linux.go#L428-L468) · [Firecracker jailer](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md)

M3 用同一份 Redis 与 BusyBox 清单对照 macOS VZ 和 Linux CRI。两端验证只读输入、同组 loopback、前台退出码 `23`、产物字节和回收。验收同时记录两端的超时接口、网络和 seccomp 行为。[M3 对照与复现](PODSANDBOX_PARITY.md)

M4 将本机打包的 ARM64 Release 产物安装到 Weige Mac 的独立临时目录。目标机为 Apple M4 Pro、macOS 26.3.1 (a)、Darwin 25.3.0 和 Virtualization.framework build 259.4.2。核对归档摘要、ad hoc 签名和虚拟化权限后，使用安装后的二进制复跑 M1 生命周期、M2 安全与宿主异常退出、M3 共用负载。20 轮清理通过，远端部署和会话目录已回收。[M4 安装与结果](../platform/macos/README.md#m4-installed-bundle-validation)

在同一 Weige Mac 上分别测量 1、4、8 个 PodSandbox，记录首次与热 `exec` 延迟、VZ 进程 RSS、磁盘增长和回收。真实模型试点从宿主收到 guest 测试输出后选择修复，在同一 VM 内复测，Redis sidecar 保存配置。[M4 并发与 Agent 试点](MACOS_VM_PERFORMANCE.md)

首个 Darwin 实验版沿用 M4 的 ARM64 ad hoc 签名归档。安装时核对 SHA-256、可执行文件签名和虚拟化权限，再用安装后的 CLI 复跑生命周期、安全策略、宿主异常退出和共用工作负载。Developer ID 签名与 Apple 公证暂缓。[Darwin 发布说明与验收](../platform/macos/RELEASE.md)

## Guest 工作负载统计

Kata Containers 4.4.0 的 agent 在 guest 中按容器 ID 查找 cgroup manager 并读取统计。Firecracker v1.18.0 的 metrics 接口由 VMM 输出设备与控制面计数。Nautilus 选用 guest cgroup v2 作为 CRI 工作负载用量来源。宿主 systemd cgroup 继续用于 VMM 的限制和节点运维。[Kata agent StatsContainer](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/src/rpc.rs#L1035-L1073) · [Firecracker metrics](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/metrics.md) · [CRI CPU 和内存字段](https://github.com/kubernetes/cri-api/blob/v0.37.2/pkg/apis/runtime/v1/api.proto)

每个容器在 guest 的 `/sys/fs/cgroup/nautilus/<containerId>` 计量，包含该容器的 init 和 exec 后代。Pod 采样读取 `/sys/fs/cgroup/nautilus` 的层级计数，可累计已退出子 cgroup 的 CPU。guest init 和 agent 在该子树之外。一次经启动身份校验的 vsock 请求传回 Pod 及其运行中容器的采样，宿主按已记录的 Pod 归属补上 ID、标签和 attempt。[guest 协议](GUEST_OCI_PROTOCOL.md)

- CPU 累计值将 `cpu.stat usage_usec` 换算成纳秒。第二次采样与前一次至少相隔一秒时，agent 用单调时钟间隔计算平均 nanocores；更密集的请求沿用最近一次已测速率。
- 使用量为 `memory.current`。工作集为使用量减 `memory.stat inactive_file`，下限为零。RSS 取匿名内存 `anon` 加内核提供的 `swapcached`；随附的 initramfs 不启用 swap，旧内核无该字段时交换缓存为零。次缺页为 `pgfault - pgmajfault`，下限为零，主缺页取 `pgmajfault`。有限的 `memory.max` 减工作集得到可用内存。无限额时省略可用内存。基础统计请求保持轻量。独立的 `podMetrics` 使用同一 guest 身份校验，并为扩展采样设置单独预算。[Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html)
- 验收通过真实 daemon 的四个 CRI 统计 RPC，令同一 Pod 的一个容器写入 16 MiB tmpfs 并计算摘要，另一个容器休眠。核对两者 CPU 增量、内存差异、Pod 汇总、列表的 ID 与标签组合筛选，以及另一个 guest 断连期间的可用性。[CRI 验收程序](../tests/vm_cri_workloads_test.rs)
- 扩展指标从同一采样读取 user/system CPU、CFS 周期和限流、内存缓存/匿名页/内核内存/映射文件及缺页计数。Pod 和容器各自报告本级 CFS 限流，Pod 计数不累加子 cgroup 的限流。验收令设定 CPU 配额的 VM 容器运行 CPU 密集任务，检查其限流计数增加、空闲邻居计数稳定、Pod 样本包含 tmpfs 对应缓存。两种 CRI 指标列表从同一来源采样。旧 agent 继续提供原有 CPU 和内存指标。[CRI 验收程序](../tests/vm_cri_workloads_test.rs)

- Pod 网络在 guest 内按接口采样一次，过滤回环和 cAdvisor 排除的接口。进程、FD、socket 和任务按各自 guest cgroup 归属，扫描分组与进程身份无法核实时省略对应值。
- 容器文件系统容量、inode 和用量来自独占的物化 rootfs。用量包含该副本的镜像块，容量反映承载文件系统。扫描按 inode 去重，限制目录遍历并排除挂载卷。每个 guest 同时只有一个文件系统采样 worker，超出等待预算时仍返回其他指标。Kata 4.4.0 同样在容器生命周期锁之外调用阻塞的统计读取。块 I/O 使用 guest 的 `io.stat`，当前 virtio-fs 根盘没有 guest 块设备时省略设备计数。Firecracker v1.18.0 的 VMM 设备指标描述整台 VM。 [Kata agent](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/src/rpc.rs#L1035-L1068) · [Firecracker metrics](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/metrics.md) · [CRI 验证记录](CRITEST_RESULTS.md)

## 独立 CLI 工作负载和 kubelet

Kata Containers 4.4.0 经 containerd 向 Kubernetes 提供 VM RuntimeClass。其本地工具使用 containerd 的 runtime namespace 定位工作负载，Kubernetes 使用 `k8s.io`。Firecracker v1.18.0 是 VMM，历史 Firecracker-containerd 集成在归档提交 `6052d72` 中为独立实例配置自己的 socket 和状态目录。Nautilus 在同一个 CRI socket 上持久化独立 CLI Pod 的所有权。默认 CRI 清单、批量统计和生命周期事件仅反映 kubelet 工作负载，Nautilus CLI 通过自身请求标记保留完整清单。已有状态记录缺省属于普通 CRI。 [Kata 开发指南](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/Developer-Guide.md) · [Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0) · [Firecracker-containerd 配置](https://github.com/firecracker-microvm/firecracker-containerd/blob/6052d721aea61a8cad3c347b0c07504ac95d869c/docs/getting-started.md)

验收在同一 daemon 上启动真实 kubelet 和独立 CLI。CLI 的 WASI 命令应保持可查询，退出后可读取其输出并执行 `--rm` 回收。通过标准 CRI 清单和事件订阅确认独立 CLI 的 Pod 与容器不可见，同时核对 Kubernetes 创建的 OCI 和 VM Pod 仍能通过原 CRI 路径查询及清理。

## 交付顺序

后续交互式启动、扩展指标、VM 容量调整与检查点按[后续优先级与设计](CRI_FOLLOW_UP.md)推进。该方案记录了与 Kata、Firecracker 的对照及每个后端的验收条件。

| 事项 | 依赖 | 合并前验收 |
| --- | --- | --- |
| [#2 节点与 guest 握手](https://github.com/nautilus-runtime/nautilus/issues/2) | 可独立实施 | 真实 KVM 上的 CLI 验证就绪协议；错误应答、超时和 VMM 提前退出均被识别并清理。 |
| [#3 每个 Pod 持有一台 VM](https://github.com/nautilus-runtime/nautilus/issues/3) | #2 | 两个 sandbox 各自拥有 VM；验证 daemon 重启、启动中断、并发停止/删除、重复调用与身份校验。 |
| [#4 guest 内 OCI 容器](https://github.com/nautilus-runtime/nautilus/issues/4) | #3 | 同一 VM 两个 OCI 容器分别创建、启动、执行与停止；十次调用保持工作区并正确返回退出码和日志。 |
| [#5 Pod 网络与资源](https://github.com/nautilus-runtime/nautilus/issues/5) | #3 | CNI、TAP、Pod IP、DNS 及资源约束可观察；网络失败、资源申请失败和删除重试释放全部资源。 |
| [#6 对 kubelet 开放 vm](https://github.com/nautilus-runtime/nautilus/issues/6) | #4、#5 | 启用后通过 CRI 发现 handler；真实 kubelet 验证 RuntimeClass、容器与流式操作、重启恢复和资源清理；复测原有 handler。 |

### 可并行开发的子任务

| 子任务 | 输入依赖 | 验收入口 |
| --- | --- | --- |
| [#11 每个 Pod 独立 virtiofsd](https://github.com/nautilus-runtime/nautilus/issues/11) | #3 | 两台 VM 的导出目录隔离，启动失败和 daemon 重启后可回收。 |
| [#12 guest OCI 管理](https://github.com/nautilus-runtime/nautilus/issues/12) | guest 身份协议 | 真实 guest 内管理两个容器，验证十次 exec、日志和退出状态。 |
| [#13 CNI、TAP 和 guest 网络](https://github.com/nautilus-runtime/nautilus/issues/13) | #3 | 从 guest 验证对端、DNS、Pod IP 和失败回收。 |
| [#14 Pod CPU 和内存](https://github.com/nautilus-runtime/nautilus/issues/14) | #3 | 对照 VMM 启动配置和宿主内核的 cgroup 限制。 |
| [#15 CRI 容器生命周期](https://github.com/nautilus-runtime/nautilus/issues/15) | #11、#12 | 经真实 daemon socket 运行 OCI 镜像，验证状态、工作区、日志和恢复。 |
| [#16 RuntimeClass 与 kubelet](https://github.com/nautilus-runtime/nautilus/issues/16) | #13、#14、#15 | 经真实 kubelet 验证调度、流式操作与清理，运行完整 critest。 |

#16 分为 [#21 宿主卷实时交付](https://github.com/nautilus-runtime/nautilus/issues/21)、[#23 Exec / Attach / PortForward](https://github.com/nautilus-runtime/nautilus/issues/23) 和 [#22 真实 kubelet 及 RuntimeClass 验收](https://github.com/nautilus-runtime/nautilus/issues/22)。前两项可独立开发，最后一项在真实集群核对两条路径。

每个 Pod 使用专属的 virtiofsd 导出容器 bundle。Kata 4.4.0 的 Rust runtime 将宿主传入的 rootfs 挂载后通过 virtio-fs 共享，containerd v2.4.2 的 OverlayFS snapshotter 为每个 active snapshot 分配独立的可写层并复用已提交的父层。Firecracker v1.18.0 的块设备接口使用宿主文件作为磁盘后端。Nautilus 沿用现有 virtio-fs bundle 路径，复用 PullImage 生成的不可变镜像树，避免为每个容器建立磁盘或重新解包镜像。[Kata 4.4.0 rootfs 共享](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime-rs/crates/resource/src/rootfs/share_fs_rootfs.rs) · [containerd v2.4.2 OverlayFS snapshotter](https://github.com/containerd/containerd/blob/v2.4.2/plugins/snapshots/overlay/overlay.go) · [Firecracker v1.18.0 块设备](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/block.md)

每个 VM 容器在宿主私有目录持有独立的 `upper`、`work` 和快照引用。daemon 将合成视图接入该 Pod 的 virtiofsd 挂载命名空间，guest 仍从 `containers/<id>/rootfs` 启动 OCI 容器。挂载前记录 bundle 和挂载身份，删除时先回收 guest 容器，再卸载视图、释放引用。镜像清理会保留仍有引用的树。关闭 OverlayFS、存储不满足快照探测条件或沿用早期 Pod 的导出时，使用原有逐容器解包路径。扩展文件系统指标沿用 guest 的容量与设备标签，可写用量只计算当前容器的 upper，并受单次采样预算约束。[Issue #76](https://github.com/nautilus-runtime/nautilus/issues/76)

首版范围为 Linux CPU 工作负载。GPU 直通、跨主机迁移和 VM 快照需要独立的资源与一致性设计。Firecracker 和 Dragonball 保留为后续 VMM 候选。工作负载兼容性由 CRI 验收结果决定，节点探针与性能测量单独记录。

### NT-19 节点工作区

[Kata Containers 4.4.0](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/fs_share_linux.go) 以 sandbox 共享目录和 bind 挂载交付文件。[Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/block.md) 提供 virtio-block 虚拟盘。工作区需要在 native OCI 与 VM 之间交换同一棵目录，选择沿用每 Pod 的 virtio-fs 交付和既有的私有挂载清场路径。保留 guest 卷的 noexec 限制。生命周期由节点工作区服务管理，快照要求先移除占用容器，不包含虚机内存和进程状态。复制成本随目录内容增长。

[CRI 验收](../tests/native_workspace.py) 由 CLI 通过标准 ContainerConfig.mounts 提交代次目录。原生容器并发申请只有一个胜出，持续写入时拒绝快照和克隆。daemon 重启后继续拒绝第二个写入者。移除后创建克隆，用 Pod VM 修改克隆，另两个原生容器分别检查原件与归档恢复件，最后通过新的原生容器核对 VM 留下的内容。

### NT-20 离线限时会话

[Pod VM #1](https://github.com/nautilus-runtime/nautilus/issues/1) 的 [#144 扩展](https://github.com/nautilus-runtime/nautilus/issues/144) 沿用同一套 Pod 生命周期。只有受信的 standalone 调用方可选择 [离线策略](CONFIGURATION.md#限时-agent-会话)。CLI 通过 CRI 提交 `runtime_handler=vm`，daemon 根据节点策略生成启动预算和容器限制，拒绝用户覆盖。kubelet 的普通 Pod 保留既有网络和资源语义。未启用 VM 或就绪探针失败时，调用方收到错误。

[Kata Containers 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/runtime/virtcontainers/network_linux.go#L405-L447) 扫描网络命名空间时跳过回环接口。[Firecracker v1.19.0](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L1697-L1734) 将虚拟网卡和 vsock 作为独立的设备配置。Nautilus 在创建离线会话时跳过网络分配，Cloud Hypervisor 不接收网卡，guest 保留回环和管理用的认证 vsock。此路径无 Pod IP、CNI 租约和端口转发。代价是工具需要的文件必须预置在镜像或工作区，节点自身的普通 VM 探针仍需通过 CNI。Pod 持久化的绝对期限用于恢复计时，停止及删除复用原有 VM 归属和清场路径。

**CRI 验收**　在[可丢弃的测试节点](../scripts/README.md#双驱动节点回归)运行以下两条命令。镜像缓存可只准备 `--image registry.k8s.io/e2e-test-images/busybox:1.29-2`。VM 资产目录需有本机架构的 `cloud-hypervisor-static`、`virtiofsd`、`vmlinux` 和 `guest41.cpio.gz`。

```sh
sudo python3 tests/native_agent.py --daemon "$DAEMON" --client "$CLIENT" --driver libcontainer --cache "$CACHE"
sudo python3 tests/native_agent.py --daemon "$DAEMON" --client "$CLIENT" --driver libcontainer --cache "$CACHE" --assets "$ASSETS"
```

[专项测试](../tests/native_agent.py) 在 daemon socket 上比较同一后端、同一已缓存签名镜像的普通启动与策略启动，三对交替计时至首次读取 boot ID。普通 VM 与限时 VM 配置相同的 224 MiB guest RAM 和 0.5 CPU，普通路径包含 CNI，限时 VM 另给 VMM 64 MiB 余量并把工具限制到 96 MiB。差值反映两种完整启动路径，不能单独归因于验签。验证签名拒绝、工作区单挂载、只读根、空能力集、无外部路由、guest 与宿主 boot ID 不同、CRI 返回的工具资源约束、按容器 ID 查询的统计和 VMM 实际 cgroup 限制，再确认 daemon 重启后 boot ID 不变、到期释放工作区且数据仍可读。

### VM cleanup under churn

[#155](https://github.com/nautilus-runtime/nautilus/issues/155) 保留 Pod 对 VM 的所有权。[Kata 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/agent/src/rpc.rs#L470-L491) 在 guest agent 中处理容器删除，[Firecracker 1.19.0](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L1750-L1760) 的 VM 操作作用于整台机器。这里单独删除容器时仍保留同 Pod 的其他容器。仅当 init 已退出、exec 已收回且 cgroup.events 确认子树为空时使用普通 runc delete，避开 [runc 1.5.3 强制删除的轮询](https://github.com/opencontainers/runc/blob/v1.5.3/delete.go#L16-L26)。状态不明、仍有进程或普通删除失败都走原强制路径。成功回复仍等待删除和持久化，恢复旧 initramfs 即可回退新建 VM。

沿用 [#151 ARM64 环境和固定 Node 镜像](VM_AGENT_LOOP.md)，daemon SHA-256 为 `c2e266e73504577e14c3ed52ffa2fb182b015bf8560228e1e9de1488d0cac157`。分别用 Go 1.26.12 从 `8e5fa06` 和 `8ee614f` 构建 guest，initramfs SHA-256 前缀为 `9d862c91987c` 和 `85b3ce9450e7`。按基线命令运行 [CRI 脚本](../tests/vm_agent_loop_benchmark.py)，使用候选脚本、每轮新 daemon、对应 guest 和提交号，指定 `--runtime vm --levels 16 --waves 20`。两组 AB BA AB 和一组 BA AB BA 共 360 波，5,760 个不同的 boot ID，57,600 次有状态热调用。[逐轮统计和原始 JSONL 校验值](benchmarks/release-arm64.csv)中每项延迟均为最近秩 P95，daemon 为每波结束后的 PSS 中位数。下表取每侧九轮中位数，变化列先配对再取中位数。

| 项目 | A | B | 配对变化 |
|---|---:|---:|---:|
| 整波回收 ms | 625.36 | 507.07 | −17.14% |
| 含资源核查 ms | 632.68 | 512.81 | −16.71% |
| StopContainer ms | 39.44 | 39.44 | −0.10% |
| RemoveContainer ms | 198.27 | 103.50 | −49.81% |
| StopPodSandbox ms | 377.35 | 380.24 | +0.81% |
| RemovePodSandbox ms | 55.34 | 50.79 | −11.40% |
| 下一波各会话冷启动 ms | 2425.47 | 2411.99 | +0.65% |
| 下一波整波启动 ms | 2555.47 | 2545.15 | +2.29% |
| daemon MiB | 169.88 | 169.13 | −0.39% |

九对中八对回收改善，三组分别为 −16.59%、−16.12%、−18.65%，均超过 1.51% 波动带。两次顺序相同的第二对出现下一波冷启动 +14.56%、+26.49%，集中在不同波次，第一组还延续到对照版。反序三对均未复现，原因未确定。保留全部样本。独立诊断版两波共 32 个会话，排队、guest 停止、guest 删除、卸载、宿主删除记录、停止 VM 和共享服务、网络清理的中位耗时分别为 0.00、0.53、4.61、29.31、1.13、163.11、80.71 ms。并发阶段不可相加。

验收包含 guest 的 TestDeleteStopped 和 TestDeleteWaitsForRuntimeIO（管道阻塞模拟删除 I/O）、vm_cri_workloads_test 的真实 CRI 重启与同 Pod 隔离，以及使用新 guest 和 #148 日志版 daemon 的 `tests/native_agent.py --faults --assets "$ASSETS"`。强制丢失 guest 后用外来文件阻止最后一次删除，保留该文件，解除阻塞后自动回收并重复 Stop/Remove。没有遗留 CRI 对象、guest 服务、挂载、网络命名空间、IP 租约或 VM 记录。18 轮 daemon 文件描述符均从 11 回到 11。

### Idle VM memory

[Kata 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/runtime/virtcontainers/clh.go#L639-L645) 使用容量为零的 balloon 启用 Cloud Hypervisor 空闲页上报。[Firecracker v1.19.0](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L63-L120) 也提供显式调整 balloon 的接口。这里保持 guest RAM 和 cgroup 预算不变，仅在节点显式设置 `[runtime.sandboxes.vm] free_page_reporting = true` 时为新 VM 请求上报。需要支持该设备的 VMM 和内核。关闭配置并重启 daemon 只影响以后启动的 VM。旧 VM 不热插拔设备。

通过 CRI 创建 1、4、16 个会话的三组 Pod，分别在未额外分配、持有 48 MiB tmpfs 文件和删除文件后采样。三组同时空闲，按组依次执行有状态突发调用，校验 boot ID、资源预算和清场。300 秒为采样时刻，各组实际恢复时刻还包括采样及前组执行时间。长空闲之后额外进行九次 5 秒循环。

使用 [#151 ARM64 环境和预拉取镜像](VM_AGENT_LOOP.md)，每个 Pod 保持一个 CPU、384 MiB guest RAM 和 512 MiB 的 VMM cgroup 上限。三对 AB BA AB 各用全新 daemon。两侧使用 #153 的 `caf2fdf`，B 另加 #154 的 `495eb00` 中的 VM 设置。A/B 的 daemon SHA-256 前缀为 `6c48309129b2` 和 `95e0662e1eeb`。在隔离节点依次运行以下命令，仅 B 开启上报。

```sh
sudo env PATH="$PATH" GOMAXPROCS=2 python3 tests/vm_idle.py \
  --config "$CONFIG" --ipam "$LEASES" --daemon-unit "$UNIT" --image "$IMAGE" \
  --seconds 300 > "$REPORT"
```

[分档数据及原始 JSONL 校验值](benchmarks/idle-arm64.csv) 中 paired2 为上述三对。下表每格为 VMM 和 virtiofsd 合计 PSS，单位 MiB，先取组内单 Pod 中位数，再取三轮中位数，依次列出 A / B。

| 负载 | 16 路 1 s | 16 路 30 s | 1 路 300 s | 4 路 300 s | 16 路 300 s |
|---|---:|---:|---:|---:|---:|
| 初始 | 130.86 / 131.00 | 131.02 / 121.18 | 131.23 / 121.11 | 131.12 / 121.24 | 131.09 / 121.18 |
| 持有 | 162.01 / 162.10 | 162.89 / 160.91 | 165.84 / 163.81 | 165.78 / 163.94 | 165.75 / 163.79 |
| 已释放 | 175.01 / 153.07 | 175.18 / 131.21 | 175.40 / 133.30 | 175.25 / 130.36 | 175.19 / 131.19 |

已释放后 300 秒，16 路配对变化为 −25.13%、−25.10%、−25.08%。VMM PSS 从 172.46 降到 128.50 MiB，virtiofsd 均约 2.74 MiB。两组服务合计 memory.current 从 177.96 降到 133.68 MiB，daemon PSS 从 154.87 降到 143.95 MiB。21 个 Pod 共存时节点 MemAvailable 从 32,212 增至 33,146 MiB。没有新增 OOM 或 swap 使用，采样时内存 PSI some 累计增量最大 278 µs。

16 路长空闲后首条命令 P95 为 211.37 / 206.76 ms，配对变化 −2.18%，一对 +6.70%，其余两对未复现。五次调用的突发吞吐从 106.17 到 110.38 次/s。十轮合计的首条命令 P95 变化 −2.85%，吞吐变化 +0.54%。早期 paired1 使用 #153 之前的 daemon，尽管同样节省约 25% 内存，十轮吞吐下降 17.69%，未通过。后续两侧都更换 daemon，不能据此认定早期回退的唯一原因。此功能默认关闭。经常重新触碰大量内存的应用应先验证恢复开销。持续持有的数据不会被回收，节点调度仍应按完整预算。

### Cold VM launch

[#152](https://github.com/nautilus-runtime/nautilus/issues/152) 以 CRI RunPodSandbox 发起到容器首次返回有效的新 boot ID 为界。[Kata 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/runtime/virtcontainers/clh.go#L887) 在启动 Cloud Hypervisor 时编排共享服务，[Firecracker 1.19.0](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L1750-L1760) 将设备配置和启动动作分开。Nautilus 持久化网络预留后，在接入 CNI 的同时检查 systemd 并持久化 VM 归属，再启动 virtiofsd。两个操作都结束且成功才提交 VMM。任一失败都由原有清场路径收回资源。批量 ip 和 tc 命令仍持有操作锁，遇错停止。启动后仍验证 systemd 单元、API 对端、socket、guest 身份、网络回执和工作负载通道。回退 daemon 即可恢复顺序启动，持久化格式不变。

复用 [ARM64 基线环境与命令](VM_AGENT_LOOP.md) 和同一预拉取 Node 镜像，每次启动全新 VM，未使用 NT-18。最终对照为已合入 #153 的 `06c2237`，候选为 `07eaf77`，daemon SHA-256 前缀分别为 `50cc5a721dcd` 和 `068488ada16c`，两侧 guest 均为 `7dcffe9a5f94`。三对 AB BA AB，每轮 1/4/16 路分别 20/6/6 波，共 840 个不同 boot ID 和 8,400 次热调用。下表为每侧三轮中位数和配对相对变化中位数。

| 并发 | 对照 P95 ms | 候选 P95 ms | 冷启动配对变化 | 空闲 PSS 变化 | 整波回收 P95 变化 |
|---|---:|---:|---:|---:|---:|
| 1 | 801.02 | 736.73 | −8.12% | −0.01% | +1.03% |
| 4 | 973.62 | 869.12 | −10.29% | −0.01% | +1.27% |
| 16 | 2282.58 | 1942.30 | −14.54% | −0.01% | −2.57% |

16 路三对分别为 −14.91%、−14.54%、−14.16%，均超过 3.22% 波动带。开启 `nautilus::vm::owner=debug,nautilus::runtime::pod::vm=debug,nautilus::cri::runtime_service=debug`，按 pod_id 关联每轮 96 个会话。三轮阶段中位数的中位数分别为 Pod 操作锁 <0.01 ms、网络预留到接入 481.42 ms、共享目录和服务准备 234.52 ms、提交 VMM 到记录 invocation 90.42 ms、确认 guest 837.80 ms、CreateContainer 含存储准备 105.83 ms、StartContainer 19.53 ms、首次 ExecSync 64.33 ms。guest 确认仍是最长阶段，网络和共享准备时间重叠。全部会话校验独立写入，CRI 清场无残留，daemon FD 均从 11 回到 11。

[五组逐轮统计及校验值](benchmarks/cold-arm64.csv) 中仅第 5 组用于上表。前四组使用 `8e5fa06` 对照。仅重叠共享和 CNI 的第 1 组改善 9.34%，增加批量 TAP 和并行查询的第 2 组改善 15.82%。第 3 组发现其他测试未退出的就绪探测，作废。清场后第 4 组改善 9.53%，仍未达标。第 5 组进一步重叠 CNI 与 systemd 预检，保留原始 CNI 错误类型。确认失败后测试必须等探测回收完毕再删除临时状态。

## ARM64 guest clock

#170 修复 ARM64 工作负载 VM 冷启动时的绝对时间。#158 使用的内核将 PL031 编为模块，旧 initramfs 没有包含驱动。相对时间正常递增，系统时间却从 Unix 纪元开始。容器状态、日志和应用读取的时间均受影响。

[Cloud Hypervisor 55.0](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/v55.0/arch/src/aarch64/fdt.rs#L675-L694) 和 [Firecracker 1.19.0](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/vmm/src/arch/aarch64/fdt.rs#L464-L472) 的 ARM64 设备树都声明了 PL031。[Kata 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/libs/protocols/protos/agent.proto#L73) 还定义了 SetGuestDateTime。Nautilus 沿用内核启动时从 rtc0 校时的机制。init 在启动 agent 前按依赖加载模块，离线 Pod 无需网络、额外 RPC 或授予容器校时权限。该机制只负责启动校时，无法保证长时间运行后或暂停恢复后的精度。期限继续由宿主判断。

在 ARM64 构建机上确认目标 guest 内核启用 `CONFIG_RTC_HCTOSYS=y`、`CONFIG_RTC_HCTOSYS_DEVICE="rtc0"`、`CONFIG_RTC_DRV_PL031=y` 或 `m`。使用匹配该内核的模块目录运行以下命令。

```sh
bash guest/build-workload-initramfs.sh /tmp/guest-rtc.cpio.gz "$GUEST_KERNEL_RELEASE"
```

内建驱动无需额外文件。模块构建缺少驱动时 modprobe 会中止打包。将新镜像部署到节点，更新 [VM 配置](VM_RUNTIMECLASS.md) 的 initramfs 路径并重启 daemon，重新创建受影响的 Pod。已有 VM 不会因 daemon 重启自动校时。回退时切回旧路径并重启 daemon，旧镜像会重现时间偏差。

[CRI 验收](CRITEST_RESULTS.md#170-arm64-guest-clock) 核对首次 ExecSync、等待与 daemon 重启后的 UTC 秒数、boot ID、生命周期和日志。下方长空闲试验保留旧镜像的观测值。

## Long idle decision

**#158 决策为不引入自动挂起、恢复或后台池。** 需要进程连续性时保持原 VM。节点可显式选择现有空闲页上报。允许丢失内存状态的任务可以主动退出、保留工作区，再以原任务身份重建。未跨租户转交进程、凭据或工作区。本次仅增加试验，未改变默认配置或 CRI。

[Kata 4.5.0](https://github.com/kata-containers/kata-containers/blob/4.5.0/src/runtime/virtcontainers/clh.go#L639-L645) 用初始容量为零的 balloon 上报空闲页。[Firecracker 1.19.0 的暂停](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L1058-L1064) 停止 vCPU 和设备模拟，[balloon](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/firecracker/swagger/firecracker.yaml#L63-L120) 单独控制。不能把停止执行计作释放内存。此前 Cloud Hypervisor 54.1 的原地暂停试验未证明从文件恢复。此次 55.0 未将暂停、跨 VM 快照恢复或热插拔列为可用 CRI 路径。

### 复现与边界

2026-12-24 UTC，dspark-50，同 [集成版](INTEGRATED_REPLAY.md) 的 ARM64、Linux 7.0.0-1019-nvidia、Cloud Hypervisor 55.0、guest、镜像、资源和 daemon。使用独占测试 socket，预拉取同一 Node 镜像。每种模式重启空闲 daemon，仅 report 设置 `free_page_reporting = true`。按 keep/report/rebuild、逆序、正序各跑一轮。每档重新创建四个独立工作区。每个 VM 写入并释放 48 MiB tmpfs。计时前 rebuild 还会删除容器与 Pod，保留工作区。

```bash
sudo env PATH="$PATH" GOMAXPROCS=2 python3 -B tests/vm_long_idle.py \
  --config "$CONFIG" --client "$CLIENT" --daemon-unit "$UNIT" --ipam "$LEASES" \
  --image "$IMAGE" --mode "$MODE" --count 4 --seconds 30 300 900 > "$REPORT"
```

[逐次观测](benchmarks/long-idle-arm64.jsonl) 中仅 `four/` 为完整对照。下表 PSS 为每组 VMM 与 virtiofsd 合计除以四，取三轮中位数。返还量从仍持有文件的采样点算起，负数表示增长。可用内存变化为整机 MemAvailable 增量除以四，含背景负载。CPU 和块读写为四个会话及 daemon 在等待窗口的 cgroup 增量，排除删除和重建。磁盘为整机已用空间变化，所有工作区分配量变化均为零。最后一列从发起恢复到 CLI 经 CRI 首次成功验证，含需要时的重建。每格 12 次，最近秩 P95 等于最大值。

| 等待 | 模式 | PSS / 返还 MiB | 可用增量 MiB | CPU 秒 | I/O KiB | 磁盘增量 MiB | 恢复 P95 ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 30 s | keep | 176.37 / −0.43 | 2.30 | 1.03 | 64 | 0.00 | 88.22 |
| 30 s | report | 135.96 / 40.06 | 46.07 | 1.05 | 52 | 0.00 | 87.89 |
| 30 s | rebuild | 0 / 175.92 | 182.57 | 0.14 | 0 | −0.40 | 1,084.89 |
| 300 s | keep | 176.40 / −0.42 | 5.32 | 9.65 | 112 | 0.00 | 86.19 |
| 300 s | report | 134.93 / 41.00 | 34.01 | 9.62 | 112 | 0.00 | 94.93 |
| 300 s | rebuild | 0 / 175.94 | 165.21 | 1.24 | 0 | −0.39 | 1,066.74 |
| 900 s | keep | 176.41 / −0.46 | 5.00 | 28.45 | 112 | 0.03 | 84.93 |
| 900 s | report | 134.92 / 41.08 | 40.81 | 28.51 | 112 | 0.02 | 86.44 |
| 900 s | rebuild | 0 / 175.91 | 199.07 | 3.90 | 0 | −0.34 | 1,107.92 |

**收益边界。** 30 秒已观察到约 40 MiB 返还，延长至 900 秒仅多约 1 MiB。重建在 900 秒可额外腾出约 135 MiB/VM，等待期四路少用 24.61 CPU 秒，代价是恢复 P95 多 1.02 秒，另有约 295 ms 的整组删除。0 PSS 只表示 VM 服务已退出，daemon 和工作区仍在。三个时长都没有恢复延迟的盈亏平衡点。未计重建期 CPU 和 I/O，不能外推总成本阈值。

300 秒 report 分轮尾延迟变化为 +14.11%、−2.42%、+5.03%，中位数略超 5% 和 #151 四路 4.78% 参考波动带。该参考使用不同的短等待命令。按保守标准拒绝默认启用，未确认可重复的性能收益。30 和 900 秒未出现相同趋势。补测 `repeat/` 仅完成 keep，节点可用内存跌破 4 GiB 启动线，停止比较。主样本等待结束时整机最低可用 4,624 MiB，无新增 OOM，单次交换余量变化不到 1 MiB。另保留八路探索样本，`interrupted/` 在服务重启时中断，后续八路第三轮未满足 6 GiB 启动线。压力下重建最慢 6.48 秒，不能把四路结果当作 SLA。

### CRI 验收与失败代价

108 次恢复均在宿主单调时钟 15 秒验收线内。通过 CLI 的 CRI 工作负载路径核验工作区 SHA-256、打开的 fd 3、boot ID、进程私有随机标记和 uptime。保持与上报两组延续原进程，相对时钟偏差小于 2 秒。重建时旧标记必须不存在，boot ID 和进程标记必须更新，工作区内容保留。本次使用的旧镜像中 guest 的 Unix 时间从接近 0 开始，**绝对时钟检查不通过**。需要宿主判断期限，不能依赖 guest 墙钟执行过期策略。

短测发现后台启动成功仍可能立即退出。正式用例在每次重建组结束后让一个新任务退出 42，确认 Exec 失败，显式删除，等资源恢复后再用相同工作区重试。30/300/900 秒组失败到清场中位数为 822/873/844 ms，额外重试为 704/682/726 ms。9 次重试均通过。最终检查无 Pod、容器、VM 服务、租约、工作区、命名空间或挂载残留。上述失败处理由调用方执行，未实现透明恢复。

# Nautilus CRI validation results (critest)

- 被测服务为 `nautilusd`。
- 各轮使用的 kubernetes-sigs/cri-tools 版本和默认跳过数列于对应验证记录。
- 跑法:`critest --runtime-endpoint=unix:///run/nautilus/nautilus.sock --image-endpoint=unix:///run/nautilus/nautilus.sock`

## 170 ARM64 guest clock

2026-12-25 UTC，dspark-50，ARM64 Linux 7.0.0-1019-nvidia，Cloud Hypervisor 55.0、virtiofsd 1.10.0、guest runc 1.5.3。沿用 #152 的 release daemon `2b21449`。只更新工作负载 initramfs，解包对比仅多一个 rtc-pl031 模块。SHA-256 如下。

| 镜像 | SHA-256 |
| --- | --- |
| #158 | `85b3ce9450e79ecc06db4ff7ba347e23a2ec9eb122023462351a0295d308e5e8` |
| #170 | `282b45f0d3646408b48368b4339ea843d97a827c410fb9a5e2776213ff91cf18` |

沿用 [Session](../tests/vm_agent_loop_benchmark.py) 的 Node 22 镜像和 CRI socket。启动命令改为先输出 clock-marker 再休眠。旧版 ExecSync 返回 Unix 秒 0，宿主为 1798160870，ContainerStatus 和 stdout 日志均落在 1970 年。新版串口确认 rtc0 注册并设置系统时间。对三个独立 boot ID，在启动、等待 3 秒和重启 daemon 后分别读取时间。用宿主发起到接收时间区间向两端各放宽 2 秒，9/9 通过。各轮读数分别为 1798160849 → 1798160853 → 1798160853、1798160854 → 1798160858 → 1798160858、1798160859 → 1798160862 → 1798160863。重启未更换 boot ID。停止后核对创建、启动、退出时间有序且落在本轮宿主时间窗口内。首轮日志为 `2026-12-25T01:07:29.743251056Z stdout F clock-marker`。

[离线 VM](../tests/native_agent.py) 带 `--assets` 和 `--faults`，仅有回环接口，重启后时间前进，30.18 秒到期。并发任务、故障清理和重复停止删除通过。[直接启动检查](../guest/tests/boot.sh) 原先指定 x86 串口，在此节点两次无法握手。ARM64 改用 PL011 对应的 ttyAMA0，保留串口诊断。旧镜像握手成功后因 createdAt 仅为 345726720 ns 被回归断言拒绝，新镜像通过生命周期、日志和流式传输测试。打包实测模块路径，并模拟内建、缺失驱动和 x86 选择分支。缺失驱动时构建失败，普通探针打包通过。未做 x86 真机启动。

对照 [CRI 合约](CRI_VM_CONTRACT.md) 与 vendored proto，ContainerStatus 时间字段保持 v0.37.2 的 4/5/6。使用独立 socket 同时指定两个端点，未过滤 critest。此套件覆盖普通 CRI 回归，VM 时钟由上述专项验证。

| 驱动 | critest | 通过 | 失败 | 跳过 |
| --- | --- | ---: | ---: | ---: |
| libcontainer | v1.37.0 | 137 | 0 | 5 |
| exec | v1.37.0 | 137 | 0 | 5 |

## 152 并行准备 VM 网络和文件共享

2026-12-24，DGX Spark ARM64，Linux 7.0.0-1019-nvidia，Cloud Hypervisor 55.0，virtiofsd 1.10.0，guest runc 1.5.3。合入 #154 后的 Release `2b21449`，daemon SHA-256 为 `ce6ac9dacae442237d07ad8ab4ab33a16ac0fb20cd137b74ff7847c6bb5f2deb`。Linux 格式和严格 Clippy 通过，锁定测试 219 通过、0 失败、8 忽略，不重复计算子进程。沿用 #144 的隔离 test.slice 和两个端点共用测试 socket 的跑法，未过滤用例。未改变 CRI v0.37.2 协议。

| 驱动 | critest | 通过 | 失败 | 跳过 |
|---|---|---:|---:|---:|
| libcontainer | v1.37.0 | 137 | 0 | 5 |
| exec | v1.37.0 | 137 | 0 | 5 |

另行执行 vm_cri_workloads_test 和 vm_pod_lifecycle_test 的真实节点用例。两个 Pod 在 daemon 重启后保留原 IP，CNI DEL 失败可重试，重复停止与删除成功。无效 IPv6 DNS 保持 gRPC Unavailable，缺失或退出的 virtiofsd、启动失败的 VMM 均未留下归属记录或 systemd 服务。初版测试在拒绝 DNS 后立即强杀 daemon，导致后台就绪探测遗留一个共享服务和一个网络命名空间。按测试 ID 清场后改为 SIGTERM 等待探测回收，再验证归属记录、命名空间、租约和服务均已释放。连续复测两次和合入 #154 后再测均通过。性能构建 `07eaf77` 的两套完整 critest 也分别为 137 通过、0 失败、5 跳过。性能数据见[冷启动实测](VM_RUNTIME.md#cold-vm-launch)。

## 154 空闲页上报

2026-12-24，DGX Spark ARM64，Linux 7.0.0-1019-nvidia，Cloud Hypervisor v55.0，virtiofsd 1.10.0，guest runc 1.5.3。使用 `caf2fdf` 和 `495eb00` 的 VM 配置及启动修改，Release daemon SHA-256 为 `95e0662e1eeb1f17054cc55b80485377a6fc12dbf33108924f10ce2340c53a3b`。Linux fmt、严格 Clippy 和锁定测试通过，216 通过、0 失败、8 忽略，扣除嵌套清场测试。CRI v0.37.2 协议未改动。按 #144 的隔离节点方法同时指定两个端点，未过滤用例。

| 驱动 | critest | 通过 | 失败 | 跳过 |
|---|---|---:|---:|---:|
| libcontainer | v1.37.0 | 137 | 0 | 5 |
| exec | v1.37.0 | 137 | 0 | 5 |

全量 CRI 测试使用默认配置。另在 vm_cri_workloads_test 和 native_agent.py 的临时 VM 配置中设 `free_page_reporting = true`。验证活跃同伴、工作负载状态、重启后 boot ID 和预算不变，30 秒期限在 30.18 秒确认清场。六轮内存测试每轮结束时 CRI 清单和资源差异为空，daemon FD 从 11 回到 11。[内存与恢复数据](VM_RUNTIME.md#idle-vm-memory)

## 153 热调用和断线恢复

2026-12-24，DGX Spark ARM64，Linux 7.0.0-1019-nvidia，Cloud Hypervisor 55.0、virtiofsd 1.10.0、guest runc 1.5.3。Release `caf2fdf`，daemon SHA-256 为 `6c48309129b296dd81f78828f82c353d11d20c50e8da674823793f1792610a7c`。核对 CRI v0.37.2 和本地 proto，未改变接口。Linux 格式、严格 Clippy 和锁定测试通过，215 通过、0 失败、8 忽略，扣除嵌套清场测试。按 #144 的 test.slice 和双端点同一测试 socket 运行未过滤的 critest。设置 LC_ALL=C，避免 IPC 测试把本地化的 ipcmk 输出当作 ID。

| 驱动 | critest | 通过 | 失败 | 跳过 |
|---|---|---:|---:|---:|
| libcontainer | v1.37.0 | 137 | 0 | 5 |
| exec | v1.37.0 | 137 | 0 | 5 |

另行运行真实 vm_cri_workloads_test。验证非零退出码和双输出流、超时和取消后的延迟写入被阻断、断线时拒绝执行且同 Pod 其他容器不受影响。初次重连测试因缓存 Unknown 返回 NotFound，修正后无需轮询，重连后的第一条命令返回字节 0x00、0xff。daemon 重启及清场通过。[吞吐与 CPU 数据](VM_AGENT_LOOP.md#hot-execsync)

## 148 跨期限恢复和清场重试

2026-12-24，DGX Spark ARM64，内核 7.0.0-1019-nvidia、Cloud Hypervisor v55.0、virtiofsd 1.10.0、guest runc 1.5.3、crictl 1.37.0。运行时代码 `3c18989`，仅补充固定原因的拒绝日志和到期时间，沿用 #144 的持久化、隔离和 CRI 行为。在同一节点执行 [native_agent.py](../tests/native_agent.py) 的 `--driver libcontainer --faults`，第二次增加 `--assets "$ASSETS"`。需支持 HTTP/2 的 curl。测试仅用于隔离的临时 systemd 服务，省略 `--faults` 可关闭故障注入。

| 后端 | 任务期限 | 中途重启后从启动请求到清场 | 跨期限重启到就绪 | 从名义期限到确认清场 | 就绪到确认清场 |
|---|---:|---:|---:|---:|---:|
| 原生 OCI | 12 s | 12.15 s | 6.293 s | 3.298 s | 4 ms |
| Pod VM | 30 s | 30.10 s | 6.975 s | 3.979 s | 3 ms |

跨期限场景仅延迟下一次激活 6 秒。名义期限从客户端发起请求算起，包含准入时间。就绪后第一次查询已为空，表中为确认延迟上界。中途重启保留 boot ID 和工作区内容，竞争写入被拒绝。模拟 guest 丢失时对本次 Pod 的 VMM 发 SIGKILL，并用未登记的文件阻断最终目录删除，观察到同一 Pod 的清场重试且文件未被误删。移除障碍后自动完成清理，重新打开工作区读回原值。按 Pod ID 关联准入、拒绝、到期、重试、移除，日志未包含私有环境标记。最终核验 CRI 清单、进程、挂载、命名空间、VM 服务与记录为空。

首轮 `crictl rmp` 在已删除对象上预查状态即返回 NotFound。改为直接向同一 CRI socket 各重放两次 StopPodSandbox 和 RemovePodSandbox，均返回 gRPC OK。旧 Pod 记录不含过期字段时仍可读取。此次为专项故障测试，全量 CRI 行为基线仍见 #144。

## 144 离线限时会话

2026-12-23，DGX Spark ARM64，Linux `7.0.0-1019-nvidia`，Cloud Hypervisor v55.0、virtiofsd 1.10.0、guest runc 1.5.3。运行时代码 `6997243`，Release daemon SHA-256 为 `c2e266e73504577e14c3ed52ffa2fb182b015bf8560228e1e9de1488d0cac157`。按 Linux CI 的 Rust 1.90.0 用隔离命名空间运行 [test-linux.sh](../scripts/test-linux.sh)，格式和严格 Clippy 通过，Rust 214 通过、0 失败、8 忽略，不重复计算清场测试的子进程。Release 用 Rust 1.100.1 构建。核对 CRI v0.37.2 后仍仅有[两项既有 Image 扩展](CRI_VM_CONTRACT.md)。

[专项测试](../tests/native_agent.py) 使用同一缓存的 BusyBox 1.29-2 ARM64 manifest。三对交替启动到首次读取 boot ID 的原始毫秒数按各路径内的时间顺序记录。普通会话有网络且资源配置不同，以下差值不能单独归因于策略开销。

| 后端 | 普通会话 ms | 离线限时 ms | 到期清场 s |
|---|---|---|---:|
| 原生 OCI | 145.78 / 131.23 / 138.93 | 106.26 / 112.77 / 126.00 | 12.13 |
| Pod VM | 1058.08 / 905.29 / 1020.51 | 848.44 / 892.51 / 909.26 | 30.26 |

两条路径均拒绝缺签、错签、端口与限额覆盖。仅有回环接口，无法连接对照组可达的宿主监听端口。根只读、工作区可写，daemon 重启后 boot ID 与工作区标记保留，按原期限清场。VM 的工具限制为 0.5 CPU 和 96 MiB，独立 guest 的 VMM cgroup 实测为 0.5 CPU 和 288 MiB。kubelet v1.37.2 在临时目录以静态 Pod 启动普通 OCI 工作负载，经 CRI ExecSync 读取 `kubelet-ok` 后清场。此项使用独立挂载命名空间和内核参数副本，未接入集群。

**完整 CRI 回归**　[节点脚本](../scripts/verify_cri_node.py) 使用 crictl 与 critest v1.37.0、seed 41、ARM64 固定清单的 89 个校验对象、NRI 和用户映射。两端点均指向该轮临时 daemon 的同一 socket，未过滤用例。测试单元在短时间内主动重启多次，第一次触发 systemd 启动速率限制，在进入套件前中断。将该临时单元的 StartLimitBurst 设为 12 后，Pod、IPC、重启专项均通过。

| 驱动及环境 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| libcontainer，宿主默认 swap | 136 | 1 | 5 |
| libcontainer，测试 slice 禁止 swap | 137 | 0 | 5 |
| 外部 runc 1.3.6，测试 slice 禁止 swap | 137 | 0 | 5 |

默认环境下 OOM 用例的 15 MiB 容器有约 20 MiB 换出，60 秒内未触发 OOM。仅给测试使用的 `test.slice` 临时设置 `MemorySwapMax=0` 后重跑，libcontainer 仅该用例状态改变。两驱动最终 142 项状态逐项相同，5 项为可选基准。清场检查通过，临时配置已撤销，宿主 swap 保持启用。此结果不保证允许换出时该 OOM 用例通过。

## NT-17 GB10 实卡验收

2026-12-15，运行时 `aceb514`，验收脚本 `6da04a4`。主线 `26209cc` 在 NVIDIA Container Toolkit 1.17.8 生成的 CDI 0.5.0 文件上报告 `cdi.specs`，隔离环境中仅在副本里改为 0.7.0 可通过。新版在未改动的文件上通过 doctor 和实际注入。0.5.0、0.6.0 仍拒绝附加组，所有版本保留路径及钩子校验。

**pro6000 回归**　两台 x86_64 隔离 VM，Linux 6.8.0-149-generic。Linux 格式和严格 Clippy 通过，Rust 214 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，未过滤，两个端点用同一测试 socket。142 项状态与 NT-09 操作锁复验逐项相同，跳过 5 项可选基准。两个驱动的混合版本 CDI、错误回滚和 kubelet 测试插件调度均通过。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

**dspark-53 实卡专项**　ARM64，Linux 7.0.0-1027-nvidia，GB10，驱动 580.196.07，CUDA 13.0，crictl v1.37.0，k3s v1.37.2+k3s1，kubelet v1.37.2。使用 [Linux 包构建](https://github.com/nautilus-runtime/nautilus/actions/runs/49439906599) 的 ARM64 daemon，SHA-256 为 `55468a85994ef74e0cc33b63d6663bc793ce6f278b59947c6409e6ecb2ed9308`。临时 Docker 节点只分配 GPU 0，网络和 cgroup 私有，开启嵌套运行时需要的能力，外层放宽 seccomp 与 AppArmor。用空的本地 kmsg 和三项 sysctl 的临时副本隔离 kubelet，不验证宿主 OOM 上报或内核调优。原始 CDI 文件只读挂入，SHA-256 为 `c492cf9044a31ddd8e501083ed83ab946a33e3f6a0150d78202a0420cccb5b70`，仅允许 `/usr/bin/nvidia-cdi-hook`。

[实卡用例](../tests/native_gpu.py) 用[离线镜像](../tests/fixtures/cuda/README.md)在真实 CUDA 设备上执行最近邻分类。前 1400 条作为参考集，其余 397 条逐条与 CPU 对照。未分配的同 Pod 容器看不到 GPU 或驱动工具，创建同设备号的节点后仍无法打开。未知设备名请求失败且无残留目录。[测试插件](../tests/fixtures/cdi-plugin/main.go)发布一个 `nvidia.com/gpu`，首个 Pod 占用时第二个因该资源不足无法调度，删除首个后第二个获得设备。

| 驱动 | 直接 CRI、首个及再次分配的 Pod | 每次与 CPU 相同 | 每次分类正确 |
|---|---|---:|---:|
| 默认 libcontainer | 3 次通过 | 397 / 397 | 381 / 397 |
| 外部 runc v1.3.6 | 3 次通过 | 397 / 397 | 381 / 397 |

初次清场发现 kubelet 根目录自绑定仍在。测试脚本现在先验证下层挂载为空，再卸载本次新建的根挂载。两种驱动均从头复验通过，CRI、runc、Pod 挂载及临时服务已清场。移除临时节点后无 GPU 计算进程，宿主 CDI 文件摘要未变。实卡专项未覆盖 NVIDIA 生产插件、6.8 实卡或 VM 直通。

## NT-09 VM 操作锁复验

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，Cloud Hypervisor v54.1、virtiofsd 1.11.1 和旧版 guest41。被测代码 `0229f12`。Linux 格式与严格 Clippy 通过，串行测试 213 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41。运行时与镜像端点共用同一测试 socket。完整未过滤回归的 142 项状态与 NT-22 逐项相同，跳过的是 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[首轮长稳](SOAK.md#持续试验)出现 `VM operation in progress`。用旧版复现持有多余描述符时状态查询返回 WouldBlock。新版验证已完成操作主动解锁，取消提交仍阻塞其他操作至最后一份描述符关闭。两台节点均通过权限、故障恢复、IPC、重启及清场专项。

在同一节点运行 [lease-handoff](../tests/vm_devices.py)，NT-22 二进制在 RunPodSandbox 返回同一报错，回滚后无挂载、VM 或网络记录残留。新版在两台节点均通过额外描述符仍打开时的启动验收，并核对容器身份、重启和资源清场。故障注入复现了可导致该报错的机制，首轮长稳没有记录当时持有描述符的进程。

## 2026-12-15 Linux Pod VM RuntimeDefault 验证

在 pro6000 的隔离 x86_64 Linux `6.8.0-149-generic` 节点使用 Cloud Hypervisor v54.1、virtiofsd 1.11.1、guest runc 1.5.3 和 crictl v1.37.0。候选 guest initramfs 使用 `0a15bfa` 的 agent 和既有 guest 内核配套模块。保留原有 profile 的字节。guest agent 的 13 项 Go 测试全部通过。

通过 CRI 对照容器级 RuntimeDefault 和 Unconfined。RuntimeDefault 的 init、ExecSync 在 daemon 重启前后都报告 `Seccomp: 2` 及非零过滤器，Unconfined 报告 `Seccomp: 0`。Localhost 配置和向旧 guest 明确请求 RuntimeDefault 均返回错误。VM 临时资源全部回收。

候选 `0a15bfa` 的 libcontainer 和外部 runc 均使用同一隔离 Unix socket 作为 runtime 和 image endpoint，分别运行完整未过滤的 `critest v1.37.0`。两个驱动均为 **137 通过、0 失败、5 跳过**，并通过原生 Pod、IPC 及 daemon 重启回归。后续更改仅涉及 Rust 格式、测试输出解析和文档。

## NT-22 验证

2026-12-15，在隔离 Linux `6.8.0-149-generic` 节点，以 `38439c2` 的 Release daemon 和 Cloud Hypervisor v54.1 复验。启用 guest Pod 总预算后，经 CRI 从 1 CPU / 384 MiB 改为 500m / 192 MiB，重复提交，再改为 750m / 256 MiB。持久化预算与 guest 报告一致。超出启动容量的 CPU 请求返回 FailedPrecondition，原预算完整保留。结合快照失败、原 VMM 恢复及 daemon 重启复查仍为 750m / 256 MiB。旧 guest 明确拒绝启用 Pod 预算。两条路径都完成清场。正式验收依赖 NT-09。


2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，测试 `6ca41ad`。Linux 格式与严格 Clippy 通过，串行测试 211 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与 NT-21 逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

Cloud Hypervisor v54.1，virtiofsd 1.11.1，guest 内核 5.15.0-208-generic。Go vet 通过，交叉构建后在 Linux 执行 agent 测试通过。新工作负载 initramfs SHA-256 为 `3d7099a184cb314867183099e255a14f83e270083f89016e9ab7d852813743a6`。在 [双 Pod CRI 工作负载测试](../tests/vm_cri_workloads_test.rs) 的既有环境中添加 `NAUTILUS_TEST_POD_LIMITS=1`，使用新 guest。另一台节点不添加此变量并使用 #41 的旧 guest，两套都通过 CRI、SPDY、异常重启与清场。

- Pod 从 1 核、384 MiB 降到 500m、192 MiB，重复后调至 750m、256 MiB。超出 CPU、内存启动容量及带 16 MiB tmpfs 占用的 250m、8 MiB 请求都被拒绝。最后一次在 guest 写 CPU 后回滚。每次对照持久化配置与 guest 内核控制项，两个容器自身的配置不变。杀死 daemon 后仅将测试数据库改回 500m、192 MiB，重启接管后两处均为 750m、256 MiB。
- [设备对照试验](../tests/vm_devices.py) 在隔离节点指定 `--daemon`、`--cache` 和包含旧 guest41.cpio.gz、vmlinux、cloud-hypervisor-static、virtiofsd 的 `--assets`，分别运行五种 `--mode`。old-agent 模式明确拒绝新选项，后台就绪探针结束后清场。早期测试在探针执行时检查命名空间，随后把常驻锁文件也计入残留，修正后两类资源分别核对。
- acpi、virtio-mem、balloon 三种模式使用独立启动包装程序。VMM 报告 1 → 2 vCPU，guest 一秒后仍只有 1 个在线。ACPI 增加 128 MiB 后 MemTotal 从 335544 到 466616 KiB，缩回并等待一秒后未回落。virtio-mem 等待两秒后仍为 335544 KiB。balloon 回收 64 MiB 后为 270008 KiB，释放后回到 335544 KiB。每轮检查恢复后的工作负载身份、重启接管及清场。此处直接调用 VMM 的结果只用于比较设备方案。[暂停及快照评估](VM_RUNTIME.md#nt-24-同节点暂停与迁移评估) 也使用同一脚本和旧 guest。

## NT-21 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，测试 `a8213a4`。Linux 格式与严格 Clippy 通过，串行测试 210 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与 NT-20 逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

使用 [Go 测试插件](../tests/fixtures/nri-plugin/main.go) 的 NRI v0.12.2 与 ttrpc v1.2.7，在两个节点运行 [NRI 专项](../tests/native_nri.py)。旧版拒绝创建后残留内部输出目录，首轮实现还发现外部 runc 在启动时未刷新准备好的 OCI 配置，且原有热更新路径仅接受 libcontainer。修复后验证如下。

- 拒绝、掉线、非法周期、重复字段声明均不发布容器，不遗留输出目录。两插件按顺序组合 96 MiB 与半核，启动前 CRI 状态和启动后实际 cgroup 均一致。
- 非法参数、4 KiB 内存并改 CPU、重复 ID 均被拒绝且 CPU 与内存不变。主动扩至 128 MiB，重连同步相同。拒绝一次 64 MiB CRI 请求，再将 113 MiB 请求调整为 112 MiB，核对提交后回调、CRI 状态及实际 cgroup。主动调回 128 MiB，驱逐触发停止回调，状态退出且重复驱逐成功。停止或删除后更新失败。
- [Agent 专项](../tests/native_agent.py) 增加 `--plugin`，验证固定限额不可改写及不可驱逐。重启后两轮按期限清场，分别耗时 12.12 秒和 12.18 秒。两节点完整回归后均通过挂载、进程和命名空间清场检查。

在隔离节点执行，可从 `tests/fixtures/nri-plugin` 运行 `go build -o /root/nt/nri-plugin .`，两个专项使用同一插件路径。按[节点回归脚本](../scripts/verify_cri_node.py)准备 daemon、镜像缓存及样例配置。测试范围和未支持的回调见[架构说明](ARCHITECTURE.md#可选-nri-生命周期插件)。

## NT-20 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，测试 `31f78b9`。Linux 格式与严格 Clippy 通过，串行测试 208 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与NT-19逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[Agent 会话专项](../tests/native_agent.py) 在旧版确认缺少 --agent。新版用独立 P-256 密钥签署平台 manifest，拒绝标签、错误密钥、缺工作区、资源覆盖和端口发布。节点删除测试 bridge 插件后仍能启动无外网会话。只有 lo、路由表为空，宿主本地可连接的测试端口在容器中无法连接。验证根目录不可写、工作区可写、NoNewPrivs 为 1、CapEff 为 0。读取 cgroup 确认 memory.max 为 100663296 字节，cpu.max 为 50000 100000，CRI 调整请求被拒绝。

早期脚本在重启后未等 socket 就绪就删除了运行目录。按测试容器 ID 确认并清理两台节点对应的进程、命名空间、挂载和外部 runc 记录。修正后按 CRI Version 恢复再继续，异常保留状态目录。最终 libcontainer 和外部 runc 从提交 12 秒会话到清场分别用时 12.29 和 12.34 秒，含中途重启 daemon。自然退出也触发清理，工作区能在新会话中复用。审计日志覆盖准入、拒绝、到期和删除，没有环境变量测试标记。两台节点随后通过完整 CRI 与清场验证。

## NT-19 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，Cloud Hypervisor v54.1 和 virtiofsd 1.11.1，测试 `4129d3b`。Linux 格式与严格 Clippy 通过，串行测试 207 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与NT-17逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[工作区专项](../tests/native_workspace.py) 在旧版确认无 workspace 命令。新版本在两台节点用同一套 CLI 和真实 CRI 验证。两个并发申请只有一个成功。持续写入时快照、克隆和删除均失败，daemon 重启后仍能读取并阻止第二次分配。移除容器后执行离线克隆和导出，损坏归档不发布，同名文件和工作区不覆盖。真实 Pod VM 修改克隆，原件与恢复件在独立 OCI 容器中保持原值。VM 移除后另一 OCI 容器读到克隆的新值。重复删除后目录为空，挂载、命名空间、运行时实例和日志托管进程清场通过。两台节点也重跑了[离线镜像专项](../tests/native_image_transfer.py)，覆盖两类传输共用的分块读写。

## NT-17 原生 CDI 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，测试 `e2e7be8`。Linux 格式与严格 Clippy 通过，串行测试 205 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与NT-16逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[原生专项](../tests/native_cdi.py) 在旧版双驱动上复现未找到的设备仍创建成功。新版两种驱动均验证 JSON/YAML 选择、公共环境被设备值覆盖、附加组、只读标记文件、允许的钩子只执行一次。用 /dev/fuse 和 /dev/loop-control 实测已分配的设备可打开，未分配的同号设备即使创建节点也无法打开。未申请的容器同样受限。缺失、重复或冲突的名称、损坏或可写的规范、未知钩子以及设备号不匹配均拒绝，未残留容器目录。

[kubelet 调度专项](../tests/kubelet_cdi_acceptance.py) 使用 k3s v1.37.2+k3s1 控制面、kubelet v1.37.2 和[测试设备插件](../tests/fixtures/cdi-plugin/main.go)。第一个 Pod 请求唯一资源并在容器内打开设备。第二个 Pod 等待调度且原因为该资源不足。释放后第二个 Pod 就绪。两台节点均通过。初次测试过早停止 kubelet，手动卸载遗留的测试投射卷。调整测试生命周期后重跑，验证无容器、命名空间、运行时记录、测试卷或 kubelet 挂载残留。

另在 pro6000 宿主 5.15 内核只读运行 `--doctor`。NVIDIA Toolkit 1.20.0 生成的 /run/cdi/nvidia.yaml 在允许 nvidia-cdi-hook 后通过 CDI 子检查，禁止钩子时出现 `cdi.specs`。样例配置的 CNI 目录在两种情况下均未通过检查。未使用宿主 GPU。两台 6.8 节点没有 NVIDIA 设备，本轮未测试真实 GPU，后续实测见 [GB10 验收](#nt-17-gb10-实卡验收)。

## NT-16 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，Cloud Hypervisor v54.1 和 virtiofsd 1.11.1，测试 `6081275`。Linux 格式与严格 Clippy 通过，串行测试 203 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与NT-15逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[离线诊断专项](../tests/native_doctor.py) 在两台节点验证生效驱动和 socket 覆盖，区分配置错误、缺少 host-local 和缺少 VM 配置，检查非法 TOML、代理和采集地址中的凭据标记未输出。两种命令均未启动服务、执行插件或改写测试目录内文件。

## NT-15 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，Cloud Hypervisor v54.1 和 virtiofsd 1.11.1，测试 `281c47a`。Linux 格式与严格 Clippy 通过，串行测试 202 通过、0 失败、8 忽略。systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与探针停机修复后逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[指标与调用链专项](../tests/native_metrics.py) 分别以 `--trace 1.0` 和 `--trace 0.0` 运行。旧版未导出。新版两种驱动均通过[本地 OTLP/HTTP 接收器](../tests/trace_collector.py) 核对请求格式、ID、时间、13 次拉取中 12 次失败、拉取与解析的父子关系，以及真实 OCI 和 Pod VM 沙箱请求与网络、VM 启动的关联。导出内容未出现私有标签、镜像名、Pod ID 或工作路径。零采样没有消息。关闭接收器后 20 次 CRI Version 在 5 秒内完成，清场通过。此处使用测试接收器，未验证第三方平台的索引与展示。

## NT-08 追加验证 VM 探针停机

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，Cloud Hypervisor v54.1 和 virtiofsd 1.11.1，测试 `ac193da`。Linux 格式与严格 Clippy 通过，串行测试 200 通过、0 失败、8 忽略。

[停机试验](../tests/vm_probe_shutdown.py) 在 CNI ADD 中引入 1 秒延迟，确认 CRI Version 可用时向 daemon 发送 SIGTERM。修改前两个驱动均留下一处挂载，重启会回收。修改后每个驱动重复两次，重启前挂载均已释放，重启后 CRI Status 的 VM handler 再次就绪，清场通过。另复跑 NT-14 指标和真实 VM 专项。8 秒上限之外仍依赖重启恢复，未注入永久卡死的插件。

systemd、cgroup v2、NRI 和用户映射，crictl 和 critest v1.37.0，seed 41，同一 socket 两个端点，完整未过滤。与 NT-14 逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

## NT-14 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，systemd、cgroup v2、NRI 和用户映射。测试 `3f031ba`，Linux 格式与严格 Clippy 通过，串行测试 200 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，镜像与运行时共用同一 socket。完整未过滤回归与 NT-13 逐项一致，跳过 5 个可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[指标专项](../tests/native_metrics.py) 在回环地址抓取。两台节点均使用 Cloud Hypervisor v54.1 和 virtiofsd 1.11.1，分别通过 CRI 创建、查询、停止并删除真实 OCI 和 VM 沙箱。确认 2 次 RunPodSandbox 成功，12 个随机不存在的私有标签对应同一组失败计数，网络、存储、VM 操作统计存在。20 组直方图标签中不含 Pod ID、镜像名、私有标签或临时目录。资源清场通过。旧构建未提供监听端点，测试中提前停止 daemon 时发现 VM 就绪探针尚未结束，另做停机回归。

## NT-13 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，systemd、cgroup v2、NRI 和用户映射。测试 `6098a2f`，Linux 格式与严格 Clippy 通过，串行测试 198 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，镜像与运行时共用同一 socket。完整未过滤回归与 NT-12 逐项一致，跳过 5 个可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

旧版 CLI 无 image-usage。[内容回收专项](../tests/native_content_gc.py) 加 `--client` 在两台节点比较预览前后的路径、inode、长度、修改时间与分配块数，确认未改变镜像文件。多标签只解绑时可回收量为 0。两个独立镜像共享 729088 字节的层时，删除一个预估与实际释放均为 20480 字节。仅剩独占镜像时两者均为 745472 字节。工作负载及镜像卷持有引用时保留内容。并发拉取、故障后重启重试和最终清场通过。对账只计镜像目录的普通文件分配块，快照、容器写层和目录元数据另计。

## NT-12 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，systemd、cgroup v2、NRI 和用户映射。测试 `ea591c4`，Linux 格式与严格 Clippy 通过，串行测试 198 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，镜像与运行时共用同一 socket。默认关闭验签的完整未过滤回归与 NT-11 逐项一致，跳过 5 个可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[启用策略的专项](../tests/native_image_verification.py) 在旧版确认未签名镜像仍可拉取。新版两种驱动都拒绝缺签、篡改、错误仓库、错误平台摘要及非信任密钥，启动时隔离失效的待提交记录。通过 CRI 拉取已签镜像，导出后更换公钥并关闭测试 Registry，旧签名及未获授权的离线改名被拒绝。新签名通过导入和按摘要拉取。同长度篡改缓存层被拒绝，撤销签名后缓存启动也被拒绝，恢复后执行得到 `verified-ok` 并清场。另复跑 NT-10 和 NT-11 的专项。验签样本由 OpenSSL 独立生成，覆盖 P-256 分离签名格式，未使用外部 Sigstore 服务。

## NT-11 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，systemd、cgroup v2、NRI 和用户映射。测试 `946cd69`，Linux 格式与严格 Clippy 通过，串行测试 196 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，镜像与运行时共用同一 socket，完整未过滤。两种驱动的 142 个结果逐项与 NT-10 一致，跳过 5 个可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[离线传输专项](../tests/native_image_transfer.py) 在旧版 CLI 复现缺少 save。新版在两台节点导出固定 BusyBox 的平台清单，核对归档摘要和同名文件保护，移除原镜像，关闭独立测试 Registry 并检查层目录为空。分别篡改清单、配置和层，三次导入均失败，未发布镜像或层。正常归档改名导入两次，镜像 ID 不变，层文件的 inode 和修改时间一致。断网运行容器输出 `offline-ok`，清场通过。另有 Rust 测试覆盖重复路径、截断、链接及内容长度错误。实机专项覆盖 amd64。

## NT-10 验证

2026-12-15，pro6000 两台隔离 VM，Linux 6.8.0-149-generic，systemd、cgroup v2、NRI 和用户映射。测试 `40306b4`，Linux 格式与严格 Clippy 通过，串行测试 193 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，镜像与运行时共用同一 socket，完整未过滤。两种驱动的 142 个结果逐项与 NT-07 一致，跳过 5 个可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

另跑 [Registry 专项](../tests/native_registry_hosts.py)。旧版无法使用配置的 HTTPS 路由。新版在两个驱动通过 503 回退、按能力分流、下载缓存凭据隔离、私有 CA 隔离、拒绝不受信令牌服务及清单摘要不符等检查。完整回归另用本地固定摘要镜像，覆盖原有单前缀模式、Pod 权限和网络故障、IPC、强制重启及清场。

## NT-07 验证

2026-12-14 在 pro6000 两台隔离 VM 测试 `047bb81`。Linux `6.8.0-149-generic`，systemd、cgroup v2、NRI 和用户映射。Linux 格式与严格 Clippy 通过，串行测试 189 通过、0 失败、8 忽略。crictl 和 critest v1.37.0，seed 41，每台节点两个端点共用同一 socket，完整未过滤。两种驱动的全部用例与 NT-08 逐项一致，跳过 5 项可选基准。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

[重启专项](../tests/native_restart_acceptance.py) 在旧版无托管进程时无法在重启后 Attach。默认驱动返回 FailedPrecondition。升级验证从支持同一托管协议的中间构建 `28282f551969bb8fae733e30198783f4bbfb42a50061752d0b32ebb77052c888` 更换为 `ff893b5b0036a12c118948ccabc15ce35e3cd61dd841e1b3e6de26174fc8f3d1`，核对新进程可执行文件。替换后通过管道重新 Attach，另一轮强制终止 daemon 后通过 PTY 重新 Attach，确认终端尺寸 27×93、输入回显、每条日志仅出现一次及退出码 37。暂停 daemon 后，init 继续输出 4096 行并退出。强制终止并重启 daemon 后，日志顺序完整、退出码为 43。两台 VM 的 CRI 对象、命名空间、挂载、运行时、子进程及托管进程清场检查通过。

外部驱动在普通 rootfs 上另行运行 [CRIU 4.3.1 双容器检查点](../tests/native_pod_checkpoint_acceptance.py)。首版未传递 overlay 开关，恢复被拒绝。修正后验证冻结、故障及超时回滚、断开恢复、归档完整性、独立启动和清场。

### 原生 OCI 托管成本

[驻留采样](../tests/native_supervisor_cost.py) 在同一台各 4 vCPU、6 GiB 的测试 VM 上分别启动旧版和新版 release。旧版摘要 `8a72faaaeeb8706b7a1791bd779167dcd2522bbe88e44c65cdcd93edfd7fbd6a`，新版 `c45872b72cdf30b2f2280701b4fbded4934546bce14c754d96200c858370d9c6`。同一 Pod 中运行 BusyBox sleep，等待 1 秒后读取三次 PSS 取中位数。只统计 daemon 和托管进程。

| 驱动 | 旧版 1 / 16 个容器 PSS KiB | 新版 1 / 16 个容器 PSS KiB | 16 个容器时旧版 / 新版总线程 |
|---|---:|---:|---:|
| libcontainer | 25814 / 33917 | 33328 / 59853 | 64 / 96 |
| 外部 runc | 28816 / 36637 | 30443 / 62246 | 64 / 96 |

16 个容器的 PSS 总差额分别约为 25.3 和 25.0 MiB，多 16 个托管进程和 32 个线程。删除后托管进程归零。单次小规模对照仅用于取舍，密度上限与长时间增长由 NT-09 另测。

## NT-08 验证

2026-12-14 在 pro6000 的两台 Linux `6.8.0-149-generic` 隔离 VM 上运行 [节点回归脚本](../scripts/verify_cri_node.py)，代码 `dc72054`，daemon 摘要与 NT-06 相同。使用 systemd、cgroup v2、crictl 与 critest v1.37.0，开启 NRI 和用户映射。每轮从 88 个校验过的对象启动本地仓库，两个端点共用本轮 socket。未过滤，seed 41。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

与 NT-06 的 Ginkgo 报告按层级、用例名及源码位置逐项一致。5 项跳过均为可选基准。两个节点均通过混合特权、CNI 故障与恢复、IPC 和用户映射重启专项。清场检查覆盖 CRI 对象、运行时条目、命名空间、测试目录挂载和 daemon 子进程。首轮 libcontainer 的用户映射受测试目录 0700 限制，改为 0711 后通过。

[Linux Rust 检查](../scripts/test-linux.sh) 在 pro6000 构建机连续三轮通过。每轮格式、严格 Clippy 通过，串行测试 186 通过、0 失败、8 忽略。测试程序没有外网路由。镜像和容器生命周期测试使用内置 OCI 仓库，检查 HTTP 下载、摘要、解包、状态和删除。[复验步骤](../scripts/README.md#linux-回归检查)。

## NT-06 验证

2026-12-14 在 pro6000 的两台隔离 VM 上验证 `401d207`，daemon SHA-256 为 `6c9af42564e8f5e51e27d0db920dda343b9ab89ae5f68cbe8043912fe19edb0e`。Linux `6.8.0-149-generic`、systemd、cgroup v2。沿用 NT-05 的 NRI、用户映射、固定镜像配置。每台 VM 在同一隔离 socket 上运行两个端点，critest v1.37.0，seed 41，全量未过滤。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

两套报告与 NT-05 逐项一致，5 项跳过均为可选基准，结束时无残留 daemon 子进程。Linux 格式与严格 Clippy 通过。第一次串行 Rust 测试中容器准备遇到 Docker Hub 未授权，原代码重跑完整套件 186 通过、0 失败、8 忽略。

[内容回收专项](../tests/native_content_gc.py) 使用 crictl v1.37.0、无镜像重写的测试 daemon 和本地临时 Registry。旧版 `cfb7a8c` 在两个驱动上均未清理最后一个标签删除后的清单。修复后验证多标签、共享层、暂停中的新拉取、运行中容器与镜像卷。损坏清单时保留待办，修复后重启 daemon，两个节点的 ImageFsInfo 均减少 757760 字节。重复删除成功。单元测试另行模拟删除独占层及部分清单后中断、重新拉取取消回收，以及未知文件保留。本轮未模拟物理断电。

## NT-05 验证

2026-12-14 在 pro6000 的两台隔离 VM 上验证 `cfb7a8c`，daemon SHA-256 为 `2b56763973339b62879161697ea31284ea047f15ca4215603526245e9a5b163b`。Linux `6.8.0-149-generic`，systemd、cgroup v2。沿用 NT-04 的镜像、NRI 和用户映射配置。critest v1.37.0 未过滤，seed 41，两端点共用每台机器的独立 socket。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

两份 Ginkgo 报告与 NT-04 各条目一致，跳过 5 项可选基准，结束时 daemon 均无残留子进程。Linux 格式与严格 Clippy 通过，串行测试 184 通过、0 失败、8 忽略。

[ImageFsInfo 专项](../tests/native_image_fs.py) 使用 crictl v1.37.0 和固定 BusyBox 镜像，在共享设备和容器目录单独挂载 tmpfs 两种布局下，逐项核对独立的 lstat 结果。测试包含 64 MiB 稀疏文件、硬链接、指向目录外的符号链接和快照固定链接。两个驱动得到相同结果。

| 场景 | 已分配字节 | inode |
|---|---:|---:|
| 旧版 `347e58c` 同盘 CRI 报告 | 137161930 | 0 |
| 修复后同盘镜像与快照 | 4251648 | 41 |
| 分盘镜像缓存 | 2977792 | 12 |
| 分盘不可变快照 | 1183744 | 29 |
| 分盘容器目录独占部分 | 8192 | 2 |

运行期间移开镜像目录，两个计数均返回缺失值，移回后无需重启即恢复原值。测试结束已卸载临时文件系统。

## NT-04 验证

2026-12-14 在 pro6000 的两台隔离 VM 上验证 `347e58c`，daemon SHA-256 为 `0f588270bdc4e61937375f5a89cdfc1b70a36c0744aa914a03ffd55b06830adc`。Linux `6.8.0-149-generic`、systemd、cgroup v2，沿用 NT-02 的固定镜像、NRI 和用户映射配置。critest v1.37.0 全量未过滤，seed 41，每台机器的两个端点共用本机独立 socket。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

两份报告的所有条目与 NT-02 一致，跳过 5 项可选基准。两个 daemon 均无残留子进程。Linux 格式与严格 Clippy 通过。第一次串行 Rust 测试中 Docker Hub 的 alpine 清单请求返回未授权，原代码重跑完整套件 182 通过、0 失败、8 忽略。

[配置核对表](CONFIGURATION.md) 逐节列出了实际执行范围。[资源限制专项](../tests/native_limits_acceptance.py) 使用 crictl v1.37.0，两个驱动均通过以下检查。

- 单镜像上限设为 728781 字节。相同大小的 BusyBox 拉取成功，6 个并发超额 nginx 拉取均返回 ResourceExhausted，镜像索引和缓存文件集合未变化。直接创建超额镜像容器失败且未遗留 bundle。
- 设置 2 个容器名额。6 个不同 Pod 并发创建，2 个成功，4 个超额。重启 daemon 后仍拒绝创建，停止其中一个仍占用名额。删除后恰好可再创建 1 个。清理后 Pod 和容器列表均为空。

## NT-02 验证

2026-12-14 在 pro6000 的两台隔离 VM 上验证 `919fdbb`，daemon SHA-256 为 `83189248b966348cb961338024a31246aadf25846a1e13b5583c027e639db1f1`。Linux `6.8.0-149-generic`，systemd、cgroup v2。沿用 NT-01 的配置和固定镜像，critest v1.37.0 全量未过滤，seed 41，运行时及镜像共用该节点的隔离 socket。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

与 NT-01 的 Ginkgo 结果逐项一致，5 项为可选基准测试。两个 daemon 测试结束时均无残留子进程。Linux 格式检查、严格 Clippy 通过，Rust 串行测试 179 通过、0 失败、8 忽略。

- [IPC 专项](../tests/native_ipc_acceptance.py) 在两个驱动上以 crictl v1.37.0 验证同 Pod 共享 IPC inode、SysV 段可见性和 `/dev/shm` 读写，跨 Pod 与独立 IPC 隔离，hostIPC、挂载覆盖、映射 UID/GID、重启后增加成员及重复 Stop 清理。使用私有映射范围、一次性 systemd 单元和 `KillMode=process` 保留工作负载。
- [Pod 检查点](../tests/native_pod_checkpoint_acceptance.py) 在外部 runc、CRIU 4.3.1 和普通根文件系统通过。遗漏共享成员、有共享文件或有 SysV 内存段均拒绝捕获。第二次 dump 失败、超时、客户端断开时，源容器恢复运行。成功恢复的两个进程均加入目标 Pod 的 IPC 命名空间和 tmpfs，未复用源 Pod。未声明支持迁移已有共享对象。

## NT-01 和 NT-03 验证

2026-12-14 在 pro6000 的两台隔离 VM 验证 `058c2e1`。daemon SHA-256 为 `9bccad203c2673db2ee660207081af333d9935f1e79455c71c17c661cd27469b`。Linux `6.8.0-149-generic`，systemd、cgroup v2，沿用下节 NRI、用户映射和固定镜像配置。每台 VM 的运行时与镜像端点使用同一个独立 Unix socket。完整运行 critest v1.37.0，seed 41，无过滤。

| 驱动 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|
| 默认 libcontainer | 137 | 0 | 5 |
| 外部 runc v1.5.3 | 137 | 0 | 5 |

与 #115 的两份 Ginkgo 报告按用例名称和源码位置逐项比对，142 项状态完全相同。5 项为需另行开启的基准测试，本轮未重跑。两次结束时 daemon 均无残留子进程。

[专项脚本](../tests/native_pod_contract.py) 使用 crictl v1.37.0，仅操作一次性节点中的独立插件目录、配置和运行时链接。旧版 `8170bef` 在两种驱动上均复现普通容器继承特权、丢失 noNewPrivileges 及错误就绪报告。两种驱动修复后均通过混合 Pod、显式及省略特权申请、缺少 bridge 或 host-local、配置损坏、hostNetwork、外部运行时缺失和在线修复检查。结束时 Pod 和容器列表均为空。

Linux 格式检查与严格 Clippy 通过。串行 Rust 测试 179 通过、0 失败、8 忽略。忽略项需要独立环境，本轮未计为通过。

## 2026-12-14 原生 OCI 的 Pod 用户命名空间与 ID 映射挂载

运行时代码 `a49394b`，daemon SHA-256 为 `197becb81709f05cf9599d1bdff9040f5e88418250ddca6023c692f6adc7cdbe`。
pro6000 上两台隔离 x86_64 VM 均运行 `6.8.0-149-generic`，使用 systemd、cgroup v2、runc v1.5.3 和 #114 的摘要固定镜像。critest 与 crictl 均为 v1.37.0。
沿用下节 NRI 命令、seed 41 和每台节点共用的 CRI socket，另外启用 [Pod 用户命名空间](ARCHITECTURE.md#pod-用户命名空间)。上游测试固定要求节点 ID 1000 起的 100000 个 ID。仅在一次性隔离节点上设置 `userns_range = { start = 1000, length = 1048576 }`，普通节点应使用专门预留的 ID 池。

| 驱动 | 未过滤通过 | 失败 | 跳过 | 单独基准通过 | 基准失败 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 默认 libcontainer | 137 | 0 | 5 | 5 | 0 |
| 外部 runc | 137 | 0 | 5 | 5 | 0 |

按组名、用例名和源码位置对比两轮 JSON。相对 #114，仅 6 项 UserNamespaces 从跳过变为通过。使用 #113 所列参数在新 daemon 上单独运行 `--benchmark`，通过项与未过滤套件跳过的 5 项完全对应。两个驱动各覆盖 142 个不同用例。四次套件结束后 daemon 均无残留子进程。

另用 [双容器验收脚本](../tests/native_userns_acceptance.py) 检查真实挂载与进程。以 root 在独立节点上运行，指定的临时 systemd 单元须在重启时保留工作负载。此脚本主动重启该单元。

```sh
python3 tests/native_userns_acceptance.py --socket "$EP" --start 524288 \
  --image registry.k8s.io/e2e-test-images/busybox:1.29-2 --restart-unit "$UNIT"
```

两个驱动都验证了命名空间 inode、容器 UID/GID 0 与节点 524288 的对应关系，拒绝 ID 段重叠、容器请求冲突和卷映射不一致。Exec 与 ExecSync 均加入原命名空间。两个根文件系统隔离，共享卷可读写或只读，节点文件原有属主 42:53 不变。重启后再次 ExecSync，重复 Stop 后 Remove，确认进程与用户命名空间句柄均消失。

Linux 上 fmt、严格 Clippy 和串行 `cargo test --locked -- --test-threads=1` 通过，178 通过、0 失败、8 忽略。在 6.8 节点上以 root 另跑这 8 项，全部通过。覆盖存储 2 项和 VM 6 项，使用 Cloud Hypervisor v54.1、virtiofsd 1.11.1 及 #113 的 guest 测试镜像。

## 2026-12-14 原生 OCI 的 NRI 生命周期与准入

运行时代码 `e2bc252`，daemon SHA-256 为 `4acd1d42a7cd58fa06c1c2a68b824ffc4b6061dbbbd9c63aa10419d8b099bbd3`。
在 pro6000 的两台隔离 x86_64 VM 上使用 `6.8.0-149-generic`、systemd、cgroup v2、runc v1.5.3 和 #113 的摘要固定镜像。
按[架构说明](ARCHITECTURE.md#可选-nri-生命周期插件)启用 `[cri].nri_socket`，将其路径传给 NRI 参数，两个 CRI 端点共用同一 daemon socket。
使用 critest v1.37.0 自带的 NRI v0.12.2 插件，无用例过滤。

```sh
critest --runtime-endpoint="$EP" --image-endpoint="$EP" --nri-socket="$NRI" --ginkgo.seed=41
```

| 驱动 | 通过 | 失败 | 跳过 |
| --- | ---: | ---: | ---: |
| 默认 libcontainer | 131 | 0 | 11 |
| 外部 runc | 131 | 0 | 11 |

按组名、用例名与源码位置逐项对比 #113 的 JSON 报告，仅 13 项 NRI 跳过变为通过，其余 129 项状态不变。两套驱动的结果完全一致。覆盖拒绝后重试、阻塞期间的可见性、自然退出和并发注册同步。仍跳过用户命名空间 6 项和可选基准 5 项。测试结束时两个 daemon 均无残留子进程。
Linux 上 fmt 和严格 Clippy 通过，`cargo test --locked -- --test-threads=1` 176 通过、0 失败、8 忽略。特权测试与可选基准结果见前轮。

## 2026-12-14 默认 libcontainer 终端与并发启动复验

运行时代码 `8ec31b3`，daemon SHA-256 为 `9739e3a65374f8e412106dd4697cc8a5b048b79f2f5354ad6ee8c5ec00eaa64d`。
在 pro6000 的两台隔离 x86_64 VM 上运行 daemon，节点内核均为 `6.8.0-149-generic`，使用 systemd、cgroup v2、runc v1.5.3 和 #112 同一套摘要固定镜像。
critest v1.37.0，seed 41，无过滤。各次运行的 RuntimeService 与 ImageService 共用该 daemon 的 Unix socket。

| 驱动 | 通过 | 失败 | 跳过 |
| --- | ---: | ---: | ---: |
| libcontainer | 118 | 0 | 24 |
| 外部 runc | 118 | 0 | 24 |

按层级、名称和源位置对齐 142 项，与 #112 的两个驱动逐项相同。24 项跳过分三组。

- 13 项 NRI 未配置插件 socket。当前没有 NRI 插件服务。
- 6 项用户命名空间找不到声明支持的 handler。完整 UID/GID 映射和挂载隔离需要单独实现。
- 5 项基准测试仅在 `--benchmark` 下执行。两个驱动单独运行均为 5 通过、0 失败，覆盖 Pod、容器、Pod 加容器启动、镜像生命周期和镜像列表。未计入上表。固定缓存和小样本仅用于功能验收。

两轮基准测试在各自新的 daemon 上使用相同参数。将下列 YAML 保存为 `params.yaml`，预建结果目录后运行
`critest --runtime-endpoint="$EP" --image-endpoint="$EP" --ginkgo.seed=41 --benchmark --benchmarking-params-file=params.yaml --benchmarking-output-dir="$OUT"`。

```yaml
containersNumber: 10
containersNumberParallel: 1
podsNumber: 10
podsNumberParallel: 1
imagesNumber: 10
imagesNumberParallel: 1
imagePullingBenchmarkImage: gcr.io/k8s-staging-cri-tools/test-image-1:latest
imageListingBenchmarkImages:
  - gcr.io/k8s-staging-cri-tools/test-image-1:latest
  - gcr.io/k8s-staging-cri-tools/test-image-2:latest
  - gcr.io/k8s-staging-cri-tools/test-image-3:latest
```

### 默认驱动交互与并发

主线 `b401392` 的终端 Exec 未通过三个描述符的 `test -t`。并发 ExecSync 出现 35 秒超时。排查与复验分别观察到子进程等待 Rust 环境锁、启动通知连接失败时子进程阻塞在 accept，以及中间进程在 glibc 分配器区域等待 futex。修复覆盖子进程环境构造、目录描述符定位通知套接字和创建中间进程时的 libc fork。无法据此判定更早的所有 wait4 挂起都出于同一原因。

在独立 daemon 上预拉 `gcr.io/k8s-staging-cri-tools/test-image-tag:test`，设置 daemon 环境变量 `DAEMON_MARK=parent` 和 debug 日志。最后一项通过 kubelet v1.37.2 执行。

```sh
python3 tests/native_exec_cgroup_acceptance.py --socket "$SOCKET" --image "$IMAGE"
python3 tests/cli_interactive_acceptance.py --socket "$SOCKET" --client "$CLIENT" --image "$IMAGE" --runtimes runc
python3 tests/kubelet_oci_attach_acceptance.py --socket "$SOCKET" --node "$NODE" --image "$IMAGE" --exec-tty
```

- 连续 18 轮，每轮 4 路并发、8 次 ExecSync。144 次均保留本次请求的带时间戳输出。检查委派 cgroup、容器环境、每轮 8 次无效终端命令、daemon 工作目录和最终子进程。
- 独立终端压力测试交替启动 25 次有效命令和 25 次无效命令，首轮与末轮均有 16 个描述符、22 个线程，结束后无残留 PTY 主端和子进程。CLI 检查前台输入输出、终端恢复和清理，确认 debug 级别的 daemon 日志没有混入 init 输出。
- kubelet 通过 Attach 将窗口从 80×24 调整至 101×33。独立 Exec 调整至 109×31 后 Ctrl-C 返回 43。重新 Attach 到原 PID 1 后 Ctrl-C 返回 42。测试 Pod 和容器均已清理。
- `tests/native_security_acceptance.py` 使用 `registry.k8s.io/e2e-test-images/busybox:1.29-2` 核对 init 与 ExecSync 的 capability，确认已遮蔽的命令直接执行失败。

### Linux 与特权测试

pro6000 宿主内核 `5.15.0-208-generic`，Rust 1.90.0。通过 `cargo fmt --check`、`cargo clippy --locked -- -D warnings`。
`cargo test --locked -- --test-threads=1` 为 171 通过、0 失败、8 忽略。将本次构建的测试程序复制到上述 6.8 节点，以 root 单独执行全部 8 项，8 通过、0 失败。嵌套 Pod VM 使用 Cloud Hypervisor v54.1、virtiofsd 1.11.1 和 `5.15.0-208-generic` guest。

| 测试 | 数量 | 复验条件 |
| --- | ---: | --- |
| 存储 | 2 | 私有挂载命名空间，检查镜像发布、失败重试、并发视图和回收 |
| `vm_resources_test` 与 `vm_network_test` | 2 | 资源探针镜像与网络镜像分别检查限额和双 guest 联网 |
| `vm_pod_lifecycle_test` | 3 | 双 Pod 接管用 `tests/fixtures/vm_share/build.sh` 构建带标记探针的镜像，另外两项使用工作负载镜像 |
| `vm_cri_workloads_test` | 1 | 工作负载镜像、静态 BusyBox、CNI 和 crictl，覆盖实际启动、资源、流式交互、重启与回收 |

首次把所有特权用例放进私有挂载命名空间时，系统级 systemd 无法访问测试建立的网络命名空间。生命周期与 CRI 工作负载测试改用独立网络命名空间并保留节点挂载可见性。普通工作负载镜像不包含双 Pod 隔离探针，单独运行该用例时需要切换上述镜像。
网络恢复测试原来只等 CRI socket 就绪，可能在后台探针运行时终止 daemon 并删除临时状态。改为等待 Status 公布 vm handler 后，连续三轮重启测试均通过，每轮结束时均无残留 VMM 或 virtiofsd 服务。

## 2026-12-14 外部 runc 终端与递归只读挂载

在 pro6000 上使用两台隔离的 x86_64 VM，内核均为 `6.8.0-149-generic`，使用 systemd、cgroup v2 和 runc v1.5.3。
运行时代码 `352aea1`，daemon SHA-256 为 `8ebe1f48b8e97979b546c092f7821778744accb9a2174660e78bf448a3b4c1b0`。
沿用 #111 的摘要固定镜像和测试环境。critest v1.37.0，seed 41，runtime 和 image 共用各自 daemon 的测试 socket，全量运行，无过滤。

| 驱动 | 版本 | 通过 | 失败 | 跳过 |
| --- | --- | ---: | ---: | ---: |
| 外部 runc | #111 | 114 | 0 | 28 |
| 外部 runc | `352aea1` | 118 | 0 | 24 |
| libcontainer | `352aea1` | 118 | 0 | 24 |

按层级、名称和源位置比对 142 项，两个驱动的结果相同。默认驱动结果不变。外部 runc 原先跳过的 4 项转为通过，
包括递归只读挂载、拒绝两种非私有传播方式和拒绝 `readonly=false`。普通只读挂载继续保留子挂载的可写性。

### 真实终端验收

主线 `b70a2ed` 拒绝终端 init，流式 Exec 的 `test -t` 也返回 1。隔离节点复验使用包含 sh、stty 和 setsid 的 BusyBox 镜像。
在独占的外部 runc 测试节点上预拉镜像。前两项直接连接测试 daemon，最后一项使用接入该 daemon 的 kubelet v1.37.2。

```sh
python3 tests/external_runc_acceptance.py --socket "$SOCKET" --daemon-pid "$DAEMON_PID" --image "$IMAGE"
python3 tests/cli_interactive_acceptance.py --socket "$SOCKET" --client "$CLIENT" --image "$IMAGE" --runtimes runc
python3 tests/kubelet_oci_attach_acceptance.py --socket "$SOCKET" --node "$NODE" --image "$IMAGE" --exec-tty
```

- 直接 CRI 测试连续三轮核对 Exec 的三个文件描述符均为终端、stderr 合流和断连回收。CLI 验证窗口调整、Ctrl-C、退出状态及本地终端恢复。
- kubelet 下 Attach 窗口由 80×24 调整至 101×33。独立 Exec 由 80×24 调整至 109×31，Ctrl-C 后返回 43。重新 Attach 到原 PID 1，Ctrl-C 后返回 42。清理后无测试 Pod 和容器。

### 挂载保护验收

- 通过 CRI 递归只读挂载含两级嵌套 tmpfs 的主机目录。容器能读出最深层文件，卷根和两级挂载写入均返回只读文件系统错误。节点仍可写入，容器能读取更新。
- 在隔离节点上使用转发到同一 runc 的测试包装程序，移除 `features` 报告中的 `rro`。创建请求返回 `Unimplemented`。另一次在创建成功后移除该能力，启动请求被拒绝。

## 2026-12-14 外部 runc 的退出码、流式交互和 Pod 指标

在 pro6000 的两个隔离 x86_64 节点上使用 Linux `6.8.0-149-generic`、systemd、cgroup v2 和 runc v1.5.3。
代码 `d162378`，daemon SHA-256 为 `b93d4fd19d0329bac21f51610bf43438716af618e603378c23c996306cd0ed66`。
沿用 #42 的镜像摘要和镜像源。critest v1.37.0 使用 seed 41，runtime 和 image 指向各自节点的同一个测试 socket，全量运行，无过滤。

| 驱动 | 版本 | 通过 | 失败 | 跳过 |
| --- | --- | ---: | ---: | ---: |
| 外部 runc | 主线 `e6db249` | 105 | 9 | 28 |
| 外部 runc | `d162378` | 114 | 0 | 28 |
| libcontainer | `d162378` | 118 | 0 | 24 |

按层级、名称和源位置比对全部 142 项。外部驱动原有的 105 项通过和 28 项跳过保持不变，以下 9 项由失败转为通过。

- 退出码和 OOM 归因共 4 项。daemon 收养分离的 init，返回实际退出码，内存耗尽时报告 137 和 OOMKilled。三项 AppArmor 用例恢复正确退出码，未修改策略。
- ExecSync 超时、两项流式 Exec 和 Attach 共 4 项。超时和断连会终止并回收 exec 进程。外部驱动支持非终端 init 的 Attach。Exec 的 `tty=true` 用例验证流式交互，未验证真实 PTY 或窗口调整。
- ListPodSandboxMetrics 共 1 项。校验 init PID、OCI 配置和 cgroup v2 成员关系后，读取该容器 scope 的实际计数。

默认驱动的 142 项状态与 #42 完全一致。两套均无镜像拉取失败，结束时 daemon 均无残留子进程。外部驱动仍比默认驱动多跳过 4 项递归只读挂载。

### 专项复验

在独占的外部 runc 测试节点预拉包含 `setsid` 的 BusyBox 镜像，使用 root、crictl 和 runc 运行以下测试。

```sh
python3 tests/external_runc_acceptance.py --socket "$SOCKET" --daemon-pid "$DAEMON_PID" --image "$IMAGE"
```

连续三轮验证 init 返回 37、两类 exec 断连、超时后重试和 HostPID 下跨进程组的子进程回收。
另验证命令启动失败、64 KiB 二进制流往返，以及 8 轮客户端断连与停止 Pod 并发、随后删除 Pod 的清理结果。
使用 CRIU 4.3.1 和普通根目录复验同节点 Pod 恢复与回滚，
并由 kubelet v1.37.2 验证单容器检查点导出、拒绝覆盖以及源进程继续运行。

## 2026-12-14 外部 runc 检查点与同节点 Pod 恢复（#42）

pro6000 两个隔离的 x86_64 节点均运行 Linux `6.8.0-149-generic`、systemd、cgroup v2 和 runc v1.5.3。
被测代码 `92f30a9`，daemon SHA-256 为 `bddfbef5cca1154533c11db0f6c6316200de272cf78e394b54643d3cb8e8d594`。
沿用下节的摘要固定镜像，critest v1.37.0，seed 41，同一测试 socket 用于 runtime 与 image，完整运行，未指定过滤条件。

| 驱动 | 版本 | 通过 | 失败 | 跳过 |
| --- | --- | ---: | ---: | ---: |
| libcontainer | 主线 `fcf3976` | 118 | 0 | 24 |
| libcontainer | #42 | 118 | 0 | 24 |
| 外部 runc | 主线 `fcf3976` | 36 | 78 | 28 |
| 外部 runc | #42 | 105 | 9 | 28 |

默认驱动 142 项状态相同。外部 runc 主线的 78 项失败均在挂载 cgroup 时出现 `no such device`。
改由 runc 在私有命名空间挂载后，69 项转为通过，无原通过项回退。另 9 项进入后续断言仍失败，涉及 OOMKilled、
流式 exec 两项、Attach、Pod 指标、AppArmor 用例的退出码三项及 ExecSync 超时。外部驱动额外跳过递归只读挂载四项。
两个驱动均无镜像拉取失败。外部驱动仍有兼容性缺口，默认驱动未切换。

### 专项验收

- 真实 kubelet v1.37.2 通过节点代理调用 `CheckpointContainer`。运行下文的单容器脚本，验证 0600 归档、
  重试不覆盖、PID 不变及计数继续。另模拟工具失败、1 秒超时和断连，三次均已解冻，未留下部分文件。
  删除测试 Pod 并回收已停止的 sandbox 后，CRI Pod 和容器均为零。
- Pod 级验收直接调用 CRI。使用外部 runc、关闭 OverlayFS、GNU tar 和 CRIU 4.3.1。
  该构建不含 libnftables，未验证已有网络连接迁移。节点上的 CRIU 3.16.1 虽通过 `criu check`，
  实际恢复发生崩溃，因此 Pod 路径拒绝 4 以前的版本。
- 准备两个持续写计数的容器。注入第二次 dump 失败、2 秒 deadline 和客户端断连，
  分别观察到第二次捕获时两个 cgroup 均处于冻结状态，之后计数恢复且输出目录为空。清单和包篡改、
  提权、缺少成员及第二个容器命令不符均被拒绝，失败后库存与原值一致。
- 反序传入两个目标配置，新 ID 均为 CREATED，启动前无 runc 实例，计数静止。
  移走恢复镜像时启动失败，放回后两个容器独立从 12 和 13 继续到 15 和 16，启动标记各一次。
  输入文件摘要不变，清理后无残余容器目录或网络命名空间。
- Linux 隔离环境串行运行 `cargo test --locked -- --test-threads=1`，164 通过、0 失败、8 忽略。
  `cargo fmt --check` 与严格 Clippy 仍报告基线的 31 个文件和 29 条错误。

在一次性测试节点上准备已拉取的 BusyBox、Python protobuf、支持 HTTP/2 的 curl 及 protoc。
故障测试需将 `tests/checkpoint_runc_fault.sh` 放入仅 root 可写的私有目录，并用其绝对路径作为
`runtime.runc.path`，真实 runc 位于 `/usr/sbin/runc`。直接使用真实 runc 时省略 `--fault-dir`。

```sh
protoc -I proto --descriptor_set_out=cri.desc proto/cri-api/runtime/v1/api.proto
python3 tests/native_pod_checkpoint_acceptance.py --socket "$SOCKET" \
  --descriptor cri.desc --image "$IMAGE" --containers "$CONTAINER_DIR" --fault-dir "$SHIM_DIR"
```

## 2026-12-14 原生 OCI 附加组与递归只读挂载

沿用下节的 pro6000 隔离节点配置、Linux `6.8.0-149-generic`、libcontainer 和按摘要固定的镜像。
critest v1.37.0 使用同一测试 socket 作为 Runtime 和 Image 端点，固定 seed 41，未过滤全量套件。
最终二进制 SHA-256 为 `ff939b1b7606344dd5ac364f0097d4f7bf36a35abd0eb0a9d69bde589ca08f52`。

| 全量轮次 | 通过 | 失败 | 跳过 |
| --- | ---: | ---: | ---: |
| [#108](https://github.com/nautilus-runtime/nautilus/pull/108) 基线 | 112 | 0 | 30 |
| 附加组与递归只读挂载 | 118 | 0 | 24 |
| 拒绝不支持的用户命名空间和映射挂载后 | 118 | 0 | 24 |

按 Ginkgo 层级、用例名和行号比对，原有 112 项通过全部保留。新增通过项包含
`SupplementalGroupsPolicy` 的 Merge、Strict，以及递归只读的嵌套 tmpfs 和三种非法参数组合。
普通只读挂载的子挂载仍可写。剩余 24 项为未配置 NRI socket 的 13 项、用户命名空间 6 项、基准测试 5 项。
最终全量运行耗时 121.303 秒。

- 另用 crictl v1.37.0 创建两个使用 `test-image-predefined-group:latest` 的容器，指定 UID 1000、
  重复的附加组 1234 和递归只读卷。使用发布单元的 `KillMode=process` 与 `Delegate=yes` 重启 daemon。
  重启前后状态中的初始 UID、GID、组和递归只读标志相同。启动后 `ExecSync id -G` 分别返回
  `1000 1234 50000` 和 `1000 1234`。非法 GID 被拒绝，Pod 和容器最终清空。
- 在隔离节点显式请求 Pod 用户命名空间，将容器 UID/GID 0 起的 100000 个 ID 映射到节点 1000 起。
  修复前 Pod 启动成功，但容器 `/proc/self/uid_map` 实测为 `0 0 4294967295`。
  修复后 RunPodSandbox 和 CreateContainer 均拒绝显式 POD 请求，未分配任何新资源。
  单独验证了无映射的 NODE 可用、非法 CONTAINER 模式与卷 ID 映射被拒绝。未宣告用户命名空间支持。
- Linux `cargo test --locked -- --test-threads=1` 有 154 项通过、0 项失败、8 项忽略。
  `cargo fmt --check` 涉及基线的 31 个文件，`cargo clippy --locked -- -D warnings` 仍有
  29 项基线诊断，按文件和错误消息核对一致。本轮实际工作负载验收覆盖原生 OCI，未运行 Pod VM 或 WASI 工作负载。

## 2026-12-14 原生 OCI 只读 Image Volume

在 pro6000 隔离 Ubuntu 22.04 x86_64 虚机上使用 Linux `6.8.0-149-generic`、systemd、cgroup v2、libcontainer 和 critest v1.37.0。
测试 daemon 通过 `storage.registry_mirror = "127.0.0.1:5151"` 从本机只读镜像库拉取上游测试镜像，
沿用套件默认引用。镜像清单文件 SHA-256 为 `f65d2fce58b8dffaebd6c8368f154666d7ac92b8a892dc50c16e974fa35e5e7e`。
本轮验证离线镜像源，未验证公网直连。每轮使用独立数据目录，Runtime 和 Image 指向同一个 CRI socket。

| 全量 critest v1.37.0 | 通过 | 失败 | 跳过 |
| --- | ---: | ---: | ---: |
| 6.8 基线，缺少公共镜像 | 84 | 28 | 30 |
| 补齐镜像后的基线 | 107 | 0 | 35 |
| 补齐镜像并支持 Image Volume | 112 | 0 | 30 |

旧二进制 SHA-256 为 `16969956dea32f107e9015c6242f64bb4bf462a74f00c63c1e099dbdec4f430f`，
新二进制为 `59536f2058b6353ad655e7ca02f5443caeab29726c0a134885ecb90f48b624d6`。
定向运行 `--ginkgo.focus='Image Volume'`，旧版选中 5 项并全部跳过，新版 5 项全部通过。
全量运行未加 focus 或 skip，耗时 119.395 秒。按 Ginkgo 层级、用例名和行号比对 142 项，
原有 107 项通过和 30 项跳过不变。新增通过的 5 项涵盖状态摘要、可执行的只读挂载、拒绝可写请求、
挂载有效子目录和拒绝缺失子路径。对照最初的 6.8 基线，28 项拉取失败均转为通过。

```sh
critest --runtime-endpoint="unix://$SOCKET" --image-endpoint="unix://$SOCKET" \
  --ginkgo.seed=41 --ginkgo.json-report=volfull.json
python3 tests/native_image_volume_acceptance.py --socket "$SOCKET"
```

另用 crictl v1.37.0 和[专项脚本](../tests/native_image_volume_acceptance.py)验证 8 种非法挂载，
用不同镜像作为工作负载和卷，核对卷 ID、文件挂载、目录内容、显式 `noexec` 和内核只读标志。
在一次性节点上另行删除已创建容器的卷镜像并重启 daemon。使用临时 systemd 单元默认的
`KillMode=control-group` 时，重启杀死 Pod 辅助进程，创建 init 时 clone 返回 `ENOMEM`。
单独改为[发布单元](../packaging/nautilusd.service.in)的 `KillMode=process` 后通过，
同时启用 `Delegate=yes` 也通过。两次都核对了重启前后的挂载状态、启动后的文件内容和删除后的 bundle 清理。

Linux 上 `cargo test --locked -- --test-threads=1` 共 152 项通过、0 项失败、8 项忽略，
包括旧挂载记录反序列化、镜像内符号链接解析与特殊文件拒绝。仓库级 `cargo fmt --check`
仍有 31 个文件存在差异，`cargo clippy --locked -- -D warnings` 仍报 29 项错误。
与基线比较，格式检查涉及的文件集合及 Clippy 按文件和消息统计的诊断一致。

## 2026-12-14 隔离节点的 CRI 镜像拉取

在 pro6000 的 Ubuntu 22.04.5 x86_64 虚机上运行 Linux `6.8.0-149-generic`、systemd、cgroup v2、libcontainer 和 critest v1.37.0。沿用下节的 `nautilusd` 二进制，`2e58114` 只增加测试及文档。runtime 和 image 均指向当轮新建 daemon 的同一 socket，使用独立空数据目录和 `--ginkgo.seed=41`。未修改宿主内核或生产配置。

| 全量运行 | 通过 | 失败 | 跳过 |
| --- | ---: | ---: | ---: |
| 6.8 基线，仅本地提供 BusyBox 和 Nginx | 84 | 28 | 30 |
| 补齐测试镜像，首次验证 | 107 | 0 | 35 |
| 使用仓库中的离线镜像脚本复验 | 107 | 0 | 35 |

基线的 18 项失败出现在 gcr.io，另 10 项出现在 registry.k8s.io，均未能拉取 manifest。补齐镜像后，按 Ginkgo 层级、用例名和行号逐项比对，原有 84 项通过和 30 项跳过均未变化。原 28 项中 **23 项通过、5 项转为跳过**。后者均为 Image Volume，涉及挂载摘要、只读挂载、拒绝可写请求、有效和无效子路径。上游套件在拉取成功后检测到功能缺口并跳过，不能据此认定支持 Image Volume。

两轮使用默认镜像引用，不设置 `--test-images-file`、`--registry-prefix`、focus 或 skip。通过 `[storage].registry_mirror` 访问同一虚机的只读镜像源。复验使用[测试镜像脚本和操作说明](../scripts/README.md)，22 个引用共 88 个唯一对象。原始索引、linux/amd64 manifest、配置和层均以摘要固定，保留跨仓库和多标签引用。该结果验证了隔离环境下的 CRI 拉取与运行，不覆盖直连公网仓库的连通性。

## 2026-12-13 原生 Pod Sandbox Metrics 内存指标

pro6000 的隔离 Ubuntu 22.04 x86_64 虚机使用同一份 `08df731` 的 `nautilusd`（SHA-256 `16969956dea32f107e9015c6242f64bb4bf462a74f00c63c1e099dbdec4f430f`）、libcontainer、systemd、cgroup v2 和下节的上游 BusyBox。仅在测试虚机中切换内核。两次定向运行都用 critest v1.37.0 的 `listing pod sandbox metrics`，5.15 重现两项缺失，6.8 通过。

| 内核 | 容器 memory.stat 的 kernel 项 | 容器 memory.peak | 全量通过 | 失败 | 跳过 |
| --- | --- | --- | ---: | ---: | ---: |
| 5.15.0-208-generic（沿用下节全量基线） | 无 | 无 | 83 | 29 | 30 |
| 6.8.0-149-generic | 有 | 有 | 84 | 28 | 30 |

全量套件使用同一 CRI socket 作为两个端点，未设置 focus 或 skip。按 Ginkgo 层级、名称和行号比对 142 项，只有 Pod Sandbox Metrics 从失败转为通过。其余 28 项均因隔离节点无法拉取公共镜像而失败。

```sh
critest --runtime-endpoint="unix://$SOCKET" --image-endpoint="unix://$SOCKET" \
  --test-images-file="$IMAGES_YAML" --ginkgo.seed=41
python3 tests/native_cadvisor_acceptance.py --socket "$SOCKET" --runc-root "$RUNC_ROOT" --image "$IMAGE"
```

验收脚本从容器 init PID 确定 cgroup，在 CRI 请求前后读数稳定时按容器 ID 对照。6.8 上两项 Gauge 的实测值均与原始字节数一致。5.15 上两项均省略。检查时应读取目标容器的 cgroup，6.8 节点根目录也没有 `memory.peak`。

| 6.8 上的容器 | container_memory_kernel_usage | container_memory_max_usage_bytes |
| --- | ---: | ---: |
| 写入 16 MiB 后运行 httpd | 700416 | 18931712 |
| 同 Pod 的 sleep | 204800 | 1064960 |
| 独立 Pod 写入并删除 16 MiB tmpfs 文件后 | 204800 | 18817024 |

最后一行通过 `ListPodSandboxMetrics` 和读至 EOF 的 `StreamPodSandboxMetrics` 分别核对。此时 `memory.current` 已降至 237568 字节，两个 RPC 仍返回内核记录的峰值。维持缺源时省略样本、实测为零时返回零的契约。新增单元测试覆盖缺源、部分可用、超过 32 位的峰值和零值。

Linux 上 `cargo test --locked -- --test-threads=1` 首轮拉取 Alpine 时收到未授权响应，原样重跑后 150 通过、0 失败、8 忽略。`cargo fmt --check` 与严格 Clippy 分别保留基线的 31 个文件和 29 项错误。

## 2026-12-13 原生 OCI Capability 与 MaskedPaths

在 pro6000 的两台隔离 x86_64 虚机上运行 Linux `5.15.0-208-generic`、systemd、cgroup v2 和 cri-tools v1.37.0。默认驱动使用基于 `b14b1a4` 的候选版。外部 runc v1.5.3 的对照和候选版均包含 #42 工作树的启动修复，候选版仅替换本轮的 `src/sandbox/spec.rs`。两个驱动分开执行完整套件，runtime 和 image 指向各自 daemon 的同一 Unix socket，固定 `--ginkgo.seed=41`。完整运行不设置 focus 或 skip。

### 定向复验

通过节点内的镜像仓库原样提供 `registry.k8s.io/e2e-test-images/busybox:1.29-2` 的 linux/amd64 manifest，摘要 `sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a`，校验配置与层摘要。该镜像的 sh 和 ls 为独立目录项的硬链接。离线时在 `$IMAGES_YAML` 中将 `defaultTestContainerImage` 指向本地镜像引用，`webServerTestImage` 沿用离线 Nginx。两个驱动上，修复前移除 NET_RAW 均导致启动失败，MaskedPaths 均通过。修复后新增、移除单项权限、新增和移除 ALL、MaskedPaths 五项均通过。

```sh
critest --runtime-endpoint="unix://$SOCKET" --image-endpoint="unix://$SOCKET" \
  --test-images-file="$IMAGES_YAML" --ginkgo.focus='MaskedPaths|capabilit' --ginkgo.seed=41
# 在同一节点使用已缓存的上述镜像，离线时 IMAGE 取本地镜像引用。
python3 tests/native_security_acceptance.py --socket "$SOCKET" --image "$IMAGE"
```

- **Capability**。旧版从 effective、permitted、bounding 删除了 NET_RAW，但 inheritable 仍有该权限。只从该集合删除它，原来报 capset EPERM 的容器即可启动。新版本在两个驱动上分别读取 init 和 ExecSync 进程的 `/proc` 状态。四组掩码均从 `a80425fb` 变为 `a80405fb`，仅移除了第 13 位，ambient 始终为零。
- **MaskedPaths**。两种驱动下，未屏蔽的 `/bin/ls` 返回 0，屏蔽后路径为字符设备，执行返回 126。原离线 BusyBox 的 shell 在显式路径被拒绝时仍能运行内置的 `ls`。仅拆分文件仍可复现。改用独立的 Dash 和 GNU ls 后执行被拒绝，但 Dash 的错误信息多了行号，无法满足 [critest 的精确文本断言](https://github.com/kubernetes-sigs/cri-tools/blob/v1.37.0/pkg/validate/security_context_linux.go#L594-L622)。本轮保留原始测试和运行时路径屏蔽逻辑。
- **失败后的清理**。默认驱动直接 ExecSync 执行被屏蔽或不存在的文件时，libcontainer 在 InitReady 前报告错误。原流程遗漏两个子进程的回收，容器 PID 1 卡在 `zap_pid_ns_processes`，StopPodSandbox 超时。修复后原始错误仍返回，两个屏蔽路径用例、一个文件缺失用例和两个对照 Pod 均正常停止、删除。两种驱动均通过重复停止，默认驱动对已删除的 Pod 重发 RemovePodSandbox 返回 `grpc-status: 0`。同一容器连续拒绝 32 次直接执行，每 8 次检查一次，daemon 的文件描述符保持 15 个，无僵尸子进程，随后正常命令和清理均成功。

### 全量 critest v1.37.0

| 驱动 | 版本 | BusyBox | 通过 | 失败 | 跳过 |
| --- | --- | --- | ---: | ---: | ---: |
| libcontainer | `b14b1a4` | 原离线镜像 | 81 | 31 | 30 |
| libcontainer | 仅修 Capability | 原离线镜像 | 82 | 30 | 30 |
| libcontainer | `b14b1a4` | 上游镜像 | 82 | 30 | 30 |
| libcontainer | 仅修 Capability | 上游镜像 | 83 | 29 | 30 |
| libcontainer | 含 ExecSync 清理修复 | 上游镜像 | 83 | 29 | 30 |
| 外部 runc | #42 对照 | 原离线镜像 | 66 | 46 | 30 |
| 外部 runc | #42 加 Capability 修复 | 原离线镜像 | 68 | 44 | 30 |
| 外部 runc | #42 加 Capability 修复 | 上游镜像 | 67 | 45 | 30 |

默认驱动在相同镜像下对照 142 项，只有 dropping capability 从失败变为通过。仅替换 BusyBox 后，只有 MaskedPaths 从失败变为通过。加入 ExecSync 清理修复后，142 项状态不变。最终 29 项失败中，18 项未能拉取 gcr.io 镜像，10 项未能拉取 registry.k8s.io 镜像，另 1 项 Pod 指标缺少 `container_memory_kernel_usage` 和 `container_memory_max_usage_bytes`。

外部 runc 使用原离线镜像时，MaskedPaths 在启动阶段找不到 sh。对比 #42，移除单项权限和一项 AppArmor 写入限制测试转为通过，后者无法归因于本次修改。换用上游镜像后，本轮 5 项目标用例在全量套件中也全部通过。相较同一版本的原离线镜像，MaskedPaths 恢复通过，两项 AppArmor 写入限制测试转为超时。45 项失败中有 28 项拉取镜像失败，另 17 项涉及 AppArmor、日志、流式连接、指标等，仍需单独排查。

在 pro6000 上串行执行 `cargo test --locked -- --test-threads=1`，149 通过、0 失败、8 忽略。新增的两个回归测试修复前均失败，修复后 `security_spec_test` 的 15 项全部通过。`cargo fmt --check` 仍报告基线的 31 个文件，`cargo clippy --locked -- -D warnings` 仍报告基线的 29 项错误。

## 2026-12-13 单容器进程检查点（#42）

在 #41 本地提交 `b14b1a4` 上验证。pro6000 隔离的 x86_64 节点运行 Linux `5.15.0-208-generic`、systemd、cgroup v2、runc v1.5.3、CRIU 3.16.1 和 kubelet v1.37.2。节点的精简 KVM 内核即使 `criu check` 通过，实际采集套接字仍会失败。换用完整内核后验证了真实归档。

启用外部 runc 驱动后，在测试节点使用有权访问节点代理的 kubectl、crictl 和本地 BusyBox 镜像。脚本创建持续写入计数的 Pod，通过 Kubernetes 节点代理调用 [kubelet checkpoint 接口](https://kubernetes.io/docs/reference/node/kubelet-checkpoint-api/)，核对容器身份、计数进展、文件模式、镜像配置摘要、进程树、内存页和 OCI 配置，最后删除该次归档和测试 Pod。

```sh
python3 tests/kubelet_checkpoint_acceptance.py --node "$NODE" --socket "$SOCKET" --image "$IMAGE"
```

| 检查项 | 实测结果 |
| --- | --- |
| 标准 kubelet POST 与同名重试 | tar 为 0600。重试返回 `AlreadyExists`，SHA-256 保持不变。 |
| 进程与容器身份 | 归档前后容器 ID、init PID 相同，计数增加。 |
| 外部工具失败、1 秒 RPC 超时、客户端断连 | 专用测试包装器在真实容器的 cgroup 中置位冻结并写入部分文件，再报错或阻塞。分别观察到 `FailedPrecondition`、`DeadlineExceeded` 和客户端中断。三次检查均已解冻，相同 PID 继续计数，暂存目录和目标文件均不存在。 |
| 故障后重试 | 恢复调用真实 runc，kubelet 再次导出成功。测试节点 CRI Stop/Remove 后容器和 Pod 列表为空。 |

以上验证覆盖进程取证，未验证可写层、外部卷、Pod 整体捕获或恢复。Rust 套件在独立网络及挂载命名空间中串行执行，152 通过、0 失败、8 忽略。严格 clippy 仍报基线的 29 项错误，fmt 仍涉及基线的 31 个文件。

cri-tools v1.37.0 使用相同的测试 daemon socket 作为运行时和镜像端点，固定 seed 41，替换默认和 Web 镜像为节点离线 BusyBox、Nginx，未筛选用例。每组 142 项。与 #41 比较时按测试层级、用例名和源代码行号对齐。

| 驱动与环境 | 通过 | 失败 | 跳过 | 耗时 |
| --- | ---: | ---: | ---: | ---: |
| 默认 libcontainer | 81 | 31 | 30 | 82.865 s |
| 外部 runc，启用单容器检查点 | 66 | 46 | 30 | 292.019 s |
| 默认驱动，额外网络命名空间，与外部驱动测试并行 | 72 | 40 | 30 | 56.031 s |
| 默认驱动，节点重启后串行复测 | 81 | 31 | 30 | 83.456 s |

默认驱动第一轮和最终串行复测的 142 项状态均与 #41 逐一相同。并行运行时多出的 9 项均在 AppArmor 加载测试配置的 BeforeEach 阶段失败，干净节点串行复测时这 9 项全部通过。

外部 runc 与默认驱动共有 31 项失败，其中 28 项为硬编码的外部镜像拉取失败，其余为 capability、MaskedPaths 和 Pod 内存指标。外部驱动另有 15 项失败，涉及 OOM 退出码、流式 Exec 与 Attach、HostNetwork、RunAsGroup 与只读根文件系统的日志断言、AppArmor 退出状态、ExecSync 超时和日志重开。外部驱动此前在该节点无法用原 cgroup 挂载启动，缺少可等价比较的外部驱动通过基线。取证用例通过不代表外部驱动达到默认驱动的一致性水平。

## 2026-12-13 固定容量 VM 中的原地调整（#41）

使用 pro6000 的隔离 x86_64 节点，Linux `5.15.0-208-generic`，Cloud Hypervisor v54.1，virtiofsd 1.11.1，guest runc 1.5.3。真实 kubelet v1.37.2 使用 `vm` RuntimeClass（128 MiB 内存开销），通过 Kubernetes `pods/resize` 调整 Guaranteed Pod。每次从独立的 guest 内存统计核对 `workingSetBytes + availableBytes`，并比对 CRI 容器与 Pod 数据、systemd cgroup 和 VMM API。

| 观测位置 | 初始 | 缩容 | 仅重启 daemon | 恢复 |
| --- | --- | --- | --- | --- |
| 容器 CPU 配额、内存上限 | 800m、512 MiB | 400m、384 MiB | 400m、384 MiB | 800m、512 MiB |
| kubelet 管理的 Pod 父 cgroup | 800m、640 MiB | 400m、512 MiB | 400m、512 MiB | 800m、640 MiB |
| VMM 服务自身的 cgroup | 800m、640 MiB | 800m、640 MiB | 800m、640 MiB | 800m、640 MiB |
| guest 启动容量 | 1 vCPU、512 MiB | 不变 | 不变 | 不变 |

容器 ID、启动时间、guest boot ID 和 VMM PID 均未变化。随后请求 900m，kubelet 收到 `UpdatePodSandboxResources` 的 `FailedPrecondition`，宿主与 guest 配额保留在 800m。恢复原请求后 kubelet 清除了调整中的状态。复测脚本使用已缓存的 BusyBox 和仅配置 128 MiB 内存开销的 VM RuntimeClass。

```sh
python3 tests/kubelet_pod_resize_acceptance.py --node "$NODE" --socket "$SOCKET" --image "$IMAGE" --vm-runtime-class "$RUNTIME_CLASS"
```

在 pro6000 物理宿主上额外运行默认忽略的 `vm_resources_test` 和 `vm_cri_workloads_test`，两项均通过。后者通过真实 CRI 创建两台 VM，覆盖重复更新、CPU 和内存超限、混合更新中内存低于实际用量、同 Pod 的其他容器、断连及 daemon 重启。另用旧版 agent 验证容器更新返回 `Unimplemented`。Linux Rust 串行测试 147 通过、0 失败、8 忽略。guest agent 的 Linux 测试 12 项通过，包括模拟 cgroup 写入失败后重试回滚。严格 Clippy 和格式检查仍有基线的 29 项诊断和 31 个文件。

最终构建使用未过滤的 `critest v1.37.0`，Runtime 与 Image 均连接 `unix:///var/lib/nt-vm43/cri.sock`，沿用下方离线镜像和 `--ginkgo.seed=41`。耗时 83.176 秒，**81 通过、31 失败、30 跳过**。逐项比较，142 项结果与原生 Pod 修复后的离线轮次一致。28 项失败发生在拉取公共镜像时，其余 3 项涉及 capability、MaskedPaths 和 Pod 内存指标。VM 专项验收通过独立的 CRI 与 kubelet 场景完成。

## 2026-12-13 原生 OCI Pod 资源同步与 systemd 挂载（#41）

在 pro6000 的隔离 x86_64 节点（Ubuntu 22.04，Linux `5.15.0-1112-kvm`，systemd，cgroup v2），使用 kubelet v1.37.2 和 K3s v1.37.2+k3s1 控制面。原先指定 Pod 父 slice 后，容器已分配到 `nautilus-<id>.scope`，挂载却仍查找 `system.slice/youki-<id>.scope`，导致启动报 `ENOENT`。修复后挂载和 OCI `cgroupsPath` 使用同一层级。

通过 [kubelet 验收脚本](../tests/kubelet_pod_resize_acceptance.py) 创建单容器 Pod，调用 Kubernetes `pods/resize` 子资源升配，再恢复初值。两组的 Pod UID、sandbox ID、容器 ID、PID 和启动时间不变，重启次数为零。逐步核对 Kubernetes 状态、CRI 容器状态、`crictl inspectp` 中的 `nautilus.podResources`、Pod 与容器的 `cpu.max` 和 `memory.max`，并通过 ExecSync 从容器内核对挂载可见值。

在已预载 BusyBox 的隔离 systemd 节点上复跑，`NODE` 指定当前 Kubernetes 节点，`SOCKET` 为本机 CRI 端点，`IMAGE` 使用本机缓存的镜像引用。测试使用默认的 100 ms CPU 周期。

```sh
python3 tests/kubelet_pod_resize_acceptance.py --node "$NODE" --socket "$SOCKET" --image "$IMAGE"
```

| QoS | 初始 requests / limits | 升配 requests / limits |
| --- | --- | --- |
| Guaranteed | 均为 250m、128 MiB | 均为 500m、192 MiB |
| Burstable | 100m、64 MiB / 250m、128 MiB | 200m、96 MiB / 600m、224 MiB |

另一次仅调整内存时，向隔离 kubelet 写入 systemd `MemoryMax` 的 D-Bus 请求注入 `EIO`。在 daemon 的 CRI 连接上观察到两轮 320 MiB 通知和 288 MiB 回滚。失败后快照和两级 cgroup 均保持 288 MiB，解除故障后重试到 320 MiB。仅重启 daemon（保留 namespace holder）后快照与重启前一致，随后再次调整至 500m、256 MiB 成功，全程容器 PID 为 4281。

在 pro6000 宿主（Linux `5.15.0-208-generic`，Cloud Hypervisor v54.1）用 `crictl v1.37.0` 和直接 CRI 请求复验原生与 VM 双容器 Pod。原生 Pod 接收通知并可查询新配置。VM 的 Pod 和容器更新均返回 `Unimplemented`，同一 VM 内的两个容器共享 guest boot ID。两种后端停止一个容器后另一个仍可执行命令，删除后未留下 Pod、容器、网络命名空间或 IP 租约。

`critest v1.37.0` 未使用 focus 或 skip 过滤器。每轮 Runtime 和 Image 端点使用同一测试 daemon 的 Unix socket。固定 `--ginkgo.seed=41` 的两轮在同一隔离节点顺序执行，分别使用全新的状态目录，BusyBox 与 Nginx 由同一本地 OCI 仓库提供。

| 构建 | 通过 | 失败 | 跳过 | 耗时 |
| --- | ---: | ---: | ---: | ---: |
| `067322b` 基线 | 21 | 91 | 30 | 74.559 s |
| #41 原生 Pod 同步与挂载修复 | 81 | 31 | 30 | 84.344 s |

按用例匹配 Ginkgo 报告，基线通过的 21 项全部保留，跳过的 30 项不变。基线 63 项 rootfs `ENOENT` 中有 60 项转为通过，另 3 项进入后续检查，分别在 capability 设置、MaskedPaths 和 Pod 内存指标处失败。该内核没有 `memory.peak` 和 `memory.stat` 的 `kernel` 项。其余 28 项在两轮中均无法拉取写死的公共镜像。

前期用精简本地镜像运行时，挂载修复前为 21 通过、91 失败、30 跳过，修复后为 78 通过、34 失败、30 跳过。补齐镜像内 `pgrep` 和 `ipcs` 后，相关的 3 项通过。另一次使用默认镜像的重试在 `registry.k8s.io` 重定向超时后手动中断，0 通过、2 失败、1 中断、139 跳过。

另在独立节点上保留本地 BusyBox 和 Nginx，同时开放测试所需的公共镜像拉取。挂载修复后的构建运行未过滤的 `critest v1.37.0`，耗时 650.111 秒，**93 通过、14 失败、35 跳过**。11 项失败发生在镜像拉取阶段，其中 10 项为 `registry.k8s.io` 重定向后的请求失败，1 项为 GCR 镜像层下载失败。其余 3 项与离线对照相同。新增的 5 项跳过来自 Image Volume 用例，镜像可用后套件检测到运行时缺少相应支持。

Linux x86_64，Rust 1.90.0，串行 `cargo test --locked` 共 146 通过、0 失败、8 忽略。另行启用默认忽略的 `vm_resources_test`，确认 guest 启动时有 2 个在线 vCPU、VMM 配置 448 MiB RAM，计入开销的宿主 `cpu.max` 为 `160000 100000`、`memory.max` 为 512 MiB。本次未实现运行中的 VM 扩缩容。严格 Clippy 的 29 项诊断和 `cargo fmt --check` 涉及的 31 个文件与同工具链基线一致。

## 2026-12-13 原生 OCI 长行日志（[#106](https://github.com/nautilus-runtime/nautilus/issues/106)）

在 Tokyo ARM64 节点（Linux `6.8.0-1060-oracle`）用 `crictl v1.31.1` 验证运行中的 libcontainer 后端。容器并发写入 stdout 和 stderr，分别检查默认 `<id>-out/out.log` 和指定的 `app/0.log`。每路依次写入四条 JSON，长度不含 CRI 前缀和换行符。

| 场景 | JSON 字节数 | 落盘验证 |
| --- | ---: | --- |
| 单次 printf | 4,096 | 完整 |
| 第 900 字节后停 1 秒再续写 | 4,096 | 完整 |
| 跨越 8 KiB 读取缓冲区 | 32,768 | 完整 |
| 末尾无换行，等待 EOF | 4,096 | 完整 |

两条路径共 16 条记录均为完整的 `F` 行，逐字节比较和 JSON 解析通过。在 Tokyo 另用 `crictl logs` 读取，每路含换行共 45,060 字节，与原始记录去除 CRI 前缀后的内容一致。

在隔离 ARM64 Linux 节点（`6.8.0-117-generic`）从 `067322b` 构建独立 daemon，使用本地 BusyBox 镜像复跑，16 条记录也全部通过，测试结束后没有残留 Pod 或容器。pro6000（x86_64，Linux `5.15.0-208-generic`）使用同一提交的 CI 构建和 `crictl v1.37.0` 复测，16 条记录全部通过。三处均未复现报告中的截断。未能取得原始样本，#106 按未复现关闭，原因仍待确认。

在 daemon 所在节点运行[验收脚本](../tests/native_log_lines_acceptance.py)，使用已拉取的 BusyBox 镜像。脚本只检查原始文件，并在结束时移除测试 Pod 及其容器。

```bash
sudo python3 tests/native_log_lines_acceptance.py \
  --socket /run/nautilus/nautilus.sock \
  --image registry.k8s.io/e2e-test-images/busybox:1.29-2
```

## 2026-12-09 原生 OCI 可写层配额（#105）

在隔离 ARM64 Linux `6.8.0-117-generic` 节点，通过 `crictl v1.37.0` 向测试 daemon 发起 CRI 请求。基线 `1b471bc` 的容器在同一验收中成功写入 10 MiB，超过配置文件里的 8 MiB。候选版在启用项目配额的 ext4 和 XFS 上验证了相同写入。

| 容器目录所在文件系统 | 实际写入字节数 | 达到 8 MiB 配额时的错误 |
| --- | ---: | --- |
| ext4 | 8,343,552 | `EDQUOT` |
| XFS | 8,323,072 | `ENOSPC` |

两个文件系统上同 Pod 的另一个容器和宿主仍可写入，删除占用文件后原容器可继续写入。在无项目配额的 ext4 和仅启用配额记账的 XFS 上，`CreateContainer` 返回 `FailedPrecondition`，并清理未交付的容器记录和 bundle。[CRI 验收脚本](../tests/native_writable_layer_quota_acceptance.py)

未过滤的 `critest v1.37.0` 使用同一隔离 Unix socket 验证 Runtime 和 Image 端点。systemd cgroup 轮次采用可访问的 BusyBox 和 Nginx 镜像副本，硬编码的上游镜像仍发生拉取超时。套件在 840.211 秒达到时限，**19 通过、24 失败、99 跳过**，跳过计数包含未调度的用例。同节点基线的定向重跑中，13 项用例复现了候选版启动容器时的 rootfs `ENOENT`。使用 cgroupfs 和原始镜像地址的重试拉取 BusyBox 成功，随后在公共仓库拉取 pause 时再次停滞，手动中止时为 **7 通过、1 中断、134 跳过**。

Linux 串行 Rust 测试 141 通过、0 失败、8 项忽略。严格 Clippy 的 89 项诊断和全库格式检查涉及的 31 个文件与同工具链基线一致。

## 2026-12-09 CRI CreateContainer 服务端超时（#99）

在隔离 ARM64 Linux `6.8.0-117-generic` 节点，通过 `crictl v1.37.0` 请求真实 Unix socket。离线 daemon 使用已缓存的 OCI HTTPD manifest 和全部镜像层，rootfs 快照从空目录创建。验收脚本暂持快照分片锁以控制准备时间。[CRI 验收脚本](../tests/native_create_timeout_acceptance.py)

| 场景 | 客户端时限 | 实测 CreateContainer 结果 |
|---|---:|---|
| 服务端配置 `30s`，准备持续阻塞 | 45 秒 | 30.050 秒返回服务端 `DeadlineExceeded` |
| 服务端配置 `1s`，准备持续阻塞 | 16 秒 | 1.025 秒返回服务端 `DeadlineExceeded` |
| 服务端配置 `30s`，调用方先到期 | 2 秒 | 2.043 秒返回客户端 `DeadlineExceeded` |
| 服务端配置 `30s`，允许 rootfs 准备完毕 | 45 秒 | 18.336 秒成功，随后启动并通过 ExecSync 验证 |

超时后释放快照锁，确认容器记录和 bundle 均清理，再在同一 Pod 重试。三种超时场景的重试均只留下一个容器和 bundle，并完成 Start 与 ExecSync。基线 `f624216` 的同一阻塞请求在 30 秒时仍未返回，由 45 秒客户端时限结束等待。

未过滤的 `critest v1.37.0` 对同一隔离 Unix socket 的 Runtime 和 Image 端点运行，**102 通过、5 失败、35 跳过**，耗时 581.671 秒。两个失败为节点基线已复现的 `rshared` 挂载传播和 capability 用例的 `NET_RAW` 错误。两个镜像用例拉取 `registry.k8s.io/pause:3.9` 时在上游重定向连接超时。另一个失败发生在 host-network 端口转发用例的 `AfterEach`，Pod 的 PID namespace holder 未退出。候选版与基线单独复跑该用例均通过。

Linux 串行 Rust 测试 140 通过、0 失败、8 项默认忽略。严格 Clippy 与基线同为 89 项诊断，格式检查仍涉及基线的 31 个文件。

## 2026-12-07 裸机 Pod VM CRI 定向验收

在 pro6000 x86_64 裸机上使用 `f624216` 的 Linux CI 包，宿主和 guest 均为 Linux `5.15.0-204-generic`，Cloud Hypervisor `v54.1`、virtiofsd `1.15.0`、guest runc `1.5.3`、`crictl v1.37.0`。测试 daemon 使用独立网络命名空间、CRI socket、状态目录、CNI 网桥及 IPAM 目录。

通过同一个 socket 的 ImageService 从隔离的 loopback registry 拉取 BusyBox OCI 测试镜像，再通过 RuntimeService 创建两个 `vm` 沙箱，各启动一个容器。两台 guest 的 boot ID 不同。同一容器的连续 ExecSync 保留文件写入，另一沙箱中无该文件。停止和删除后核对 CRI Pod 与容器、VM 状态、网络命名空间和 IPAM 租约均为零。本轮仅覆盖裸机 CRI 定向场景。[Linux CI 构建](https://github.com/nautilus-runtime/nautilus/actions/runs/47547487005)

## 2026-11-26 Pod VM OCI 镜像快照复用

在 pro6000 的隔离 Debian 13 KVM 节点验证 Nautilus Release 构建 `8526792`，宿主 Linux `6.12.118+deb13-cloud-amd64`、Cloud Hypervisor `v55.0`、virtiofsd `1.13.2`、guest Linux `5.15.0-191-generic`。真实 CRI 验证同一镜像快照可供同 Pod 的两个容器使用，各有独立的 upper，镜像文件的写入和删除互相隔离。验证了只读根、daemon 重启后写入保留、发布中断后的重复回滚、容器删除后即时卸载、virtiofsd 异常退出和最终零残留。关闭 OverlayFS 后重复运行同一 VM 场景，逐容器解包路径也通过。[Issue #76](https://github.com/nautilus-runtime/nautilus/issues/76)

未过滤的 `critest v1.37.0` 对同一隔离 Unix socket 验证 Runtime 和 Image，**107 通过、0 失败、35 跳过**（289.950 秒），剩余 Pod 和容器各为 0。Linux Rust 测试 139 通过、0 失败、8 项默认忽略。严格 Clippy 维持基线的 29 项诊断，格式检查仍涉及基线的 31 个文件。[同镜像与配额的 Kata A/B](VM_AGENT_LOOP.md#oci-rootfs-快照复用-ab)

## 2026-12-09 原生 OCI 容器内 PTY

在隔离的 Ubuntu 24.04 ARM64 节点（Linux `6.8.0-117-generic`）对比 `f624216` 和修复版。通过 `crictl v1.37.0` 启动 `tty=false`、UID 1001、capabilities 全部移除且启用 `no_new_privs` 的容器。旧版的 `forkpty()` 返回 `ENOENT`。修复版在 systemd 和 cgroupfs 驱动下均成功分配 PTY 并完成双向读写，`/dev/ptmx` 解析后的设备权限为 `0666`。真实 kubelet `v1.37.2` 通过管道 Attach、TTY 窗口调整、重连和 Ctrl-C 退出码验证。定向测试结束后没有残留 Pod 或容器。[问题 #98](https://github.com/nautilus-runtime/nautilus/issues/98) · [容器内 PTY 回归探针](../tests/native_pty_acceptance.py) · [kubelet Attach 验收](../tests/kubelet_oci_attach_acceptance.py)

完整未过滤的 `critest v1.37.0` 对同一个隔离 CRI socket 验证 Runtime 和 Image，**105 通过、2 失败、35 跳过**（231.147 秒）。失败项为 `rshared` 挂载传播和移除 `NET_RAW` 时的 `capset` 错误。两项都在同一节点对 `f624216` 定向复现。capability 用例在两版均留下一个 Pod 和容器记录，需额外清理。

Linux Rust 测试 139 通过、0 失败、8 项默认忽略。Rust 1.98.0 下，严格 Clippy 的 89 项诊断与同工具链基线一致。全库格式检查仍涉及基线中的 31 个文件。

## 2026-11-26 Pod VM guest 文件系统、进程与网络扩展指标

在 pro6000 的隔离 Debian 13 KVM 节点验证 `780b258`。宿主 Linux `6.12.118+deb13-cloud-amd64`，Cloud Hypervisor `v55.0`，virtiofsd `1.13.2`，guest Linux `5.15.0-191-generic`。真实 kubelet `v1.37.2` 的 `/metrics/cadvisor` 与 CRI 列表和读至 EOF 的流式列表核对了两台 VM Pod、三个容器的 **118 条序列、29 个指标族**。同一 daemon 对运行中的旧 agent 回退到 `podStats`，保留全部 65 条原有 CPU 和内存序列。

目标容器写入 16 MiB 文件、创建硬链接并写入独立 tmpfs，采样只增加目标 rootfs 的 16,777,216 字节。空闲同 Pod 容器和另一 VM 用量不变，容量及 inode 与 guest statfs 一致。进程、文件描述符和 socket 对照 guest 的进程记录。16 MiB HTTP 传输使目标 Pod 的 `eth0` 发送计数增加 17,542,601 字节，单独核对另一 Pod 及 guest `/proc/net/dev`。网络序列只出现在 Pod 范围，默认 VM 无 guest 块设备，未产生块 I/O 序列。设备映射和真实零值由 Linux Go 测试及 Rust 指标投影测试核对。[问题 #40](https://github.com/nautilus-runtime/nautilus/issues/40)

完整未过滤的 `critest v1.37.0` 对同一隔离 Runtime 和 Image socket 运行，**107 通过、0 失败、35 跳过**（281.391 秒），结束时无残留 Pod 或容器。Linux Rust 测试 138 通过、0 失败、8 项默认忽略，Linux guest Go 测试 10 项通过。Clippy 的 29 项诊断和格式检查涉及的 31 个文件均与基线一致。

## 2026-12-09 原生 OCI 默认 DNS（#97）

在隔离 ARM64 Linux `6.8.0-117-generic` 节点用 `crictl v1.37.0` 对照 `f624216`。无显式 CRI DNS 时，基线的 host-network 容器缺少 `/etc/resolv.conf`。候选版的 host-network 和独立网络容器都采用节点 DNS 配置并成功发起 DNS 查询。未配置节点 DNS 时，验证了复制节点 resolver 文件，以及在独立网络中从 systemd-resolved 的 loopback stub 切换到上游 resolver 文件。另验证显式 CRI DNS 和直接挂载的 resolver 各自优先，以及 `/etc/hosts` 仍可用。

未过滤的 `critest v1.37.0` 对同一隔离 Unix socket 的 Runtime 和 Image 端点运行，**105 通过、2 失败、35 跳过**，耗时 280.618 秒。两项失败为同节点基线已复现的 `rshared` 挂载传播和 capability 用例的 `NET_RAW` 错误。Linux 串行 Rust 测试 139 通过、0 失败、8 项默认忽略。严格 Clippy 保留基线的 89 项诊断，格式检查仍涉及基线的 31 个文件。

## 2026-11-26 原生 OCI 沙箱网络命名空间

在 pro6000 的隔离 Debian 13 节点（Linux `6.12.118+deb13-cloud-amd64`、systemd 257）使用上游 kubelet `v1.37.2` 并排运行 `hostNetwork: true` 和普通 CNI 静态 Pod。旧版原生沙箱缺少 `linux.namespaces.options`，kubelet 判定网络模式不匹配并停止 hostNetwork 容器。修复版 `9795fce` 从已持久化的 Pod 状态报告 `NODE` 和 `POD`，同时核对两种容器的实际网络命名空间分别与宿主相同和独立。

保持 kubelet 运行，通过 `systemctl restart` 重启 daemon。两种 Pod 的 sandbox ID、容器 ID、init PID 和启动时间保持不变，CRI 持续返回相同网络模式，CNI Pod 的地址保持不变，两条容器心跳均从 1 增至 10。清场后 CRI Pod 和容器均为零。[问题 #73](https://github.com/nautilus-runtime/nautilus/issues/73)

未过滤的 `critest v1.37.0` 在同一隔离 Unix socket 上测试 Runtime 和 Image，**107 通过、0 失败、35 跳过**（322.293 秒），结束时 CRI Pod 和容器均为零。Linux Rust 测试 137 通过、0 失败、8 项默认忽略。严格 Clippy 保持基线的 29 项诊断，全库格式检查仍涉及基线的 31 个文件。

## 2026-11-26 VM Pod 并发清理

在 pro6000 的隔离 Debian 13 KVM 节点复现 16 路 `StopPodSandbox` 在 6 秒期限内阻塞。daemon 的 7 个 sled I/O 线程同时等待由同一线程池负责的落盘任务。修复 `14868c4` 后首波耗时 397 毫秒，重复 Stop、并发 Remove 以及删除后的 Stop 和 Remove 均成功。Cloud Hypervisor 为 `v55.0`，宿主内核为 `6.12.118+deb13-cloud-amd64`，virtiofsd 为 `1.13.2`。连续 6 波各并发 16 个 VM Pod，合计 96 个 Pod、960 次热 ExecSync，整波回收 P95 为 812 毫秒。结束时本轮 Pod、容器、VM 服务、挂载、网络命名空间和 IP 租约均已回收。[基准记录](VM_AGENT_LOOP.md#16-路并发回收复验) · [问题 #66](https://github.com/nautilus-runtime/nautilus/issues/66)

集成日志轮转、VM 流式交互和安装更新后的 `2e41a9f` 在同一个隔离 Unix socket 上通过 Runtime 和 Image 的完整 `critest v1.37.0`，结果为 **107 通过、0 失败、35 跳过**（286.347 秒），结束时 CRI Pod 和容器均为零。Linux Rust 测试 136 通过、0 失败、8 项默认忽略。并发提交回归在旧版 15 秒内受控失败，修复版在 0.06 秒完成并重新打开数据库，确认只保留应存记录。严格 Clippy 的 29 项诊断与基线一致，格式检查仍涉及基线的 31 个文件。

## 2026-11-26 Pod VM 流式交互恢复

在 `pro6000` 的 Debian 13 嵌套 KVM 节点验证 `5ab551a`。宿主运行 Linux `6.12.118+deb13-cloud-amd64`，使用 Cloud Hypervisor `v55.0` 和 virtiofsd `1.13.2`。分别在交互 exec、3 MiB 二进制 stdin 和 attach 前短暂隐藏 guest vsock，并通过 CRI 确认容器状态变为 `Unknown`。恢复原 socket 后，上游 `crictl v1.37.0` 首次请求即成功，三个场景无需先调用 `ContainerStatus` 刷新。另以相同生产代码连续完成 20 次 3 MiB 二进制往返。

未过滤的 `critest v1.37.0` 使用同一个 CRI socket 的 runtime 和 image 端点，结果为 **107 通过、0 失败、35 跳过**（287.442 秒），结束后 Pod 和容器均为零。Linux Rust 测试完整复跑为 134 通过、0 失败、8 项默认忽略。严格 Clippy 与基线相同，仍有 29 项诊断。全库格式检查沿用存量差异。

## 2026-11-26 原生容器日志轮转

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）通过真实 CRI socket 验证 `ac3fec2`。原生容器在重命名旧日志后先写入一条记录，随后连续请求两次 `ReopenContainerLog`。修复版保留新旧日志各自的内容，后续输出继续进入当前文件。再次移走文件后，reopen 在输出到来前重建文件。目标路径为目录时返回 `Internal`。基线会清空替换文件并对目录返回成功。两轮均清理全部测试 Pod 和容器。[问题 #68](https://github.com/nautilus-runtime/nautilus/issues/68)

另用上游 kubelet `v1.37.2` 和集成候选版 `2e41a9f` 运行原生 CNI 静态 Pod。日志上限 4 KiB，每 3 秒检查一次。kubelet 对同一容器完成 6 次 `ReopenContainerLog`，450 条编号记录跨 6 份归档逐条核对，无丢失或重复，当前日志包含最后一次轮转后写入的完成标记。验收后 CRI Pod 和容器均为零。

Linux 串行 Rust 测试 135 通过、0 失败、8 忽略。严格 Clippy 保持基线的 29 项诊断，全库格式检查涉及基线的 31 个文件。未过滤的 `critest` v1.37.0 使用同一隔离 Runtime 和 Image socket，**107 通过、0 失败、35 跳过**，耗时 286.737 秒，无残留 Pod 或容器。

## 2026-11-25 OCI 镜像层流式解包

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）验证 Release 构建 `b5f9af9`。同一 21 层镜像依次运行 4、8、16 并发 Pod VM，全部 28 个 Pod 清理后，daemon PSS 由原版的 447.4 MiB 降到 62.9 MiB。96 MiB 的单波 PSS 增量预算在原版返回失败，在修复版通过。[分配器诊断及前后对照](VM_AGENT_LOOP.md#daemon-解包内存复验)

Cloud Hypervisor v55.0、virtiofsd 1.13.2 和真实 CRI 的 VM 工作负载与 daemon 恢复场景通过。附带的可选 `crictl` 交互用例在原版与修复版均复现失败。Linux 串行 Rust 测试 134 通过、0 失败、8 项忽略，覆盖 tar、gzip 和 zstd 的文件读取、whiteout 与硬链接。严格 Clippy 保持基线的 29 项诊断，格式检查涉及基线的 31 个文件。

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**107 通过、0 失败、35 跳过**，耗时 314.576 秒，结束时无残留 Pod 或容器。

## 2026-11-25 原生 OCI CPU 与内存原地调整

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118、systemd 257）验证 `48c4112`。未修改 resize 相关配置的 kubelet v1.37.2 通过 Pod `/resize` 完成 Guaranteed 和 Burstable Pod 的升配与降配。Guaranteed Pod 从 250m/128 MiB 调到 500m/256 MiB，再调到 300m/96 MiB。容器 ID、PID、启动时间和重启次数均保持原值，CRI、Kubernetes、容器和 Pod cgroup 以及 systemd scope 报告一致，调整结束后容器已解冻。

分别通过 systemd 和 cgroupfs 运行直接 CRI 验收。请求将内存上限降到低于当前用量的 8 MiB，并同时修改 CPU，RPC 返回 `FailedPrecondition`，两项限制都没有变化。停止并重新启动同一容器 ID 后，新进程继承调整后的限制。故障注入在部分 CPU 控制已写入、内存更新尚未提交时终止 daemon。daemon 重启后恢复旧 cgroup 值、CRI 状态和解冻状态，随后重试成功。[资源更新任务 #41](https://github.com/nautilus-runtime/nautilus/issues/41)

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**107 通过、0 失败、35 跳过**，耗时 311.270 秒，结束时无残留 Pod 或容器。Linux 串行 Rust 测试 134 通过、0 失败、8 项忽略。严格 Clippy 的 29 项诊断与基线一致，格式检查仍涉及基线的 31 个文件。

## 2026-11-25 cgroupfs 强制删除

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）复现旧版 cgroupfs 驱动的 `RemoveContainer` 超时。报错后读取 `cgroup.events` 已显示 `populated 0`，随后的目录删除成功。修复 `6fc8333` 对 libcgroups 超时后的 `EBUSY` 增加最多一秒的等待，保留持续失败时的内核错误。[问题 #57](https://github.com/nautilus-runtime/nautilus/issues/57) · [回归探针](../tests/native_cgroup_acceptance.py)

通过真实 CRI socket 连续执行 20 轮繁忙容器与空闲邻居强制删除，两者每轮首次删除均成功，所有 cgroup 目录均回收。另模拟延迟释放 cgroup，旧版在 0.166 秒报错，修复版在 0.327 秒成功。保留子 cgroup 时，修复版在 1.173 秒返回 `EBUSY`。清除子 cgroup 后重试可清理。

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**105 通过、0 失败、37 跳过**，耗时 301.874 秒，结束时 CRI Pod 与容器均为零。Linux 串行 Rust 测试 121 通过、0 失败、8 项忽略。严格 Clippy 保持基线的 29 项诊断，格式检查涉及基线的 31 个文件。

## 2026-11-25 OCI、VM 与 WASI 前台交互

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）验证 `0fe4db0`。原生 OCI 和 Cloud Hypervisor v55.0 Pod VM（virtiofsd 1.13.2，guest Linux 5.15.0-191）通过 `nautilus run` 验证 256 KiB 二进制 stdin 往返、独立 stderr、首条输出、快速退出、TTY 缩放、Ctrl-C 和本地终端恢复。原生 OCI 还验证了从继承文件的当前偏移读取和 stdout 管道写满时的 SIGINT 与 `--rm`。[OCI 与 VM 验收脚本](../tests/cli_interactive_acceptance.py)

WASI Preview 1 的两个 handler 别名共做了 9 次空输入和二进制输入测试。模块在连续两次读到 EOF 后返回 37。阻塞读期间收到 SIGINT 会取消运行，CLI 返回 130。WASI 的 TTY 请求在创建工作负载前报错。带独立工作负载可见性请求的 CRI 清单确认测试后没有 Pod sandbox 或容器。[WASI 验收脚本](../tests/wasi_cli_acceptance.py)

原生 `kubectl attach` 在真实 kubelet v1.37.2 上复验了管道 EOF、TTY 重连、窗口调整和退出码。Linux 串行 Rust 测试 126 通过、0 失败、8 项忽略，严格 Clippy 保持基线的 29 项诊断。故意让 VM init 在客户端发送输入和 resize 时退出的两项 Go 回归在旧版复现，修复后连续 10 轮通过。

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**105 通过、0 失败、37 跳过**，耗时 301.533 秒。结束时 CRI Pod 与容器均为零。

## 2026-12-09 原生 OCI Exec 的 systemd 子 cgroup（#100）

在隔离 ARM64 Linux `6.8.0-117-generic` 节点用 `crictl v1.37.0` 对照 `f624216`。init 位于已委派控制器的 `work/controller` 子 cgroup 时，基线的流式 Exec 和 ExecSync 均返回 `EBUSY`。候选版两者均退出 0，且报告的 cgroup 与 init 完全相同。

同一隔离 cgroupfs daemon 的 Unix socket 用作 Runtime 和 Image 端点，未过滤的 `critest v1.37.0` 为 **103 通过、4 失败、35 跳过**，耗时 380.296 秒。基线已复现 `rshared` 挂载传播和 capability 用例的 `NET_RAW` 失败。另两项发生在日志重开和 seccomp unconfined 用例的 `AfterEach` 清理阶段，候选版和基线定向重复各三次均通过。

Linux 串行 Rust 测试 140 通过、0 失败、8 项默认忽略。严格 Clippy 保留基线的 89 项诊断，格式检查报告与基线相同的 31 个文件。

## 2026-11-25 原生 OCI init Attach

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）使用 Kubernetes v1.37.2 验证 `f046243`。管道模式连接 PID 1，返回首条 stdout、独立 stderr 和 stdin 输入。客户端关闭 stdin 后，init 观察到 EOF，输出仍进入 CRI 日志，`kubectl attach` 返回退出码 37。TTY 模式首次接入时读取启动输出，窗口从 24×80 调到 33×101。断开后重连同一个 init，Ctrl-C 触发 init 的信号处理并返回退出码 42。删除测试命名空间后 CRI 中没有该命名空间的 Pod sandbox 或容器。[真实 kubelet 验收脚本](../tests/kubelet_oci_attach_acceptance.py)

通过真实 CRI socket，在确认另一容器已经退出后再调用 Attach，仍收到首条输出和工作负载退出码 37。Linux 串行 Rust 测试 117 通过、0 失败、8 项忽略，覆盖有界启动输出、任一通道过载时释放整个会话和快速退出。严格 Clippy 保持基线的 29 项诊断，全库格式检查仍报告存量差异。

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**105 通过、0 失败、37 跳过**，耗时 297.094 秒。结束时 CRI Pod 与容器均为零。

## 2026-11-25 后台工作负载自动回收

在 pro6000 的独立 Debian 13 节点（Linux 6.12.118、Cloud Hypervisor v55.0）验证 `nautilus run -d --rm`。OCI、Registry WASI 和 VM 均返回容器 ID，并在执行结束后回收容器及其隐式 Pod。VM 执行期间可见的宿主日志目录随后删除。CLI 对旧 daemon 在创建资源前拒绝此选项。

强制终止 daemon 后，WASI 运行实例在重启期间收敛为已退出并完成回收。另一次在独立测试服务中保留 OCI 原进程，记录 daemon PID 变化，并确认相同的容器 init PID 在新 daemon 就绪后仍存活。原进程退出后，新 daemon 回收其隐式 Pod、容器、宿主日志目录和 OCI 运行状态。

首轮 `critest` v1.37.0 的安全上下文用例因公开 Registry CDN 拉取超时失败。预拉取该用例镜像后，对同一候选版本和 socket 重跑未过滤的 Runtime 与 Image 套件，105 通过、0 失败、37 跳过，耗时 264.137 秒，结束时 CRI Pod 和容器数均为零。Linux 串行 Rust 测试为 114 通过、0 失败、8 项忽略。严格 Clippy 保持基线的 29 项诊断，全库格式检查仍报告存量差异。

## 2026-11-25 原生 OCI cgroup v2 用量

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）用真实 CRI socket 验证 `fde4793`。systemd 驱动下，运行负载的子进程增加约 1.53 秒 CPU 时间。其 init 和同 Pod 的空闲容器 CPU 增量均为 0。两容器工作集为 17,125,376 和 167,936 字节。CPU 与内存采样均与宿主 cgroup 文件核对，Pod 的计数等于两容器之和。

cgroupfs 驱动也返回了匹配的计数。强制删除负载时，首次 RemoveContainer 收到 cgroup 回收超时。基线构建也复现了该现象。两次均经重试清理全部测试 Pod 与容器。[真实 CRI 验收脚本](../tests/native_cgroup_acceptance.py) · [跟踪问题 #57](https://github.com/nautilus-runtime/nautilus/issues/57)

在 Kubernetes v1.37.2 启用 `PodAndContainerStatsFromCRI` 后，真实 kubelet 的 `/stats/summary` 分别返回忙容器 490,809,000 ns 和空闲容器 8,649,000 ns，内存工作集相差 16,908,288 字节。Linux 串行 Rust 测试 118 通过、0 失败、8 项忽略。与原生 Attach 分支联合构建后，121 通过、0 失败、8 项忽略。联合构建严格 Clippy 保持基线的 29 项诊断，格式检查涉及基线的 31 个文件。

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**105 通过、0 失败、37 跳过**，耗时 292.595 秒。结束时 CRI Pod 与容器均为零。

## 2026-11-25 原生 OCI 内存、交换和压力统计

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）验证 `848deb0`。通过真实 CRI socket 将容器 RSS、主缺页和次缺页、64 MiB 限额下的可用内存、交换空间用量和 CPU／内存／I/O 压力累计时间与所属 cgroup 文件核对。Pod CPU 和工作集等于容器之和。[回归探针](../tests/native_cgroup_acceptance.py)

Kubernetes v1.37.2 的 `/stats/summary` 返回可用内存、RSS 和缺页计数。每个测试容器的可用内存与工作集之和等于其 64 MiB 限额。完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**105 通过、0 失败、37 跳过**，耗时 381.696 秒，结束时 CRI Pod 与容器均为零。Linux 串行 Rust 测试 122 通过、0 失败、8 项忽略，严格 Clippy 保持基线的 29 项诊断。

## 2026-11-25 CRI cAdvisor 兼容扩展指标

在 pro6000 的隔离 Debian 13 节点（Linux 6.12.118）验证 `2e786b8`。CRI 返回 52 个描述符，覆盖 critest v1.37.0 要求的 45 个指标名。真实 OCI 测试写入 16 MiB 后，繁忙容器的可写层用量比空闲容器多 16,777,216 字节，同时读取到 1 个进程、4 个文件描述符和 1 个 socket。Pod 网络样本过滤了 loopback 和 cAdvisor 同样排除的接口。将同设备目录绑定到测试可写层后，CRI 省略文件系统用量，仍返回进程样本。[真实 CRI 验收脚本](../tests/native_cadvisor_acceptance.py) · [cAdvisor 接口过滤](https://github.com/google/cadvisor/blob/lib/v0.60.5/lib/container/libcontainer/handler.go#L378-L404)

真实 kubelet v1.37.2 的 `/metrics/cadvisor` 在一个原生 Pod 上观察到 47 个指标族。使用 Cloud Hypervisor v55.0 和 virtiofsd 1.13.2，在同一 CRI socket 上同时运行 OCI 与 VM Pod，列表和以 EOF 结束的流式 RPC 返回相同的 Pod、容器和指标集合。VM 通过 guest 采样发布基础 CPU 和内存指标。[扩展指标任务 #40](https://github.com/nautilus-runtime/nautilus/issues/40)

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**107 通过、0 失败、35 跳过**，耗时 301.538 秒。描述符与 Pod 指标的两项用例均通过，结束时 CRI Pod 与容器均为零。Linux 串行 Rust 测试 129 通过、0 失败、8 项忽略。严格 Clippy 保持基线的 29 项诊断。

## 2026-11-25 Pod VM guest CPU 与内存扩展指标

在 pro6000 隔离 Debian 13 节点（Linux 6.12.118、Cloud Hypervisor v55.0、virtiofsd 1.13.2）验证 `3cf1b82`。使用新 guest agent 启动真实 VM。容器 CPU 配额为 500m，负载运行后 CFS 限流周期从 11 增加到 31，同 Pod 空闲容器没有相同增量。写入 16 MiB tmpfs 后，CRI 返回增长的内存缓存计数。普通列表和以 EOF 结束的流式列表均返回对应的 Pod 和容器指标。运行时重启验收通过。附带的 `crictl exec -i` 联验首轮退出 1，同一候选重试与原基线均通过。[VM CRI 验收](../tests/vm_cri_workloads_test.rs) · [跟踪任务 #40](https://github.com/nautilus-runtime/nautilus/issues/40)

完整未过滤的 `critest` v1.37.0 对同一隔离 socket 运行 Runtime 和 Image 验收，**107 通过、0 失败、35 跳过**，耗时 306.849 秒，结束时没有 CRI Pod 或容器。Linux 串行 Rust 测试 130 通过、0 失败、8 项忽略，guest Go 测试通过。严格 Clippy 保持基线的 29 项诊断，格式检查涉及基线的 31 个文件。

## 2026-11-25 独立 CLI 与 kubelet 共用 socket

在 pro6000 的独立 Debian 13 节点（Linux 6.12.118、Cloud Hypervisor v55.0）用同一 daemon 启动真实 kubelet v1.37.2 和 Nautilus CLI。标准 CRI 清单返回 Kubernetes 创建的原生 OCI 和 VM 容器，CLI 创建的 WASI 容器仅在 CLI 清单可见。经过 65 秒，独立 WASI 容器仍可读出此前已经退出的进程日志，两个 Kubernetes Pod 保持 Running。连续十次前台 `--rm` 与一次显式删除均成功。

包含 CLI 所有权和后台回收候选的联合构建运行完整 `critest` v1.37.0，同一 Unix socket 同时作为 Runtime 和 Image 端点。105 通过、0 失败、37 跳过，耗时 294.146 秒，结束时 CRI Pod 和容器数均为零。独立测试该所有权变更的 Linux Rust 串行套件为 113 通过、0 失败、8 项忽略。严格 Clippy 保持基线的 29 项诊断，全库格式检查仍报告存量差异。

## 2026-11-25 CRI 容器生命周期事件（GetContainerEvents）

在 pro6000 的独立 Debian 13 嵌套 KVM 节点（Linux 6.12.118、Cloud Hypervisor v55.0）验证 `GetContainerEvents`。双并发 CRI 订阅端分别验证了 OCI（退出码 37）、WASI（退出码 29）、Pod VM（退出码 35）、强制删除运行中 OCI 容器与 Pod VM 级联停删五种路径，均按 `CREATED -> STARTED -> STOPPED -> DELETED` 顺序送达且携带对应 Pod 状态与同 Pod 容器快照（删除事件排除已删容器），重复 Stop/Remove 不产生重复事件，新订阅重连不回放历史事件。另一次验证直接终止运行中 VM 的 VMM，两路订阅在发起停删前均收到 STOPPED，快照将不可取得退出码的容器标为 UNKNOWN。结束时 CRI Pod 与容器数归零。

真实 Kubernetes v1.37.2 kubelet 启用 `--feature-gates=EventedPLEG=true` 后，`/configz` 报告 `EventedPLEG=true`，`/metrics` 报告 `kubelet_evented_pleg_connection_success_count 1` 与 `kubelet_evented_pleg_connection_error_count 0`；OCI（exit 37）、Cloud Hypervisor v55.0 Pod VM（exit 35）、TLS Registry 打包 WASI（exit 0）以及运行中删除的 OCI Pod 均触发 `Evented PLEG: requested pod relist after container termination` 并匹配对应 Pod UID 与容器 ID。

完整未过滤 `critest` v1.37.0 对隔离 daemon 的同一 Unix socket 同时测试 Runtime 和 Image 端点，**105 通过、0 失败、37 跳过**，耗时 308.946 秒，结束时 CRI Pod 与容器数均为零。首次复验因测试节点上两个 bridge 使用同一子网，四项联网用例超时。改用独立子网后整套通过。Linux 离线串行 Rust 测试 112 通过、0 失败、8 项默认忽略，含 4 项事件状态机与滞后订阅单测。全库格式检查报告 31 个文件有差异，严格 Clippy 报告与基线相同的 29 项诊断。

## 2026-11-25 OCI 镜像中的 WASI 命令

Kubernetes v1.37.2 在 pro6000 的独立 Debian 13 节点（Linux 6.12.118）通过 `wasi` RuntimeClass 从 TLS Registry 拉取多架构镜像。Pod 成功退出，`kubectl logs` 返回模块输出。第二个镜像只有 OCI CMD，入口经镜像内绝对符号链接解析，`kubectl logs` 与 `nautilus logs` 返回相同内容。单独运行的 CLI 也验证了镜像默认命令参数和环境变量以及请求覆盖。

日志轮转后、CRI reopen 前写入的新文件内容被保留。重启 daemon 会清理上次中断的暂存目录和无容器记录的发布目录，并保留已有容器的文件。删除 Pod 后，CRI Pod、容器和暂存目录均归零。完整 `critest` v1.37.0 联合回归见下一节。Linux 单线程 Rust 测试为 108 通过、0 失败、8 项默认忽略。全库格式检查仍有存量差异，严格 Clippy 报告与基线相同的 29 项诊断。

## 2026-11-25 OCI 镜像元数据校验

在 pro6000 的独立 Debian 13 节点（Linux 6.12.118）以 OCI WASI 联合构建验证，共用的 CRI ImageService 从 TLS Registry 拉取多架构镜像。分别篡改 registry 返回的 manifest digest、index 所选子 manifest 和 config JSON，三种拉取均被拒绝。使用 SHA-512 校验 config descriptor 的镜像仍以配置原始字节的 SHA-256 作为 CRI ImageID，kubelet v1.37.2 用该镜像成功启动 WASI 命令。

联合构建在同一 Unix socket 同时测试 Runtime 和 Image 端点。完整 `critest` v1.37.0 为 105 通过、0 失败、37 跳过，耗时 294.798 秒，结束时 Pod 与容器列表均为空。

## 2026-11-25 WASI 异步生命周期

在 pro6000 的独立 Debian 13 嵌套 KVM 节点（Linux 6.12.118）验证。忙循环和等待 WASI 时钟的模块均在仍然运行时返回容器 ID，随后从 CRI 停止并得到退出码 137。重复停止成功。前台输出和 Ctrl-C 后 `--rm` 回收通过。强制终止 daemon 后，重启在同一状态库中将原实例标为 `RuntimeRestarted`，最后 CRI Pod 和容器列表均为空。

完整 `critest` v1.37.0 使用同一 Unix socket 的 Runtime 和 Image 端点，105 通过、0 失败、37 跳过，耗时 687.680 秒。随后将入口点检查保留在 Start 调用以恢复 Create 的旧语义。该修订通过 Linux 单元测试。

## 2026-11-25 OCI、WASI 和 VM CLI

在 pro6000 的独立 Debian 13 嵌套 KVM 节点（Linux 6.12.118、Cloud Hypervisor v55.0）使用真实 daemon 验证。OCI 与 VM 的前台命令分别返回独立 stdout、stderr 与退出码 37。WASI 本地模块收到参数并返回输出与退出码 29。无输出的 OCI 命令、`-d` 后执行 `exec`、前台收到 Ctrl-C 后退出 130，以及 `--rm` 回收隐式 Pod 均通过。

完整 `critest` v1.37.0 使用同一个 Unix socket 作为 Runtime 和 Image 端点，105 通过、0 失败、37 跳过，耗时 292.075 秒。套件结束时 CRI Pod 与容器数均为零。

## 2026-11-25 CRI 有限列表流

在 pro6000 的独立 Debian 13 嵌套 KVM 节点（Linux 6.12.118）运行未过滤的 `critest` v1.37.0。Runtime 和 Image 端点使用同一个 daemon socket。包含五个列表流的初版代码通过 105 项，0 失败，37 跳过，耗时 419.113 秒。

随后用真实 gRPC 客户端对同一 daemon 上的 OCI 容器、Cloud Hypervisor v55.0 VM 容器及已拉取镜像调用五种列表流，核对 ID、父 Pod、AND 标签筛选、空结果、无重复和 EOF。该用例还发现普通容器列表漏用标签，修复后同时复验普通查询和列表流。

## 2026-11-25 Pod VM 的 CRI 用量统计

在两个隔离节点用提交 `0b1e188` 的同一 daemon 二进制运行未过滤的 critest，检验默认 OCI 后端。每轮的 runtime 和 image endpoint 均指向该节点专用的 Unix socket。两轮退出码均为 0，清理后各自的 CRI Pod 和容器数均为零。

| critest 版本 | 通过 | 失败 | 跳过 | 耗时 |
|---|---:|---:|---:|---:|
| v1.31.1 | 96 | 0 | 17 | 237.372 秒 |
| v1.37.0 | 105 | 0 | 37 | 321.110 秒 |

提交 `0b1e188` 在独立的 Debian 13 嵌套 KVM 节点通过双 Pod 验收，耗时 13.50 秒。节点使用 Linux 6.12.118、Cloud Hypervisor v55.0 和 virtiofsd 1.13.2，guest 使用 Linux 5.15.0-191。通过 CRI 在同一 Pod 的一个容器内写入 16 MiB tmpfs，再由 exec 子进程对该文件执行 12 次 SHA-256。该容器的累计 CPU 为 677,363,000 ns，内存为 19,103,744 字节。同 Pod 空闲容器分别为 24,089,000 ns 和 2,019,328 字节。

四个 CRI 用量接口均经过真实 daemon 验证。Pod 统计包含两个容器和 Pod 父 cgroup 的用量。列表按 ID、Pod 和标签过滤，另一台空 Pod 可独立取样。切断首个 Pod 的 guest 连接后，该容器的单项查询报错，另一台 Pod 仍能返回用量。[CRI 验收用例](../tests/vm_cri_workloads_test.rs)

独立节点的 kubelet v1.37.2 在 `/configz` 报告 `PodAndContainerStatsFromCRI=true`。通过 Kubernetes API 的 Node 代理读取 `/stats/summary`，其中 alpha Pod、web 和 console 容器的工作集分别为 17,350,656、17,125,376 和 217,088 字节。beta Pod 和 client 容器分别为 290,816 和 286,720 字节。重启 daemon 后两个 Pod 保持原有身份。强制终止 beta 的 VMM 后，alpha 仍能处理请求。删除 Pod 后，VMM、virtiofsd、网络命名空间和 IPAM 租约均已回收，CRI Pod 列表为空。[kubelet 验收用例](../tests/kubelet_vm_acceptance.py)

Linux 完整 Rust 测试为 104 通过、0 失败、8 项默认忽略。与主线 `12e7d5c` 对照，全库 `cargo fmt --check` 仍报告相同的 31 个文件，`cargo clippy --locked -- -D warnings` 仍报告相同的 29 项诊断。

复查 KVM 夹具时发现，最后一次重启 daemon 后，CRI 列表已清空，但三个独立运行各留下一对属于内部就绪探针的 VMM 和 virtiofsd 服务。原夹具在探针运行时终止 daemon，并开始删除临时状态目录。加入宿主资源断言后，同一场景在 13.76 秒后如实报错，保留了完整目录。分别在探针运行时发送 SIGKILL 和 SIGTERM，再从原状态目录重启，daemon 均回收了旧服务、网络命名空间、IPAM 租约和归属记录。

修正后的夹具在 CRI 公告 `vm` handler 后继续执行，关闭 daemon 后复查该次测试的资源。真实 KVM 连续三轮通过，耗时 17.84、17.33、17.22 秒。第四轮由另一 daemon 同时运行独立的 VM Pod，用例在 17.11 秒内通过。运行前后的 systemd 服务、网络命名空间、IPAM 租约和归属记录一致，独立 Pod 保持 Ready，VMM 进程 ID 未变。[夹具修复记录](https://github.com/nautilus-runtime/nautilus/issues/34)

## 2026-11-24 真实 kubelet 和 RuntimeClass

在 pro6000 的独立 Debian 13 嵌套 KVM 节点验证提交 `58e5ea5`。API server、scheduler、controller-manager、kubelet 与 kubectl 均为 Kubernetes v1.37.2，节点为 Linux 6.12.118、systemd 257.13、Cloud Hypervisor v55.0 和 virtiofsd 1.13.2，guest 为 Linux 5.15.0-191。测试通过 Kubernetes API 提交两个 VM Pod，在三个 Ready 容器上核对日志、镜像 ID、同 Pod 共享和跨 Pod 独立的 boot ID、跨 Pod HTTP、原 init 的交互式 attach、端口转发和 `kubectl exec` 传回的退出码 35。[复验脚本](../tests/kubelet_vm_acceptance.py) [RuntimeClass 和节点配置](VM_RUNTIMECLASS.md)

两个 Pod 的地址为 `10.232.0.41` 与 `10.232.0.40`。强制终止再启动 daemon 后，两个 IP、两个 boot ID 和三个容器 ID 均保持。随后向第二个 VMM 发 SIGKILL，第一个 Pod 保持原 boot ID，仍能通过 kubectl 路径提供 HTTP。kubelet 删除两者后，测试命名空间的 CRI sandbox 数归零，VMM、virtiofsd、owner 日志、网络命名空间与 IPAM 租约回到测试前状态。

guest 与宿主均读到对方写入的 hostPath 文件。ConfigMap 在 guest 中只读，kubelet 切换投影后，轮询重新打开文件取得新值。宿主 cgroup 报告 1 个 CPU、512 MiB 上限和 `memory.oom.group=1`，guest 检出一个 vCPU 和扣除开销后的内存。CRI 容器与 Pod 的批量用量查询均省略 guest 条目。默认 OCI Pod 保持 Ready，进程位于 kubelet 指定的 systemd scope。独立 WASI 模块通过同一 daemon 运行，CRI 记录退出码 23。

在同一 daemon 替换测试 CNI 配置并触发一次 VM 创建失败，CRI 和 Node 均撤回 `vm`，修复配置后两者自动恢复。以升级前的运行中 VM 验证，daemon 升级后保持 guest boot，依据 MainPID 持有的 OFD 锁登记原 inode 131691，随后 VMM 被强制终止，整个 attempt 可回收。另一台升级前已退出的 VM 保留了遗留锁的原 inode 131687，Pod 和原 IP 均成功回收。[VMM 锁的恢复规则](VM_RUNTIME.md#首版使用系统级-systemd-托管-vmm)

新版 critest v1.37.0 首轮为 101 通过、4 失败、37 跳过。两个失败涉及镜像配置 ID，另两项涉及并发 RemoveImage 和 sandbox attempt。修复后、加入 VMM 锁恢复前的 `385b34d` 为 105 通过、0 失败、37 跳过，v1.31.1 为 96 通过、0 失败、17 跳过。最终在 `58e5ea5` 上分别以同一 daemon 的 Unix socket 作为 runtime 和 image endpoint，未过滤的 **v1.37.0 为 105 通过、0 失败、37 跳过**，耗时 320.568 秒，**v1.31.1 为 96 通过、0 失败、17 跳过**，耗时 235.510 秒。另用 v1.31.1 聚焦 HostNetwork=false 的快速退出清理用例，1 通过、0 失败、112 项未选中，耗时 5.032 秒。两个独立节点在各自套件结束后均通过 CRI 确认 Pod 和容器数为零。该提交运行完整 Rust 测试得到 104 通过、0 失败、8 项默认忽略。全库 fmt 涉及与主线基线相同的 31 个文件，Clippy 在 `-D warnings` 下均报告 29 项诊断。

## 2026-11-24 Pod VM 宿主卷

提交 `66c4bc0` 在 pro6000 的 Linux 6.12.118 嵌套 KVM 节点上通过完整 critest v1.31.1。runtime 和 image endpoint 共用隔离 daemon 的 Unix socket，**96 通过、0 失败、17 跳过**，耗时 229.026 秒。首轮测试中节点的镜像仓库代理失去监听，84 项在镜像拉取时失败，12 项通过、17 项跳过。恢复代理后用同一 daemon 二进制、新状态目录和相同随机种子重跑，结束时通过 CRI 确认 Pod 和容器计数均为零。

同一提交的 Linux Rust 测试为 96 通过、0 失败、8 项默认忽略。通过独立 CRI 验收，在 Cloud Hypervisor v54.1 与 virtiofsd 1.13.2 上验证了同一普通文件以不同读写权限挂入不同容器、宿主与 guest 的双向修改、kubelet 投影目录的原子切换、两个 Pod 的隔离以及 daemon 和文件系统服务异常退出后的回收。持久化占位身份后、发布前的中断用例也验证了同名无关文件的 inode 得以保留。该 KVM 用例耗时 12.81 秒。[挂载模型和限制](VM_RUNTIME.md)

## 2026-11-24 Pod VM 工作负载和网络

在 pro6000 的 Linux 6.12.118 嵌套 KVM 节点，runtime 和 image endpoint 指向同一个隔离 daemon。对 PR #24 运行未过滤的 critest v1.31.1。提交 `302d543` 得到 96 通过、0 失败、17 跳过，耗时 244.594 秒。提交 `714ae01` 得到 **95 通过、1 失败、17 跳过**，耗时 236.036 秒。失败发生在默认 OCI 后端，HostNetwork=false 的 AfterEach 对已快速退出的容器执行 Stop 时，systemd 已回收其 youki scope。较早提交的完整套件与聚焦运行均复现过。后续提交仅调整静态错误值的写法和格式。[修复跟踪](https://github.com/nautilus-runtime/nautilus/issues/25)

`b7eb13f` 的 Linux Rust 测试为 96 通过、0 失败、8 项默认忽略。全库格式检查仍涉及基线的 31 个文件，Clippy 仍报告 29 条诊断。独立运行的真实 CRI 测试使用 Cloud Hypervisor v55.0，覆盖双 Pod 网络与 DNS、两个 OCI 容器、十次 ExecSync、超时和取消、guest 连接中断、daemon 被强制终止后的恢复、日志及重复清理。Cloud Hypervisor v54.1 在 Linux 5.15.0-191 物理宿主上另行通过双 Pod 网络测试。[运行步骤](VM_RUNTIME.md)

## 2026-11-24 VM 的交互式 CRI

在 pro6000 的隔离节点使用 crictl v1.37.0、Cloud Hypervisor v55.0 和实际 guest，通过 CRI 单独核对 Exec、Attach、PortForward。修订前标准输入的 3 MiB 二进制内容经 guest cat 只返回 2,387,968 字节。修订后 3,145,728 字节逐字节一致。另验证了独立 stderr、非零退出码、终端尺寸、重连到原 init、客户端断开时取消执行、目标端口不存在、连续转发两个连接和 guest 失联的错误。在单独的 SPDY 测试中，一条流半关闭后仍能读取，将其复位后另一条流仍能传输。

`347c4dc` 上默认 OCI 的未过滤 critest v1.31.1 为 **95 通过、1 失败、17 跳过**，耗时 245.738 秒。唯一失败是 HostNetwork=false 清理快速退出容器时缺失 systemd scope。合入 #25 对应修复后，在最终组合 `a594097` 的新状态目录重跑，结果为 **96 通过、0 失败、17 跳过**，耗时 234.533 秒。单独运行随项目引入的 SPDY 测试，36 项通过。Cloud Hypervisor v55.0 的双 Pod 测试在 15.94 秒内完成卷、流、daemon 恢复和清理的联合验收。[协议及验证步骤](GUEST_OCI_PROTOCOL.md)

## 2026-11-24 普通 OCI 容器快速退出

在独立的 Debian 13 节点（Linux 6.12.118、systemd 257、cgroup v2）上，提交 `b7eb13f` 的 `HostNetwork is false` 用例第二轮复现清理失败。daemon 已记录 init 的退出码 0，随后 systemd 回收了其 scope，StopContainer 枚举 cgroup 进程时收到 ENOENT。

提交 `ae6e5b1` 针对同一用例连续运行 8 轮，每轮均为 1 通过、0 失败、112 跳过。同一隔离 daemon 的 Unix socket 用作 runtime 和 image endpoint，完整 critest v1.31.1 为 **96 通过、0 失败、17 跳过**，耗时 237.543 秒。通过 CRI 复查，测试结束后 Pod 与容器数量均为零。另用 12 个退出码为 37 的原生 OCI 容器执行 24 次 StopContainer 和 24 次 RemoveContainer，重复停止后退出码与结束时间均保持一致。[问题记录](https://github.com/nautilus-runtime/nautilus/issues/25)

此前一次验证遇到镜像仓库代理中断，得到 12 通过、84 失败、17 跳过。代理恢复后使用新的状态目录完成验证。Linux Rust 测试 97 通过、8 项默认忽略。与基线 `20d68ed` 对照，fmt 报告同样的 31 个文件，clippy 在 `-D warnings` 下报告同样的 10 项诊断。

## 2026-11-24 Pod VM 生命周期

PR #10 的生产代码提交为 `af327ce`。用 Cloud Hypervisor v54.1 在 Linux 5.15.0-191 物理宿主验证，再用 v55.0 在同机的 Linux 6.12.118、systemd 257 嵌套 KVM 节点复验。每轮启动两个实验性 Pod VM，再通过真实 daemon 的 CRI socket 验证 guest boot ID、强制终止并重启 daemon、并发及重复 Stop/Remove、意外退出后的清理。[实验范围与运行命令](VM_RUNTIME.md#首版使用系统级-systemd-托管-vmm)

在同一嵌套节点上将 runtime 和 image endpoint 都指向隔离 daemon 的 Unix socket，运行未过滤的 critest v1.31.1。首轮冷缓存为 **95 通过、1 失败、17 跳过**，失败发生在 port-forward 用例从 GCR 拉取 nginx 镜像层时，尚未创建容器。恢复测试代理、预置 31 个按 SHA-256 核验的官方压缩层后，用全新的状态目录重跑整套，结果为 **96 通过、0 失败、17 跳过**，耗时 239.851 秒，退出码 0。17 项跳过包括 user namespace 6 项、递归只读挂载 4 项、SupplementalGroupsPolicy 2 项及默认关闭的 benchmark 5 项。该套件检验默认运行时，VM 行为另由上述双 Pod 验收覆盖。

在独立 Linux 网络命名空间以单测试线程执行 `cargo test --locked --offline`，84 项通过，3 项默认忽略。真实 VM 测试另行执行通过。额外执行两项默认忽略的 OverlayFS 测试，其中重新挂载视图的测试在本次提交和基线 `32d26c0` 上均读回了底层文件内容。两版的全库格式检查均涉及相同的 31 个文件，Clippy 均报告相同的 29 条诊断。

## 2026-11-24 拉取阶段解包

版本 `4666bb5` 通过 28 项库测试，包括解包失败后的重试、拉取日志恢复、快照复用、退役和延迟卸载。critest v1.31.1 运行镜像管理与 RemoveImage 幂等性相关的 9 项用例，9 项通过，其余 104 项未选中。独立 CRI 检查还验证了拉取超时后的四路重试和关闭 OverlayFS 后的完整生命周期。见[启动性能和测试边界](PERFORMANCE.md)。

## 2026-11-24 引擎升级验证

youki 0.8.0 通过 27 项库测试、13 项 OCI 安全配置测试和 2 项集成测试。另以 CRI 验证了 exec 退出码、工作负载退出码、NoNewPrivs、seccomp 过滤器继承、双向挂载传播及旧版容器升级。2026-08-28 的 96 项 critest 结果对应当时的引擎版本。本轮测量口径和原始数据见[性能报告](PERFORMANCE.md)。

## 基线演进

| 日期 | 结果 | 说明 |
|---|---|---|
| 2026-08-25 早 | 5 / 91 | 首次接入;根因 CRI Image.size=0 + id 填引用 |
| 2026-08-25 | 29 / 67 | size(manifest 层字节)+ identity 修复 |
| 2026-08-25 | 57 / 39 | 幂等 stop/remove、Image.uid、同 digest 归并、安全规格模块、apparmor 全绿 |
| 2026-08-25 | 65 / 31 | AppArmor 9/9 聚焦、seccomp SecurityProfile 字段提取 |
| 2026-08-26 | 72 / 24 | Image Manager 收口(引用定位、repo digests、pull deadline)|
| 2026-08-27 | **79 / 17** | DNS(search/options resolv.conf)、cap 名规范化+五 set 全加、privileged sandbox→容器继承全 caps、mount propagation 2/3(rslave/rprivate)|
| 2026-08-27 | **83 / 13** | fork-engine:seccomp 继承、cap ALL、ReadOnlyRootfs、hostPort |
| 2026-08-27 | **89 / 7** | **Streaming 5 用例全绿**(SPDY server:exec tty×2/attach/portforward×2)+ hostNetwork pod 语义修复(OOM 用例随之恢复)|
| 2026-08-28 | **95 / 1** | pod pidns 持有者 + pid/ipc namespace 语义、rbind/rshared 卷挂载、直 exec 无 wrapper、OOM 归因、EINTR 修复;余 1 为 attach 竞态(误标 AppArmor)|
| 2026-08-28 | **96 / 0 全绿(两连跑)** | **attach 终局修复**:honor CRI stdin(open_stdin 保持 init 存活,attach spawn 不再撞 Stopped)|

## 终局:96 / 0(2026-08-28,113 specs / 17 skipped 为 critest 自身架构跳过)

最后 1 个不稳定失败的全链路(每轮 ~1 个,漂移在不同 spec 名下):

- **表象**:critest 汇总把失败记在 "AppArmor permissive" 等无辜 spec 名下
  (`Expected "" to equal "hello"`)。
- **真相**:失败断言在 `streaming.go:290` —— **attach 用例**。其检测 goroutine
  (`Eventually(60s)`) 通过 `GinkgoRecover()` 把失败记到当时正在运行的下一个 spec。
- **机制**:attach 容器是 `Stdin:true` 的 `/bin/sh`。nautilus 原先不接 stdin →
  sh 瞬间 EOF 退出 → 容器 Stopped。attach 拨号时 libcontainer tenant exec 拒绝
  `incompatible container status: Stopped` → spawn 失败 → error 流通知路径又未
  送达(客户端把**空** error 流 EOF 解码为成功,见 client-go errorstream.go:
  `watchErrorStream` 空 payload → nil)→ `StreamWithContext` 干净返回 → attach
  spec "通过" → pod 被删 → goroutine 60s 必然超时 → 污染下一个 spec。
- **修复**:honor CRI `ContainerConfig.stdin` —— `open_stdin` 下 daemon 创建
  stdin 管道并把写半端停靠(`close_container_stdin` 于 stop/remove 释放),
  init 阻塞在空闲 stdin 上保持 Running(与 containerd 行为一致)→ attach spawn
  稳定成功。
- 佐证:containerd 能过该用例正因其为 stdin 容器保持 stdin 基础设施,init 不会提前退出。

## 2026-08-28 89→96 全过程要点

| 类别 | 修复 |
|---|---|
| NamespaceOption HostPid/HostIpc + pid=POD | pod 级 PID ns 持有者(`fork_pidns_holder`,parked grandchild + bind-mount ns 句柄);容器 `__POD_PIDNS__` 占位替换;pid=NODE/CONTAINER 独立 ns;host ipc 依赖 `kernel.shm_rmid_forced=0`(已持久化 sysctl.d) |
| Mount readonly/rshared | 卷挂载改 `rbind`;rshared 需要 fork 侧 prepare_rootfs 放行 → fork 分支 `fix/rootfs-propagation-recursive` (2b4cdda) |
| fork 回归排查 | b51cb5c/6a0d9e8(纯 SIGCHLD init-clone)导致 tenant waitpid/reaper ECHILD,git bisect 定位后弃用,回 2867015 + rshared 补丁 |
| 直 exec | 去掉 shell wrapper:workload 直 exec 为容器 init/tenant,退出码诚实、pid1 语义正确 |
| stdio 管道 | socketpair 不可经 /proc/self/fd 重开(ENXIO)→ 全改 pipe;tokio UnixStream 包 pipe 报 ENOTSOCK;AsyncFd(epoll)+fork 会卡死 gRPC accept loop → **阻塞线程 + EINTR 重试**(read/write 均) |
| OOM 归因 | start 时 system.slice oom_kill 基线 + 30ms scope memory.events 轮询 + `oom_killed()` 兜底;exit 137 → reason=OOMKilled |
| fd 泄漏 | pidns 持有者继承全部 daemon fd → 全量跑挂 EMFILE;`close_out_inherited_fds()` 关闭 >2 |
| 网络 | 宿主残留 docker br-\* 桥占 172.20.0.0/16 与 nautilus0 冲突 → 删除后 multi-container 网络恢复 |
| 可观测 | 流服务器会话/流/tenant 生命周期插桩;exec 泵 EINTR 重试与退出原因日志;`tracing-log` 桥让 spdystream-rs 内部日志可见 |

## Streaming 实现纪要(2026-08-27,5/5)
- `src/cri/streaming.rs` + `spdystream-rs 0.1.2`;SPDY remotecommand v4 +
  portforward.k8s.io;三个 CRI RPC 返回 `http://127.0.0.1:{port}/{mode}/{token}`
- 协议要点:token 承载全部会话参数(critest 不回传查询参数);通道由
  `streamType` 头区分;101 必须回显 X-Stream-Protocol-Version;exit code 走
  error 流 metav1.Status;v1 portforward 为纯字节中继;请求流不带 `:path`
  伪头 → 用 parse_upgrade_request/Connection::serve 自行拼装以解析路径
- 后端 `SandboxBackend::exec_stream`:libcontainer tenant + socketpair stdio,
  WNOHANG reap;断连 SIGKILL 防泄漏
- 已知限制:attach=容器内新起 /bin/sh(主进程 stdio 文件化,无法注入 stdin);
  tty 无真实 PTY(critest 断言仅内容);debug 日志级别下 libcontainer 行会泄入
  exec 输出(INFO 干净)
- (attach 客户端 goroutine 偶发竞态已由 stdin honor 修复终结,见上 96/0 终局)

## 关键经验 / 已修复的坑
- libcontainer 0.7 seccomp 加载路径:spec 省略 noNewPrivileges → 前置加载(cap-drop 前)成功;
  有 NNP 键 → 后置加载 → EPERM
- tenant exec 的 seccomp/readonlyPaths 等 spec 应用:已通过 fork libcontainer 解决
  (Bevisy/youki rev 25338b60 起 tenant 保留 seccomp/maskedPaths/readonlyPaths/rootfsPropagation)
- runc-CLI exec 读不了 libcontainer 0.7 的 state(工厂 panic) — 不能用作 exec 退路
- cap 名须 CAP_ 前缀;adds 须进全部五个 capability set,否则 drop_privileges 报错
- 旧版对 privileged 的继承行为已由 [NT-01](#nt-01-和-nt-03-验证) 修正。

## 2026-08-27 fork-engine 方案(82/14)

- **fork libcontainer**:Bevisy/youki rev 25338b60 — tenant(exec) 保留
  seccomp/maskedPaths/readonlyPaths/rootfsPropagation;nautilus [patch] 指向 fork
- 成果:seccomp default+localhost ✓(chmod 400 / 被拦)、cap ALL add/drop ✓
  (CAP_ALL normalize 展开 41 全量)、ReadOnlyRootfs ✓(dual-stream stdout/stderr 分离)、
  exec inherits apparmor/NoNewPrivileges
- 附属:OOMKilled reason 已实现(exit137+cgroup oom_kill),用例仍挂因 busybox dd
  不真正超限(环境/命令语义,非实现缺陷);AppArmor enforce 3 项仍挂(exec 的 apparmor
  profile 应用在 tenant 中需进一步验证)
- hostPort 通过(loopback forwarder 抽公共 helper,CRI 沙箱路径同享)→ **83/13**
- 剩余 13:Streaming 5 · NamespaceOption 2(exec ns 死锁) · AppArmor enforce 3 ·
  OOM 1(busybox dd 不超限) · Mount readonly 1(mount 语义) · rshared 1(引擎限制)

## 剩余 13 项逐条根因(2026-08-27 深挖结论)
- Streaming 5(exec tty ×2 / attach / portforward ×2):CRI v1.31 用 SPDY remotecommand,
  需实现 streaming server(网络层自研,数千行)→ 下轮专项
- ContainerPID / HostIpc 2:独立 pid/ipc ns 容器 exec 在 libcontainer 消息握手 hang
  (非 seccomp——nnp true-only 修正后仍挂)→ fork 深修
- AppArmor enforce 3:profile 已 load、bundle apparmorProfile 正确、with_apparmor 已传,
  但 exec 进程未进容器 AppArmor 域(宿主 LSM×tenant 应用点)→ 待查 apply 静默失败
- OOMKilled 1:reaper+cgroup 事件检测已实现;critest 命令 dd bs=20M 在
  busybox+8/16MB cgroup 下秒退 exit0(未真正 OOM,cgroup MemoryMax 已由 systemd 设置)→ 环境/命令语义
- Mount readonly 1:ro bind 生效(touch 被拒),但用例需容器内 tmpfs 子挂载可写,
  exec mount 语义待核
- rshared 1:libcontainer prepare_rootfs 拒绝 rshared rootfsPropagation(engine)

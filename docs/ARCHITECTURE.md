# Nautilus 架构设计文档

> 2026-11-24 更新了 Pod VM 路径。OCI 和 WASI 的历史测试数据及度量以各自的验证日期为准。
> 测试基线见 [CRITEST_RESULTS.md](CRITEST_RESULTS.md),规划见 [DEVELOPMENT_ROADMAP.md](DEVELOPMENT_ROADMAP.md)。

## 1. 项目定位

Nautilus 是 Rust 实现的 Kubernetes CRI 兼容容器运行时,差异化方向是
**多沙箱统一运行时**:单二进制(~10MB 级、空闲 PSS 实测 10 MiB)同时纳管
runc 容器与 WASM 工作负载，生命周期策略用 Wasm 进程内热插拔。
启用 `vm` 的节点为每个 PodSandbox attempt 启动独立的 Cloud Hypervisor 与 virtiofsd。系统级 systemd 持有两个服务，自研 guest agent 通过 runc 管理该 Pod 的 OCI 容器。nautilusd 重启后核对服务、socket 和 guest 启动身份，再恢复管理。[VM 运行时设计](VM_RUNTIME.md) · [RuntimeClass 节点配置](VM_RUNTIMECLASS.md)

| 问题 | 回答 |
|---|---|
| 为什么要 Rust? | 可直接调用 Wasmtime 和 libcontainer，独立选择工作负载的托管方式 |
| 为什么不用 containerd/CRI-O? | 单二进制多引擎、默认加固、常驻 <10MB,三者无现成方案同时满足 |

## 2. 总体架构

```
   nautilus (docker 风格客户端)          kubelet / crictl / critest
            │ CRI gRPC (UDS)                    │ CRI gRPC (UDS)
            └──────────────┬─────────────────────┘
                           ▼
        /run/nautilus/nautilus.sock (0660, root:root)
   ┌──────────────────────────────────────────────────────────┐
   │                    nautilusd (单进程)                     │
   │  ┌────────────────────────────────────────────────────┐  │
   │  │ CRI gRPC 服务 (tonic/prost, CRI proto 43 RPC)      │  │
   │  │  RuntimeService · ImageService · Version           │  │
   │  │  Streaming server (SPDY: exec/attach/portforward)  │  │
   │  └───────────────┬────────────────────────────────────┘  │
   │  ┌───────────────▼───────────────┐   ┌────────────────┐  │
   │  │  Sandbox 路由 (runtime_handler)│   │  PolicyEngine  │  │
   │  │  ┌────────────┐ ┌───────────┐ │   │  (wasmtime,    │  │
   │  │  │ RuncSandbox│ │WasmSandbox│ │   │   进程内热加载) │  │
   │  │  │(libcontainer)│ (wasmtime) │ │   └────────────────┘  │
   │  │  └────────────┘ └───────────┘ │                       │
   │  └───────────────────────────────┘                       │
   │  ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌────────────┐  │
   │  │ 网络/podnet│ │ 存储/pull │ │ 状态/sled │ │ 安全 (spec)│  │
   │  └──────────┘ └──────────┘ └──────────┘ └────────────┘  │
   └──────────────────────────────────────────────────────────┘
```

Pod VM 的组件分布在宿主与 guest 两侧。CRI 仍通过同一 Unix socket 进入 nautilusd。

```text
nautilusd ── systemd ── Cloud Hypervisor ── Pod guest
    │                                         ├── Nautilus guest agent ── runc
    ├── 认证的 vsock ───────────────────────────┘
    └── 每 Pod 的 virtiofsd ─── rootfs 和该 Pod 请求的卷
宿主 CNI ── Pod netns / TAP ── guest NIC
```

WASI 容器由 daemon 内的 Wasmtime 执行。CRI 先持久化 Running，再放行该次执行。CPU 密集的 guest 由 epoch 驱动让出调度，等待 WASI 时钟或异步日志 I/O 的任务也能由 Stop 取消。daemon 重启时将上一实例留下的 Running 记录收敛为 RuntimeRestarted，以便 kubelet 按 Pod 重启策略处理。

### 技术栈(实际依赖)

| 领域 | 选型 | 说明 |
|---|---|---|
| 异步运行时 | tokio 1.x | 全 feature |
| gRPC | tonic 0.12 + prost 0.13 | UDS 监听 |
| OCI 容器引擎 | **youki libcontainer 0.8.0** | 默认在 OCI 托管进程内运行，支持外部 runc 驱动。exec 继承 OCI 安全设置的差异见[依赖说明](../vendor/libcontainer/NAUTILUS.md)。 |
| WASM | wasmtime 26 + wasmtime-wasi 26 | 沙箱执行 + 策略引擎复用 |
| 镜像分发 | oci-distribution 0.11(rustls) | 原生拉取,零 docker CLI 依赖 |
| 流式协议 | spdystream-rs 0.1.2 | remotecommand v4 与 port-forward。原生 OCI 与 VM 均可连接原 init 和调整其 PTY 窗口，VM 的端口转发由 guest 拨号。 |
| 状态存储 | sled 0.34 | PodState/ContainerState 持久化 |
| OCI 类型 | oci-spec 0.10 | spec 生成 |
| 安全 | nix / libc / libseccomp | ns、mount、cap、seccomp |

## 3. 源码结构

```
src/
├── main.rs               # nautilusd 入口:参数、配置、服务装配、信号处理
├── bin/nautilus.rs       # docker 风格客户端(经 CRI gRPC 操作 daemon)
├── core/
│   ├── config.rs         # TOML 配置(serde;未知节忽略,向后兼容)
│   ├── error.rs          # thiserror 错误体系
│   └── state.rs          # sled 状态持久化
├── cri/
│   ├── runtime_service.rs# RuntimeService:Pod/容器生命周期编排
│   ├── image_service.rs  # ImageService:pull/list/remove/status
│   ├── streaming.rs      # SPDY 流式 server(exec/attach/portforward)
│   └── version.rs        # Version RPC
├── sandbox/
│   ├── mod.rs            # Sandbox trait + ResourceLimits 等抽象
│   ├── runc_backend.rs   # libcontainer 进程内实现(exec-runc 兜底)
│   ├── wasm_backend.rs   # wasmtime WASI 实现
│   └── spec.rs           # CRI 安全上下文 → OCI spec(seccomp/AppArmor/caps)
├── runtime/
│   ├── pod.rs            # PodState(pod 级 netns/pidns/ipcns 持有者语义)
│   └── container.rs      # ContainerState / WorkloadSpec
├── network/
│   ├── podnet.rs         # pod netns holder(fork + unshare + bind-mount)
│   ├── cni.rs            # CNI chain 执行器(stdin JSON / stdout Result)
│   ├── bridge.rs         # nautilus0 网桥
│   ├── publish.rs        # hostPort 发布(loopback forwarder)
│   └── sysctl.rs         # sysctl 作用域路由
├── storage/
│   ├── pull.rs           # 原生 registry 拉取(内容寻址层缓存、Basic auth)
│   ├── unpack.rs         # layer 解包(whiteout/opaque、路径穿越防护)
│   └── image.rs          # 镜像记录(tags/repo digests 归并、引用定位)
├── policy/mod.rs         # Wasm 策略引擎(hooks、fuel、timeout、热加载)
├── vm/                   # Pod VM 服务归属、资源、guest 协议和流式传输
└── proto/                # 从仓库的 Kubernetes CRI v1 proto 生成绑定
```

## 4. 关键抽象与流程

### 4.1 Sandbox trait(多后端路由)

```rust
// src/sandbox/mod.rs
#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle>;
    async fn start(&self, h: &SandboxHandle) -> Result<()>;
    async fn stop(&self, h: &SandboxHandle, force: bool) -> Result<()>;
    async fn stats(&self, h: &SandboxHandle) -> Result<SandboxStats>;
    fn handles(&self, class: &str) -> bool;   // RuntimeClass 匹配
}
```

- `runtime_service.rs` 面向该 trait 编排;后端按 CRI
  `RunPodSandboxRequest.runtime_handler` 路由(未知 handler 按 CRI 规范拒绝)。
- K8s 用户侧声明 `runtimeClassName: wasi` 即路由到 wasm 引擎;config
  `[sandboxes]` 段控制 `default_handler` / `wasm_enabled`。
- PodState 记 `runtime_handler`、ContainerState 记 `sandbox_kind`
  (serde default 向后兼容旧状态文件)。

### 4.2 原生 OCI 后端

- 默认 `ContainerBuilder::as_init().build()` + `start/kill/delete`,
  fork 在 `spawn_blocking` 执行;`runtime.runc.driver = "exec"` 回退子进程方案。
- 工作负载**直 exec**(无 shell wrapper):容器 init/tenant 退出码诚实、pid1 语义正确。
- CRI LinuxContainerResources → `ResourceLimits` → OCI `linux.resources`
  (cpu shares/quota/period/cpuset/memory,仅写非零约束)。
- **init stdio** 使用可经 `/proc/self/fd` 重开的 pipe，TTY 容器使用独立 devpts 内的 PTY。阻塞读写线程将输出写入 CRI 日志，并通过有界队列送给 Attach 客户端。
- 两个驱动都在 create 后、start 前记录 init 的 cgroup 和父级 `oom_kill` 基线。结合自身 `memory.events` 采样和父级回读判断退出码 137 是否为 OOMKilled。外部驱动按 bundle 的 init PID、OCI cgroupsPath 和实际成员关系定位 cgroup v2，拒绝采集其他容器的 scope。
- 托管进程启用 Linux child subreaper，按 PID 回收 init。外部驱动的 daemon 另行启用 subreaper，按 PID 回收通过它启动的 exec 进程。删除 HostPID 工作负载时，其他进程组的子进程也可能被收养。删除后用 pidfd 和所属 cgroup 核对身份，只回收该容器的已退出子进程。
- 日志:CRI LogPath 标准落盘(RFC3339 行格式、append、rotate 后 reopen)。

#### Daemon 重启与升级

每次原生 OCI Start 都由 `nautilusd --oci-supervisor` 托管一个 init。复用同一二进制，托管进程不打开 sled、不监听 CRI。daemon 通过私有 socketpair 传入本次启动参数。托管进程持有管道或 PTY、写入 CRI 日志、观察 OOM 和 waitpid，通过有界队列为当前 daemon 提供 Attach。部署需保留 systemd 的 `KillMode=process`。

实例 UUID、节点 boot ID、进程 PID 和启动时钟记录在 bundle 下仅属主管理的 `.supervisor` 目录中。托管进程原子更新 `owner.json`，记录退出状态后自行结束。新 daemon 先核对本次实例、进程身份及 Unix socket 对端凭据，再建立新的转发通道。旧的 SPDY 连接会断开，客户端需重新请求 Attach。离线期间的历史输出可通过 CRI 日志读取。若仅托管进程丢失，确认对应 init 已消失后才以 `SupervisorLost` 和未知退出码 -1 收敛。

参考 [containerd Runtime v2](https://github.com/containerd/containerd/blob/main/docs/runtime-v2.md) 的 shim 生命周期分离和 [Docker live restore](https://docs.docker.com/engine/daemon/live-restore/) 对离线日志管道容量的说明。按容器托管可单独处理退出、回收和故障，代价是每个存活的 init 多一个进程。若规模测试表明此项限制密度，再评估按 Pod 共享托管进程的成本和故障范围。[重启、升级及内存对照](CRITEST_RESULTS.md#nt-07-验证)。

升级前已在旧式 daemon 内启动的容器无法补领已关闭的文件描述符。需要连续日志和重新 Attach 时，在升级后重建这些容器。接管要求同一台运行中的主机、相同驱动、兼容协议和相同状态目录。主机重启、变更驱动和跨节点迁移不在保证范围。

#### 单容器检查点

`CheckpointContainer` 支持 systemd 与 cgroup v2 下由 `runtime.runc.driver = "exec"` 启动的原生 OCI 容器。runc 挂载私有 cgroup 命名空间，init 的 stdout 和 stderr 经独立管道进入 CRI 日志，runc 自身的诊断写入 bundle 的 runc.log，避免 CRIU 解析容器外的宿主日志挂载。daemon 通过 `criu check` 探测节点能力，再核对 runc 报告的运行状态、容器 ID、PID、bundle 和专属 scope。无法捕获的工作负载会返回错误。默认 libcontainer、VM 和 WASI 尚不支持该操作。

调用方给出受信任目录中的绝对归档路径。超时为正数时按秒计，为零时沿用 `cri.request_timeout`，包含等待 Pod 操作锁的时间。daemon 在持锁的工作线程内调用 `runc checkpoint --leave-running`，核对 cgroup 已解冻以及源实例仍在运行。超时或断连后工作线程终止其工具进程组，通过已打开的 cgroup.freeze 检查并清除残留的冻结请求，清理临时文件后释放锁。仅仍在等待的 RPC 能将同目录的临时文件发布到目标，已存在的文件不会被覆盖。RPC 超时后清理可能仍在进行。

归档是权限为 `0600` 的 tar，含 `checkpoint/` 下的 CRIU 镜像、OCI `spec.dump` 和 `manifest.json`（格式 `nautilus.process.v1`、镜像身份、架构、内核和工具版本）。进程内存和环境变量可能含凭据，文件应仅供节点管理员取证，使用后及时删除。归档不包含可写根文件系统或外部卷，不能用来调用 `RestorePod`。详见[设计取舍](CRI_FOLLOW_UP.md#p2-checkpoint--restore)。

#### 同节点 Pod 检查点与恢复

`CheckpointPod` 和 `RestorePod` 额外要求 `storage.overlay.enabled = false`、CRIU 4 或以上和 GNU tar。仅接受受信任的节点管理员提供的本机目录。调用方需设置 gRPC deadline，options 留空。支持独立 PID、使用 Pod 网络的非特权 OCI 容器。私有 IPC 可单独捕获。使用共享 IPC 时需同时选择所有运行中的共享成员。冻结后如果发现共享 tmpfs 已使用、SysV IPC 对象或 POSIX 消息队列，操作会失败并解冻。runc 逐容器恢复时加入新 Pod 的 IPC 命名空间，无法还原多个容器共同使用的内核对象。旧版私有 IPC 归档恢复时使用显式 CONTAINER IPC。外部卷、设备、交互输入、TTY、宿主命名空间和跨节点迁移不在支持范围内。CRIU 无法捕获的内核对象（如某些连接）会使操作失败。

1. 调用方提供现有的空目录和非空、无重复的容器 ID 列表。daemon 持有 Pod 操作锁，检查所有成员，再设置各自的 `cgroup.freeze`。所有 `cgroup.events` 确认冻结后才开始第一次 dump。每个容器的 CRIU 镜像与完整根目录一起打包。整个窗口内保持冻结，耗时与镜像和可写数据量有关。成功、工具失败和取消均尝试解冻所有成员。客户端断连后工作线程继续清理。
2. 完成解冻后计算各包的 SHA-256，用节点 `runtime.state_dir/checkpoint-v1.key` 签署清单（HMAC-SHA256），最终通过一次目录重命名发布。密钥在符合条件的容器准备时生成，权限为 0600。删除密钥将使历史归档不可恢复。归档包含明文内存、进程配置和文件，请保护目录和密钥，使用后清理归档。
3. `RestorePod` 验证清单、平台和工具版本，按名称匹配目标配置。镜像身份、命令、环境、凭据及隔离设置必须匹配。新建的沙箱提供网络、cgroup 和日志路径。各包复制到独立位置并验证摘要后才解包，原目录保持不变。失败时回收本次创建的容器、网络和沙箱。
4. 返回的新容器均为 CREATED，直到各自的 `StartContainer` 才执行 `runc restore`。缺失进程镜像时拒绝启动。此接口供受信任的 CRI 客户端使用，不能用单容器的取证 tar 代替 Pod 检查点。

### 4.3 pod 级命名空间持有者

RunPodSandbox 时创建常驻 holder 子进程(均 fork → unshare → fork 孙进程,
creator 写握手 pipe 后退出;孙进程 park 保持 ns 存活;holder 会
`close_out_inherited_fds()` 防 fd 泄漏):

| ns | holder | 用途 |
|---|---|---|
| net | unshare(CLONE_NEWNET),bind-mount `/proc/<pid>/ns/net` → netns 目录 | CNI 挂网;同 pod 容器共享 |
| pid | unshare(CLONE_NEWPID),bind-mount ns/pid | 容器 spec `__POD_PIDNS__` 占位替换;pid=POD 共享 |
| ipc | unshare(CLONE_NEWIPC)，固定在 `/run/nautilus/ipcns/<pod-id>` | 共享 SysV IPC，应用 IPC sysctls |

原生 OCI 默认在 RunPodSandbox 创建 IPC 命名空间和一份 64 MiB 的 tmpfs。容器共享 `/dev/shm`，用户映射 Pod 使用相同的 ID 映射视图。显式指定的同路径挂载优先。重启后，新成员复用已有资源。缺少共享资源时创建失败。Stop 先停止所有成员，再卸载共享内存并释放 IPC 持有进程。旧记录保留原来的命名空间和挂载行为，重建 Pod 后获得新语义。

沙箱指定 NODE 时使用节点 IPC 和节点的 `/dev/shm`。普通 Pod 的成员不能单独申请 NODE。CONTAINER 使用独立 IPC 和 tmpfs，TARGET 暂不支持。

NamespaceOption:HOST(省略 ns 类型)/ POD / CONTAINER / NODE 各自落位;
hostNetwork 为 pod 级字段,容器强制继承(跳过 netns/CNI/port-publish)。

### 4.4 网络

- CNI 执行器:按 chain 顺序 exec 插件;conflist 顶层 name/cniVersion 注入;
  loopback 用 `CNI_IFNAME=lo`,其余 eth0;ADD 结果 IP 写入
  PodSandboxStatus.network.ip;Stop 级联 DEL + 杀 holder + umount(MNT_DETACH)。
- 原生 OCI 的 CRI Status 每次按文件名顺序检查首份 CNI 配置、插件和 IPAM 的执行权限。探测不写配置，也不运行 ADD。缺少依赖或配置解析失败时，NetworkReady 返回 false 和原因。普通 Pod 返回 Unavailable，显式 hostNetwork 仍可创建。修复后下次请求重新检查。默认使用外部 runc 时，RuntimeReady 还检查其可执行文件。
- conf_dir 为空时在首次使用网络时生成默认 `10-nautilus.conflist`(loopback+bridge+host-local,
  ipMasq=false 避免 iptables 依赖)。
- hostPort:loopback forwarder(沙箱与流式路径共享 helper)。

### 4.5 镜像(原生分发,零 docker 依赖)

- `pull.rs`:oci-distribution rustls 客户端;sha256 流式校验;层缓存
  `<image_dir>/layers/<digest>.blob`。`storage.registry_mirror` 以单一前缀重写拉取地址，也会改写显式指定的非 Docker Hub 仓库。
- 镜像 config(entrypoint/cmd/env/workdir)从 registry 取 typed ConfigFile。
- 认证:CRI AuthConfig(username/password + base64 auth)→ Basic 认证。
- 语义:Image.ID = config digest;size = manifest 层字节;同 digest 多 tag
  归并单记录;remove 为 docker untag 语义;引用定位器支持精确键/tag/digest/ID 前缀。
- manifest+config 本地缓存 → 已缓存镜像的 create 完全离线。
- 删除最后一个索引引用时，先持久化对应配置摘要到 `image_dir/.retired-images-v1/`。后台回收器在启动、删除和重试周期检查待办。拉取和创建持有共享锁，回收器只在无在途使用者时取得独占锁。已重新拉取的镜像取消回收。现有容器和镜像卷继续保护对应内容。仅删除待回收清单独占的层，先删除层，再删除清单，最后清除待办。遇到清单损坏或身份缺失时保留内容。没有明确删除记录的历史文件、容量阈值和按年龄淘汰不在此路径处理。
- `ImageFsInfo` 按已分配的 512 字节块计费，按设备和 inode 对硬链接去重。镜像缓存和不可变快照位于同一设备时合并统计，分盘时分别报告并另列容器目录的独占使用量。符号链接只统计链接本身。扫描超时或失败时省略对应数值，CLI 显示 unknown。

#### OCI 根文件系统快照

启用 OverlayFS 时，`PullImage` 成功返回前会准备好可复用的镜像树。拉取先解析平台 manifest，
再在 `storage.container_dir/.snapshots-v1` 的临时目录探测挂载能力，按层解包并应用 OCI whiteout、权限和属主。
解包在镜像索引锁之外进行。成功后写入拉取日志，在分片锁内以原子重命名发布镜像树，再更新标签和索引。
解包失败会丢弃临时树，原有标签继续可用。进程在提交阶段退出时，下次启动根据日志和本地压缩层完成发布。

缓存键由镜像配置摘要和平台 manifest 摘要组成。旧缓存缺少 manifest 摘要时使用完整 manifest 派生键。
重复拉取复用已发布的树。正常的 `CreateContainer` 只需固定这棵树并准备容器的可写层。
对升级前只缓存了压缩层的镜像，或直接发起的创建请求，仍可在创建时补建镜像树。

每个 bundle 独占 OverlayFS 的 upper 和 work。创建和启动分别在短生命周期线程的挂载命名空间内挂载 rootfs，启用 inode 索引以保留硬链接写时复制语义。操作结束即释放该线程的挂载，运行中的容器保留自己的视图。镜像树是只读 lower，
容器写入及运行时生成的 hosts、resolv.conf 都进入各自的 upper。bundle 和缓存之间的
硬链接把镜像树的生命周期与容器绑定，两者放在同一文件系统。删除镜像的最后一个索引引用后，
空闲快照立即回收，仍有容器引用的快照延迟到最后一个 bundle 卸载删除后回收。
显式重新拉取同一镜像可撤销待回收标记。压缩层仍使用原有镜像缓存。

`[storage.overlay].writable_layer_limit_bytes` 为每个新原生 OCI 容器的 upper 和 work
设置同一个文件系统项目硬配额，默认 `0`，表示关闭。启用时填写 1024 的整数倍，并为
`storage.container_dir` 所在的 XFS 或 ext4 启用项目配额强制执行（`prjquota`），ext4 格式还需包含
`project` 和 `quota` 特性及项目配额 inode。宿主内核须支持 `quotactl_fd`。同一文件系统上将
`0x4e410000` 到 `0x4e41ffff` 的项目 ID 留给一个 Nautilus daemon，且容器目录父级须使用默认项目 ID。
配额由内核随可写层保留，修改配置只影响随后创建的容器。空间分配触顶后返回 `EDQUOT`，XFS 也可能返回 `ENOSPC`。
启用配额时，如果挂载或后端条件无法创建受限的 OverlayFS 可写层，原生容器创建会返回错误。
绑定挂载、CRI 日志、共享镜像和构建缓存分别由各自的存储控制管理，VM 和 WASI 也有独立的存储路径。
此选项限制常规文件写入。对可改动文件系统项目属性的工作负载，仍应使用专用文件系统或外部存储隔离。
[Docker overlay2 配额](https://docs.docker.com/reference/cli/dockerd/) · [Linux 配额接口](https://man7.org/linux/man-pages/man2/quotactl.2.html)

启动时清理未完成发布的临时树和未写入容器状态的受管 bundle。已创建或已停止的容器
在 Start 时用原 upper 重新挂载；Pod 辅助进程不会将其他容器的挂载保留在守护进程的命名空间中。删除时先结束运行时实例，再释放 bundle 和引用。
升级前创建的普通 rootfs 继续使用原目录。宿主不支持 OverlayFS 时可自动回退到逐容器解包，
双向传播（rshared）的宿主卷使用逐容器解包以保留宿主挂载传播关系。也可设置 `storage.overlay.enabled = false` 为新容器显式选择此路径。WASI 不经过 OCI 快照。

#### 原生 OCI 只读镜像卷

kubelet 先调用 `PullImage`，再把返回的镜像 ID 放到 `Mount.image.image`。原生
`runc` handler 在创建容器时解析已拉取的镜像，固定仓库摘要并核对本地清单的配置摘要。
`ContainerStatus.mounts[].image.image_ref` 返回卷镜像的配置摘要，`host_path` 留空。
VM 和 WASI 不接受镜像卷。

每个容器在自己的 bundle 中按镜像 ID 各解包一次。卷与容器可写层分离，同一镜像的多个
挂载共用一棵目录树。删除缓存或重新拉取标签不改变已创建的卷。容器创建失败或删除时，
卷随 bundle 回收。这会增加解包时间与磁盘占用，卷数据不计入可写层配额。

镜像卷要求只读、私有传播且不能同时指定宿主路径。非空 `image_sub_path` 必须是相对路径，
不能含 `..` 分量。Nautilus 用 pathrs 在镜像根目录内解析符号链接，只接受已存在的普通文件
或目录。OCI 使用 `bind,ro,nosuid,nodev,rprivate`，仅在请求显式指定时添加 `noexec`。
不支持的挂载选项、SELinux 重标记和 ID 映射会导致创建失败。

### 4.6 流式 server(exec / attach / portforward)

`src/cri/streaming.rs` + spdystream-rs,SPDY/3.1 remotecommand v4.channel.k8s.io
+ portforward.k8s.io;三个 CRI RPC 返回 `http://127.0.0.1:{port}/{mode}/{token}`,
监听 127.0.0.1:0 懒启动。

协议要点(对实现有决定性影响):
- critest 不回传查询参数 → **会话参数在 CRI RPC 时全部注册进 token**
- 通道靠 SYN_STREAM 的 `streamType` 头区分(error/stdin/stdout/stderr/resize);
  portforward 为 data/error + port + requestID 头
- 101 响应必须回显 `X-Stream-Protocol-Version`,否则客户端拒绝
- Go 客户端 SPDY 请求流不带 `:path` 伪头 → 用 parse_upgrade_request +
  Connection::serve 自行拼装解析路径
- 退出码走 error 流 metav1.Status JSON(空 EOF = 成功);v1 portforward 纯字节中继
- 两个原生驱动的非终端 Exec 使用独立管道传递 stdin、stdout 和 stderr。外部驱动通过 `runc exec --detach --pid-file` 取得容器内命令对应的宿主 PID。断连时关闭退出结果接收端，负责 waitpid 的工作线程只向仍未回收的子进程发出 SIGKILL。两个驱动的 ExecSync 均在超时或断连后终止并回收该命令。每次请求用两个匿名临时文件分别接收 stdout 和 stderr，各最多返回 16 MiB。命令退出后直接读取文件，无需等待后代关闭管道。

- 原生 OCI Attach 的 token 绑定现有 init 实例。首个输出客户端最多回读每个通道最早的 16 KiB，随后接收实时输出。stdin 同时由一个客户端使用。断开连接释放其写入权，`stdinOnce` 同时关闭 pipe 写端或向 canonical PTY 发送 EOF 字符。
- 原生 OCI Attach 要求 init 由当前 daemon 启动。两个驱动的 Attach 和 Exec 均支持管道和真实 PTY。libcontainer 直接交付每次终端 Exec 的 PTY 主端。终端命令与普通命令沿用相同的身份、安全设置和 cgroup。
- libcontainer 在单线程的 init 和 exec 子进程中用 libc 清空并重建 OCI 环境，避免等待其他线程持有的 Rust 环境变量锁。中间进程经 libc fork 创建，最终子进程仍通过 `CLONE_PARENT` 交由 daemon 回收。通知套接字通过 `/proc/self/fd` 下的目录描述符定位，启动时不切换 daemon 工作目录。创建 init 和 exec 进程时局部关闭构建器 tracing，工作负载输出无需再按时间戳过滤。
- 外部 runc 为终端 init 和每次终端 Exec 分别创建 PTY。daemon 在权限为 0700 的临时目录内监听一次性 Unix socket，通过 `--console-socket` 接收一个 PTY 主端，校验描述符类型并设置 close-on-exec。init 的主端由原有 Attach 和日志通道管理，断开后仍可重连。Exec 的主端只属于该次命令。两者均合并 stdout 和 stderr，按客户端发送的宽高调整窗口。
- WASI Preview 1 Attach 连接当前执行实例的异步管道。启用 stdin 后，模块可在连接前等待输入，`stdinOnce` 在客户端结束输入时交付 EOF。Attach 分开转发 stdout 和 stderr，并保留本地模块的原始日志及 OCI 打包模块的 CRI 日志格式。Stop 可以取消正在等待输入的任务。

### 4.7 安全

- **安全规格模块 `sandbox::spec`**(TDD,10 单测):CRI 安全上下文 → OCI spec。
  runtime/default 内置 seccomp(moby 维护 profile,剥离非 OCI 字段 +
  aarch64 flat architectures——libcontainer 不认 OCI archMap);
  localhost/<name> kubelet 布局解析(防穿越);绝对路径直读。
- AppArmor:宿主 loader 集成,per-container profile 应用全合规。
- 原生 OCI 与 VM 在准备工作负载时解析用户身份。`Merge` 合并镜像中该 UID 对应账号的组和 CRI 指定的组，
  `Strict` 只使用请求的附加组。初始身份随容器保存，`ContainerStatus.user.linux` 的组列表含主 GID，
  旧记录不推测身份。WASI 没有 Linux 容器进程，拒绝 `Strict` 请求。
- 两个原生驱动都在分离的挂载副本上探测内核递归只读能力。外部驱动还要求配置的 `runc features` 在 `mountOptions` 中明确列出 `rro`。首次探测结果随服务实例缓存，启动包含递归只读主机卷的容器前再次核对外部运行时，避免替换二进制后丢失保护。探测通过后，原生 handler 接受
  `readonly=true` 且私有传播的递归只读主机卷，使用 OCI `rbind` 和 `rro` 覆盖已有子挂载。
  普通只读卷仍允许原有的可写子挂载。VM 和 WASI 不声明递归只读能力。
- [Pod 用户命名空间](#pod-用户命名空间)默认关闭。未映射的 Pod 可省略配置或使用不带映射的 `NODE`。不支持的显式映射会被拒绝。
- 原生 OCI capability 名统一使用 `CAP_` 前缀。按请求从所有已有集合移除指定权限，
  再将普通新增权限写入 effective、permitted 和 bounding。普通新增不扩大 inheritable
  或 ambient。沙箱的 privileged 仅表示许可。容器必须单独申请特权，沙箱未许可时返回 PermissionDenied。省略安全上下文的普通容器保持默认权限。
- noNewPrivileges/readonly rootfs:配置默认 + CRI 请求级覆盖
  (LinuxContainerSecurityContext → ContainerState → WorkloadSpec → OCI spec)。
- 基线伪文件系统:/proc procfs、/dev tmpfs、/sys sysfs ro。
- **CRI socket 0660**(root:root,对齐 containerd/CRI-O 惯例——0755 等于
  本地任意用户可起特权容器)。
- sysctls:Net/Ipc/Other 作用域路由。
- 幂等语义:Stop/Remove Pod/Container 对缺失或已停资源返回成功
  (kubelet 清理路径依赖)。

### 4.8 Wasm 策略引擎

`src/policy/mod.rs`,进程内 wasmtime 评估,无 sidecar 无 IPC:

- 策略 ABI:导出 `memory`、`alloc(len)->ptr`、`evaluate(ptr,len)->i32`
  (0=放行),可选 `reason_ptr/reason_len` 回传拒绝原因
- 钩子点:run_pod_sandbox / create_container / start_container(`[policy].hooks`)
- Module 按 (mtime,size) 热加载,替换文件即生效
- fail-open 默认,`fail_closed` 可切;`fuel_limit`(默认 10M)+ `timeout_ms`
  (默认 100)双保险,策略死循环不拖垮运行时
- demo:`examples/policy-deny-label`,no_std wasm32 模块 383 字节,按 label 拒绝
- 后续方向:WIT/component 接口(任意语言写策略)

#### Pod 用户命名空间

原生 OCI 的两个驱动可共享 Pod 级用户命名空间。先在节点上为本 daemon 独占预留一段不与节点账户、其他运行时或从属 ID 池重叠的 UID 和 GID，再在 `[runtime.runc]` 下设置范围。以下仅为示例，管理员需让 kubelet 分配的映射落在此范围内。

```toml
[runtime.runc]
userns_range = { start = 524288, length = 1048576 }
```

- 启用条件包括有效范围、可用的 CNI 插件目录、未配置可写层配额，以及在容器存储文件系统上成功创建用户命名空间和 ID 映射挂载。首次探测结果随 daemon 缓存。每个外部卷所在的文件系统也必须支持 ID 映射，否则启动失败。
- CRI `POD` 模式只接受从容器 ID 0 开始、节点起点非零、UID 与 GID 完全相同的单段映射。daemon 对照持久记录检查冲突，从预留到删除 Pod 一直占用此范围。容器可继承或显式提交同一映射。拒绝使用主机命名空间、特权模式、主机设备及主机级 sysctl。VM 和 WASI 不声明此特性。
- `/run/nautilus/userns/<pod-id>` 固定命名空间。网络、IPC 和 PID 持有进程先加入它，随后各自建立命名空间。容器初始进程与 Exec、ExecSync 共享用户命名空间。停止时先清理容器与其他命名空间，再释放用户命名空间。旧 Pod 记录按无映射读取。
- 映射 Pod 使用独立解包的根文件系统。启动线程在私有挂载命名空间内用 `open_tree`、`mount_setattr` 和 `move_mount` 挂载带有 ID 映射的根目录及卷。运行时配置、日志和 PID 文件保留节点身份。节点上仅保留空的 `/run/nautilus/mapped-view/rootfs` 目录，供两套驱动在发起 Exec 时解析路径。
- 只接受 UID/GID 映射与 Pod 一致的私有传播主机卷。卷内的 ID 对应宿主文件系统上的原始 ID，不能把不受信任工作负载可写的目录用于节点上的受信任程序。映射挂载设置 `nosuid,nodev`。不支持镜像卷、附加挂载选项、SELinux 重标记或检查点恢复。映射失败时不会回退到节点身份。

#### 可选 NRI 生命周期插件

原生 OCI 的 `runc` handler 支持通过独立 Unix socket 连接外部 [NRI v0.12.2 插件](https://github.com/containerd/nri/tree/v0.12.2)。使用 cri-tools v1.37.0 配套的 protobuf 和双向 ttrpc。默认关闭，插件需由节点管理员在 daemon 之外启动。按以下方式配置后，使用这一 socket 启动插件。

```toml
[cri]
nri_socket = "/run/nautilus/nri.sock"
```

- 使用与 CRI 不同的绝对路径。父目录必须已存在、归 root 所有，且组和其他用户不可写。socket 权限为 0600，检查对端 UID 为 0。插件可以看到 Pod 和容器的标识、标签、注解等元数据，并能拒绝创建或启动，只允许连接受信任的插件。
- 注册后先 Configure，再发送已发布的 Pod 和容器快照。Synchronize 与状态发布互斥，并发创建的容器会出现在快照或随后的回调中。按两位数字索引顺序调用订阅的插件。注册与配置各有 5 秒时限，单次插件调用时限 10 秒。单条消息上限 4 MiB，大于上限的同步快照会导致注册失败。
- RunPodSandbox 和 CreateContainer 回调成功后才发布对象。StartContainer 在执行前调用。已连接的插件拒绝准入会使该次 CRI 操作失败。PostCreateContainer、PostStartContainer、StopContainer 和 RemoveContainer 跟随状态提交。自然退出也会发出停止通知。StopPodSandbox 发生在工作负载停止后、拆除网络前。RemovePodSandbox 跟随持久状态删除。通知失败记录警告，继续清理。
- 插件可以影响节点上其他工作负载的资源和可用性。仅接入受信任的管理员插件。断开的插件不会阻止后续请求，不可用作强制安全策略。Agent 会话的固定限额禁止插件调整，也不接受插件驱逐。
- 按 [NRI v0.12.2 协议](https://github.com/containerd/nri/blob/v0.12.2/pkg/api/api.proto)区分创建调整、CRI 更新回调和主动请求。与 [containerd v2.4.2 的 NRI 接入](https://github.com/containerd/containerd/blob/v2.4.2/internal/nri/nri.go)相比，当前仅接受内存上限、CPU 份额、配额和周期。显式零、无效范围、同一次回调链内重复声明同一字段或混入其他已知字段会拒绝整个调整。快照和通知提供这四项已设限额。
- CreateContainer 允许调整当前容器。后续插件看到之前的调整，准入后才持久化，启动前刷新 OCI 配置。CRI 更新先调用 UpdateContainer，可改写本次目标的资源。成功提交后 PostUpdateContainer 报告最终值。两种驱动都复用持久化回滚记录和 cgroup v2 写入及回读，外部 runc 先核对 bundle 的 init PID 和对应 cgroup。
- 回调外调用 Runtime.UpdateContainers 时，每连接一次只接受一项请求。每批最多 64 个不同 ID，逐容器独立提交，失败项按 ignore_failure 返回。单独请求一次驱逐一个运行中容器，停止后保留 CRI 退出记录，可重试。主动更新不递归触发更新回调。驱逐可收到 StopContainer 通知。
- 暂不支持回调中嵌套主动请求、创建或更新时附带其他容器操作、插件自动发现、VM 和 WASI 事件。同步时请求更新会导致注册失败，停止时的更新请求只记录警告。

### 4.9 状态与配置

- sled 持久化 PodState/ContainerState;新增字段均 serde default,旧状态文件兼容。
- 配置层次:默认值 → TOML 文件;未知节/字段忽略(旧配置向后兼容)。

见[配置生效范围](CONFIGURATION.md)。`runtime.max_containers` 在创建前预留名额，`storage.max_image_size` 按所选平台的配置和压缩层总字节数校验。部分兼容字段仅可解析，不能依赖它们实施策略。

`[cri].request_timeout` 为 `CreateContainer` 设置服务端时限，默认 `30s`，涵盖等待 Pod 锁、镜像准备和容器状态登记。到期返回 gRPC `DeadlineExceeded`；调用方也可以设置更短的时限。RPC 结束时仍在进行的 rootfs 准备会在 Pod 锁内完成并清理未交付的容器及 bundle，共享镜像快照可供后续请求复用。

## 5. 生产就绪项(已落地)

- SIGINT + SIGTERM 共用优雅退出路径(systemd stop 走 SIGTERM);socket 文件清理
- PullImage 凭据贯穿(私有镜像可用,错误凭据被 registry 401 拒绝)
- 零编译警告;脚手架空壳已删(monitoring/performance/experimental/plugins/
  security、conmon/runc 封装共 ~2900 行)
- grpc-timeout 三层强制(预算下限 + tokio 定时器 + Instant 回检)
- exec_sync 超时下沉 backend(WNOHANG + SIGKILL + reap,不泄漏进程)
- 资源统计:container_stats / list_container_stats / pod_sandbox_stats
  (原生 libcontainer 容器读取所属 cgroup v2 的累计 CPU 时间、内存工作集、RSS、缺页次数与 swap。
  CPU、内存和 I/O 压力来自同一 cgroup 的 PSI，未提供的计数不填充。
  其他后端和 cgroup v1 节点沿用 `/proc` 进程统计);`scripts/measure_memory.sh` 内存测量

## 6. 验证体系

| 层 | 工具/脚本 | 现状 |
|---|---|---|
| 单元/集成 | `cargo test --locked` 串行运行，另跑 8 项特权测试 | 常规 178 通过，特权 8 通过 |
| CRI 一致性 | [critest v1.37.0](CRITEST_RESULTS.md) | 启用 NRI 和用户命名空间后，两个原生驱动各 137 通过、0 失败、5 跳过，另各通过 5 项基准 |
| 端到端冒烟 | `scripts/verify_remote.sh`(13 断言)、`smoke_ctl.sh`/`smoke_workloads.sh` | ALL-P0-PASS |
| 策略 demo | `examples/policy-deny-label` | POLICY-DENY-PASS |

在 Linux 上可直接运行 `cargo build`。远程构建时，为 `scripts/verify_remote.sh`
设置 `NAUTILUS_REMOTE=<host>`，脚本会按目标机器的架构选择构建目标。
运维注意:跑 critest 前查 `/proc/pressure/cpu` 与失控进程(CPU 饥饿会造成
随机挂起,与代码无关);kill -9 测试进程会泄漏容器 workload。

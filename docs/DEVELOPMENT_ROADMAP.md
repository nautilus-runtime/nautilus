# Nautilus 开发路线图

[演进任务和验收条件](EVOLUTION.md)按生产可靠性、生产运维与 AI 工作负载、高级运行时能力分三个里程碑跟踪。

## 当前能力

截至 2026-12-23，kubelet 和 Nautilus CLI 通过同一 CRI v1 socket 管理三类工作负载。节点默认可运行原生 OCI 容器和 WASI Preview 1 命令。按 [Pod VM 节点指南](VM_RUNTIMECLASS.md) 配置 KVM、系统级 systemd、Cloud Hypervisor、virtiofsd、guest 镜像和网络后，kubelet 可以通过 RuntimeClass 为每个 Pod 创建独立的 Linux guest。

| 范围 | 已验证的行为 |
|---|---|
| 运行与交互 | OCI 和 Pod VM 支持连接容器 init 的交互输入、Attach 和 PTY。Pod VM guest 连接恢复后，首次新建交互 exec 或 Attach 即可使用，无需先查询容器状态，且支持二进制标准输入。WASI 命令支持前台标准输入，OCI 打包命令提供 CRI 日志。CLI 支持前后台运行与自动回收。[工作负载示例](../README.md#what-you-can-run) |
| Kubernetes | 在 kubelet v1.37.2 上实测原生 OCI hostNetwork 和普通 CNI Pod 在 daemon 重启时保留网络模式及运行中的容器，也验证了 VM RuntimeClass、网络、日志、exec 和重启恢复。原生 OCI 的 Guaranteed 和 Burstable 容器可以原地调整 CPU 和内存。[节点验收](VM_RUNTIMECLASS.md) · [CRI 验证记录](CRITEST_RESULTS.md) |
| 镜像和存储 | PullImage 缓存压缩层并准备可复用的镜像树。流式解包覆盖 tar、gzip 和 zstd。21 层镜像的配对测试中，两版各完成 110 个 VM Pod、1,100 次热 ExecSync，清理并发为 4；清场后 daemon PSS 从 705.0 MiB 降到 71.9 MiB。[测量条件](VM_AGENT_LOOP.md#daemon-解包内存复验) |
| 镜像交付 | 支持按源配置 Registry、单平台 OCI 离线导入导出和按仓库校验 P-256 分离签名。删除最后一个引用时回收独占内容，CLI 可预览空间。[配置](CONFIGURATION.md#按源域配置-registry) · [验签测试](CRITEST_RESULTS.md#nt-12-验证) |
| 节点运维 | 可选 Prometheus 和 OTLP 导出，支持离线配置检查和依赖诊断。[配置与限制](CONFIGURATION.md#prometheus-指标) |
| Agent | 原生 OCI 与 VM 可使用单写者工作区，支持离线克隆、快照与恢复。两者均支持可信 standalone 调用方显式选择[离线限时会话](CONFIGURATION.md#限时-agent-会话)。VM 可由 Agent Sandbox 管理预热库存。[工作区](CONFIGURATION.md#节点工作区) · [领取实测](VM_RUNTIME.md#nt-18-vm-冷启动与预热领取) |
| CRI 指标 | 原生 OCI 和 VM 通过 kubelet 暴露 cAdvisor 兼容指标。VM 包含可归属的 guest 文件系统、进程和 Pod 网卡，设备 I/O 取决于 guest 的块设备。 [CRI 验证记录](CRITEST_RESULTS.md) |
| 网络与安全 | 原生 OCI 支持 CNI、hostPort、seccomp 和 AppArmor。Pod VM 当前使用 IPv4 bridge 和 host-local CNI。Wasm 策略可在创建 Pod、创建容器和启动容器时检查请求。[架构](ARCHITECTURE.md) · [VM 设计](VM_RUNTIME.md) |

默认 libcontainer 和外部 runc 分别运行完整未过滤的 `critest` v1.37.0，各自在同一隔离 Unix socket 上验证 RuntimeService 与 ImageService，启用 NRI 和 Pod 用户命名空间后各 **137 通过、0 失败、5 跳过**。单独启用基准模式后，两套驱动各自通过余下 5 项。[NT-22](CRITEST_RESULTS.md#nt-22-验证) 的 Linux 串行 Rust 测试 211 通过、0 失败、8 忽略。特权场景单独执行。Pod VM 流式恢复用上游 `crictl` 另行验证。两套测试的覆盖范围和历史 v1.31.1 基线均见[验证记录](CRITEST_RESULTS.md)。

## 后续能力与验收边界

[CRI 功能跟踪 #36](https://github.com/nautilus-runtime/nautilus/issues/36) 及下列两个子任务已关闭。表中列出既有验收范围和需要另行设计的扩展。

| 工作 | 剩余范围 |
|---|---|
| NRI 插件 | 原生 OCI 已通过 13 项插件注册、同步与生命周期测试。默认关闭。[可选配置](ARCHITECTURE.md#可选-nri-生命周期插件)支持生命周期观察、准入、CPU 和内存调整、主动更新与单容器驱逐。跨容器联动回调尚未支持。 |
| Pod 用户命名空间 | 两个原生驱动均通过 6 项测试及双容器挂载、Exec 和重启验收。[可选配置](ARCHITECTURE.md#pod-用户命名空间)仅接受预留范围内的单段 UID/GID 映射，卷映射须与 Pod 一致。 |
| [资源原地调整 #41](https://github.com/nautilus-runtime/nautilus/issues/41) | 已验证原生 OCI 与固定容量 VM 中的容器限额调整、Pod 通知、回滚和 daemon 重启。可显式启用 [guest Pod 总预算](VM_RUNTIME.md#nt-22-pod-共享资源调整)。VM 设备热插拔未开放，WASI 资源更新待评估。 |
| [Checkpoint 与 Restore #42](https://github.com/nautilus-runtime/nautilus/issues/42) | 外部 runc 在同节点通过单容器取证、Pod 一致冻结、普通根目录与进程捕获和延迟启动验收。共享 IPC 需包含所有运行中的共享成员且无待迁移的共享对象。OverlayFS、外部卷、跨节点、VM 和 WASI 恢复尚未支持。 |

2026-11-24 的 BusyBox OCI 对照中，预热串行创建加启动 P95 为 47.3 ms，四路并发为 92.2 ms。Pod VM 在单节点连续完成 6 波，每波 16 路并发启动与回收，共 96 个 Pod、960 次热 ExecSync，整波回收 P95 为 812 ms。后续[容量与长稳试验](SOAK.md)单独记录驻留数量、并发启动、异常恢复和资源余量。[原生 OCI 测量](PERFORMANCE.md) · [Pod VM 测量](VM_AGENT_LOOP.md)

2026 年 8 月还记录了 e2e 等待 `wait4` 偶发挂起、libcontainer 的 DEBUG 日志进入 exec 输出。本轮修复了可复现的并发 ExecSync 环境锁等待、终端启动失败泄漏和日志混入问题，详见[复验记录](CRITEST_RESULTS.md)。早期挂起缺少相同阻塞点的证据，无法确认根因一致。

中长期候选方向包括 Wasm 策略的 WIT/component 接口、无密钥验签、按容量与闲置时长触发的镜像淘汰、状态存储评估、机密计算和兼容性认证。[原生 CDI](CRITEST_RESULTS.md#nt-17-原生-cdi-验证)已验证设备隔离和测试插件调度。真实 GPU 推理与 [VM GPU 直通](VM_RUNTIME.md#nt-23-vm-gpu-归属与验收)仍需独占设备。

## 验证要求

按 [AGENTS.md](../AGENTS.md) 在 Linux 运行 `cargo fmt --check`、`cargo clippy --locked -- -D warnings` 和 `cargo test --locked`。2026-12-15 已通过格式与严格 Clippy 检查。特权用例需要按场景选择 guest 镜像，详见[验证记录](CRITEST_RESULTS.md)。

本轮稳定性验证覆盖 [VM 流式交互恢复](https://github.com/nautilus-runtime/nautilus/issues/65)、[16 路 VM Pod 并发回收](https://github.com/nautilus-runtime/nautilus/issues/66) 与 [CRI 日志轮转时保留新日志](https://github.com/nautilus-runtime/nautilus/issues/68)。各轮环境、结果及限制见[验证记录](CRITEST_RESULTS.md)。

CRI 可见变更还需对实际 daemon 的 Runtime 和 Image socket 运行完整 critest，分别记录通过、失败与跳过数。VM 生命周期变更需记录宿主内核和 VMM 版本，并经 CRI 验证路由、状态及清理。涉及 Kubernetes 可见行为时用真实 kubelet 复测。

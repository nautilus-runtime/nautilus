# OCI 与 Pod VM 长稳验证

[演进清单](EVOLUTION.md) 的 NT-09 分开记录容量试跑与持续 72 小时的验收。不能把短跑次数累加到长稳结果中。

## 复验环境

只在为本次测试创建的空闲、可丢弃的 systemd Linux 虚拟机执行。[驱动脚本](../scripts/soak_cri_node.py) 会向指定测试 daemon 发送 SIGKILL。测试进程须能使用 pidfd。不要使用生产节点、运行其他 Pod 的主机或系统默认的运行时服务。

1. 按[节点回归指南](../scripts/README.md)准备工具、镜像缓存、用户映射、CNI 和独立目录。参考 `verify_cri_node.configure` 生成 `$BASE/config.toml`，保留脚本中的 state、containers、netns、ipam、runc 子目录及 `$BASE/cri.sock`。为测试留出独立的 /24 子网。镜像仓库在测试期间持续提供固定的 BusyBox 1.29-2，预拉取并校验配置摘要。
2. 按 [RuntimeClass 指南](VM_RUNTIMECLASS.md) 启用 VM 工作负载、KVM、guest agent、Cloud Hypervisor 和 virtiofsd。为每台 guest 分配 192 MiB 和 64 MiB overhead。每个 Pod 一个容器。测试配置下的 runc handler 采用默认 libcontainer。
3. 以独立 unit 启动 `"$DAEMON" --config "$BASE/config.toml"`。使用 `KillMode=process`、`Restart=on-failure`、`RestartSec=1`、`Delegate=yes`，确认 VM handler 已就绪。脚本先将 MainPID、可执行文件、配置路径和 socket 与指定服务核对。只有指定实例会收到信号。
4. 分别以 `MODE=smoke`、`MODE=capacity`、`MODE=soak` 执行。每次使用新的结果目录。长稳驱动应使用独立于测试 daemon 的 unit，避免 SSH 断线导致试验中止。

```sh
python3 scripts/soak_cri_node.py --base "$BASE" --daemon "$DAEMON" \
  --unit "$UNIT" --mode "$MODE" --results "$RESULTS"
python3 scripts/summarize_soak.py "$RESULTS"
```

## 判定方式

- 每波按指定并发创建 Pod、创建和启动容器、同步 Exec 读取初始进程写入的唯一标记及 boot ID。所有成员必须同时存活，同一波的 VM boot ID 必须互不相同。耗时从调用 crictl 到返回，包含客户端启动和本地排队。表中 P95 使用最近秩，ready 从第一次 RunPodSandbox 计至首次 Exec 成功。
- 容量试跑每波强制重启一次。长稳在 72 小时内分配 162 波，45 轮 OCI 32/64/128 和 9 轮 VM 16/32/64。计划在 100 波运行期间强制重启 daemon。检查就绪后所有标记和 boot ID 保持一致。每波持续驻留至下一时间边界，每 5 分钟复验一次。每次清场核对 CRI、命名空间、活动挂载、IPAM、运行时目录、托管进程与 VM 服务。
- 可用内存低于 1 GiB、测试目录可用空间低于 4 GiB、意外重启、残留资源、超时或身份不一致均停止试验。失败时保留现场。检查 `events.jsonl` 与各波原始计时 `wave-*.json`。汇总脚本拒绝未完成的报告，并复核样本数、唯一 ID、P95、重启次数和总时长。
- 记录每波并发驻留时和清场后的资源，区分缓存、线程池波动与持续增长。关键路径 P95 变化超过 10% 要复测。通过的最大档位给出本配置的可用规模下界。未测试更高档位前，不能宣称测得硬上限。

## 2026-12-14 容量试跑

pro6000 上的隔离 VM，8 vCPU、16 GiB，内核 `6.8.0-149-generic`。运行主线 [91619a2](https://github.com/nautilus-runtime/nautilus/commit/91619a2) 对应的 release daemon，SHA-256 为 `c45872b72cdf30b2f2280701b4fbded4934546bce14c754d96200c858370d9c6`。Cloud Hypervisor v54.1、virtiofsd 1.11.1、crictl v1.37.0，guest initramfs 的 SHA-256 为 `adf6d796d6a5e1baba9c519262911eaf83621d6a7cc4da47a72c4cb86cf71d0e`。使用嵌套虚拟化，结果包含此开销。

| 并发 Pod | 第一轮 ready P95 ms | 第二轮 ms | 第三轮 ms |
|---|---:|---:|---:|
| OCI 32 | 694.94 | 797.38 | 784.38 |
| OCI 64 | 1422.94 | 1465.06 | 1491.87 |
| OCI 128 | 3042.35 | 2930.86 | 3012.16 |
| VM 16 | 5684.53 | 6289.11 | 6051.94 |
| VM 32 | 11839.51 | 11760.56 | 13142.42 |
| VM 64 | 23757.56 | 23292.96 | 23934.99 |

三轮各完成 224 个 OCI 和 112 个 VM 生命周期、6 次强制重启。各轮重启恢复 P95 为 2674.02、2456.30、2439.17 ms。各波清场后 daemon 文件描述符均为 12，可用内存采样最低 6918 MiB。每轮均通过标记、guest boot ID 和资源检查。首轮用早期驱动，第二、三轮使用 `f497a2b` 的驱动，均使用相同的被测二进制。

OCI 32 和 VM 16 第二轮较第一轮增加超过 10%，因此复测全矩阵。第三轮 OCI 32 的 P95 样本中，sandbox 与 start 分别耗时 533 和 154 ms，第一轮对应样本为 477 和 71 ms。VM 32 第三轮比首轮增加 11%，其中沙箱创建 P95 从 11694 增至 12946 ms。相同版本的多轮数据说明节点有波动，不能据此判定版本回退。后续版本对照应交替运行，并保留原始样本。

## 持续试验

北京时间 2026-12-14 23:54 开始 72 小时试验。完成前保持 NT-09 开放。长稳结论需独立核对 10080 个 OCI、1008 个 VM、100 次重启、每波清场、资源趋势及 P95。

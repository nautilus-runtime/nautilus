# M4 · macOS PodSandbox 并发验收与 Agent 试点

使用 Weige Mac 上的 Apple Virtualization.framework 运行签名 ARM64 Release。安装验收见 [M4 安装记录](../platform/macos/README.md#m4-installed-bundle-validation)，Linux 同任务对照见 [M3](PODSANDBOX_PARITY.md)。

本次主机是 Apple M4 Pro，12 核、48 GiB，macOS 26.3.1 (a)、Darwin 25.3.0、Virtualization.framework build `259.4.2`。基线为 `8bdb348`，含本次验收入口，构建用 Swift 6.4.2，Mach-O 目标为 macOS 26.0。远端验证了 ad hoc 签名与二进制 SHA-256 `c9668dda423edbb011e9920edb13768d53deb6f538cdba332164acd26a6509f2`。Guest 采用 Linux 6.18.56、Apple Containerization 0.57.0 和 runc 1.5.3。

## 并发测量方法

- 每档并发为 1、4、8，各 10 波。每波创建全新 PodSandbox，每个 sandbox 中运行一个固定 OCI 摘要的 BusyBox 容器。工作负载沿用实验版策略，每台 VM 为 2 vCPU、512 MiB，每个容器为 1 核、128 MiB 和 128 个 task。它是轻负载容量测试。
- 首次镜像下载、解包和初始化根盘准备只测一次。每个 sandbox 的启动延迟从提交创建开始，到第一次成功 `exec` 读取有效的 guest boot ID。随后用同一命令测一次热 `exec`。每波校验全新的 sandbox ID 与 boot ID，并同时回收所有 VM。波次回收延迟截止最后一个 `remove` 完成。P50 和 P95 使用最近秩。
- 宿主采样目标间隔为 250 ms。整波全部 VM 就绪后保留短采样窗口，波间保留只剩镜像缓存的采样窗口。两段等待均在启动、`exec` 和回收计时之外。VZ 进程通过实际打开的 guest 磁盘归属到 sandbox，RSS 包含本轮 VZ 进程和负责运行 benchmark 的进程。RSS 合计会重复计入共享页。swap 是宿主全局观测值。
- 磁盘统计按文件 `st_blocks × 512` 汇总 sandbox 下分配的 guest 磁盘块。APFS clone 共享物理块，单文件块数相加会重复计入共享块。额外记录同一卷可用空间的变化以观察物理分配，系统的其他写入也会影响这个值。

## 2026-11-28 性能结果

30 波全部通过，共启动和回收 130 台 VM，130 个 sandbox ID 和 boot ID 均唯一。一次性镜像预备耗时 30.43 秒，三档依次执行。

| 并发 PodSandbox | VM 样本 | 到首个 `exec` P50 / P95 | 热 `exec` P50 / P95 | 整波启动 P50 / P95 | 整波回收 P50 / P95 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 10 | 366.09 / 396.18 ms | 11.62 / 12.20 ms | 366.21 / 396.32 ms | 131.49 / 152.00 ms |
| 4 | 40 | 461.14 / 478.94 ms | 12.93 / 13.97 ms | 468.38 / 487.31 ms | 140.41 / 155.52 ms |
| 8 | 80 | 578.46 / 721.35 ms | 14.76 / 18.13 ms | 591.67 / 728.99 ms | 144.41 / 164.37 ms |

| 并发 PodSandbox | 全部存活时峰值 RSS | guest 磁盘分配块峰值 | APFS 卷可用空间下降中位 / 最大 | 全归属采样 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 311.16 MiB | 186.92 MiB | 0.13 / 0.36 MiB | 38 次，覆盖 10/10 波 |
| 4 | 1,114.47 MiB | 747.69 MiB | 0.46 / 1.71 MiB | 39 次，覆盖 10/10 波 |
| 8 | 2,194.03 MiB | 1,495.38 MiB | 0.94 / 1.68 MiB | 39 次，覆盖 10/10 波 |

RSS 为 benchmark 进程与本轮 VZ 进程的同一时刻合计。APFS 可用空间列取每波开始前仅有缓存时的样本，减去该波内可用空间的最低样本，30 波均采到这两个阶段。宿主 swap 在所有档位均为 24.25 MiB。终止 benchmark 后，工作目录中的分配块和归属的 VZ 进程均归零。

## 真实模型试点结果

在控制机用 Pi 1.5.2 调用 `magpie/codex/gpt-6-luna`，实际执行三个独立 PodSandbox 会话。BusyBox 读取只读输入，在 `/workspace` 中比较产物。Redis 持有渲染模式。模型只观察可复现的失败输出，从工具清单选择修改，再调用测试确认结果。每个会话的三次工具调用保留同一 guest boot ID，三次会话的 sandbox 和 boot ID 各不相同。

| 会话 | 模型选择 | 结果 |
| --- | --- | --- |
| 升序并保留重复项 | `test` → `ascending` → `test` | 首次修复通过，sandbox 已回收 |
| 降序并保留重复项 | `test` → `descending` → `test` | 首次修复通过，sandbox 已回收 |
| 升序去重 | `test` → `unique` → `test` | 首次修复通过，sandbox 已回收 |

三个受控任务全部通过，九次模型决策对应九次真实 guest 工具执行。模型决策墙钟时间的中位数为 4.69 秒，包含每次启动 Pi 与推理请求。guest 网络只有 loopback，模型请求与凭据在控制机处理。

验收后取回了 benchmark 的原始事件、宿主采样和统计，以及三个 Agent 会话的工具记录。删除了 Weige 的临时安装、镜像、报告和工作目录。删除前路径无打开文件，VZ 进程快照与验收前一致。

## 复现

按 [签名构建与安装](../platform/macos/README.md#build-and-install-an-experimental-darwin-bundle) 准备 `SIGNED_PROBE` 和 `GUEST_ASSETS`。`WORK_PARENT` 为已存在的独立临时目录。`REPORT_DIR` 由脚本新建。

```sh
rtk proxy python3 platform/macos/benchmark-darwin.py \
  "$SIGNED_PROBE" "$GUEST_ASSETS" "$WORK_PARENT" "$REPORT_DIR" --waves 10 --interval 0.25
```

Agent 试点使用现有 [Linux 工具任务](../tests/vm_agent_loop_workload.py) 的测试、编辑、复测结构。macOS 版本将排序模式存入同一 PodSandbox 的 Redis sidecar。真实模型在控制机上接收 guest 测试输出，在四个固定工具中选择下一步。`agent-pilot` 只接受这些工具名，Redis 和 BusyBox 在无默认路由的 Linux guest 中保持同一个 boot ID。每轮必须观察失败、修复、通过和回收，模型侧凭据保留在控制机。

```sh
rtk proxy python3 platform/macos/run-agent-pilot.py \
  --provider "$PI_PROVIDER" --model "$PI_MODEL" --sessions 3 --transcript "$TRANSCRIPT" \
  -- ssh -T -o ForwardAgent=no "$MAC_HOST" "$REMOTE_PROBE" agent-pilot "$REMOTE_ASSETS" "$REMOTE_WORK"
```

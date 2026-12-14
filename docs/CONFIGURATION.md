# 配置生效范围

本表按 [配置结构](../src/core/config.rs)、[默认配置](../nautilus.toml) 和生产代码调用点核对。字段能解析或通过启动校验，不保证运行时执行对应策略。未接入项为旧配置保留，请勿依赖它们实施限制。默认配置与程序默认值由仓库测试逐项比较。

## 资源限制

- `runtime.max_containers` 默认 1000。所有 Pod 与后端共用节点名额。创建前预留，准备失败或取消时释放。已提交的容器在删除前持续计数，包括 Created、运行中和已退出的记录。重启从 sled 重建计数。调低上限不驱逐已有容器。达到上限时，CreateContainer 返回 ResourceExhausted。
- `storage.max_image_size` 默认 10GB，按所选平台的 OCI 配置对象和全部压缩层描述符字节数之和计算，复用层也计入。接受正整数字节数，或 B、KB 至 TB、KiB 至 TiB，单位不区分大小写。10GB 等于 10,000,000,000 字节。无效值使启动失败。PullImage 在请求配置与层之前检查清单，超额返回 ResourceExhausted。流式写入受描述符长度限制。缓存命中、创建根文件系统和挂载镜像卷同样受限。已有镜像仍可查询、删除。单镜像限额不约束解压后大小、节点总用量或所有并发请求的总带宽。
- `storage.overlay.writable_layer_limit_bytes` 约束可写层，依赖 OverlayFS 及支持的配额环境。0 关闭，非零值必须为 1024 的整数倍。与 CRI 的 CPU、内存限制分别配置。

实现见 [名额与状态提交](../src/core/state.rs)、[容器创建](../src/runtime/container.rs)、[镜像缓存与下载](../src/storage/pull.rs) 和 [卷准备](../src/storage/pull/volume.rs)。

## 各节执行路径

| 配置节 | 已接入的字段和条件 | 仅校验或尚未接入 |
|---|---|---|
| runtime | `state_dir` 存放状态，`max_containers` 控制创建 | `worker_threads` 仅校验非零。日志使用环境过滤器或 CLI 参数。未接入 `log_level`、`default_runtime`、`runc_path` |
| runtime.runc | `driver` 选择 libcontainer 或外部 runc。`path` 启动时检查存在性，外部驱动调用该文件。`root` 用于内置驱动。`systemd_cgroup` 选择 cgroup 管理方式。`userns_range` 需通过节点探测 | — |
| runtime.sandboxes | `default_handler` 选择默认后端，`wasm_enabled`、`vm_workloads_enabled` 控制可用性。VM 的 `vmm`、`kernel`、`initramfs`、`virtiofsd` 依赖对应宿主能力 | — |
| storage | `image_dir`、`container_dir`、`max_image_size`。`registry_mirror` 为单一重写前缀，显式的非 Docker Hub 域名也会拼到该前缀下 | `gc_threshold` 仅校验范围。`root_dir`、`tmp_dir`、`cache_size` 未接入。没有 CLI 拉取后端 |
| storage.overlay | `enabled`、`mount_options`、`writable_layer_limit_bytes` | `ignore_chown_errors` |
| storage.gc | `enable` 控制已删除镜像的内容回收。`interval` 为重试周期，启动及删除操作另会触发检查。禁用时保留待回收记录 | `threshold`、`max_unused_age` |
| network | `cni_config_dir`、`cni_bin_dir`、`netns_dir`。`bridge_name`、`subnet`、`gateway` 用于生成默认链。`dns` 的 nameservers、search_domains、options 用作默认值 | `default_network`，firewall 的 `enable_iptables`、`masquerade` |
| cri | `listen_address` 可被 CLI 覆盖。`nri_socket` 可选。`request_timeout` 用于 CreateContainer 和未指定超时的 CheckpointContainer | `max_concurrent_streams` 仅校验非零。`stream_idle_timeout`、`max_recv_message_size`、`max_send_message_size` 未接入 |
| security | OCI 使用 `no_new_privileges` 和 `read_only_root_filesystem` 默认值、`seccomp_profile_path` 和 `seccomp_profile_root`。VM 检查只读根，拒绝不支持的 `seccomp`、`enable_apparmor`、`enable_selinux` 等要求 | `enabled`、`selinux`、`apparmor`、`allow_privileged`、`default_capabilities`、`disabled_syscalls`、`policies_dir`、`audit` 均未提供全局强制策略。特权申请受沙箱和容器两级 CRI 声明约束 |
| policy | `enabled` 且 `path` 非空时，按 `hooks` 调用。使用 `fail_closed`、`fuel_limit`、`timeout_ms` | — |
| limits | — | `max_open_files`、`max_processes` 仅校验非零。`max_memory_usage`、`max_cpu_usage` 未接入 |
| registry、auth、proxy | 凭据由 CRI PullImage 提供 | `default_registry`、`insecure_registries`、`registry_mirrors`、`config_file`、`credential_helpers`、`http_proxy`、`https_proxy`、`no_proxy` |
| environment、debug | — | `default_env`、`enable_pprof`、`pprof_address`、`enable_debug_api`、`debug_api_address` |

可复核入口包括 [daemon 启动](../src/main.rs)、[后端注册](../src/sandbox/mod.rs)、[原生 OCI](../src/sandbox/runc_backend.rs)、[安全上下文](../src/sandbox/spec.rs)、[VM](../src/sandbox/vm_backend.rs)、[CNI](../src/network/podnet.rs)、[CRI](../src/cri/runtime_service.rs) 和 [Wasm 策略](../src/policy/mod.rs)。本表区分实际调用与仅解析的字段。资源限制的实机验收见 [CRI 记录](CRITEST_RESULTS.md)。

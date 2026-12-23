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
| registry、auth、proxy | 按源域配置 `registry.hosts` 端点。`registry.verification` 按仓库和平台清单验签。凭据由 CRI PullImage 提供 | `default_registry`、`insecure_registries`、`registry_mirrors`、`config_file`、`credential_helpers`、`http_proxy`、`https_proxy`、`no_proxy` |
| environment、debug | — | `default_env`、`enable_pprof`、`pprof_address`、`enable_debug_api`、`debug_api_address` |

可复核入口包括 [daemon 启动](../src/main.rs)、[后端注册](../src/sandbox/mod.rs)、[原生 OCI](../src/sandbox/runc_backend.rs)、[安全上下文](../src/sandbox/spec.rs)、[VM](../src/sandbox/vm_backend.rs)、[CNI](../src/network/podnet.rs)、[CRI](../src/cri/runtime_service.rs) 和 [Wasm 策略](../src/policy/mod.rs)。本表区分实际调用与仅解析的字段。资源限制的实机验收见 [CRI 记录](CRITEST_RESULTS.md)。

## 按源域配置 Registry

```toml
[[registry.hosts."registry.example"]]
server = "https://cache.example"
capabilities = ["pull"]

[[registry.hosts."registry.example"]]
server = "https://registry.example"
capabilities = ["resolve", "pull"]
auth = "cri"
ca_file = "/etc/nautilus/registry-ca.pem"
token_server = "https://auth.example"
```

按镜像源域名及端口匹配。上述配置只允许源站将标签解析为摘要，按摘要下载清单、配置和层时先试缓存。每组至少包含一个 `pull`，只配置 `pull` 时需按摘要拉取。首次连接出错或返回 404、429、5xx 时按声明顺序尝试下一个具备对应能力的端点。禁止重定向，不隐式追加源站，摘要不符或认证失败时终止。能力划分参考 [containerd registry hosts](https://github.com/containerd/containerd/blob/main/docs/hosts.md)。

端点 URL 只填协议、域名及可选端口。默认为匿名。仅原始 HTTPS 源站可设置 `auth = "cri"`，使用 CRI 用户名和密码或编码的 auth，提供 server_address 时检查其与源域匹配。支持 Basic 和 [Bearer 认证](https://docs.docker.com/reference/api/registry/auth/)，令牌请求仅申请当前仓库的拉取权限。令牌服务默认与端点同源，跨域时须显式指定可信 HTTPS `token_server`，该服务也能收到登录凭据。可用绝对路径的 PEM 文件为单个端点及其令牌服务补充 CA。无需私有 CA 或独立认证服务时省略对应字段。

未配置的域继续使用原拉取路径。`registry.hosts` 与 `storage.registry_mirror` 互斥。旧的全局镜像前缀跨域重写时不传递源站凭据。

## 按仓库验证镜像签名

默认关闭。启用后采用允许清单，未列出的仓库一律拒绝。节点管理员负责提供公钥和分离签名，镜像、缓存端点和归档均不能提供信任根。配置示例使用镜像的完整源仓库名，保留端口，省略标签和摘要。

```toml
[registry.verification]
signature_dir = "/etc/nautilus/signatures"

[registry.verification.keys]
"registry.example/team/app" = ["/etc/nautilus/keys/release.pub"]
```

按平台清单的摘要命名签名文件，例为 `sha256-<64 位十六进制>.jsonl`。文件放在 `signature_dir`，上限 1 MiB，最多读取前 64 行。每行采用 [Cosign 分离签名](https://docs.sigstore.dev/cosign/verifying/verify/) 的 JSON 对象，`Payload` 和 `Base64Signature` 均为标准 Base64。签名覆盖原始载荷字节。公钥为 PEM SubjectPublicKeyInfo 格式的 P-256 密钥，使用 [ECDSA SHA-256 和 DER 签名](https://docs.rs/ring/latest/ring/signature/static.ECDSA_P256_SHA256_ASN1.html)。`critical.type` 必须为 `cosign container image signature`，`critical.identity.docker-reference` 与源仓库名完全一致，`critical.image.docker-manifest-digest` 与平台清单摘要一致。仅签多架构索引无法通过。离线改名到另一个仓库需要为目标仓库另备签名。

每个仓库配置 1 到 16 把公钥。配置的公钥文件均需可读且格式有效，任意一把验证通过即可。轮换时先准备新旧两份签名，再原子替换公钥文件，验证成功后移除旧签名。文件内容在每次准入时读取，变更配置路径需重启 daemon。管理员应保证密钥目录和签名目录只允许可信人员写入。

拉取、归档导入、缓存启动和镜像卷均按源仓库验证。按镜像 ID 启动时使用本地索引选出的固定引用。读取缓存时额外校验原始清单、配置和层，会增加磁盘读取。首次启用前应重新拉取缺少原始清单的旧镜像。撤销密钥不终止已运行容器。重放时验签失败的拉取记录保留在镜像目录的 `pull.rejected-*`，需按现行策略重新拉取。当前范围不含自动下载签名、无密钥身份、透明日志、已解包快照的独立完整性证明及本地文件形式的 WASI 模块。

## Prometheus 指标

```toml
[metrics]
listen = "127.0.0.1:9323"
```

省略 `listen` 时关闭。只允许本机回环 IP 和非零端口，绑定失败会阻止启动。使用 `GET /metrics` 抓取当前 daemon 进程的 `nautilus_operation_duration_seconds`。它是按秒计的直方图，`_count` 为完成次数，`_sum` 为累计耗时，`_bucket` 可用于估算分位数。重启后重新计数。单次连接限时 5 秒，最多同时接受 16 个连接。

| component | operation |
|---|---|
| cri | 由仓库内 CRI protobuf 生成的方法名。统计到 gRPC 状态头或尾部，未完成的流关闭时计入取消 |
| network | CNI 链 add、del、other |
| storage | pull、import、collect。collect 包括没有待回收内容的检查 |
| vm | launch、remove。包含就绪探针，不能直接作为业务 Pod 数 |

`outcome` 仅使用 ok、error 和 cancelled。标签不携带请求参数、工作负载 ID、路径、镜像或错误文本。不同组件的耗时可能嵌套，不能直接相加。

## OpenTelemetry 调用链

```toml
[tracing]
endpoint = "http://127.0.0.1:4318/v1/traces"
sample_ratio = 0.05
```

省略此节或采样率为 0 时关闭。与 Prometheus 独立启用。采样率在 0 至 1 之间，每个 CRI 请求在入口随机决定是否采样。清单解析、存储、CNI 和 VM 启动继承所处请求的上下文。后台定时操作没有 CRI 父请求时不单独导出。使用本地生成的标识，只发送固定操作名、耗时对应的时间戳、结果、服务名称与版本。不会向收集端复制请求元数据、参数或原始错误。

指定完整 [OTLP/HTTP JSON](https://opentelemetry.io/docs/specs/otlp/) 接收地址。明文 HTTP 只允许回环 IP，其他目标需 HTTPS。不接受内嵌凭据、查询串或片段，不跟随重定向，不使用代理。异步队列最多 512 个 span，单批最多 64 个，发送限时 2 秒。失败批次丢弃并退避 1 秒，队列满时舍弃新 span。停机不等待导出，可能丢失末尾记录。

## 离线诊断

```sh
nautilusd --config /etc/nautilus/nautilus.toml --check-config
nautilusd --config /etc/nautilus/nautilus.toml --doctor
```

两条命令均在服务启动前输出 JSON，成功时退出码为 0。可用 `--socket` 覆盖监听路径。`effective` 仅展示允许公开的生效参数、开关和计数，省略路径、任意字符串、凭据、URL 与解析错误原文。`failures` 列出需检查的配置字段或依赖，修正后重新运行。

- `--check-config` 使用启动校验器（含配置引用的本地文件检查），额外提示未知驱动、不匹配的默认 handler 和非绝对 socket 路径。
- `--doctor` 还检查外部 runc、systemd 目录、策略文件、CNI 链及 IPAM 插件。请求启用 VM 时检查 KVM、TUN、VMM 和启动资源。检查只读取本地状态，不执行插件或引导 guest。实际可用性仍需 CRI 验收。

## 原生 CDI

默认关闭。启用后，只有节点 CRI 的 `ContainerConfig.CDI_devices` 全限定名可以选择设备。kubelet 通过设备插件分配资源，普通标签、环境变量和注解不触发注入。节点的 CRI socket 具有管理权限，直接调用者必须自行协调设备分配。设备插件负责独占和调度。

```toml
[cdi]
spec_dirs = ["/run/cdi"]
allowed_hooks = ["/usr/bin/nvidia-cdi-hook"]
```

- 仅在信任管理员生成的规范和所有引用文件时启用。配置目录及可执行钩子的路径各级均须由 root 持有，不得经符号链接或允许组及其他用户写入。规范限 root 持有的普通文件，同样禁止组及其他用户写入。使用 `/run/cdi` 可避开 `/var/run` 的符号链接。钩子的参数、环境及挂载源来自受信任的规范，配置可执行文件等同授权该生成方调用它。不使用钩子时省略 `allowed_hooks`。
- 支持 [CDI 规范](https://github.com/cncf-tags/container-device-interface/blob/v0.7.0/SPEC.md#released-versions) 0.5.0、0.6.0、0.7.0 的子集。0.5.0 的设备类别名不能含点，只有 0.7.0 支持 `additionalGids`。不接受 annotations 和 Intel RDT。每次请求重新读取 JSON、YAML，最多 256 个文件合计 8 MiB。支持环境变量、额外组、现存字符和块设备、bind 或 rbind 挂载与显式允许的 createContainer 钩子。钩子未设超时时使用 30 秒。每份规范的公共编辑只应用一次。其他版本、未知编辑、歧义名称、重复请求、设备号不符和目的地冲突会使请求失败。未申请设备的容器不读取规范。
- 原生 OCI 两种驱动均支持。不支持映射用户的 Pod、WASM、VM、与旧式设备请求混用或设备容器检查点。关闭 CDI 后新请求明确失败。更新规范影响后续创建，已准备的容器沿用原 OCI 配置。
- `nautilusd --config FILE --doctor` 可离线检查规范、各候选设备及依赖。不会执行钩子、打开设备或挂载文件。出现 `cdi.specs` 时检查目录权限、重复名称、允许的钩子、驱动文件及设备号。通过预检后仍需在目标硬件验证实际工作负载。

### 隔离测试

仅在可丢弃的空白 systemd 节点运行。按 [CRI 节点脚本](../scripts/verify_cri_node.py) 准备镜像缓存、CNI、runc、crictl 和 /dev/fuse、/dev/loop-control。在目标架构构建测试插件。调度专项额外要求 k3s、kubectl、kubelet、测试网卡地址 192.0.2.41 及不存在的 /var/lib/kubelet。该专项将启动独立控制面和 kubelet。

```sh
(cd tests/fixtures/cdi-plugin && go build -o /tmp/cdi-plugin .)
python3 tests/native_cdi.py --daemon /path/nautilusd --cache /path/cache --driver libcontainer
python3 tests/native_cdi.py --daemon /path/nautilusd --cache /path/cache --driver libcontainer --plugin /tmp/cdi-plugin
```

切换到 `--driver exec` 重复两种测试。插件只发布一个测试资源，实际 GPU 调度和推理需要独立硬件验收。

## 节点工作区

`nautilus workspace` 通过 daemon 的 Unix socket 管理 `storage.root_dir/.workspaces-v1` 下的独立目录。使用绝对、无符号链接的存储路径，留足克隆和归档的临时空间。工作区独立于容器、Pod 和镜像生命周期，需显式删除。

```sh
nautilus workspace create source
nautilus run --rm --workspace source busybox:latest sh -c 'echo hello >/workspace/message'
nautilus workspace clone source experiment
nautilus workspace snapshot source -o source.tar
nautilus workspace restore recovered -i source.tar
nautilus workspace ls
nautilus workspace rm experiment
nautilus workspace rm recovered
nautilus workspace rm source
```

- 名称限 1 至 64 个 ASCII 字符，首位为字母或数字，其余可加点、下划线和短横线。一个容器至多挂载一个工作区，固定在 `/workspace`。支持原生 OCI 和已启用的 Pod VM。原生挂载使用私有 bind、nosuid、nodev。VM 还受 virtio-fs 卷的 noexec 限制。用户映射和 WASM 暂不支持。
- 一个容器从创建到移除独占工作区，包括停止后仍可启动的容器。执行快照、克隆或删除前，先移除占用者。daemon 在准备容器时串行检查工作区代次和已持久化的挂载记录，重启后仍生效。名称复用会分配新的目录标识。管理员须独占管理存储根，直接修改目录或另行绑定宿主路径不在一致性保证内。
- 克隆执行完整复制，原件和副本独立写入。快照使用 POSIX ustar，末尾追加 512 字节校验块（NTWS0001、前面全部数据的 SHA-256、补零）。可用 tar 查看，恢复要求保留原文件。校验只能发现损坏，来源仍须可信。恢复采用独立临时目录，成功后一次重命名发布。输出文件和同名工作区均禁止覆盖。删除可重试。
- 当前单份快照最多 4 GiB、10 万条记录，路径须能以 ustar 表示。保留普通目录、单链接普通文件、数字 UID/GID、普通权限和秒级修改时间。拒绝符号链接、硬链接、特殊文件和嵌套挂载。扩展属性、ACL 和特殊权限位不随快照复制。快照限制不限制运行中的工作区磁盘用量。节点串行处理涉及工作区的操作，大型快照会使其他工作区操作排队。

## 限时 Agent 会话

在专用节点配置 [镜像验签](#按仓库验证镜像签名) 后，可显式启用原生 OCI 或 [Pod VM](VM_RUNTIME.md#nt-20-离线限时会话) 会话。下面使用测试镜像的 Linux amd64 平台 manifest 摘要。需要在 `registry.verification.keys` 中为该完整仓库设置可信公钥，向节点提供对应签名并预先拉取镜像。开启验签会影响该节点的普通镜像准入。

```toml
[agent]
allowed_images = ["registry.k8s.io/e2e-test-images/busybox@sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a"]
cpu_millis = 500
memory_bytes = 100663296
timeout_secs = 600
```

```sh
image=registry.k8s.io/e2e-test-images/busybox@sha256:f1fa97a4e1dab565da2790e6c76f8aecf87c44c9ac7ba53a9c65af96ec472c4a
nautilus workspace create task
id=$(nautilus run -d --agent --workspace task "$image" sleep 600)
nautilus exec "$id" sh -c 'echo result >/workspace/output'
nautilus rm -f "$id"
nautilus workspace snapshot task -o task.tar
```

在已启用 [VM handler](VM_RUNTIMECLASS.md) 的节点，给上面的 `run` 增加 `--runtime vm` 即可将同一镜像放入专属 guest。该选择仅适用于可信 standalone 调用方，kubelet 设置 RuntimeClass 不会触发限时策略。VM 不可用时请求失败。移除 `[agent]` 并重启 daemon 可禁止新会话。

- 使用 systemd cgroup，CPU 10 至 1000000 毫核、内存至少 4 MiB、时限 1 至 86400 秒。会话只接受完整、在允许列表中且已签名的摘要引用。创建与启动时均检查签名。不允许端口发布、额外设备、覆盖限额、在线调整或额外挂载。仅支持后台单容器，每个会话独占一个已创建的工作区。
- 根文件系统只读，移除 Linux capabilities，开启 no_new_privs。临时设备文件系统、共享内存等标准 OCI 挂载仍存在。原生容器使用独立网络命名空间，VM 会话不创建虚拟网卡。两者均不为会话执行 CNI ADD，无外部接口和路由，禁止 PortForward。节点 VM 就绪探针仍需要普通 CNI。工作区是唯一允许的用户数据挂载，按任务分配，输出视为不可信。
- VM 内的工具容器使用配置的 CPU 和内存限制。Guest RAM 为工具内存加 128 MiB，再向上对齐至 2 MiB。VMM 的 systemd 内存上限再加 64 MiB，CPU 配额与工具相同。上例为 96 MiB 工具、224 MiB guest、288 MiB VMM 上限。virtiofsd 使用独立的 systemd 服务，节点规划时还要预留其资源。
- 从沙箱申请开始计时。退出或到期后 daemon 自动移除会话，保留工作区。持久化绝对期限，daemon 重启后按剩余时间重新安排。daemon 停机或 Pod 操作阻塞时清场可能延迟。超时清场失败将重试。可按日志中的 `agent_session` 查询准入、拒绝、到期及移除事件。使用 info 日志级别。
- 这是由受信调度方选择的运行配置。CRI socket 和节点管理权限必须留在可信端。不要向模型或工作负载开放 socket、主机凭据或任意 CRI 命令。原生容器仍共享宿主内核。两种后端都不为工作区设置磁盘配额。

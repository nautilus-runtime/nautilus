# Nautilus CRI 测试脚本使用指南

## Linux 回归检查

[Linux Rust checks](../.github/workflows/linux-tests.yml) 在 PR 和主线推送时运行 `scripts/test-linux.sh`，包含格式、严格 Clippy 和串行 `cargo test --locked`。在安装好构建依赖及 Rust 的 `wasm32-unknown-unknown` 目标的专用 Linux 构建机上以普通用户执行。脚本先用独立锁文件构建策略测试所需的 WASM 示例。测试程序通过 `sudo -n` 进入独立的 PID、挂载、IPC 和网络命名空间，使用临时 /run、/var/lib 和独立的 cni0。镜像生命周期用例连接测试进程内的 OCI 仓库。拉取 Cargo 依赖仍可能需要网络。测试代码拥有 root 权限，仅在可丢弃的环境运行可信代码。

### 双驱动节点回归

在两台空闲、可丢弃的 Linux amd64 或 arm64 VM 各执行一次下面的命令，分别设置 `DRIVER=libcontainer` 和 `DRIVER=exec`。也可在同一台 VM 上按顺序执行，结果目录每次须为新目录。需有 systemd、cgroup v2、Python 3.10+、iproute2、util-linux、runc、crictl 和 critest v1.37.0，及 /opt/cni/bin 下的 loopback、bridge、host-local。预留 UID/GID 1000–1049575 和 10.238.91.0/24，节点应有非回环主机地址。不要在工作节点或共享构建机执行。按下一节第 1 步准备镜像缓存，复制到 VM 后可断网。

```sh
sudo python3 scripts/verify_cri_node.py --daemon "$DAEMON" --cache "$CACHE" \
  --driver "$DRIVER" --results "$RESULTS"
```

脚本验证缓存，启动仅监听回环地址的临时仓库和独立 systemd 服务，检查混合特权、CNI 插件缺失、配置损坏、外部运行时不可用、IPC 隔离、用户映射及重启。随后运行完整 critest，启用 NRI 和用户映射。结果目录保留版本与摘要、专项日志和 Ginkgo JSON。仅当用例数和结果符合[基线](../docs/CRITEST_RESULTS.md)、无工作负载或遗留进程、挂载与命名空间检查通过、测试服务及网桥已清理时才写入 `clean`。失败时保留控制台所示临时目录，检查日志及挂载后销毁测试 VM。

节点回归还会在管道测试中重启服务，在 PTY 测试中强制终止 daemon，并在暂停 daemon 后校验连续日志和离线退出码。可加 `--upgrade-to /absolute/path/to/new/nautilusd`，在第一次管道重启时切换测试目录内的软链接；两份二进制均需支持兼容的 OCI 托管协议。后续完整 critest 使用新版本。另可在空闲专用 VM 上对同一镜像执行 `python3 tests/native_supervisor_cost.py --socket "$SOCKET" --unit "$UNIT" --image "$IMAGE"`，记录 1 和 16 个驻留容器下的 PSS 与线程数。

## 在隔离节点运行 critest v1.37.0

[`critest_registry.py`](critest_registry.py) 为 Linux amd64 和 arm64 验收提供只读的本地镜像源。它按目标架构从[固定清单](critest-images-v1.37.0.txt)解析 22 个引用，对每个索引、平台 manifest、配置和层核对 SHA-256，并核对描述符中的字节数。清单保留同一镜像的多标签、跨仓库引用和原始摘要，适合验证镜像 ID、状态和删除。切换 cri-tools 版本时需重新核对引用和摘要。

1. 在可访问上游仓库及其重定向地址的机器上，用 Python 3.9+ 和 curl 准备缓存。跨架构准备时指定 `--arch amd64` 或 `--arch arm64`。脚本在 aarch64 节点默认选择 arm64，其他机器默认选择 amd64。清单按 [cri-tools v1.37.0 的 GOARCH](https://github.com/kubernetes-sigs/cri-tools/blob/v1.37.0/pkg/validate/consts_linux.go#L31) 选择独立的 hostnet-nginx 镜像。中断后可重跑。已存在的文件也会校验，摘要不符时先移走对应文件再重试。

   ```sh
   python3 scripts/critest_registry.py fetch "$CACHE"
   ```

2. 把缓存目录、脚本和同目录的清单复制到测试节点。在测试 daemon 所在网络命名空间执行以下命令。服务只监听本机回环地址，仅响应清单中的路径，无需外网。

   ```sh
   python3 scripts/critest_registry.py check "$CACHE"
   python3 scripts/critest_registry.py serve "$CACHE"
   ```

3. 在独立测试配置的 `[storage]` 节中设置 `registry_mirror = "127.0.0.1:5151"`，使用独立的空数据目录启动 `nautilusd`。这是测试专用镜像源，不能提供任意业务镜像。保留 critest 默认镜像名，两个端点使用相同的测试 socket。

   ```sh
   critest --runtime-endpoint="unix://$SOCKET" --image-endpoint="unix://$SOCKET" \
     --ginkgo.seed=41 --ginkgo.no-color --ginkgo.json-report=critest.json
   ```

[6.8 内核验收记录](../docs/CRITEST_RESULTS.md)区分了拉取失败、通过和功能未实现导致的跳过。

## 脚本概览

### 1. nautilus_critest.sh (推荐)
**主要的统一测试脚本**，提供完整的测试功能和多种测试模式。

```bash
# 运行本地完整测试（推荐）
./nautilus_critest.sh local

# 运行快速容器测试
./nautilus_critest.sh quick

# 运行容器化测试
./nautilus_critest.sh container

# 仅安装依赖
./nautilus_critest.sh install-deps

# 清理环境
./nautilus_critest.sh clean

# 显示帮助
./nautilus_critest.sh help
```

### 2. critest_runner.sh
**本地测试脚本**，直接在物理环境中运行 CRI 测试。

```bash
# 运行本地测试
./critest_runner.sh
```

### 3. docker_critest.sh
**容器化测试脚本**，在 Docker 容器中运行测试。

```bash
# 构建测试镜像
./docker_critest.sh build

# 运行容器化测试
./docker_critest.sh run

# 运行本地容器测试
./docker_critest.sh local

# 清理环境
./docker_critest.sh clean
```

### 4. simple_critest.sh
**简化测试脚本**，主要用于容器内部环境。

```bash
# 运行基础测试
./simple_critest.sh basic

# 运行完整测试
./simple_critest.sh full
```

## 测试模式说明

### 本地测试 (local)
- **优点**: 功能最完整，性能最好，调试方便
- **缺点**: 需要安装较多依赖
- **适用场景**: 开发环境，详细测试

### 容器化测试 (container)
- **优点**: 环境隔离，依赖管理简单
- **缺点**: 需要构建镜像，启动较慢
- **适用场景**: CI/CD 环境，生产验证

### 快速测试 (quick)
- **优点**: 启动快速，无需预构建镜像
- **缺点**: 功能有限，仅基础测试
- **适用场景**: 快速验证，基础功能检查

## 系统要求

### 基础要求
- Linux 操作系统
- 非 root 用户（脚本会自动检查）
- sudo 权限（用于安装依赖和系统配置）

### 依赖组件
脚本会自动安装以下依赖：
- Go 1.21.5+
- Rust (最新稳定版)
- runc 1.1.10
- CNI 插件 v1.3.0
- critest (最新版)
- 系统工具: curl, wget, git, jq, bc, tar, make

### Docker 要求（容器化测试）
- Docker Engine
- 当前用户需要 Docker 权限或 sudo 权限

## 使用步骤

### 快速开始

1. **运行本地测试**（推荐新手）:
   ```bash
   cd scripts
   ./nautilus_critest.sh local
   ```

2. **运行快速验证**:
   ```bash
   ./nautilus_critest.sh quick
   ```

### 详细步骤

1. **检查环境**:
   ```bash
   # 确保在非 root 用户下
   whoami
   
   # 检查 sudo 权限
   sudo -v
   ```

2. **安装依赖**（可选）:
   ```bash
   ./nautilus_critest.sh install-deps
   ```

3. **选择测试模式**:
   ```bash
   # 本地测试 - 功能最完整
   ./nautilus_critest.sh local
   
   # 或者容器化测试 - 环境隔离
   ./nautilus_critest.sh container
   
   # 或者快速测试 - 基础验证
   ./nautilus_critest.sh quick
   ```

4. **查看结果**:
   测试完成后，结果会保存在以下位置：
   - 详细报告: `/tmp/nautilus-critest/reports/critest-report.md`
   - 测试日志: `/tmp/nautilus-critest/reports/critest-output.txt`
   - JSON 结果: `/tmp/nautilus-critest/reports/critest-results.json`

## 测试结果解读

### 成功率标准
- **≥95%**: ✅ 测试通过 - CRI 兼容性良好
- **80-94%**: ⚠️ 测试部分通过 - 存在一些兼容性问题
- **<80%**: ❌ 测试失败 - 存在严重的兼容性问题

### 常见问题

1. **权限问题**:
   ```bash
   # 确保不是 root 用户
   [[ $EUID -ne 0 ]] && echo "正确：非 root 用户" || echo "错误：请切换到非 root 用户"
   
   # 检查 sudo 权限
   sudo -v
   ```

2. **Docker 权限问题**:
   ```bash
   # 添加用户到 docker 组
   sudo usermod -aG docker $USER
   newgrp docker
   ```

3. **网络问题**:
   ```bash
   # 检查代理设置
   echo $HTTP_PROXY
   echo $HTTPS_PROXY
   
   # 测试网络连接
   curl -I https://github.com
   ```

4. **依赖安装失败**:
   ```bash
   # 更新包管理器
   sudo apt-get update
   
   # 手动安装基础依赖
   sudo apt-get install -y curl wget git jq bc build-essential
   ```

## 清理环境

```bash
# 清理所有测试环境
./nautilus_critest.sh clean

# 或者使用其他脚本清理
./docker_critest.sh clean
```

## 故障排除

### 查看日志
```bash
# Nautilus 服务日志
cat /tmp/nautilus-critest/logs/nautilus.log

# critest 测试日志
cat /tmp/nautilus-critest/reports/critest-output.txt
```

### 手动调试
```bash
# 检查 Nautilus 进程
ps aux | grep nautilus

# 检查 CRI socket
ls -la /tmp/nautilus-critest/nautilus.sock

# 测试 CRI 连接
critest --runtime-endpoint=unix:///tmp/nautilus-critest/nautilus.sock --ginkgo.focus="should get runtime version"
```

### 重新开始
```bash
# 完全清理并重新开始
./nautilus_critest.sh clean
sudo pkill -f nautilus
sudo rm -rf /tmp/nautilus-critest
./nautilus_critest.sh local
```

## 脚本特性

### 安全特性
- ✅ 非 root 用户执行
- ✅ 自动权限检查
- ✅ 安全的 sudo 使用
- ✅ 完整的清理机制

### 便利特性
- ✅ 自动依赖安装
- ✅ 智能环境检测
- ✅ 详细的日志记录
- ✅ 友好的错误提示
- ✅ 多种测试模式

### 兼容特性
- ✅ 支持代理环境
- ✅ Docker 权限自适应
- ✅ 网络配置自动化
- ✅ 跨平台兼容

## 贡献指南

如果您发现问题或有改进建议，请：

1. 查看现有的 GitHub Issues
2. 提交详细的问题报告
3. 包含测试日志和环境信息
4. 提供复现步骤

## 许可证

本项目遵循与 Nautilus 主项目相同的许可证。
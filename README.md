# gpu-shift

纯 Rust 编写的**开箱即用 Linux GPU 热切换与 VFIO 直通软件**——单二进制、零 Python/Bash 依赖，兼具 **Material 3 卡片式 TUI（原生鼠标 + DMS 动态主题）** 与 **AI Agent 原生接口（CLI `--json` + 内置 stdio MCP）**。

## 核心特性

- **零硬编码自动探测**：直接读取 `/sys/bus/pci/devices`、`/sys/kernel/iommu_groups`、`/dev/dri/by-path` 与 `/proc/*/fd`，自动识别 NVIDIA / AMD / Intel 显卡、同槽音频设备、IOMMU 隔离度与占卡进程。
- **一键环境体检（`gpu-shift doctor`）**：自动检查内核 IOMMU、显卡分组隔离、`vfio-pci`、`libvirt`、`kvmfr` 与桌面合成器就绪状态。
- **Material 3 卡片式 TUI（`ratatui`）**：
  - 自动跟随 DMS / Matugen 配色（支持明暗模式，无 DMS 时回退内置主题）。
  - 原生鼠标支持（左键点击、悬停高亮、点空白处关闭弹窗、滚轮滚动）。
  - 内置设置面板（按 `s`）：多虚拟机选择、默认直通/宿主卡、合成器适配、Looking Glass、自动挂摘 VM `hostdev` 与 `systemd-run` 后台脱离开关，持久化至 `~/.config/gpu-shift/config.toml`。
- **实战级执行引擎**：按驱动动态卸载/解绑、自动挂摘 libvirt `<hostdev>`、PID 文件锁防重入、`systemd-run` 脱离桌面后台执行，以及全链路 `--dry-run` 安全演练。
- **AI Agent 原生友好**：全命令支持 `--json` 结构化输出，内置 `gpu-shift mcp`（stdio MCP 服务）并附带 [`SKILL.md`](./SKILL.md)。

## 快速开始

```bash
# 从源码编译 Release 单二进制
cargo build --release

# 打开交互式 TUI（支持键盘 j/k/Enter/s/d/r/q 与原生鼠标）
./target/release/gpu-shift

# 自动探测状态与体检
./target/release/gpu-shift status
./target/release/gpu-shift doctor

# 安全演练（零修改预览每一步）
./target/release/gpu-shift detach 0000:01:00.0 --vm Win11 --lg --dry-run --json

# 一键安装到 ~/.local/bin/gpu-shift
./packaging/install.sh
```

## AI Agent / MCP 接入

```json
{
  "mcpServers": {
    "gpu-shift": {
      "command": "gpu-shift",
      "args": ["mcp"]
    }
  }
}
```

MCP 工具 `gpu_shift_detach` / `gpu_shift_attach` 默认 `dry_run: true`，仅在显式传入 `dry_run: false` 时才执行实际系统变更。

---
name: gpu-shift
description: Inspect Linux GPUs, IOMMU isolation, VMs, and safely plan or execute VFIO GPU passthrough hot-swaps via gpu-shift CLI or MCP.
---

# gpu-shift Agent 使用指南

当用户需要查询 Linux 显卡绑定状态、排查 VFIO/IOMMU 环境，或执行独显/核显热切换与虚拟机联动时，优先使用 `gpu-shift`（或接入 `gpu-shift mcp`）。

## 推荐调用顺序

1. **先只读探测**：运行 `gpu-shift status --json` 与 `gpu-shift doctor --json`，不要猜测 PCI 地址或虚拟机名称。
2. **先演练再确认**：在执行任何实际直通或恢复前，必须先跑带 `--dry-run --json` 的命令，把生成的 `plan.steps` 和 `plan.warnings` 展示给用户确认：
   - 直通/踢出预览：`gpu-shift detach <pci_addr> [--vm <vm_name>] [--lg] --dry-run --json`
   - 恢复预览：`gpu-shift attach <pci_addr> [--vm <vm_name>] [--force] --dry-run --json`
3. **获批后再实际执行**：移除 `--dry-run`（桌面合成器会重启，默认自动通过 `systemd-run` 后台脱离执行）。

## MCP 接入配置示例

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

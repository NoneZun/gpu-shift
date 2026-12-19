#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> 编译 gpu-shift (release)..."
cargo build --release

echo "==> 安装二进制到 ~/.local/bin/gpu-shift"
mkdir -p "$HOME/.local/bin"
install -m 755 target/release/gpu-shift "$HOME/.local/bin/gpu-shift"

echo "==> 生成默认配置（如不存在）"
"$HOME/.local/bin/gpu-shift" init-config || true

echo "==> 完成！运行 'gpu-shift' 打开终端界面，或运行 'gpu-shift doctor' 体检。"

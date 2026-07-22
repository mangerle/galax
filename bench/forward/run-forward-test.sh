#!/bin/bash
# Galax 网关转发集成测试脚本（支持 HTTP 与 WebSocket 协议）。
#
# 用法：
#   bash bench/run-forward-test.sh             # 使用 debug 二进制进行测试（默认，编译快）
#   bash bench/run-forward-test.sh --release   # 使用 release 二进制进行测试
#

set -euo pipefail

# ===== 默认参数 =====
BUILD_TYPE="debug"

# ===== 路径常量 =====
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BENCH_DIR="$ROOT/bench"
FORWARD_DIR="$SCRIPT_DIR"

# ===== 解析命令行参数 =====
while [[ $# -gt 0 ]]; do
  case "$1" in
    --release) BUILD_TYPE="release"; shift;;
    *) echo "未知参数: $1" >&2; exit 1;;
  esac
done

# 根据构建类型指定二进制路径
if [ "$BUILD_TYPE" = "release" ]; then
  GALAX_BIN="$ROOT/target/release/galax"
  ECHO_BIN="$BENCH_DIR/echo-server/target/release/echo-server"
else
  GALAX_BIN="$ROOT/target/debug/galax"
  ECHO_BIN="$BENCH_DIR/echo-server/target/debug/echo-server"
fi

# 运行时 PID 记录
GALAX_PID=""
ECHO_PIDS=()

echo "=========================================="
echo "1. 依赖与环境准备"
echo "=========================================="

# 检查 Node.js 环境
if ! command -v node >/dev/null 2>&1; then
  echo "ERROR: 缺少 node。请先安装 Node.js" >&2
  exit 1
fi

# 在 bench 目录安装依赖
echo "正在安装 Node.js 测试依赖 (ws 模块)..."
(cd "$BENCH_DIR" && npm install)

# ===== 编译校验 =====
echo "正在检查被测二进制并按需编译 ($BUILD_TYPE)..."

if [ "$BUILD_TYPE" = "release" ]; then
  if [ ! -x "$GALAX_BIN" ]; then
    echo "未找到 release 版 galax，正在编译..."
    (cd "$ROOT" && cargo build --release --package galax)
  fi
  if [ ! -x "$ECHO_BIN" ]; then
    echo "未找到 release 版 echo-server，正在编译..."
    (cd "$BENCH_DIR/echo-server" && cargo build --release)
  fi
else
  if [ ! -x "$GALAX_BIN" ]; then
    echo "未找到 debug 版 galax，正在编译..."
    (cd "$ROOT" && cargo build --package galax)
  fi
  if [ ! -x "$ECHO_BIN" ]; then
    echo "未找到 debug 版 echo-server，正在编译..."
    (cd "$BENCH_DIR/echo-server" && cargo build)
  fi
fi

# ===== 清理残留进程 =====
cleanup_residual() {
  pkill -f "$ECHO_BIN" 2>/dev/null || true
  pkill -f "$GALAX_BIN -c" 2>/dev/null || true
  sleep 0.5
}
cleanup_residual

echo "=========================================="
echo "2. 启动被测服务"
echo "=========================================="

# 启动双 echo-server 实例（模拟负载均衡后端）
mkdir -p "$FORWARD_DIR/logs"
echo "启动第一个 echo-server 实例 (端口 18080)..."
nohup "$ECHO_BIN" 18080 > "$FORWARD_DIR/logs/echo-18080.log" 2>&1 &
ECHO_PIDS+=($!)

echo "启动第二个 echo-server 实例 (端口 18081)..."
nohup "$ECHO_BIN" 18081 > "$FORWARD_DIR/logs/echo-18081.log" 2>&1 &
ECHO_PIDS+=($!)

sleep 1

# 启动 Galax 网关（必须在 forward 目录启动，因为其配置文件中使用相对路径）
echo "启动 Galax 网关 (监听 8000)..."
(cd "$FORWARD_DIR" && nohup "$GALAX_BIN" -c gateway-test.yaml > "$FORWARD_DIR/logs/galax.log" 2>&1 &)
sleep 2

GALAX_PID=$(pgrep -f "$GALAX_BIN -c gateway-test.yaml" | head -1 || true)
if [ -z "$GALAX_PID" ]; then
  echo "ERROR: Galax 网关启动失败，请检查配置或日志" >&2
  exit 1
fi

echo "服务已成功启动！"
echo "echo-server PIDs: ${ECHO_PIDS[*]}"
echo "galax PID: $GALAX_PID"

# ===== 进程自动清理逻辑 =====
cleanup() {
  echo "=========================================="
  echo "正在清理后台测试进程..."
  echo "=========================================="
  if [ -n "$GALAX_PID" ]; then
    kill "$GALAX_PID" 2>/dev/null || true
  fi
  for pid in "${ECHO_PIDS[@]}"; do
    kill "$pid" 2>/dev/null || true
  done
  wait "$GALAX_PID" 2>/dev/null || true
  for pid in "${ECHO_PIDS[@]}"; do
    wait "$pid" 2>/dev/null || true
  done
  cleanup_residual
  echo "清理完成。"
}
trap cleanup EXIT

if ! node "$FORWARD_DIR/forward-client.js"; then
  echo "❌ 测试执行失败！输出后台日志以供排查："
  echo "=== Galax 日志 ==="
  cat "$FORWARD_DIR/logs/galax.log" || true
  echo "=== Echo-Server 18080 日志 ==="
  cat "$FORWARD_DIR/logs/echo-18080.log" || true
  echo "=== Echo-Server 18081 日志 ==="
  cat "$FORWARD_DIR/logs/echo-18081.log" || true
  exit 1
fi

echo "=========================================="
echo "🎉 集成测试全部通过！"
echo "=========================================="

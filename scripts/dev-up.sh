#!/usr/bin/env bash
# Panel 本地开发一键启动脚本
# 用法:
#   bash scripts/dev-up.sh [选项]
# 选项:
#   --dev          同时启动 panel-web Vite 热更新开发服务器 (http://127.0.0.1:4173)
#   --agy          solution-mcp 使用 agy_cli 后端（默认使用 mock 后端）
#   --with-worker  若存在 ~/.panel/worker.toml（或 PANEL_WORKER_CONFIG），同时启动 panel-worker
#   --skip-build   跳过 panel-web 前端构建（仅在已构建过 dist 且未传 --dev 时生效）
#   --release      使用 cargo --release 模式编译并运行
#   -h, --help     显示本帮助信息

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

MODE_DEV=0
BACKEND="${SOLUTION_MCP_BACKEND:-mock}"
WITH_WORKER=0
SKIP_BUILD=0
CARGO_PROFILE_FLAG=""
CARGO_TARGET_SUBDIR="debug"

usage() {
  sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dev)
      MODE_DEV=1
      ;;
    --agy)
      BACKEND="agy_cli"
      ;;
    --with-worker)
      WITH_WORKER=1
      ;;
    --skip-build)
      SKIP_BUILD=1
      ;;
    --release)
      CARGO_PROFILE_FLAG="--release"
      CARGO_TARGET_SUBDIR="release"
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
  shift
done

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "错误: 未找到必需命令 '$1'，请先安装并加入 PATH。" >&2
    exit 1
  fi
}

sha256_hex() {
  local input="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    printf '%s' "$input" | sha256sum | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    printf '%s' "$input" | shasum -a 256 | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then
    printf '%s' "$input" | openssl dgst -sha256 | awk '{print $NF}'
  else
    echo "错误: 未找到 sha256sum / shasum / openssl，无法计算 Token 哈希。" >&2
    exit 1
  fi
}

http_ok() {
  local url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsS --max-time 2 "$url" >/dev/null 2>&1
  else
    node -e "fetch('$url').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))" >/dev/null 2>&1
  fi
}

wait_for_health() {
  local name="$1"
  local url="$2"
  local pid="$3"
  local log_file="$4"
  local retries=60

  while [ "$retries" -gt 0 ]; do
    if ! kill -0 "$pid" >/dev/null 2>&1; then
      echo "错误: $name 进程已提前退出，请查看日志: $log_file" >&2
      tail -n 30 "$log_file" >&2 || true
      exit 1
    fi
    if http_ok "$url"; then
      return 0
    fi
    sleep 0.5
    retries=$((retries - 1))
  done

  echo "错误: 等待 $name 就绪超时 ($url)，请查看日志: $log_file" >&2
  tail -n 30 "$log_file" >&2 || true
  exit 1
}

require_cmd cargo
require_cmd node
require_cmd pnpm

if [ "$BACKEND" = "agy_cli" ]; then
  AGY_BIN="${SOLUTION_MCP_AGY_BINARY:-agy}"
  if ! command -v "$AGY_BIN" >/dev/null 2>&1; then
    echo "错误: 使用 --agy 时需要 '$AGY_BIN' 在 PATH 中，或设置 SOLUTION_MCP_AGY_BINARY。" >&2
    exit 1
  fi
fi

# 默认开发环境变量（可通过外部环境变量覆盖）
# 设置 PANEL_BIND_HOST=0.0.0.0 可一键让三个服务均监听所有网卡
export PANEL_BIND_HOST="${PANEL_BIND_HOST:-127.0.0.1}"
export SOLUTION_MCP_ADDR="${SOLUTION_MCP_ADDR:-${PANEL_BIND_HOST}:8787}"
export SOLUTION_MCP_BACKEND="$BACKEND"
export PANEL_HUB_BIND="${PANEL_HUB_BIND:-${PANEL_BIND_HOST}:8080}"
export PANEL_WEB_HOST="${PANEL_WEB_HOST:-${PANEL_BIND_HOST}}"
export PANEL_WEB_PORT="${PANEL_WEB_PORT:-4173}"
export PANEL_HUB_ADMIN_USERNAME="${PANEL_HUB_ADMIN_USERNAME:-commander}"
export PANEL_HUB_ADMIN_PASSWORD="${PANEL_HUB_ADMIN_PASSWORD:-change-me-dev}"

# 当服务绑定 0.0.0.0 时，内部回环请求仍使用 127.0.0.1
SOLUTION_MCP_CLIENT_ADDR="${SOLUTION_MCP_ADDR/#0.0.0.0:/127.0.0.1:}"
PANEL_HUB_CLIENT_ADDR="${PANEL_HUB_BIND/#0.0.0.0:/127.0.0.1:}"
export PANEL_HUB_SOLUTION_MCP_URL="${PANEL_HUB_SOLUTION_MCP_URL:-http://${SOLUTION_MCP_CLIENT_ADDR}/mcp}"
export PANEL_HUB_SOLUTION_MCP_TOKEN="${PANEL_HUB_SOLUTION_MCP_TOKEN:-dev-mcp-token}"
export PANEL_HUB_WEB_DIST="${PANEL_HUB_WEB_DIST:-packages/panel-web/dist}"

RUNTIME_DIR="$ROOT_DIR/.scratch/dev-up"
mkdir -p "$RUNTIME_DIR"
export PANEL_HUB_DB="${PANEL_HUB_DB:-$RUNTIME_DIR/panel-hub.sqlite3}"

if [ -z "${SOLUTION_MCP_TOKENS:-}" ]; then
  MCP_TOKEN_HASH="$(sha256_hex "$PANEL_HUB_SOLUTION_MCP_TOKEN")"
  export SOLUTION_MCP_TOKENS="local-hub:${MCP_TOKEN_HASH}:4"
fi

if [ ! -d "$ROOT_DIR/node_modules" ]; then
  echo "[1/4] 正在安装 pnpm 工作区依赖..."
  pnpm install
else
  echo "[1/4] 检测到 node_modules，跳过 pnpm install。"
fi

if [ "$MODE_DEV" -eq 0 ]; then
  if [ "$SKIP_BUILD" -eq 0 ] || [ ! -d "$ROOT_DIR/packages/panel-web/dist" ]; then
    echo "[2/4] 正在构建 panel-web 前端静态资源..."
    pnpm --filter panel-web build
  else
    echo "[2/4] 检测到 --skip-build 且 dist 已存在，跳过前端构建。"
  fi
else
  echo "[2/4] 使用 Vite 热更新开发模式，跳过静态构建。"
fi

echo "[3/4] 正在编译 Rust 服务 (solution-mcp, panel-hub${WITH_WORKER:+, panel-worker})..."
BUILD_PACKAGES=(-p solution-mcp -p panel-hub)
WORKER_CFG="${PANEL_WORKER_CONFIG:-$HOME/.panel/worker.toml}"
if [ "$WITH_WORKER" -eq 1 ]; then
  if [ ! -f "$WORKER_CFG" ]; then
    echo "警告: 未找到 Worker 配置文件 ($WORKER_CFG)，本次将不启动 panel-worker。" >&2
    WITH_WORKER=0
  else
    BUILD_PACKAGES+=(-p panel-worker)
  fi
fi
cargo build $CARGO_PROFILE_FLAG "${BUILD_PACKAGES[@]}"

TARGET_BIN_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/${CARGO_TARGET_SUBDIR}"
MCP_BIN="$TARGET_BIN_DIR/solution-mcp"
HUB_BIN="$TARGET_BIN_DIR/panel-hub"
WORKER_BIN="$TARGET_BIN_DIR/panel-worker"

PIDS=()
cleanup() {
  local exit_code=$?
  trap - EXIT INT TERM
  if [ ${#PIDS[@]} -gt 0 ]; then
    echo ""
    echo "正在停止 Panel 本地服务..."
    for pid in "${PIDS[@]}"; do
      if kill -0 "$pid" >/dev/null 2>&1; then
        kill "$pid" >/dev/null 2>&1 || true
      fi
    done
    wait "${PIDS[@]}" 2>/dev/null || true
  fi
  exit "$exit_code"
}
trap cleanup EXIT INT TERM

echo "[4/4] 正在启动本地服务..."
MCP_LOG="$RUNTIME_DIR/solution-mcp.log"
"$MCP_BIN" >"$MCP_LOG" 2>&1 &
MCP_PID=$!
PIDS+=("$MCP_PID")
wait_for_health "solution-mcp" "http://${SOLUTION_MCP_CLIENT_ADDR}/health" "$MCP_PID" "$MCP_LOG"

HUB_LOG="$RUNTIME_DIR/panel-hub.log"
"$HUB_BIN" >"$HUB_LOG" 2>&1 &
HUB_PID=$!
PIDS+=("$HUB_PID")
wait_for_health "panel-hub" "http://${PANEL_HUB_CLIENT_ADDR}/health" "$HUB_PID" "$HUB_LOG"

VITE_PID=""
if [ "$MODE_DEV" -eq 1 ]; then
  VITE_LOG="$RUNTIME_DIR/panel-web-dev.log"
  PANEL_HUB_URL="http://${PANEL_HUB_CLIENT_ADDR}" pnpm --filter panel-web dev >"$VITE_LOG" 2>&1 &
  VITE_PID=$!
  PIDS+=("$VITE_PID")
fi

WORKER_PID=""
if [ "$WITH_WORKER" -eq 1 ]; then
  WORKER_LOG="$RUNTIME_DIR/panel-worker.log"
  "$WORKER_BIN" >"$WORKER_LOG" 2>&1 &
  WORKER_PID=$!
  PIDS+=("$WORKER_PID")
fi

echo ""
echo "============================================================"
echo "Panel 本地服务已就绪！"
echo "------------------------------------------------------------"
echo "  solution-mcp : http://${SOLUTION_MCP_ADDR} (后端: ${SOLUTION_MCP_BACKEND})"
echo "  panel-hub    : http://${PANEL_HUB_BIND}"
if [ "$MODE_DEV" -eq 1 ]; then
  echo "  panel-web    : http://${PANEL_WEB_HOST}:${PANEL_WEB_PORT} (Vite 热更新代理 -> panel-hub)"
else
  echo "  panel-web    : http://${PANEL_HUB_BIND} (由 panel-hub 同源托管)"
fi
echo "  管理员账号   : ${PANEL_HUB_ADMIN_USERNAME} / ${PANEL_HUB_ADMIN_PASSWORD}"
echo "  SQLite 数据库: ${PANEL_HUB_DB}"
echo "  日志目录     : ${RUNTIME_DIR}"
if [ "$WITH_WORKER" -eq 1 ]; then
  echo "  panel-worker : 已启动 (配置: ${WORKER_CFG})"
else
  echo "  panel-worker : 未启动（请在面板注册节点并配置 ~/.panel/worker.toml 后运行 cargo run -p panel-worker，或附加 --with-worker）"
fi
echo "------------------------------------------------------------"
echo "按 Ctrl+C 停止所有服务。"
echo "============================================================"

# 持续等待任一核心子进程退出
wait -n "${PIDS[@]}"
echo "检测到某个服务已退出，正在清理其余进程..." >&2
exit 1

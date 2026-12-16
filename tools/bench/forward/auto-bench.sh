#!/bin/bash
# Galax 网关全流程自动化压测脚本。
#
# 一键完成三维度压测:QPS 吞吐对比 + CPU 火焰图 + 内存占用采样,并汇总报告。
# 详细的原理说明与结果解读见同目录 BENCHMARK.md。
#
# 用法:
#   bash tools/bench/forward/auto-bench.sh                       # 全流程(默认)
#   bash tools/bench/forward/auto-bench.sh --mode qps            # 仅 QPS 对比
#   bash tools/bench/forward/auto-bench.sh --mode cpu            # 仅 CPU 火焰图
#   bash tools/bench/forward/auto-bench.sh --mode mem            # 仅内存占用
#   bash tools/bench/forward/auto-bench.sh --mode all            # 全流程
#
# 被测二进制(两种方式,详见 BENCHMARK.md「被测二进制」):
#   - 源码编译:默认路径 target/bench-release/galax(压测专用 profile,保留
#     符号表供火焰图)与 tools/bench/echo-server/target/release/echo-server
#   - 预编译二进制:用 --galax-bin / --echo-bin 指定,脚本跳过编译
#
# 可选参数:
#   --conc <N>          并发连接数(默认 500)
#   --duration <S>      单次压测时长秒(默认 30,CPU/内存模块各自适用)
#   --threads <N>       wrk 线程数(默认 4)
#   --body <sizes>      body 大小列表(默认 "64 256 1k 4k 64k";CPU/内存固定用首个)
#   --galax-bin <PATH>  galax 二进制路径(指定后跳过编译检查)
#   --echo-bin <PATH>   echo-server 二进制路径(指定后跳过编译检查)
#   --keep              结束后保留被测进程(默认清理)
#   --no-build          跳过编译检查(假定默认路径二进制已就绪)
#
# 产物保存至:tools/bench/results/<时间戳>/

set -euo pipefail

# ===== 默认参数 =====
MODE="all"
CONC=500
DURATION=30
THREADS=4
BODY_SIZES="64 256 1k 4k 64k"
CPU_BODY="256"
MEM_BODY="256"
MEM_DURATION=60
KEEP=false
NO_BUILD=false

# 二进制路径:为空表示用默认路径(并参与编译检查);非空表示用户指定(跳过编译)
GALAX_BIN=""
ECHO_BIN=""

# ===== 路径常量(脚本位于 tools/bench/forward/) =====
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT="$(cd "$BENCH_DIR/../.." && pwd)"
FORWARD_DIR="$SCRIPT_DIR"
DEFAULT_GALAX_BIN="$ROOT/target/bench-release/galax"
DEFAULT_ECHO_BIN="$BENCH_DIR/echo-server/target/release/echo-server"
TS="$(date +%Y%m%d-%H%M%S)"
RESULT_DIR="$BENCH_DIR/results/$TS"
# PID 文件目录:固定路径(每次运行 RESULT_DIR 都是新的),供下次运行的残留清理使用
PID_DIR="$BENCH_DIR/logs"

# 运行时 PID(本脚本启动的服务,清理时只动这些)
GALAX_PID=""
ECHO_PIDS=()

# ===== 颜色输出 =====
if [[ -t 1 ]]; then
  C_GREEN=$'\e[32m'; C_YELLOW=$'\e[33m'; C_RED=$'\e[31m'; C_CYAN=$'\e[36m'; C_OFF=$'\e[0m'
else
  C_GREEN=""; C_YELLOW=""; C_RED=""; C_CYAN=""; C_OFF=""
fi
log()  { echo "${C_GREEN}[$(date +%T)]${C_OFF} $*"; }
warn() { echo "${C_YELLOW}[$(date +%T)] WARN${C_OFF} $*" >&2; }
err()  { echo "${C_RED}[$(date +%T)] ERROR${C_OFF} $*" >&2; }
step() { echo ""; echo "${C_CYAN}========== $* ==========${C_OFF}"; }

# ===== 参数解析 =====
parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --mode)      MODE="$2"; shift 2;;
      --conc)      CONC="$2"; shift 2;;
      --duration)  DURATION="$2"; shift 2;;
      --threads)   THREADS="$2"; shift 2;;
      --body)      BODY_SIZES="$2"; CPU_BODY="${2%% *}"; MEM_BODY="${2%% *}"; shift 2;;
      --galax-bin) GALAX_BIN="$2"; shift 2;;
      --echo-bin)  ECHO_BIN="$2"; shift 2;;
      --keep)      KEEP=true; shift;;
      --no-build)  NO_BUILD=true; shift;;
      -h|--help)   sed -n '2,28p' "$0"; exit 0;;
      *) err "未知参数: $1"; exit 1;;
    esac
  done
  # 未指定则回落默认路径
  [[ -z "$GALAX_BIN" ]] && GALAX_BIN="$DEFAULT_GALAX_BIN"
  [[ -z "$ECHO_BIN" ]] && ECHO_BIN="$DEFAULT_ECHO_BIN"
}

# ===== 依赖检查 =====
check_deps() {
  step "环境检查"
  # 基础依赖(所有模式都需要)
  local missing=()
  command -v wrk >/dev/null 2>&1 || missing+=("wrk")
  command -v curl >/dev/null 2>&1 || missing+=("curl")
  if [[ ${#missing[@]} -gt 0 ]]; then
    err "缺少依赖: ${missing[*]}"
    err "  wrk:  sudo apt install -y wrk"
    exit 1
  fi
  # CPU 模块额外依赖:perf + sudo 权限 + 火焰图脚本(qps/mem 模式不需要)
  if [[ "$MODE" == "cpu" || "$MODE" == "all" ]]; then
    command -v perf >/dev/null 2>&1 || {
      err "CPU 模块需要 perf: sudo apt install -y linux-tools-common linux-tools-generic"
      exit 1
    }
    local paranoid
    paranoid=$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null || echo 3)
    if [[ "$paranoid" -gt 1 ]]; then
      if ! sudo -n true 2>/dev/null; then
        err "perf 需要权限:perf_event_paranoid=$paranoid 且 sudo 不可免密"
        err "  解决:sudo sysctl -w kernel.perf_event_paranoid=1,或配置 sudo 免密"
        exit 1
      fi
      log "perf_event_paranoid=$paranoid,CPU 模块将使用 sudo perf"
    fi
    [[ -x "$FORWARD_DIR/flamegraph.pl" ]] || download_tool flamegraph.pl
    [[ -x "$FORWARD_DIR/stackcollapse-perf.pl" ]] || download_tool stackcollapse-perf.pl
  fi
  log "依赖检查通过"
}

download_tool() {
  local name="$1"
  warn "缺少 $name,从 GitHub 下载..."
  curl -sSL -o "$FORWARD_DIR/$name" "https://raw.githubusercontent.com/brendangregg/FlameGraph/master/$name"
  chmod +x "$FORWARD_DIR/$name"
  log "$name 下载完成"
}

# ===== 二进制检查与编译 =====
# - 用户通过 --galax-bin/--echo-bin 指定:跳过编译,仅校验文件可执行
# - 使用默认路径:缺失则 cargo build 编译
build_if_needed() {
  if $NO_BUILD; then
    # --no-build:校验二进制存在即可,不编译
    verify_binary "$GALAX_BIN" "galax"
    verify_binary "$ECHO_BIN" "echo-server"
    return
  fi
  step "二进制检查"
  # galax
  if [[ "$GALAX_BIN" != "$DEFAULT_GALAX_BIN" ]]; then
    # 用户指定路径,只校验不编译
    verify_binary "$GALAX_BIN" "galax"
    log "使用指定 galax 二进制: $GALAX_BIN"
  elif [[ ! -x "$GALAX_BIN" ]]; then
    log "编译 galax bench-release(LTO,约 1-2 分钟)..."
    (cd "$ROOT" && cargo build --profile bench-release --package galax)
  else
    log "galax 二进制已存在: $GALAX_BIN"
  fi
  # echo-server
  if [[ "$ECHO_BIN" != "$DEFAULT_ECHO_BIN" ]]; then
    verify_binary "$ECHO_BIN" "echo-server"
    log "使用指定 echo-server 二进制: $ECHO_BIN"
  elif [[ ! -x "$ECHO_BIN" ]]; then
    log "编译 echo-server release..."
    (cd "$BENCH_DIR/echo-server" && cargo build --release)
  else
    log "echo-server 二进制已存在: $ECHO_BIN"
  fi
}

verify_binary() {
  local bin="$1" name="$2"
  if [[ ! -x "$bin" ]]; then
    err "$name 二进制不存在或不可执行: $bin"
    err "  源码编译:cargo build --profile bench-release --package galax 等(见 BENCHMARK.md)"
    err "  或用 --${name%%-*}-bin 指定预编译二进制路径"
    exit 1
  fi
}

# ===== 进程管理 =====
# 按 PID 文件精确终止:TERM 后轮询 1s,仍存活再 KILL(等价于旧 pkill 的
# "强制清理"意图),但只作用于本脚本启动的进程——PID 文件 + /proc cmdline
# 双重校验,避免 pkill -f 按完整路径正则匹配误杀同路径二进制的其他实例
# (并行压测、手工启动的同二进制进程),并防 PID 复用误杀。
kill_pidfile() {
  local pidfile="$1" bin="$2"
  [[ -f "$pidfile" ]] || return 0
  local pid
  pid="$(cat "$pidfile" 2>/dev/null || true)"
  [[ -n "$pid" ]] || { rm -f "$pidfile"; return 0; }
  if [[ -d "/proc/$pid" ]] && tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -qF "$bin"; then
    kill "$pid" 2>/dev/null || true
    local i
    for ((i = 0; i < 10; i++)); do
      [[ -d "/proc/$pid" ]] || break
      sleep 0.1
    done
    if [[ -d "/proc/$pid" ]]; then
      kill -9 "$pid" 2>/dev/null || true
    fi
  fi
  rm -f "$pidfile"
}

cleanup_residual() {
  log "清理残留被测进程..."
  mkdir -p "$PID_DIR"
  kill_pidfile "$PID_DIR/galax.pid" "$GALAX_BIN"
  kill_pidfile "$PID_DIR/echo-18080.pid" "$ECHO_BIN"
  kill_pidfile "$PID_DIR/echo-18081.pid" "$ECHO_BIN"
  sleep 1
}

start_services() {
  step "启动被测服务"
  mkdir -p "$RESULT_DIR"
  mkdir -p "$PID_DIR"
  # echo-server 双实例(轮询负载均衡的两个上游)
  nohup "$ECHO_BIN" 18080 >"$RESULT_DIR/echo-18080.log" 2>&1 &
  echo $! > "$PID_DIR/echo-18080.pid"
  ECHO_PIDS+=($!)
  nohup "$ECHO_BIN" 18081 >"$RESULT_DIR/echo-18081.log" 2>&1 &
  echo $! > "$PID_DIR/echo-18081.pid"
  ECHO_PIDS+=($!)
  sleep 1
  # galax 必须从配置所在目录(tools/bench/forward)启动:dynamic_config.path 为相对路径,以工作目录为基准
  # exec 使子 shell 进程直接变为 galax,后台任务 PID 即 galax 进程 PID,
  # 写入 PID 文件供后续精确按 PID 清理(不用 pkill 全路径匹配)
  (cd "$FORWARD_DIR" && exec nohup "$GALAX_BIN" -c gateway-test.yaml >"$RESULT_DIR/galax.log" 2>&1) &
  echo $! > "$PID_DIR/galax.pid"
  sleep 2
  # 从 PID 文件读取(启动时已写入),不再用 pgrep 全路径匹配
  GALAX_PID="$(cat "$PID_DIR/galax.pid" 2>/dev/null || true)"
  if [[ -z "$GALAX_PID" ]] || ! kill -0 "$GALAX_PID" 2>/dev/null; then
    err "galax 启动失败,日志末尾:"
    tail -20 "$RESULT_DIR/galax.log" >&2 || true
    exit 1
  fi
  log "echo-server PIDs: ${ECHO_PIDS[*]} (二进制: $ECHO_BIN)"
  log "galax PID: $GALAX_PID (二进制: $GALAX_BIN)"
  # 链路验证
  local code
  code=$(curl -s -o /dev/null -w "%{http_code}" --max-time 5 "http://127.0.0.1:8000/user1/64" || echo "000")
  if [[ "$code" != "200" ]]; then
    err "链路验证失败(HTTP $code),galax 日志末尾:"
    tail -20 "$RESULT_DIR/galax.log" >&2 || true
    exit 1
  fi
  log "链路验证通过:/user1/64 -> HTTP 200"
}

stop_services() {
  if $KEEP; then
    log "--keep 已指定,保留被测进程(galax=$GALAX_PID, echo=${ECHO_PIDS[*]})"
    return
  fi
  log "停止被测进程..."
  [[ -n "$GALAX_PID" ]] && kill "$GALAX_PID" 2>/dev/null || true
  for pid in "${ECHO_PIDS[@]}"; do
    kill "$pid" 2>/dev/null || true
  done
  sleep 1
  # graceful shutdown 可能拖延,按 PID 文件精确强制清理(见 kill_pidfile)
  kill_pidfile "$PID_DIR/galax.pid" "$GALAX_BIN"
  kill_pidfile "$PID_DIR/echo-18080.pid" "$ECHO_BIN"
  kill_pidfile "$PID_DIR/echo-18081.pid" "$ECHO_BIN"
}

# ===== QPS 压测 =====
run_qps() {
  step "QPS 压测(直连上游 vs 经网关)"
  local out="$RESULT_DIR/qps.txt"
  {
    printf "# QPS 压测:%s线程 %s并发 %ss,body sizes: %s\n" "$THREADS" "$CONC" "$DURATION" "$BODY_SIZES"
    printf "%-8s %-8s %12s %12s %12s\n" "body" "路径" "QPS" "p50" "p99"
  } > "$out"
  for size in $BODY_SIZES; do
    # 直连上游
    local direct d_qps d_p50 d_p99
    direct=$(wrk -t"$THREADS" -c"$CONC" -d"${DURATION}s" --latency "http://127.0.0.1:18080/$size" 2>/dev/null || echo "")
    d_qps=$(echo "$direct" | grep "Requests/sec" | awk '{printf "%.0f", $2}' || true)
    d_p50=$(echo "$direct" | grep " 50%" | awk '{print $2}' || true)
    d_p99=$(echo "$direct" | grep " 99%" | awk '{print $2}' || true)
    printf "%-8s %-8s %12s %12s %12s\n" "${size}B" "直连" "${d_qps:-NA}" "${d_p50:-NA}" "${d_p99:-NA}" | tee -a "$out"
    # 经网关(/user1/{size} 经 strip_prefix=1 后到上游 /{size})
    local gw g_qps g_p50 g_p99
    gw=$(wrk -t"$THREADS" -c"$CONC" -d"${DURATION}s" --latency "http://127.0.0.1:8000/user1/$size" 2>/dev/null || echo "")
    g_qps=$(echo "$gw" | grep "Requests/sec" | awk '{printf "%.0f", $2}' || true)
    g_p50=$(echo "$gw" | grep " 50%" | awk '{print $2}' || true)
    g_p99=$(echo "$gw" | grep " 99%" | awk '{print $2}' || true)
    printf "%-8s %-8s %12s %12s %12s\n" "${size}B" "经网关" "${g_qps:-NA}" "${g_p50:-NA}" "${g_p99:-NA}" | tee -a "$out"
    echo "----------------------------------------------------------" | tee -a "$out"
  done
  log "QPS 结果:$out"
}

# ===== CPU 火焰图 =====
run_cpu() {
  step "CPU 火焰图(body=${CPU_BODY}B, perf DWARF 采样)"
  local perf_data="$RESULT_DIR/perf.data"
  local folded="$RESULT_DIR/cpu.folded"
  local svg="$RESULT_DIR/flamegraph-${CPU_BODY}b.svg"
  local hot="$RESULT_DIR/cpu-hotspots.txt"
  # 采样时长:压测时长减去爬坡与收尾,至少 10s
  local perf_sleep
  if (( DURATION > 15 )); then perf_sleep=$((DURATION - 5)); else perf_sleep=10; fi
  # 后台 wrk 压测,期间 perf 采样
  wrk -t"$THREADS" -c"$CONC" -d"${DURATION}s" "http://127.0.0.1:8000/user1/$CPU_BODY" >"$RESULT_DIR/wrk-cpu.log" 2>&1 &
  local wrk_pid=$!
  log "wrk 压测 ${DURATION}s,3s 爬坡后 perf 采样 ${perf_sleep}s..."
  sleep 3
  sudo perf record -e cpu-clock -F 99 -p "$GALAX_PID" -g --call-graph=dwarf -o "$perf_data" -- sleep "$perf_sleep" 2>&1 | tail -3 || true
  wait "$wrk_pid" 2>/dev/null || true
  log "生成火焰图..."
  sudo perf script -i "$perf_data" 2>/dev/null | "$FORWARD_DIR/stackcollapse-perf.pl" > "$folded" 2>/dev/null || true
  "$FORWARD_DIR/flamegraph.pl" --title="Galax ${CPU_BODY}B CPU 火焰图" "$folded" > "$svg" 2>/dev/null || true
  # 热点排名(self time)
  {
    echo "# CPU 热点 Top 30 (self time, 不含被调用函数)"
    sudo perf report -i "$perf_data" --stdio --no-children -g none 2>/dev/null | grep -E "^\s+[0-9]+\..*%" | head -30 || true
  } > "$hot"
  log "火焰图 SVG:$svg"
  log "热点排名:$hot"
  log "perf 原始数据:$perf_data (root 所有,$(sudo du -h "$perf_data" 2>/dev/null | cut -f1 || echo '?'))"
}

# ===== 内存占用 =====
run_mem() {
  step "内存占用采样(body=${MEM_BODY}B, ${MEM_DURATION}s 压测 + 20s 回落)"
  local out="$RESULT_DIR/memory.txt"
  local mem_csv="$RESULT_DIR/memory.csv"
  echo "时间戳(s),RSS(kB),RssAnon(kB),活跃连接数" > "$mem_csv"
  # 空载基线
  local base_rss base_anon
  base_rss=$(grep "^VmRSS:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
  base_anon=$(grep "^RssAnon:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
  log "空载 RSS:${base_rss} kB,RssAnon:${base_anon} kB"
  {
    echo "# 内存占用采样:${MEM_BODY}B body,${CONC}并发,压测${MEM_DURATION}s + 回落20s"
    echo "# 空载基线:RSS=${base_rss}kB RssAnon=${base_anon}kB"
    echo "时间戳(s)  RSS(kB)  RssAnon(kB)  连接数"
  } > "$out"
  # 后台 wrk 压测
  wrk -t"$THREADS" -c"$CONC" -d"${MEM_DURATION}s" "http://127.0.0.1:8000/user1/$MEM_BODY" >"$RESULT_DIR/wrk-mem.log" 2>&1 &
  local wrk_pid=$!
  sleep 2
  local start=$(( $(date +%s) ))
  # 压测中采样(每 2s)
  local samples=$(( MEM_DURATION / 2 ))
  local i rss anon conn elapsed
  for ((i=0; i<samples; i++)); do
    rss=$(grep "^VmRSS:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
    anon=$(grep "^RssAnon:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
    conn=$(ss -tn 2>/dev/null | grep -c ":8000" || true)
    elapsed=$(( $(date +%s) - start ))
    printf "%-10s %-10s %-12s %-8s\n" "$elapsed" "$rss" "$anon" "$conn" | tee -a "$out"
    echo "$elapsed,$rss,$anon,$conn" >> "$mem_csv"
    sleep 2
  done
  wait "$wrk_pid" 2>/dev/null || true
  # 回落期采样(看 mimalloc arena 是否归还 OS)
  log "压测结束,采样回落期 20s..."
  for ((i=0; i<10; i++)); do
    rss=$(grep "^VmRSS:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
    anon=$(grep "^RssAnon:" /proc/$GALAX_PID/status | awk '{print $2}' || true)
    conn=$(ss -tn 2>/dev/null | grep -c ":8000" || true)
    elapsed=$(( $(date +%s) - start ))
    printf "%-10s %-10s %-12s %-8s\n" "$elapsed" "$rss" "$anon" "$conn" | tee -a "$out"
    echo "$elapsed,$rss,$anon,$conn" >> "$mem_csv"
    sleep 2
  done
  # 分析汇总
  local peak_rss steady_rss per_conn
  peak_rss=$(awk -F, 'NR>1 && $2+0>max{max=$2+0} END{print max}' "$mem_csv" || true)
  steady_rss=$(tail -1 "$mem_csv" | cut -d, -f2 || true)
  if [[ -n "$base_rss" && -n "$peak_rss" && "$CONC" -gt 0 ]]; then
    per_conn=$(awk "BEGIN{printf \"%.1f\", ($peak_rss - $base_rss) / ($CONC * 2)}")
  else
    per_conn="NA"
  fi
  {
    echo ""
    echo "# 内存分析汇总"
    echo "#   空载 RSS:        ${base_rss} kB"
    echo "#   压测峰值 RSS:    ${peak_rss} kB"
    echo "#   压测后稳态 RSS:  ${steady_rss} kB"
    echo "#   per-connection:  ${per_conn} kB/连接 =(峰值-空载)/(并发×2,下游+上游)"
    echo "#   注:mimalloc arena 保留——压测后 RSS 不回落属正常,arena 供后续分配复用"
  } | tee -a "$out"
  log "内存结果:$out"
}

# ===== 汇总 =====
summary() {
  step "压测汇总"
  log "结果目录:$RESULT_DIR"
  ls -lh "$RESULT_DIR" 2>/dev/null
  echo ""
  echo "产物说明:"
  echo "  qps.txt             QPS 对比表(直连 vs 网关,各 body size)"
  echo "  flamegraph-*.svg    CPU 火焰图(浏览器打开,可交互缩放)"
  echo "  cpu-hotspots.txt    CPU 热点函数 Top 30"
  echo "  memory.txt / .csv   内存占用采样曲线与分析"
  echo "  *.log               各服务/压测日志"
  echo ""
  echo "详细解读见:$FORWARD_DIR/BENCHMARK.md"
}

# ===== 主流程 =====
main() {
  parse_args "$@"
  check_deps
  build_if_needed
  trap stop_services EXIT
  cleanup_residual
  start_services
  case "$MODE" in
    qps) run_qps;;
    cpu) run_cpu;;
    mem) run_mem;;
    all) run_qps; run_cpu; run_mem;;
    *) err "未知 mode: $MODE (可选: qps|cpu|mem|all)"; exit 1;;
  esac
  summary
}

main "$@"

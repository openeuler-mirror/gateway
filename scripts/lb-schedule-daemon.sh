#!/bin/bash
# lb-schedule-daemon.sh — gateway-lb 定时启停守护（期望状态对账循环）
#
# 语义：窗口内确保 LB 进程存活（含 crash 自愈），窗口外确保停止（含漏杀补偿）。
# 配合网关 deployment_health_check（path: /__lb_healthz + auto_offline_enabled
# + auto_recovery_enabled）实现"LB 进程启停 = deployment 自动上下线"，网关零改动。
#
# 默认路径按仓库相对位置解析（与本脚本所在目录推导，任意 CWD 启动均可）：
#   二进制：misc/LB/target/release/gateway-lb
#   配置  ：misc/LB/lb-schedule.yaml
# 可用环境变量覆盖：LB_BIN / LB_CONFIG / ON_AT / OFF_AT / TICK / LB_LOG / LOCK
#
# 启动示例：
#   nohup scripts/lb-schedule-daemon.sh >>/tmp/lb-daemon.log 2>&1 &
# 或用单个 systemd unit 托管本脚本（ExecStart=本脚本, Restart=always），
# 让 systemd 只负责"脚本永远活着"，调度逻辑全在此处。
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

LB_BIN="${LB_BIN:-$REPO_ROOT/misc/LB/target/release/gateway-lb}"
LB_CONFIG="${LB_CONFIG:-$REPO_ROOT/misc/LB/lb-schedule.yaml}"
ON_AT="${ON_AT:-08:05}"    # 允许时段开始（含）
OFF_AT="${OFF_AT:-20:00}"  # 允许时段结束（不含）
TICK="${TICK:-30}"         # 对账周期（秒）
VERIFY_SECS="${VERIFY_SECS:-2}"   # 启动验证等待（秒）
MAX_FAILS="${MAX_FAILS:-3}"       # 连续启动失败次数阈值，达到后退避
BACKOFF_SECS="${BACKOFF_SECS:-300}"  # 退避时长（秒）
LB_LOG="${LB_LOG:-/tmp/gateway-lb.log}"
LOCK="${LOCK:-/tmp/lb-schedule-daemon.lock}"

[ -x "$LB_BIN" ] || { echo "LB binary not found: $LB_BIN (run: cd misc/LB && cargo build --release)" >&2; exit 1; }
[ -f "$LB_CONFIG" ] || { echo "LB config not found: $LB_CONFIG" >&2; exit 1; }

# 单实例保护
exec 9>"$LOCK"
flock -n 9 || { echo "lb-schedule-daemon already running"; exit 1; }

MATCH="$LB_BIN -c $LB_CONFIG"
is_up() { pgrep -f "$MATCH" >/dev/null; }

FAILS=0
STOPPING=0
while true; do
  now=$(date +%H:%M)
  if [[ "$now" < "$ON_AT" ]] || ! [[ "$now" < "$OFF_AT" ]]; then
    # 窗口外：确保停止
    if is_up; then
      # SIGTERM → Pingora 优雅 drain：端口立刻关闭（探测即失败），进程在
      # 默认 grace period（300s）后自行退出。drain 中重复 SIGTERM 被吞无害，
      # 每 tick 仍 pkill 以兜住窗口外新出现的进程。
      pkill -TERM -f "$MATCH"
      if [ "$STOPPING" -eq 0 ]; then
        echo "$(date '+%F %T') window closed, LB stop requested (graceful drain, exits within ~5min)"
        STOPPING=1
      fi
    elif [ "$STOPPING" -eq 1 ]; then
      echo "$(date '+%F %T') LB fully exited"
      STOPPING=0
    fi
    FAILS=0
  else
    # 窗口内：确保存活
    if ! is_up; then
      STOPPING=0
      nohup "$LB_BIN" -c "$LB_CONFIG" >>"$LB_LOG" 2>&1 &
      newpid=$!
      # 启动验证：LB 若秒退（配置错误/端口冲突）不能盲目每 tick 重启刷屏
      sleep "$VERIFY_SECS"
      if kill -0 "$newpid" 2>/dev/null; then
        FAILS=0
        echo "$(date '+%F %T') window open, LB started (pid $newpid)"
      else
        FAILS=$((FAILS + 1))
        echo "$(date '+%F %T') LB exited at startup (attempt $FAILS/$MAX_FAILS); tail of $LB_LOG:" >&2
        tail -n 3 "$LB_LOG" >&2
        if [ "$FAILS" -ge "$MAX_FAILS" ]; then
          echo "$(date '+%F %T') $MAX_FAILS consecutive startup failures, backing off ${BACKOFF_SECS}s" >&2
          sleep "$BACKOFF_SECS"
          FAILS=0
        fi
      fi
    fi
  fi
  sleep "$TICK"
done

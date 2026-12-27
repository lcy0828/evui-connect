#!/usr/bin/env bash
# 不经过 EvuiOS，直接在车上运行，用于调试。正式安装走 EvuiOS 应用包，见 tesla-native/evpkg。
# 程序先复制到 /run：/opt/games 不允许执行。
# 窗口按挡位自动避让：倒车、摄像头画面出现或读不到挡位时隐藏，所以不需要匹配固件版本。
set -euo pipefail

APP_DIR="$(cd "$(dirname "$0")/.." && pwd)"
STAGE_DIR="/run/evui-tesla/bin"
RUN_DIR="/run/evui-tesla"
STATE_DIR="$APP_DIR/state"
IPC_SOCK="/run/evui-tesla-presenter.sock"

ENABLE_SOFTAP=1
EXTRA_DAEMON_ARGS=()
for arg in "$@"; do
    case "$arg" in
        --no-softap) ENABLE_SOFTAP=0 ;;
        *) EXTRA_DAEMON_ARGS+=("$arg") ;;
    esac
done

bash "$APP_DIR/scripts/stop_on_car.sh" >/dev/null 2>&1 || true

mkdir -p "$STAGE_DIR" "$STATE_DIR"
cp -f "$APP_DIR/bin/evui-tesla-daemon" "$STAGE_DIR/evui-tesla-daemon"
cp -f "$APP_DIR/bin/evui-tesla-presenter" "$STAGE_DIR/evui-tesla-presenter"
chmod 755 "$STAGE_DIR/evui-tesla-daemon" "$STAGE_DIR/evui-tesla-presenter"

# 先确认这台车允许运行，再动别的。
"$STAGE_DIR/evui-tesla-daemon" --version >/dev/null
"$STAGE_DIR/evui-tesla-presenter" --version >/dev/null

DAEMON_FLAGS=(--ipc-socket "$IPC_SOCK" --data-dir "$STATE_DIR")
if [ "$ENABLE_SOFTAP" -eq 1 ]; then
    DAEMON_FLAGS+=(--enable-softap)
fi

nohup "$STAGE_DIR/evui-tesla-daemon" "${DAEMON_FLAGS[@]}" ${EXTRA_DAEMON_ARGS[@]+"${EXTRA_DAEMON_ARGS[@]}"} \
    </dev/null >"$RUN_DIR/daemon.log" 2>&1 &
echo $! >"$RUN_DIR/daemon.pid"

for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    [ -S "$IPC_SOCK" ] && break
    sleep 0.1
done

if [ -f /etc/libva.env ]; then
    # shellcheck disable=SC1091
    . /etc/libva.env
fi
export LIBVA_DRIVER_NAME="${LIBVA_DRIVER_NAME:-radeonsi}"
export DISPLAY="${DISPLAY:-:0.0}"

nohup "$STAGE_DIR/evui-tesla-presenter" --ipc-socket "$IPC_SOCK" \
    </dev/null >"$RUN_DIR/presenter.log" 2>&1 &
echo $! >"$RUN_DIR/presenter.pid"

echo "EVUI Tesla started: daemon_pid=$(cat "$RUN_DIR/daemon.pid") presenter_pid=$(cat "$RUN_DIR/presenter.pid")"
echo "Logs: $RUN_DIR/daemon.log , $RUN_DIR/presenter.log"

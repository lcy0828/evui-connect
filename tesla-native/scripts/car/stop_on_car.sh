#!/usr/bin/env bash
# 停止上屏程序和守护进程，并确保热点接口和防火墙规则都已移除。
set -euo pipefail

RUN_DIR="/run/evui-tesla"

stop_pidfile() {
    local pid
    pid="$(cat "$1" 2>/dev/null || true)"
    if [ -n "$pid" ] && kill -TERM "$pid" 2>/dev/null; then
        # 守护进程最多用 8 秒拆热点。
        for _ in $(seq 1 90); do
            kill -0 "$pid" 2>/dev/null || break
            sleep 0.1
        done
        kill -9 "$pid" 2>/dev/null || true
    fi
    rm -f "$1"
}

stop_pidfile "$RUN_DIR/presenter.pid"
stop_pidfile "$RUN_DIR/daemon.pid"

# 守护进程被强杀时才会有残留。休眠会带走接口而留下规则，所以两者分开清。
if [ -d /sys/class/net/ve-evui0 ]; then
    iw dev ve-evui0 del || echo "热点接口 ve-evui0 没能删除" >&2
fi
if [ ! -d /sys/class/net/ve-evui0 ]; then
    while iptables -w 3 -D INPUT -i ve-evui0 -j EVUI_AP 2>/dev/null; do :; done
    iptables -w 3 -F EVUI_AP 2>/dev/null || true
    iptables -w 3 -X EVUI_AP 2>/dev/null || true
fi
rm -f /run/evui-tesla-presenter.sock
echo "EVUI 已停止"

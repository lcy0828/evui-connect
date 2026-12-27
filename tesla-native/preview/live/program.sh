#!/bin/bash
# 选好手机以后启动守护进程，和车上是同一份。它记住的手机放在 /state，下次不用再确认。
pkill -x evui-tesla-daem; for _ in $(seq 30); do pgrep -x evui-tesla-daem >/dev/null || break; sleep .1; done
rm -f /run/live/status.json
[ "$1" = stop ] && exit
exec /app/bin/evui-tesla-daemon --ipc-socket /tmp/p.sock --data-dir /state --phone-ip "$(hostname -I | awk '{print $1}')" \
    --status-file /run/live/status.json --request-file /run/live/request.json >/run/live/daemon.log 2>&1

#!/bin/bash
# 按 EvuiOS 的方式运行应用包：清空环境变量、独立进程组、停止时给整组发 SIGTERM。
set -u
FAILED=0
check() { local name="$1"; shift; if "$@"; then echo "通过  $name"; else echo "失败  $name"; FAILED=1; fi; }
within() { for _ in $(seq $(($1 * 10))); do "${@:2}" >/dev/null 2>&1 && return 0; sleep .1; done; return 1; }
Xvfb :9 -screen 0 1920x1200x24 >/dev/null 2>&1 & sleep 2
cp -r /pkg /run/pkg; mkdir -p /run/data /run/rt
launch() {
    env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin HOME=/run/data LANG=C.UTF-8 DISPLAY=:9 \
        EVUIOS_APP_DIR=/run/pkg EVUIOS_DATA_DIR=/run/data EVUIOS_RUNTIME_DIR=/run/rt setsid bash /run/pkg/service/run >/run/log 2>&1 &
    PID=$!
}
status() { grep -q "$1" /run/rt/status.json; }
launch
check "写出状态文件" within 5 status '"hotspot"'
check "读不到挡位时报告原因" within 3 status '"state":"error"'
check "没有无线网卡时热点显示等待" within 5 status '"state":"waiting"'
check "状态文件只有 root 能读" test "$(stat -c %a /run/rt/status.json)" = 600
check "上屏程序在运行" within 3 pgrep -f evui-tesla-presenter
pkill -9 -f evui-tesla-presenter; sleep .3
check "上屏程序意外退出后自动重开" within 5 pgrep -f evui-tesla-presenter
kill -TERM -- -$PID
check "整组收到 SIGTERM 后退出" within 9 sh -c "! pgrep -f 'pkg/(bin|service)'"
rm /run/rt/status.json; printf '#!/bin/sh\necho 缺少系统库; exit 127\n' >/run/pkg/bin/evui-tesla-presenter
launch; wait $PID; code=$?
check "程序无法运行时退出码为 3" test $code = 3
check "并在状态里说明" status '"state":"unsupported"'
exit $FAILED

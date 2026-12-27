#!/bin/bash
# 容器里的“车”：一块 1920×1200 的屏幕、报挡位的假车、装进车里的上屏程序。守护进程等选好手机再启动（program.sh）。
export DISPLAY=:9
Xvfb :9 -screen 0 1920x1200x24 >/dev/null 2>&1 &
for _ in $(seq 50); do xwininfo -root >/dev/null 2>&1 && break; sleep .1; done
IP=$(hostname -I | awk '{print $1}') # 手机的两个端口经电脑转过来
for p in 8786 8787; do perl /live/relay.pl "$IP" $p phone $((p + 10000)) & done
mkdir -p /run/dbus; dbus-uuidgen --ensure
printf '<busconfig><policy context="default"><allow own="com.tesla.Debug"/><allow send_destination="com.tesla.Debug"/><allow own="com.tesla.CenterDisplayDbus"/><allow send_destination="com.tesla.CenterDisplayDbus"/></policy></busconfig>' >/etc/dbus-1/system.d/fake-car.conf
dbus-daemon --system --fork
/bench/fake_car /run/live/car &
touch /tmp/ready
while :; do /app/bin/evui-tesla-presenter --ipc-socket /tmp/p.sock 2>/run/live/presenter.log; sleep .5; done

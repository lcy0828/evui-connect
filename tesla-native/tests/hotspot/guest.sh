#!/bin/bash
# 在虚拟车机里运行（QEMU 的 init）。wlan0 = 车机 Wi-Fi，wlan1 = 手机，wlan2 = 家里的路由器。
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
T=/test; STATUS=/run/evui/status.json; FAILED=0
mountpoint -q /proc || mount -t proc proc /proc
mountpoint -q /sys || mount -t sysfs sys /sys
mount -t tmpfs -o exec run /run; mount -t tmpfs tmp /tmp; mkdir -p /run/dbus /run/evui /run/netns /data
ip link set lo up
finish() { echo "=== 失败项：$FAILED"; sync; echo o >/proc/sysrq-trigger; sleep 30; }
trap finish EXIT
ok() { echo "通过  $1"; }
bad() { echo "失败  $1"; FAILED=$((FAILED+1)); tail -n 3 /run/daemon.log; }
check() { local name="$1"; shift; if "$@"; then ok "$name"; else bad "$name"; fi; }
within() { local s=$1; shift; for _ in $(seq $((s*2))); do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done; return 1; }

hotspot_is() { grep -q "\"hotspot\":{\"state\":\"$1\"" $STATUS; }
ap_on() { iw dev ve-evui0 info 2>/dev/null | grep -q "($1 MHz)"; }
gone() { [ ! -e /sys/class/net/ve-evui0 ] && ! iptables -S | grep -q -e EVUI_AP -e ve-evui0; }
one_chain() { [ "$(iptables -S INPUT | grep -c ve-evui0)" = 1 ]; }
listen() { while true; do busybox nc -l -p "$1" </dev/null >/dev/null 2>&1 || sleep 0.2; done; }
connects() { timeout 3 bash -c "exec 3<>/dev/tcp/$1/$2" 2>/dev/null; }
from_phone() { ip netns exec phone bash -c "$(declare -f connects); connects $1 $2"; }

radio_on() {
    modprobe mac80211_hwsim radios=3 channels=2
    ip netns add phone 2>/dev/null
    iw reg set CN; sleep 0.5
    iw phy "$(basename "$(readlink /sys/class/net/wlan1/phy80211)")" set netns name phone
    wpa_supplicant -B -u -O /run/wpa_supplicant -i wlan0 -c $T/car.conf -f /run/car-wpa.log >/dev/null
}
home_router() {
    printf 'network={\nssid="home"\nmode=2\nfrequency=%s\nkey_mgmt=NONE\n}\n' "$1" >/run/home.conf
    wpa_supplicant -B -i wlan2 -c /run/home.conf -P /run/home.pid >/dev/null
    wpa_cli -p /run/wpa_supplicant -i wlan0 enable_network 0 >/dev/null
    within 20 sh -c "iw dev wlan0 link | grep -q 'freq: $1'"
}
start_daemon() {
    /test/evui-tesla-daemon --enable-softap --data-dir /data --status-file $STATUS --ipc-socket /run/evui/ipc.sock >>/run/daemon.log 2>&1 &
    DAEMON=$!
}
stop_daemon() { kill -TERM $DAEMON; within 9 sh -c "! kill -0 $DAEMON 2>/dev/null"; }
phone_joins() {
    local ssid pass
    ssid=$(sed 's/.*"ssid":"\([^"]*\)".*/\1/' $STATUS); pass=$(sed 's/.*"passphrase":"\([^"]*\)".*/\1/' $STATUS)
    printf 'network={\nssid="%s"\npsk="%s"\n}\n' "$ssid" "$pass" >/run/phone.conf
    ip netns exec phone sh -c '[ -f /run/phone.pid ] && kill $(cat /run/phone.pid); sleep 0.5; /run/phone-wpa -B -i wlan1 -c /run/phone.conf -P /run/phone.pid' >/dev/null
    within 20 ip netns exec phone sh -c 'iw dev wlan1 link | grep -q "Connected to"' || return 1
    ip netns exec phone busybox udhcpc -n -q -t 5 -T 1 -i wlan1 -s $T/lease.sh >/dev/null 2>&1
}

# 与原厂 /sbin/firewall 相同的骨架：默认丢弃，末尾逐协议拒绝。
iptables -P INPUT DROP; iptables -P FORWARD DROP
iptables -A INPUT -i lo -j ACCEPT
iptables -A INPUT -p tcp --dport 22 -j ACCEPT   # 模拟不限接口开放的服务，例如 SSH
iptables -A INPUT -p udp -j REJECT; iptables -A INPUT -p tcp -j REJECT --reject-with tcp-reset; iptables -A INPUT -j REJECT
# 手机不受车上 AppArmor 策略管（策略按路径生效）。
cp /usr/sbin/wpa_supplicant /run/phone-wpa
dbus-uuidgen --ensure; dbus-daemon --system --fork
listen 22 &
echo "=== 开始"

echo "--- 车机 Wi-Fi 没打开"
start_daemon
check "没有无线网卡时进入等待而不是退出" within 5 hotspot_is waiting
radio_on
check "Wi-Fi 打开后热点自动出现" within 25 hotspot_is ready
check "热点的 MAC 和车机 Wi-Fi 不同" sh -c '! cmp -s /sys/class/net/ve-evui0/address /sys/class/net/wlan0/address'
check "使用 5745 MHz（149 信道）" ap_on 5745

echo "--- 手机接入"
check "手机用屏幕上的名称和密码连上并拿到地址" phone_joins
check "没有下发网关和 DNS，手机保留自己的流量" grep -qx 'router= dns=' /run/lease
check "租约地址在 192.168.49.10 起的范围" grep -q '^ip=192.168.49.1[0-9]$' /run/lease
check "手机能访问 CarPlay 端口 7000" from_phone 192.168.49.1 7000
check "对照：22 端口确实有服务在监听" within 5 connects 127.0.0.1 22
check "手机不能访问车机 22 端口" sh -c '! ip netns exec phone timeout 3 bash -c "exec 3<>/dev/tcp/192.168.49.1/22" 2>/dev/null'
ip netns exec phone bash -c "$(declare -f listen); listen 8787" &
check "车机能主动连接手机 8787" within 5 connects "$(sed -n 's/^ip=//p' /run/lease)" 8787
check "日志里没有热点密码" sh -c "! grep -q \"\$(sed 's/.*\"passphrase\":\"\([^\"]*\)\".*/\1/' $STATUS)\" /run/daemon.log"

echo "--- 休眠：原厂先停 wpa_supplicant，再卸载驱动"
kill "$(pgrep -f 'i wlan0')"; sleep 1
check "驱动可以正常卸载，热点没有占住它" sh -c 'ip netns exec phone sh -c "kill \$(cat /run/phone.pid)"; sleep 0.5; rmmod mac80211_hwsim'
check "休眠期间显示等待" within 15 hotspot_is waiting
radio_on
check "唤醒后热点自己恢复" within 25 hotspot_is ready
check "手机重新接入" phone_joins
check "仍能访问 7000 端口" from_phone 192.168.49.1 7000
check "防火墙规则没有重复" one_chain

echo "--- 异常退出与正常停止"
kill -9 $DAEMON; sleep 0.5
start_daemon
check "被强杀后重新启动，热点恢复" within 25 hotspot_is ready
check "残留规则已清理，只剩一条" one_chain
check "收到 SIGTERM 后 9 秒内退出" stop_daemon
check "停止后接口和防火墙规则全部移除" gone

echo "--- 车机已连接 5 GHz 的 36 信道"
check "车机连上家里的 Wi-Fi（5180 MHz）" home_router 5180
start_daemon
check "热点启动" within 25 hotspot_is ready
check "热点跟随 5180 MHz，不抢信道" ap_on 5180
check "车机自己的 Wi-Fi 没有断" sh -c "iw dev wlan0 link | grep -q 'freq: 5180'"
stop_daemon

echo "--- BCM4359 车型的启动方式"
mkdir -p /var/lib; echo BCM4359 >/var/lib/wifi-bt-module-name
start_daemon
check "热点启动" within 25 hotspot_is ready
check "手机接入" phone_joins
stop_daemon
check "停止后全部移除" gone
rm /var/lib/wifi-bt-module-name

if [ -f $T/apparmor-policy ]; then
    echo "--- 车上的 AppArmor 策略"
    kill "$(pgrep -f 'i wlan0')"; sleep 1
    mountpoint -q /sys/kernel/security || mount -t securityfs s /sys/kernel/security
    cat $T/apparmor-policy >/sys/kernel/security/apparmor/.load && grep wpa_supplicant /sys/kernel/security/apparmor/profiles
    cp $T/car.conf /run/evui/own.conf
    check "旧做法（自己启动 wpa_supplicant）确实被拒绝" sh -c '! wpa_supplicant -B -i wlan0 -c /run/evui/own.conf >/run/old.log 2>&1'
    grep -iE "denied|fail" /run/old.log | head -3
    rm /var/run; mkdir -p /var/run/wpa_supplicant /var/run/dbus; mount --bind /run/dbus /var/run/dbus
    ip link set wlan0 up
    wpa_supplicant -u -O /var/run/wpa_supplicant >/run/new.log 2>&1 &
    sleep 1; cat /proc/$!/attr/current
    start_daemon
    check "新做法在同一策略下能启动" within 25 hotspot_is ready
    check "手机接入" phone_joins
    stop_daemon
fi

#!/usr/bin/env bash
# 不上车的热点测试：在 QEMU 虚拟车机里用虚拟无线网卡跑打包好的守护进程。先运行 scripts/build_linux_amd64.sh。
# 可选：APPARMOR_POLICY=<车上的 /etc/apparmor.compiled/usr.sbin.wpa_supplicant> 时，加测原厂策略下能否启动。
# 测不到的：QCA6595、BCM4359 驱动本身的行为和真实信号，要上车确认。
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
NATIVE="$(cd "$HERE/../.." && pwd)"
OUT="$NATIVE/build/hotspot"
GUEST=local/evui-hotspot-guest:1
RUNNER=local/evui-hotspot-qemu:1
mkdir -p "$OUT/test"
docker image inspect "$GUEST" >/dev/null 2>&1 || docker build --platform linux/amd64 -t "$GUEST" -f "$HERE/Dockerfile.guest" "$HERE"
docker image inspect "$RUNNER" >/dev/null 2>&1 || docker build -t "$RUNNER" -f "$HERE/Dockerfile.qemu" "$HERE"
if [ ! -f "$OUT/root.img" ]; then
    id="$(docker create --platform linux/amd64 "$GUEST")"
    trap 'docker rm "$id" >/dev/null' EXIT
    docker export "$id" -o "$OUT/root.tar"
    docker run --rm -v "$OUT:/out" "$RUNNER" bash -c '
        mkdir /r && tar -xf /out/root.tar -C /r && mkdir -p /r/test
        cp /r/boot/vmlinuz-* /out/vmlinuz && cp /r/boot/initrd.img-* /out/initrd && rm -rf /r/boot/*
        mke2fs -q -t ext4 -d /r /out/root.img 1600M && rm /out/root.tar'
fi
cp -f "$HERE"/{guest.sh,lease.sh,car.conf} "$NATIVE/dist/evui-tesla/bin/evui-tesla-daemon" "$OUT/test/"
chmod 755 "$OUT/test/"*.sh "$OUT/test/evui-tesla-daemon"
rm -f "$OUT/test/apparmor-policy"
[ -z "${APPARMOR_POLICY:-}" ] || cp "$APPARMOR_POLICY" "$OUT/test/apparmor-policy"
docker run --rm -v "$OUT:/out" "$RUNNER" bash -c '
    mke2fs -q -t ext4 -d /out/test /tmp/test.img 64M
    exec timeout 900 qemu-system-x86_64 -machine q35 -accel tcg,thread=multi -cpu max -smp 2 -m 1024 -nographic -no-reboot \
        -kernel /out/vmlinuz -initrd /out/initrd -append "root=/dev/vda rw console=ttyS0 quiet loglevel=1 panic=5 init=/bin/bash -- -c \"mount /dev/vdb /test; exec /test/guest.sh\"" \
        -drive file=/out/root.img,format=raw,if=virtio,snapshot=on -drive file=/tmp/test.img,format=raw,if=virtio' | tee "$OUT/log.txt"
grep -q "=== 失败项：0" "$OUT/log.txt"

#!/usr/bin/env bash
# Non-intrusive Tesla INFOZ (`x86_64`) hardware & firmware readiness probe.
# Never modifies read-only RootFS `/`; runs its programs from `/run`, because `/opt/games` is noexec.
set -euo pipefail

APP_DIR="$(cd "$(dirname "$0")/.." && pwd)"
STAGE_DIR="/run/evui-tesla/bin"
mkdir -p "$STAGE_DIR"

cp -f "$APP_DIR/bin/evui-tesla-daemon" "$STAGE_DIR/evui-tesla-daemon"
cp -f "$APP_DIR/bin/evui-tesla-presenter" "$STAGE_DIR/evui-tesla-presenter"
chmod 755 "$STAGE_DIR/evui-tesla-daemon" "$STAGE_DIR/evui-tesla-presenter"

echo "=== [1/6] Tesla INFOZ Kernel & XPin Status ==="
uname -a
if [ -f /sys/kernel/security/xpin/enforce ]; then
    echo "XPin enforce=$(cat /sys/kernel/security/xpin/enforce)"
fi
echo "evui-tesla-daemon    : $("$STAGE_DIR/evui-tesla-daemon" --version)"
echo "evui-tesla-presenter : $("$STAGE_DIR/evui-tesla-presenter" --version)"

echo "=== [2/6] Onboard Apple MFi 3.0 Chip (/dev/i2c-2@0x10) ==="
"$STAGE_DIR/evui-tesla-daemon" --check-mfi || echo "WARN: MFi chip probe returned non-zero"

echo "=== [3/6] Wireless CarPlay Readiness (BlueZ + iAP2 + MFi) ==="
"$STAGE_DIR/evui-tesla-daemon" --check-carplay || echo "WARN: CarPlay readiness probe returned non-zero"

echo "=== [4/6] Concurrent 5GHz DBS SoftAP (ve-evui0) Capability ==="
"$STAGE_DIR/evui-tesla-daemon" --check-softap || echo "WARN: SoftAP capability check returned non-zero"

echo "=== [5/6] AMD Radeon Vega VA-API + FFmpeg Hardware Decode ==="
if [ -f /etc/libva.env ]; then
    # shellcheck disable=SC1091
    . /etc/libva.env
fi
export LIBVA_DRIVER_NAME="${LIBVA_DRIVER_NAME:-radeonsi}"
export DISPLAY="${DISPLAY:-:0.0}"
"$STAGE_DIR/evui-tesla-presenter" --check-vaapi || echo "WARN: VA-API probe returned non-zero"

echo "=== [6/6] 挡位与摄像头（决定窗口能否显示）==="
for name in VAPI_shiftState GUI_gearStripShowingRequest VAPI_gearStripEnable GUI_backupCameraShowing GUI_blindspotCameraShowing GUI_blindSpotCamPositions GUI_frontFasciaCameraShowing; do
    echo "$name = $(/usr/local/bin/lv "$name" 2 2>&1)"
done

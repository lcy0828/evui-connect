#!/usr/bin/env bash
# Deploy `dist/evui-tesla-linux-amd64.tar.gz` to Tesla INFOZ `/opt/games/evui-tesla` over Tailscale SSH.
# Usage:
#   ./scripts/deploy_to_car.sh           # Upload & run non-intrusive hardware probe
#   ./scripts/deploy_to_car.sh --start   # Upload, probe, and launch daemon + VA-API presenter
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TESLA_NATIVE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TARBALL="$TESLA_NATIVE_DIR/dist/evui-tesla-linux-amd64.tar.gz"
SSH_HELPER="${TESLA_SSH_HELPER:-}"
CAR_HOST="${TESLA_CAR_HOST:-}"
CAR_PORT="${TESLA_CAR_PORT:-22}"
REMOTE_DIR="/opt/games/usr/evui-tesla"

if [ -z "$CAR_HOST" ]; then
    echo "ERROR: TESLA_CAR_HOST is not set. Example:" >&2
    echo "  TESLA_CAR_HOST=<car-ip> TESLA_CAR_PORT=22 $0 [--start]" >&2
    exit 1
fi

if [ ! -f "$TARBALL" ]; then
    echo "Bundle not found at $TARBALL; building first..."
    "$SCRIPT_DIR/build_linux_amd64.sh"
fi

if ! nc -z -G 8 "$CAR_HOST" "$CAR_PORT" 2>/dev/null; then
    echo "ERROR: tesla-car ($CAR_HOST:$CAR_PORT) is currently asleep or unreachable over Tailscale."
    echo "Wake the vehicle via the Tesla app or cabin door, then re-run: $0 $*"
    exit 2
fi

run_ssh() {
    if [ -x "$SSH_HELPER" ]; then
        "$SSH_HELPER" "$@"
    else
        ssh -p "$CAR_PORT" "root@$CAR_HOST" "$@"
    fi
}

echo "[1/3] Uploading $(basename "$TARBALL") -> tesla-car:$REMOTE_DIR ..."
REMOTE_PARENT="$(dirname "$REMOTE_DIR")"
run_ssh "mkdir -p '$REMOTE_DIR'"
run_ssh "tar -xzof - -C '$REMOTE_PARENT'" < "$TARBALL"

echo "[2/3] Running non-intrusive Tesla hardware & Build ID probe..."
run_ssh "bash '$REMOTE_DIR/scripts/probe_car_hw.sh'"

if [ "${1:-}" = "--start" ]; then
    echo "[3/3] Starting EVUI Tesla daemon + VA-API presenter..."
    run_ssh "bash '$REMOTE_DIR/scripts/run_on_car.sh' ${*:2}"
else
    echo "[3/3] Deployment verified. Run '$0 --start' (or '$REMOTE_DIR/scripts/run_on_car.sh' on car) to launch."
fi

#!/usr/bin/env bash
set -euo pipefail

# Launch script for Schorl Quest 3 Native XR (default: Pure-Black Hyprland Mirror).
# Strictly targets Quest 3 via explicit serial (-s) so TouchDeck tablet is never touched.

ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
ADB="${SCHORL_ADB:-/nix/store/4nyjjyb96jdn7yzp2prr8085icb2mha7-android-tools-37.0.0p1/bin/adb}"
APK="$ROOT/quest-client/app/build/outputs/apk/debug/app-debug.apk"
HOST_BIN="$ROOT/target/release/schorl-native"
LAUNCHER_BIN="$ROOT/target/release/schorl-launcher"
PORT="${SCHORL_PORT:-27189}"
MODE="${SCHORL_MODE:-mirror}"
MIRROR_OUTPUT="${SCHORL_MIRROR_OUTPUT:-HDMI-A-1}"
PANEL_WIDTH="${SCHORL_PANEL_WIDTH:-2.35}"
PANEL_DISTANCE="${SCHORL_PANEL_DISTANCE:-1.45}"
MAX_SIZE="${SCHORL_MAX_SIZE:-native}"
ENCODER="${SCHORL_ENCODER:-x264}"
ATLAS="${SCHORL_ATLAS:-3840x2160}"
WINDOW_SIZE="${SCHORL_WINDOW_SIZE:-1600x1000}"
QP="${SCHORL_QP:-16}"
RENDER_SCALE="${SCHORL_RENDER_SCALE:-1.25}"
QUEST_SERIAL="${SCHORL_QUEST_SERIAL:-}"

if [[ "$MODE" == "mirror" ]]; then
    SHADER="${SCHORL_SHADER:-$ROOT/shaders/pure_black_desktop.frag}"
else
    SHADER="${SCHORL_SHADER:-$ROOT/shaders/default_world.frag}"
fi

if [[ -z "$QUEST_SERIAL" ]]; then
    QUEST_SERIAL="$("$ADB" devices | awk '$2=="device" && $1 ~ /^2G0YC/ {print $1; exit}')"
fi

if [[ -z "$QUEST_SERIAL" ]]; then
    echo "Quest 3 (2G0YC...) not found in 'device' state. Current adb devices:" >&2
    "$ADB" devices -l >&2
    echo "If shown as 'unauthorized', put on Quest 3 and accept 'Allow USB debugging'." >&2
    exit 1
fi

if ! quest_model="$("$ADB" -s "$QUEST_SERIAL" shell getprop ro.product.model)"; then
    echo "[quest-native] Could not verify the selected headset model." >&2
    exit 1
fi
case "${quest_model//$'\r'/}" in
    'Quest 3'|'Meta Quest 3'|'Oculus Quest 3') ;;
    *) echo "[quest-native] The selected device must report Quest 3." >&2; exit 1 ;;
esac

echo "[quest-native] Using Quest 3 serial: $QUEST_SERIAL (mode=$MODE)"
if [[ -f "$APK" && "${SCHORL_SKIP_INSTALL:-0}" != "1" ]]; then
    echo "[quest-native] Installing $APK ..."
    "$ADB" -s "$QUEST_SERIAL" install -r "$APK"
fi

echo "[quest-native] Setting USB TCP reverse tcp:$PORT -> tcp:$PORT ..."
"$ADB" -s "$QUEST_SERIAL" reverse "tcp:$PORT" "tcp:$PORT"

echo "[quest-native] Launching Schorl Native XR on Quest 3 (render_scale=$RENDER_SCALE) ..."
"$ADB" -s "$QUEST_SERIAL" shell am start -n dev.minamorl.schorl.quest/.MainActivity \
    --es host "127.0.0.1" --ei port "$PORT" --ef render_scale "$RENDER_SCALE"

ARGS=(
    --bind "127.0.0.1:$PORT"
    --shader "$SHADER"
    --encoder "$ENCODER"
    --qp "$QP"
)

if [[ "$MODE" == "mirror" ]]; then
    ARGS+=(
        --mirror-output "$MIRROR_OUTPUT"
        --panel-width "$PANEL_WIDTH"
        --panel-distance "$PANEL_DISTANCE"
        --max-size "$MAX_SIZE"
    )
else
    ARGS+=(
        --atlas "$ATLAS"
        --window-size "$WINDOW_SIZE"
    )
    if [[ $# -gt 0 ]]; then
        ARGS+=(-- "$@")
    else
        ARGS+=(--exec "foot" --exec "foot")
        if [[ -x "$LAUNCHER_BIN" && "${SCHORL_NO_LAUNCHER:-0}" != "1" ]]; then
            ARGS+=(--exec "$LAUNCHER_BIN")
        fi
    fi
fi

export SCHORL_FFMPEG="${SCHORL_FFMPEG:-/home/minamorl/.nix-profile/bin/ffmpeg}"
echo "[quest-native] Starting host: $HOST_BIN ${ARGS[*]}"
exec nix develop "$ROOT" --command "$HOST_BIN" "${ARGS[@]}"

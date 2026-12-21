#!/usr/bin/env bash
# schorl-quest-three-setup.sh — ExecStartPre for schorl-quest-three.service
#
# Purpose: prepare the host side of the Schorl Quest 3 three-panel stream
# before the streamer starts, idempotently:
#   1. Wait (up to 30s) for the Hyprland IPC socket to appear.
#   2. Create the fixed-name headless outputs SCHORL-RIGHT and
#      SCHORL-BOTTOM if they are missing, and (re)apply their monitor
#      placement on every run so restarts converge to the same layout.
#   3. Best-effort: restore `adb reverse tcp:27189 tcp:27189` (a Quest
#      reboot drops it). A missing/unresponsive adb never fails setup.
#      The Quest is always addressed by serial: more than one adb device
#      is attached to this host, and a serial-less `adb reverse` fails
#      with "more than one device/emulator".
#
# Display-side failures (no Hyprland socket, hyprctl errors) exit 1 so
# systemd marks the unit failed instead of streaming to a wrong layout.
#
# Test hooks: SCHORL_HYPRCTL and SCHORL_ADB override the binaries used;
# SCHORL_QUEST_SERIAL overrides the Quest serial.
set -u

XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export XDG_RUNTIME_DIR

HYPRCTL="${SCHORL_HYPRCTL:-hyprctl}"
QUEST_SERIAL="${SCHORL_QUEST_SERIAL:-2G0YC5ZG5V0BVF}"

log() { echo "[schorl-quest-three-setup] $*"; }
die() { echo "[schorl-quest-three-setup] ERROR: $*" >&2; exit 1; }

# --- 1. Wait for the Hyprland socket -------------------------------------
# Socket layout: $XDG_RUNTIME_DIR/hypr/<HYPRLAND_INSTANCE_SIGNATURE>/.socket.sock
# The signature is inherited from the systemd user manager environment when
# available; without it, accept any hypr/*/.socket.sock under the runtime dir.
wait_for_hyprland() {
  local i sig
  for i in $(seq 1 30); do
    if [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
      [ -S "$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock" ] && return 0
    else
      for sig in "$XDG_RUNTIME_DIR"/hypr/*/.socket.sock; do
        [ -S "$sig" ] && return 0
      done
    fi
    sleep 1
  done
  return 1
}

wait_for_hyprland || die "Hyprland socket not found under $XDG_RUNTIME_DIR/hypr after 30s"
log "Hyprland socket is present"

# --- 2. Headless outputs (idempotent) -------------------------------------
# Real geometry (verified with hyprctl -j monitors):
#   HDMI-A-1     3840x2160@120 pos 0,0     scale 1.25 (logical 3072x1728)
#   SCHORL-RIGHT  1280x720@60  pos 3072,0  scale 1
#   SCHORL-BOTTOM 1280x704@60  pos 896,1728 scale 1
ensure_output() {
  local name="$1" mode="$2" pos="$3"
  if "$HYPRCTL" monitors 2>/dev/null | grep -q "Monitor ${name} "; then
    log "output $name already exists"
  else
    log "creating headless output $name"
    "$HYPRCTL" output create headless "$name" || die "failed to create output $name"
  fi
  # Always re-apply placement: cheap, and makes restarts converge.
  "$HYPRCTL" keyword monitor "${name},${mode}@60,${pos},1" \
    || die "failed to apply monitor keyword for $name"
  log "output $name configured: ${mode}@60 at ${pos} scale 1"
}

ensure_output "SCHORL-RIGHT" "1280x720" "3072x0"
ensure_output "SCHORL-BOTTOM" "1280x704" "896x1728"

# --- 3. adb reverse (best-effort) -----------------------------------------
find_adb() {
  if [ -n "${SCHORL_ADB:-}" ]; then
    echo "$SCHORL_ADB"; return 0
  fi
  if command -v adb >/dev/null 2>&1; then
    command -v adb; return 0
  fi
  local cand
  for cand in /nix/store/*-android-tools-*/bin/adb; do
    [ -x "$cand" ] && { echo "$cand"; return 0; }
  done
  return 1
}

ADB_BIN="$(find_adb || true)"
if [ -z "$ADB_BIN" ]; then
  log "adb not found; skipping adb reverse (best-effort)"
elif "$ADB_BIN" -s "$QUEST_SERIAL" get-state >/dev/null 2>&1; then
  if "$ADB_BIN" -s "$QUEST_SERIAL" reverse tcp:27189 tcp:27189; then
    log "adb -s $QUEST_SERIAL reverse tcp:27189 tcp:27189 restored via $ADB_BIN"
  else
    log "adb reverse for $QUEST_SERIAL failed (best-effort, continuing)"
  fi
else
  log "Quest $QUEST_SERIAL not responsive via adb; skipping adb reverse (best-effort)"
fi

log "setup complete"
exit 0

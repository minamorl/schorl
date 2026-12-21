#!/usr/bin/env bash
# schorl-quest-adb-reverse.sh — keep `adb reverse tcp:27189 tcp:27189` on the Quest
#
# Purpose: the Quest client prefers the USB path (127.0.0.1:27189 through
# adb reverse) and silently falls back to Wi-Fi when the reverse is missing.
# The reverse is dropped whenever the Quest reboots, is re-plugged, or the
# host adb server restarts, so a one-shot reverse at streamer start is not
# enough. This loop re-applies it:
#   1. block until the Quest is in the `device` state (adb wait-for-device);
#   2. if tcp:27189 is not in `adb reverse --list`, add it;
#   3. block until the Quest disconnects, waking every CHECK_SECS to
#      re-check (covers a reverse removed while the device stayed attached).
# adb failures never exit the loop; they are logged and retried.
#
# Test hooks: SCHORL_ADB overrides the adb binary, SCHORL_QUEST_SERIAL the
# serial, SCHORL_REVERSE_CHECK_SECS the re-check period, SCHORL_REVERSE_ONCE=1
# runs a single iteration and exits.
set -u

QUEST_SERIAL="${SCHORL_QUEST_SERIAL:-2G0YC5ZG5V0BVF}"
PORT_SPEC="tcp:27189"
CHECK_SECS="${SCHORL_REVERSE_CHECK_SECS:-10}"

log() { echo "[schorl-quest-adb-reverse] $*"; }

# Prefer the binary of the adb server already running: a client whose
# version differs from the server's kills and restarts the server, which
# would drop every reverse/forward and disturb other adb users on the host.
find_adb() {
  if [ -n "${SCHORL_ADB:-}" ]; then
    echo "$SCHORL_ADB"; return 0
  fi
  local pid
  for pid in $(pgrep -x adb 2>/dev/null); do
    if tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -q 'fork-server'; then
      readlink "/proc/$pid/exe" && return 0
    fi
  done
  if command -v adb >/dev/null 2>&1; then
    command -v adb; return 0
  fi
  local cand
  for cand in /nix/store/*-android-tools-*/bin/adb; do
    [ -x "$cand" ] && { echo "$cand"; return 0; }
  done
  return 1
}

ADB="$(find_adb)" || { log "ERROR: adb not found"; exit 1; }
log "watching $QUEST_SERIAL via $ADB (re-check every ${CHECK_SECS}s)"

has_reverse() {
  "$ADB" -s "$QUEST_SERIAL" reverse --list 2>/dev/null \
    | grep -q " ${PORT_SPEC} ${PORT_SPEC}\$"
}

while :; do
  if ! "$ADB" -s "$QUEST_SERIAL" wait-for-device 2>/dev/null; then
    sleep 2; continue
  fi
  if has_reverse; then
    :
  elif "$ADB" -s "$QUEST_SERIAL" reverse "$PORT_SPEC" "$PORT_SPEC" >/dev/null 2>&1 && has_reverse; then
    log "reverse ${PORT_SPEC} ${PORT_SPEC} applied on $QUEST_SERIAL"
  else
    log "reverse on $QUEST_SERIAL failed; retrying"
    sleep 2
  fi
  [ "${SCHORL_REVERSE_ONCE:-0}" = 1 ] && exit 0
  # Returns early on disconnect (or adb server loss); otherwise times out
  # after CHECK_SECS and the loop re-checks the reverse.
  timeout "$CHECK_SECS" "$ADB" -s "$QUEST_SERIAL" wait-for-disconnect >/dev/null 2>&1
done

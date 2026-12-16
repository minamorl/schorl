#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# schorl-cockpit.sh — Multi-Panel VR Cockpit Switcher for Quest 3 + Hyprland
#
# Manages virtual headless side/bottom (and optional 2K virtual main) Hyprland
# outputs, configures seamless logical mouse edges around HDMI-A-1 (respecting
# HiDPI fractional scaling like 3840x2160 @ scale 1.25 -> 3072x1728), switches
# `schorl-quest-native.service` to multi-panel mode over USB + Wi-Fi LAN, and
# restores physical HDMI-A-1 to 4K on down, service exit, or Quest disconnect
# while it can verify continuous ownership.
# =============================================================================

SCRIPT_PATH="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")"
ROOT="${SCHORL_REPO_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)}"
HOST_BIN="${SCHORL_BIN:-$ROOT/target/release/schorl-native}"
SHADER_PATH="${SCHORL_SHADER:-$ROOT/shaders/pure_black_desktop.frag}"
UNIT_NAME="${SCHORL_UNIT_NAME:-schorl-quest-native}"
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
STATE_DIR="${SCHORL_STATE_DIR:-$RUNTIME_DIR/schorl-cockpit}"
STATE_FILE="$STATE_DIR/state.env"
CTL_SOCK="${SCHORL_CTL_SOCK:-$RUNTIME_DIR/schorl-native.ctl}"

HYPRCTL_BIN="${SCHORL_HYPRCTL:-hyprctl}"
SYSTEMCTL_BIN="${SCHORL_SYSTEMCTL:-systemctl}"
SYSTEMD_RUN_BIN="${SCHORL_SYSTEMD_RUN:-systemd-run}"
SS_BIN="${SCHORL_SS:-ss}"
NIX_BIN="${SCHORL_NIX_BIN:-/run/current-system/sw/bin/nix}"
FFMPEG_BIN="${SCHORL_FFMPEG:-/home/minamorl/.nix-profile/bin/ffmpeg}"

# Defaults
DRY_RUN=0
SIDE_POS="right"
MAIN_OUTPUT="HDMI-A-1"
MAIN_VIRTUAL_NAME="SCHORL-MAIN"
SIDE_NAME="SCHORL-SIDE"
BOTTOM_NAME="SCHORL-BOTTOM"
EXISTING_SIDE_OUTPUT="auto" # auto (use connected DP-1 as right panel, else virtual SCHORL-SIDE) | virtual | <OUTPUT_NAME>
EXISTING_BOTTOM_OUTPUT=""
PREFERRED_RIGHT_PHYSICAL="DP-1"
MAIN_RES="2560x1440"
MAIN_HZ="90"
MAIN_SCALE="1.0"
SIDE_RES="1920x1080"
SIDE_HZ="60"
SIDE_SCALE="1.0"
BOTTOM_RES="1920x720"
BOTTOM_HZ="60"
BOTTOM_SCALE="1.0"
HIDE_PHYSICAL=0
HIDE_METHOD="dpms"
PARKED=0
SERVICE_INVOCATION=""
GUARD_NAME=""
GUARD_EPOCH=""
OUTPUT_NAMESPACE=""
PANEL_SIDE=""
PANEL_BOTTOM=""
BIND_ADDR="127.0.0.1:27189"
LAN_INTERFACE=""
ENCODER="auto"
QP="16"
MAX_BITRATE_MBPS=""
RESOLUTION_MODE="balanced"
PANEL_WIDTH="2.35"
PANEL_DISTANCE="1.45"
DISCONNECT_RESTORE_SECS="15"
usage() {
    cat <<'EOF'
Usage:
  scripts/schorl-cockpit.sh up [options]
  scripts/schorl-cockpit.sh down [--dry-run]
  scripts/schorl-cockpit.sh restore-physical [--dry-run]
  scripts/schorl-cockpit.sh status

Options for `up`:
  --side right|left                Side panel placement (default: right)
  --main-output NAME               Physical primary output (default: HDMI-A-1; other physical outputs like DP-* are never touched)
  --side-output auto|virtual|NAME  Side panel source (default: auto -> mirror connected DP-1 directly as right panel, else create virtual SCHORL-SIDE)
  --bottom-output NAME             Use an existing connected output directly as the bottom panel instead of creating a virtual output
  --main-res WxH                   Main panel target/virtual resolution (default: 2560x1440)
  --main-hz HZ                     Virtual main refresh rate with --hide-physical (default: 90)
  --side-res WxH                   Side virtual monitor resolution (default: 1920x1080)
  --bottom-res WxH                 Bottom virtual monitor resolution (default: 1920x720)
  --side-scale SCALE               Side virtual monitor scale (default: 1.0)
  --bottom-scale SCALE             Bottom virtual monitor scale (default: 1.0)
  --hide-physical                  Preview the hidden-screen layout in dry-run
  --hide-method dpms               Hide via DPMS (legacy 'disable' also uses DPMS)
  --bind HOST:PORT                 USB loopback by default (127.0.0.1:27189), or a LAN interface address
  --lan-interface NAME             Enable mutually authenticated Wi-Fi LAN on this interface
                                   Set SCHORL_TLS_ENV_FILE if credentials are supplied via systemd EnvironmentFile
  --encoder auto|vaapi|x264        H.264 encoder (default: auto -> h264_vaapi when TouchDeck video-off)
  --qp N                           H.264 QP/CRF 10..32 (default: 16)
  --max-bitrate-mbps N             Wi-Fi VBV bitrate cap Mbps (0 = uncapped, default: auto 40 on LAN)
  --resolution-mode balanced|main-priority  Atlas cell split mode (default: balanced)
  --panel-width M                  Primary panel physical width in meters (default: 2.35)
  --panel-distance M               Primary panel distance in meters (default: 1.45)
  --disconnect-restore-secs N      Auto-restore physical 4K N seconds after Quest disconnect (default: 15)
  --dry-run                        Print calculated layout and commands without modifying Hyprland/systemd
EOF
}

die() {
    echo "[schorl-cockpit] ERROR: $*" >&2
    exit 1
}

log() {
    echo "[schorl-cockpit] $*"
}

validate_wxh() {
    local val="$1"
    local label="$2"
    if [[ ! "$val" =~ ^[0-9]+x[0-9]+$ ]]; then
        die "invalid $label '$val' (expected WxH, e.g. 1920x1080)"
    fi
    local w="${val%x*}"
    local h="${val#*x}"
    (( w >= 320 && h >= 200 )) || die "$label '$val' is too small"
}

validate_scale() {
    local val="$1"
    local label="$2"
    if [[ ! "$val" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
        die "invalid $label '$val' (expected positive number)"
    fi
    awk -v s="$val" 'BEGIN { exit !(s > 0.1 && s <= 4.0) }' || die "$label '$val' out of range"
}

ensure_hypr_sig() {
    if [[ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]]; then
        return 0
    fi
    local uid_dir="/run/user/$(id -u)/hypr"
    if [[ -d "$uid_dir" ]]; then
        local latest
        latest="$(ls -1t "$uid_dir" 2>/dev/null | head -n1 || true)"
        if [[ -n "$latest" ]]; then
            export HYPRLAND_INSTANCE_SIGNATURE="$latest"
        fi
    fi
}

hypr_query() {
    ensure_hypr_sig
    "$HYPRCTL_BIN" "$@"
}

print_dry_cmd() {
    printf '[dry-run]'
    local arg
    for arg in "$@"; do
        if [[ "$arg" =~ [[:space:]\'\(\)\$\;\|\&] ]]; then
            printf ' %q' "$arg"
        else
            printf ' %s' "$arg"
        fi
    done
    printf '\n'
}

hypr_mut() {
    if (( DRY_RUN )); then
        print_dry_cmd "$HYPRCTL_BIN" "$@"
        return 0
    fi
    ensure_hypr_sig
    local response
    response="$("$HYPRCTL_BIN" "$@")" || return 1
    if [[ "$response" != ok ]]; then
        log "Hyprland rejected $1: $response" >&2
        return 1
    fi
}

sys_mut() {
    if (( DRY_RUN )); then
        print_dry_cmd "$@"
        return 0
    fi
    "$@"
}

# Read monitor JSON array (all monitors including disabled when `all` passed).
list_monitors_json() {
    local scope="${1:-}"
    if [[ "$scope" == "all" ]]; then
        hypr_query -j monitors all
    else
        hypr_query -j monitors
    fi
}

monitors_snapshot() {
    list_monitors_json all | jq -ce 'if type == "array" and all(.[];
        (.name | type) == "string" and (.id | type) == "number") then . else error("invalid monitors response") end'
}

owned_output_status() {
    local name="$1" id="$2" monitors lifetime snapshot
    monitors="$(monitors_snapshot)" || return 1
    snapshot="$(jq -r --arg name "$name" --arg id "$id" '
        [.[] | select(.name == $name)] |
        if length == 0 then "absent"
        elif length == 1 and (.[0].id | tostring) == $id then "owned"
        else "foreign" end' <<<"$monitors")" || return 1
    lifetime="$(guard_request check "$name")" || return 1
    if [[ "$lifetime" == "$snapshot" && "$id" =~ ^[0-9]+$ ]]; then
        printf '%s\n' "$lifetime"
    else
        printf 'foreign\n'
    fi
}

guard_socket() { printf '%s/%s/watch.sock' "$STATE_DIR" "$GUARD_NAME"; }

guard_request() {
    local command="$1" name="${2:-}" request="$1"
    [[ "$GUARD_NAME" =~ ^guard\.[A-Za-z0-9]{16}$ ]] || return 1
    if [[ "$command" != hello ]]; then
        [[ "$GUARD_EPOCH" =~ ^[0-9a-f]{32}$ ]] || return 1
        request="$command $GUARD_EPOCH $name"
    fi
    "$HOST_BIN" --ctl-sock "$(guard_socket)" --ctl "$request"
}

physical_owned() {
    [[ "$(guard_request check "$MAIN_OUTPUT")" == owned ]] || {
        log "Could not verify the physical output lifetime for $MAIN_OUTPUT. Keeping cockpit state." >&2
        return 1
    }
}

stop_output_guard() {
    [[ "$GUARD_NAME" =~ ^guard\.[A-Za-z0-9]{16}$ ]] || return 1
    local unit="schorl-$GUARD_NAME.service"
    if ! "$SYSTEMCTL_BIN" --user stop "$unit"; then
        [[ "$("$SYSTEMCTL_BIN" --user show "$unit" --property=LoadState --value)" == not-found ]] || return 1
    fi
    rm -f "$(guard_socket)" && rmdir "$STATE_DIR/$GUARD_NAME"
}

selected_wayland_display() {
    hypr_query -j instances | jq -er --arg instance "$HYPRLAND_INSTANCE_SIGNATURE" '
        [.[] | select(.instance == $instance) | .wl_socket | strings | select(length > 0)] |
        if length == 1 then .[0] else empty end'
}

start_output_guard() {
    local display="$1" directory
    directory="$(mktemp -d "$STATE_DIR/guard.XXXXXXXXXXXXXXXX")" || return 1
    GUARD_NAME="${directory##*/}"
    if ! "$SYSTEMD_RUN_BIN" --user --quiet --collect --unit="schorl-$GUARD_NAME" \
        --property=Type=notify --property=NotifyAccess=all --property=TimeoutStartSec=20s \
        --working-directory="$ROOT" --setenv="WAYLAND_DISPLAY=$display" \
        --setenv="XDG_RUNTIME_DIR=$RUNTIME_DIR" \
        "$NIX_BIN" develop "$ROOT" --command "$HOST_BIN" --output-guard --ctl-sock "$(guard_socket)" ||
       ! GUARD_EPOCH="$(guard_request hello)" || [[ ! "$GUARD_EPOCH" =~ ^[0-9a-f]{32}$ ]] ||
       [[ "$(guard_request claim-physical "$MAIN_OUTPUT")" != owned ]]; then
        stop_output_guard || true
        return 1
    fi
}

next_output_namespace() {
    if (( DRY_RUN )); then
        OUTPUT_NAMESPACE=preview
        return 0
    fi
    local directory
    directory="$(mktemp -d "$STATE_DIR/n.XXXXXXXXXXXXXXXX")" || return 1
    OUTPUT_NAMESPACE="${directory##*.}"
    rmdir "$directory"
}

wait_backoff() {
    local base_ms=$1 attempt=$2 delay
    local ms=$((base_ms << attempt))
    (( ms += RANDOM % (ms / 4 + 1) ))
    printf -v delay '%d.%03d' "$((ms / 1000))" "$((ms % 1000))"
    sleep "$delay"
}

# Compute logical dimensions & origin of a monitor from `hyprctl -j monitors` JSON.
# Outputs: "x y width height scale refresh_hz logical_w logical_h"
read_monitor_geom() {
    local mon_json="$1"
    local target="$2"
    jq -r --arg name "$target" '
        map(select(.name == $name)) | first |
        if . == null then empty else
            ((.transform // 0) % 2 == 1) as $rot |
            (if $rot then .height else .width end) as $pw |
            (if $rot then .width else .height end) as $ph |
            (.scale // 1.0) as $sc |
            "\(.x // 0) \(.y // 0) \(.width) \(.height) \($sc) \(.refreshRate // 60 | round) \(($pw / $sc) | floor) \(($ph / $sc) | floor)"
        end
    ' <<<"$mon_json"
}

logical_dim() {
    local px="$1"
    local scale="$2"
    awk -v p="$px" -v s="$scale" 'BEGIN { printf "%d", int(p / s) }'
}

# Given existing Hyprland monitors JSON, adjust candidate rectangle `(cx, cy, cw, ch)`
# so it never overlaps any OTHER active output (such as a connected DP-1/DP-2/DP-3
# projector). `push_dir` is "right", "left", or "down".
# Outputs: "final_x final_y"
avoid_monitor_overlaps() {
    local mon_json="$1"
    local skip_csv="$2"
    local cx="$3"
    local cy="$4"
    local cw="$5"
    local ch="$6"
    local push_dir="$7"

    jq -r \
        --arg skip "$skip_csv" \
        --argjson cx "$cx" \
        --argjson cy "$cy" \
        --argjson cw "$cw" \
        --argjson ch "$ch" \
        --arg dir "$push_dir" '
        ($skip | split(",") | map(select(length > 0))) as $skips |
        [
            .[] |
            select((.disabled // false) == false) |
            select(.name as $n | ($skips | index($n)) == null) |
            ((.transform // 0) % 2 == 1) as $rot |
            (if $rot then .height else .width end) as $pw |
            (if $rot then .width else .height end) as $ph |
            (.scale // 1.0) as $sc |
            {
                x: (.x // 0),
                y: (.y // 0),
                w: (($pw / $sc) | floor),
                h: (($ph / $sc) | floor)
            }
        ] as $rects |
        def overlaps($ax; $ay; $aw; $ah; $b):
            ($ax < ($b.x + $b.w)) and (($ax + $aw) > $b.x) and
            ($ay < ($b.y + $b.h)) and (($ay + $ah) > $b.y);
        def resolve($x; $y; $iter):
            if $iter >= 16 then [$x, $y]
            else
                ([ $rects[] | select(overlaps($x; $y; $cw; $ch; .)) ] | first) as $hit |
                if $hit == null then [$x, $y]
                elif $dir == "right" then resolve($hit.x + $hit.w; $y; $iter + 1)
                elif $dir == "left" then resolve($hit.x - $cw; $y; $iter + 1)
                else resolve($x; $hit.y + $hit.h; $iter + 1)
                end
            end;
        resolve($cx; $cy; 0) | "\(.[0]) \(.[1])"
    ' <<<"$mon_json"
}

create_headless_output() {
    local wanted="$1-$OUTPUT_NAMESPACE" slot="$2"
    [[ "$1" =~ ^[A-Za-z0-9_.-]{1,64}$ ]] || return 1
    local existing_json
    existing_json="$(monitors_snapshot)" || return 1

    if jq -e --arg n "$wanted" 'any(.[]; .name == $n)' <<<"$existing_json" >/dev/null 2>&1; then
        log "Output $wanted already exists. Cockpit ownership cannot be established." >&2
        return 1
    fi

    if (( DRY_RUN )); then
        hypr_mut output create headless "$wanted"
        printf -v "$slot" '%s' "$wanted"
        printf -v "${slot}_ID" '%s' 0
        return 0
    fi

    [[ "$(guard_request prepare "$wanted")" == prepared ]] || return 1
    # Persist an unresolved claim before requesting an output. A lost observation
    # must not turn an output that may have been created into a removable one.
    printf -v "$slot" '%s' "$wanted"
    printf -v "${slot}_ID" '%s' ''
    save_state_file || return 1
    if ! hypr_mut output create headless "$wanted"; then
        # Recover the previous service when both interfaces prove the request
        # left no output. Keep an unresolved claim if an event may have occurred.
        existing_json="$(monitors_snapshot)" || return 1
        if jq -e --arg n "$wanted" 'all(.[]; .name != $n)' <<<"$existing_json" >/dev/null &&
            [[ "$(guard_request cancel "$wanted")" == canceled ]]; then
            printf -v "$slot" '%s' ''
            save_state_file || return 1
        fi
        return 1
    fi
    local after_json created id attempt
    for attempt in 0 1 2 3 4 5; do
        after_json="$(monitors_snapshot)" || return 1
        created="$(jq -c --arg name "$wanted" '[.[] | select(.name == $name)]' <<<"$after_json")" || return 1
        if [[ "$created" != '[]' ]]; then
            id="$(jq -er 'if length == 1 then .[0].id else empty end' <<<"$created")" || return 1
            if [[ "$(guard_request claim-created "$wanted")" == owned ]]; then
                printf -v "${slot}_ID" '%s' "$id"
                save_state_file
                return
            fi
        fi
        if (( attempt < 5 )); then wait_backoff 50 "$attempt"; fi
    done
    log "Could not prove ownership of the named headless output $wanted. Keeping cockpit state." >&2
    return 1
}

configure_created_output() {
    local name="$1" id="$2" settings="$3"
    if (( ! DRY_RUN )); then
        [[ "$(owned_output_status "$name" "$id")" == owned ]] || return 1
    fi
    hypr_mut keyword monitor "$name,$settings"
}

# Safely move all workspaces (preserving workspace IDs like Workspace 3 `paint`)
# from `src_output` onto `dst_output`.
evacuate_output_to() {
    local src_output="$1"
    local dst_output="$2"
    [[ "$src_output" == "$dst_output" ]] && return 0

    local ws_json ws_ids ws_id
    ws_json="$(hypr_query -j workspaces)" || return 1
    ws_ids="$(jq -ce --arg m "$src_output" '[.[] | select(.monitor == $m and .id > 0) | .id]' <<<"$ws_json")" || return 1
    local -a workspaces=()
    mapfile -t workspaces < <(jq -r '.[]' <<<"$ws_ids")
    for ws_id in "${workspaces[@]}"; do
        if (( ! DRY_RUN )); then
            [[ "$(guard_request check "$src_output")" == owned && "$(guard_request check "$dst_output")" == owned ]] || return 1
        fi
        log "Evacuating workspace $ws_id from $src_output -> $dst_output"
        hypr_mut dispatch moveworkspacetomonitor "$ws_id $dst_output" || return 1
    done

    # Only check for remaining orphan clients when NOT in dry-run (otherwise dry-run
    # hasn't moved the workspaces yet) and never collapse distinct numbered workspaces.
    if (( DRY_RUN )); then
        return 0
    fi
    ws_json="$(hypr_query -j workspaces)" || return 1
    jq -e --argjson ids "$ws_ids" --arg dst "$dst_output" '
        . as $after | all($ids[]; . as $id | $after | any(.id == $id and .monitor == $dst))
    ' <<<"$ws_json" >/dev/null || {
        log "Workspace move from $src_output to $dst_output was not confirmed" >&2
        return 1
    }

    local mon_json src_id dst_id dst_ws clients_json addrs addr
    mon_json="$(monitors_snapshot)" || return 1
    src_id="$(jq -er --arg m "$src_output" '.[] | select(.name == $m) | .id' <<<"$mon_json")" || return 1
    dst_id="$(jq -er --arg m "$dst_output" '.[] | select(.name == $m) | .id' <<<"$mon_json")" || return 1
    clients_json="$(hypr_query -j clients)" || return 1
    addrs="$(jq -ce --argjson mid "$src_id" '[.[] | select(.monitor == $mid) | .address]' <<<"$clients_json")" || return 1
    if [[ "$addrs" == '[]' ]]; then return 0; fi
    dst_ws="$(jq -er --arg m "$dst_output" '.[] | select(.name == $m and .activeWorkspace.id > 0) | .activeWorkspace.id' <<<"$mon_json")" || return 1
    local -a clients=()
    mapfile -t clients < <(jq -r '.[]' <<<"$addrs")
    for addr in "${clients[@]}"; do
        [[ "$(guard_request check "$src_output")" == owned && "$(guard_request check "$dst_output")" == owned ]] || return 1
        log "Evacuating remaining window $addr from $src_output -> workspace $dst_ws ($dst_output)"
        hypr_mut dispatch movetoworkspacesilent "${dst_ws},address:${addr}" || return 1
    done
    clients_json="$(hypr_query -j clients)" || return 1
    jq -e --argjson addrs "$addrs" --argjson src "$src_id" --argjson dst "$dst_id" '
        all(.[]; .address as $address | .monitor != $src and
            (($addrs | index($address) | not) or .monitor == $dst))
    ' <<<"$clients_json" >/dev/null || {
        log "Client move from $src_output to $dst_output was not confirmed" >&2
        return 1
    }
}

# Optionally rebind touchdeck-usb-pen to `target_output` ONLY when present in Hyprland devices.
rebind_touchdeck_pen_if_present() {
    local target_output="$1"
    local devices_json
    devices_json="$(hypr_query -j devices 2>/dev/null || echo '{}')"
    if ! jq -e '(.tablets // []) | any(.[]; .name == "touchdeck-usb-pen")' <<<"$devices_json" >/dev/null 2>&1; then
        return 0
    fi
    log "Binding touchdeck-usb-pen -> $target_output"
    if [[ "$(hypr_query eval 'return true' 2>/dev/null || true)" == "ok" ]]; then
        hypr_mut eval "hl.device({name='touchdeck-usb-pen',output='${target_output}',relative_input=false,transform=0})" || return 1
    else
        hypr_mut keyword 'device[touchdeck-usb-pen]:output' "$target_output" || return 1
        hypr_mut keyword 'device[touchdeck-usb-pen]:relative_input' false || return 1
        hypr_mut keyword 'device[touchdeck-usb-pen]:transform' 0 || return 1
    fi
}

# Snapshot existing single-monitor schorl-quest-native.service settings before overriding.
capture_original_service_state() {
    ORIG_WORKDIR="$ROOT"
    ORIG_EXEC=""
    if "$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=WorkingDirectory,ExecStart --no-pager >/dev/null 2>&1; then
        local wd
        wd="$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=WorkingDirectory --value --no-pager 2>/dev/null || true)"
        [[ -n "$wd" ]] && ORIG_WORKDIR="$wd"
        # Extract raw argv from `systemctl --user cat` if transient unit exists.
        local unit_cat
        unit_cat="$("$SYSTEMCTL_BIN" --user cat "${UNIT_NAME}.service" --no-pager 2>/dev/null || true)"
        ORIG_EXEC="$(awk '/^ExecStart=/ && $0 != "ExecStart=" { sub(/^ExecStart=/, ""); print; exit }' <<<"$unit_cat")"
    fi
}

save_state_file() {
    if (( DRY_RUN )); then
        log "[dry-run] would write state file $STATE_FILE"
        return 0
    fi
    mkdir -p "$STATE_DIR" || return 1
    chmod 700 "$STATE_DIR" || return 1
    {
        printf 'STATE_VERSION=3\n'
        printf 'COMPOSITOR_INSTANCE=%q\n' "$HYPRLAND_INSTANCE_SIGNATURE"
        printf 'GUARD_NAME=%q\n' "$GUARD_NAME"
        printf 'GUARD_EPOCH=%q\n' "$GUARD_EPOCH"
        printf 'OUTPUT_NAMESPACE=%q\n' "$OUTPUT_NAMESPACE"
        printf 'SERVICE_INVOCATION=%q\n' "$SERVICE_INVOCATION"
        printf 'MAIN_OUTPUT=%q\n' "$MAIN_OUTPUT"
        printf 'ORIG_MAIN_MODE=%q\n' "$ORIG_MAIN_MODE"
        printf 'ORIG_MAIN_POS=%q\n' "$ORIG_MAIN_POS"
        printf 'ORIG_MAIN_SCALE=%q\n' "$ORIG_MAIN_SCALE"
        printf 'HIDE_PHYSICAL=%q\n' "$HIDE_PHYSICAL"
        printf 'HIDE_METHOD=%q\n' "$HIDE_METHOD"
        printf 'PARKED=%q\n' "$PARKED"
        printf 'PEN_REBOUND=%q\n' "$PEN_REBOUND"
        printf 'CREATED_MAIN=%q\n' "$CREATED_MAIN"
        printf 'CREATED_MAIN_ID=%q\n' "$CREATED_MAIN_ID"
        printf 'CREATED_SIDE=%q\n' "$CREATED_SIDE"
        printf 'CREATED_SIDE_ID=%q\n' "$CREATED_SIDE_ID"
        printf 'CREATED_BOTTOM=%q\n' "$CREATED_BOTTOM"
        printf 'CREATED_BOTTOM_ID=%q\n' "$CREATED_BOTTOM_ID"
        printf 'PANEL_SIDE=%q\n' "$PANEL_SIDE"
        printf 'PANEL_BOTTOM=%q\n' "$PANEL_BOTTOM"
        printf 'ORIG_WORKDIR=%q\n' "$ORIG_WORKDIR"
        printf 'ORIG_EXEC=%q\n' "$ORIG_EXEC"
    } >"$STATE_FILE.tmp" || return 1
    chmod 600 "$STATE_FILE.tmp" || return 1
    mv "$STATE_FILE.tmp" "$STATE_FILE"
}

load_state_file() {
    [[ -f "$STATE_FILE" ]] || return 1
    STATE_VERSION="" COMPOSITOR_INSTANCE="" SERVICE_INVOCATION=""
    GUARD_NAME="" GUARD_EPOCH="" OUTPUT_NAMESPACE=""
    MAIN_OUTPUT="" ORIG_MAIN_MODE="" ORIG_MAIN_POS="" ORIG_MAIN_SCALE=""
    HIDE_PHYSICAL="" HIDE_METHOD="" PARKED="" PEN_REBOUND=""
    CREATED_MAIN_ID="" CREATED_SIDE_ID="" CREATED_BOTTOM_ID=""
    PANEL_SIDE="" PANEL_BOTTOM=""
    # shellcheck disable=SC1090
    source "$STATE_FILE" || return 1
    [[ "$STATE_VERSION" == 3 && "$COMPOSITOR_INSTANCE" == "$HYPRLAND_INSTANCE_SIGNATURE" &&
        "$GUARD_NAME" =~ ^guard\.[A-Za-z0-9]{16}$ && "$GUARD_EPOCH" =~ ^[0-9a-f]{32}$ &&
        "$OUTPUT_NAMESPACE" =~ ^[A-Za-z0-9]{16}$ ]] || {
        log "Cockpit state has no verified ownership in this compositor instance: $STATE_FILE" >&2
        return 1
    }
    [[ -n "${MAIN_OUTPUT:-}" && -n "${ORIG_MAIN_MODE:-}" && -n "${ORIG_MAIN_POS:-}" && -n "${ORIG_MAIN_SCALE:-}" ]] || return 1
    [[ "$HIDE_PHYSICAL" =~ ^[01]$ && "$PARKED" =~ ^[01]$ && "$PEN_REBOUND" =~ ^[01]$ ]] || return 1
    [[ "$HIDE_METHOD" == disable || "$HIDE_METHOD" == dpms ]] || return 1
    [[ -v CREATED_MAIN && -v CREATED_SIDE && -v CREATED_BOTTOM && -v ORIG_WORKDIR && -v ORIG_EXEC ]] || return 1
    local slot name_var id_var name id
    for slot in MAIN SIDE BOTTOM; do
        name_var="CREATED_$slot" id_var="CREATED_${slot}_ID"
        name="${!name_var:-}" id="${!id_var:-}"
        if [[ -n "$name" ]]; then
            [[ "$name" != "$MAIN_OUTPUT" && "$name" == *"-$OUTPUT_NAMESPACE" && ( -z "$id" || "$id" =~ ^[0-9]+$ ) ]] || return 1
        elif [[ -n "$id" ]]; then
            return 1
        fi
    done
}

physical_output_is_4k() {
    list_monitors_json all | jq -e --arg name "$1" 'any(.[];
        .name == $name and .width == 3840 and .height == 2160
        and .disabled == false and .dpmsStatus == true)' >/dev/null
}

verify_output_ownership() {
    physical_owned || return 1
    local role name_var id_var name id status
    for role in MAIN SIDE BOTTOM; do
        name_var="CREATED_$role" id_var="CREATED_${role}_ID"
        name="${!name_var}" id="${!id_var}"
        [[ -n "$name" ]] || continue
        status="$(owned_output_status "$name" "$id")" || status=unknown
        if [[ "$status" != owned && "$status" != absent ]]; then
            log "Output lifetime could not be confirmed for $name. Keeping cockpit state." >&2
            return 1
        fi
    done
}

virtual_cleanup_confirmed() {
    local role name_var id_var name id
    for role in MAIN SIDE BOTTOM; do
        name_var="CREATED_$role" id_var="CREATED_${role}_ID"
        name="${!name_var}" id="${!id_var}"
        [[ -n "$name" ]] || continue
        if [[ "$(owned_output_status "$name" "$id")" != absent ]]; then
            log "Cannot confirm safe removal of $name. Keeping cockpit state and the default display path." >&2
            return 1
        fi
    done
}

verify_resume_outputs() {
    local snapshot panel
    local center="${CREATED_MAIN:-$MAIN_OUTPUT}"
    local side="${PANEL_SIDE:-$CREATED_SIDE}" bottom="${PANEL_BOTTOM:-$CREATED_BOTTOM}"
    [[ -n "$side" && -n "$bottom" ]] || return 1
    physical_owned && physical_output_is_4k "$MAIN_OUTPUT" || return 1
    snapshot="$(monitors_snapshot)" || return 1
    for panel in "$center" "$side" "$bottom"; do
        if ! jq -e --arg name "$panel" \
            '[.[] | select(.name == $name)] | length == 1 and
             all(.[]; .disabled == false and .dpmsStatus == true)' <<<"$snapshot" >/dev/null ||
            [[ "$(guard_request check "$panel")" != owned ]]; then
            log "Cockpit panel $panel is unavailable or its lifetime cannot be verified. Keeping the physical display path." >&2
            return 1
        fi
    done
    local role name_var id_var
    for role in MAIN SIDE BOTTOM; do
        name_var="CREATED_$role" id_var="CREATED_${role}_ID"
        if [[ -n "${!name_var}" ]] &&
           [[ "$(owned_output_status "${!name_var}" "${!id_var}")" != owned ]]; then
            return 1
        fi
    done
}

cmd_restore_physical() (
    local action="${1:-teardown}" expected="${2:-}"
    [[ -f "$STATE_FILE" ]] || return 0
    load_state_file || return 1
    [[ -z "$expected" || "$expected" == "$SERVICE_INVOCATION" ]] || return 0
    verify_output_ownership || return 1
    local main_out="$MAIN_OUTPUT"
    # Hyprland's name-based monitor and DPMS commands have no lifetime check.
    if ! physical_output_is_4k "$main_out"; then
        log "Physical 4K is unconfirmed for $main_out. Retaining virtual outputs and recovery state." >&2
        return 75
    fi
    physical_owned || return 1
    if [[ "$action" != park ]]; then
        # output remove only takes a name, so a successful observation cannot
        # authorize a subsequent removal on a different IPC connection.
        virtual_cleanup_confirmed || return 1
        physical_output_is_4k "$main_out" && physical_owned || return 1
    fi

    # 2. Restore touchdeck-usb-pen mapping to physical HDMI-A-1 if we changed it.
    if [[ "$PEN_REBOUND" == "1" ]]; then
        rebind_touchdeck_pen_if_present "$main_out" || return 1
    fi

    if [[ "$action" == park ]]; then
        PARKED=1
        PEN_REBOUND=0
        save_state_file || return 1
        if [[ -n "$CREATED_MAIN" ]]; then
            [[ "$(owned_output_status "$CREATED_MAIN" "$CREATED_MAIN_ID")" == owned ]] || return 1
            evacuate_output_to "$CREATED_MAIN" "$main_out" || return 1
        fi
        return 0
    fi

    # Mark physical as restored inside state file so repeat calls are fast no-ops.
    if [[ -f "$STATE_FILE" ]] && (( ! DRY_RUN )); then
        HIDE_PHYSICAL=0
        PARKED=0
        PEN_REBOUND=0
        SERVICE_INVOCATION=""
        CREATED_MAIN=""
        CREATED_SIDE=""
        CREATED_BOTTOM=""
        CREATED_MAIN_ID=""
        CREATED_SIDE_ID=""
        CREATED_BOTTOM_ID=""
        PANEL_SIDE=""
        PANEL_BOTTOM=""
        save_state_file
    fi
)

restore_session() {
    local expected="$1" attempt status
    for attempt in 0 1 2 3 4 5; do
        if cmd_restore_physical teardown "$expected"; then
            return 0
        else
            status=$?
        fi
        [[ "$status" == 75 ]] || return "$status"
        if (( attempt < 5 )); then wait_backoff 250 "$attempt"; fi
    done
    jq -cn --arg ts "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        --arg msg "Physical 4K restore retries exhausted for invocation $expected. Keeping cockpit state." \
        '{ts: $ts, level: "error", trace_id: null, msg: $msg}' >&2
    return 1
}

resume_invocation_is_current() {
    [[ -n "${INVOCATION_ID:-}" && "$INVOCATION_ID" == "$SERVICE_INVOCATION" ]] &&
        [[ "$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=InvocationID --value)" == "$SERVICE_INVOCATION" ]] &&
        [[ "$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=ActiveState --value)" == active ]]
}

cmd_resume_panels() (
    load_state_file || return 1
    resume_invocation_is_current && verify_resume_outputs && resume_invocation_is_current || return 1
    if [[ "$HIDE_PHYSICAL" == 1 ]]; then
        # A mode event reports a DPMS request before its deferred DRM commit.
        log "Keeping the physical display on. Pending DPMS off cannot be revoked on connection teardown." >&2
        return 1
    fi
    [[ "$PARKED" == 1 ]] || return 0
    PARKED=0
    save_state_file
)

# ExecStopPost only submits a separate unit. The owner may still be waiting for systemctl stop.
schedule_restore() {
    local invocation="${INVOCATION_ID:-}"
    [[ "$invocation" =~ ^[0-9a-f]{32}$ ]] || return 1
    sys_mut "$SYSTEMD_RUN_BIN" --user --quiet --no-block --collect \
        --setenv="SCHORL_BIN=$HOST_BIN" \
        --setenv="SCHORL_STATE_DIR=$STATE_DIR" \
        --setenv="XDG_RUNTIME_DIR=$RUNTIME_DIR" \
        --setenv="HYPRLAND_INSTANCE_SIGNATURE=$HYPRLAND_INSTANCE_SIGNATURE" \
        "$SCRIPT_PATH" restore-session "$invocation"
}

stop_cockpit_service() {
    if ! sys_mut "$SYSTEMCTL_BIN" --user stop "${UNIT_NAME}.service"; then
        [[ "$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=LoadState --value)" == not-found ]] || return 1
    fi
    sys_mut "$SYSTEMCTL_BIN" --user reset-failed "${UNIT_NAME}.service" || true
}

record_switch_state() {
    local width height hz x y scale unused_w unused_h
    read -r x y width height scale hz unused_w unused_h <<<"$1"
    ORIG_MAIN_MODE="${width}x${height}@${hz}"
    ORIG_MAIN_POS="${x}x${y}"
    ORIG_MAIN_SCALE="$scale"
    CREATED_MAIN="" CREATED_SIDE="" CREATED_BOTTOM=""
    CREATED_MAIN_ID="" CREATED_SIDE_ID="" CREATED_BOTTOM_ID=""
    PANEL_SIDE="" PANEL_BOTTOM=""
    SERVICE_INVOCATION="" PEN_REBOUND=0 PARKED=1
    save_state_file
}

cmd_up() {
    command -v flock >/dev/null || die "flock is required for serialized display restoration"
    if (( HIDE_PHYSICAL && ! DRY_RUN )); then
        die "Physical display hiding is unavailable: pending DPMS off cannot be revoked on connection teardown"
    fi
    if [[ -n "$LAN_INTERFACE" ]]; then
        [[ "$BIND_ADDR" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}:[0-9]+$ && "$BIND_ADDR" != 127.* && "$BIND_ADDR" != 0.0.0.0:* ]] ||
            die "--lan-interface requires --bind with that interface's IPv4 address and port"
        if [[ -n "${SCHORL_TLS_ENV_FILE:-}" ]]; then
            [[ "$SCHORL_TLS_ENV_FILE" == /* && -r "$SCHORL_TLS_ENV_FILE" ]] || die "SCHORL_TLS_ENV_FILE must be an absolute readable path"
        fi
    elif [[ "$BIND_ADDR" != 127.* && "$BIND_ADDR" != localhost:* && "$BIND_ADDR" != '[::1]:'* ]]; then
        die "A LAN address requires --lan-interface"
    fi
    validate_wxh "$MAIN_RES" "--main-res"
    validate_wxh "$SIDE_RES" "--side-res"
    validate_wxh "$BOTTOM_RES" "--bottom-res"
    validate_scale "$MAIN_SCALE" "--main-scale"
    validate_scale "$SIDE_SCALE" "--side-scale"
    validate_scale "$BOTTOM_SCALE" "--bottom-scale"
    [[ "$SIDE_POS" == "right" || "$SIDE_POS" == "left" ]] || die "--side must be right or left"
    [[ "$HIDE_METHOD" == "disable" || "$HIDE_METHOD" == "dpms" ]] || die "--hide-method must be disable or dpms"
    if [[ "$HIDE_METHOD" == disable ]]; then
        log "Using DPMS so hiding the physical display preserves its Wayland output lifetime."
        HIDE_METHOD=dpms
    fi
    [[ "$RESOLUTION_MODE" == "balanced" || "$RESOLUTION_MODE" == "main-priority" ]] || die "--resolution-mode must be balanced or main-priority"
    [[ "$ENCODER" == "auto" || "$ENCODER" == "vaapi" || "$ENCODER" == "x264" ]] || die "--encoder must be auto|vaapi|x264"

    local -a tls_props=()
    if [[ -n "$LAN_INTERFACE" ]]; then
        local name
        for name in SCHORL_TLS_CERT SCHORL_TLS_KEY SCHORL_TLS_CLIENT_CA; do
            if [[ -v "$name" ]]; then tls_props+=(--setenv="$name"); fi
        done
        if [[ -n "${SCHORL_TLS_ENV_FILE:-}" ]]; then
            tls_props+=(--property="EnvironmentFile=$SCHORL_TLS_ENV_FILE")
        fi
        sys_mut "$SYSTEMD_RUN_BIN" --user --quiet --wait --collect --pipe \
            --working-directory="$ROOT" --property=Type=exec --property=RuntimeMaxSec=60s \
            "${tls_props[@]}" "$NIX_BIN" develop "$ROOT" --command "$HOST_BIN" \
            --check-lan-config --bind "$BIND_ADDR" --lan-interface "$LAN_INTERFACE" ||
            die "LAN service configuration check failed"
    fi

    ORIG_WORKDIR="$ROOT"
    ORIG_EXEC=""
    local pre_switch_geom="" started_guard=0 display="${WAYLAND_DISPLAY:-wayland-1}"
    if (( ! DRY_RUN )); then
        display="$(selected_wayland_display)" || die "Could not select the Wayland socket for this Hyprland instance"
        [[ "$display" != *$'\n'* ]] || die "Invalid Wayland socket name"
    fi
    next_output_namespace || die "Could not allocate a cockpit output namespace"
    if [[ -f "$STATE_FILE" ]]; then
        local -a previous_service=()
        local saved_original
        saved_original="$(load_state_file && verify_output_ownership && virtual_cleanup_confirmed &&
            physical_output_is_4k "$MAIN_OUTPUT" && physical_owned &&
            printf '%s\n' "${ORIG_WORKDIR:-$ROOT}" "${ORIG_EXEC:-}" "$GUARD_NAME" "$GUARD_EPOCH")" ||
            die "Previous cockpit output ownership cannot be verified"
        mapfile -t previous_service <<<"$saved_original"
        ORIG_WORKDIR="${previous_service[0]:-$ROOT}"
        ORIG_EXEC="${previous_service[1]:-}"
        GUARD_NAME="${previous_service[2]}"
        GUARD_EPOCH="${previous_service[3]}"
    else
        capture_original_service_state
        local before_switch
        if (( ! DRY_RUN )); then
            start_output_guard "$display" || die "Could not establish physical output ownership"
            started_guard=1
        fi
        if ! before_switch="$(monitors_snapshot)" ||
           ! pre_switch_geom="$(read_monitor_geom "$before_switch" "$MAIN_OUTPUT")" ||
           [[ -z "$pre_switch_geom" ]] ||
           { (( ! DRY_RUN )) && { ! physical_output_is_4k "$MAIN_OUTPUT" || ! physical_owned; }; }; then
            if (( started_guard )); then stop_output_guard || true; fi
            die "Could not verify the original geometry of '$MAIN_OUTPUT'"
        fi
    fi

    if ! stop_cockpit_service; then
        if (( started_guard )); then stop_output_guard || true; fi
        die "Could not finish stopping ${UNIT_NAME}.service"
    fi
    if (( ! DRY_RUN )); then
        trap 'status=$?; if (( status != 0 )); then trap - EXIT; cmd_down || true; fi' EXIT
        if [[ -f "$STATE_FILE" ]]; then
            cmd_restore_physical || die "Previous cockpit state could not be restored safely"
        else
            record_switch_state "$pre_switch_geom" || die "Could not save the original mirror settings"
        fi
        [[ "$(guard_request claim-physical "$MAIN_OUTPUT")" == owned ]] ||
            die "Physical output '$MAIN_OUTPUT' has no verified lifetime"
    fi

    local mon_json
    mon_json="$(list_monitors_json)"
    local geom
    geom="$(read_monitor_geom "$mon_json" "$MAIN_OUTPUT")"
    [[ -n "$geom" ]] || die "primary output '$MAIN_OUTPUT' not found in hyprctl monitors"
    if (( ! DRY_RUN )); then physical_owned || return 1; fi

    local mx my mw mh mscale mhz mlw mlh
    read -r mx my mw mh mscale mhz mlw mlh <<<"$geom"
    record_switch_state "$geom"

    local center_output="$MAIN_OUTPUT"
    local anchor_x="$mx"
    local anchor_y="$my"
    local anchor_lw="$mlw"
    local anchor_lh="$mlh"

    local resolved_existing_side=""
    if [[ "$EXISTING_SIDE_OUTPUT" == "auto" ]]; then
        if [[ "$SIDE_POS" == "right" && "$MAIN_OUTPUT" != "$PREFERRED_RIGHT_PHYSICAL" ]] && \
            jq -e --arg n "$PREFERRED_RIGHT_PHYSICAL" 'any(.[]; .name == $n and (.disabled // false) == false)' <<<"$mon_json" >/dev/null 2>&1; then
            resolved_existing_side="$PREFERRED_RIGHT_PHYSICAL"
            log "Auto-selected connected physical projector '$resolved_existing_side' as right panel (synced with DP-1; no virtual SCHORL-SIDE needed)"
        fi
    elif [[ "$EXISTING_SIDE_OUTPUT" != "virtual" && -n "$EXISTING_SIDE_OUTPUT" ]]; then
        jq -e --arg n "$EXISTING_SIDE_OUTPUT" 'any(.[]; .name == $n and (.disabled // false) == false)' <<<"$mon_json" >/dev/null 2>&1 \
            || die "--side-output '$EXISTING_SIDE_OUTPUT' not found among active Hyprland monitors"
        resolved_existing_side="$EXISTING_SIDE_OUTPUT"
        log "Using explicit connected output '$resolved_existing_side' directly as side panel (not creating/removing virtual output)"
    fi

    if (( HIDE_PHYSICAL )); then
        local vmw="${MAIN_RES%x*}"
        local vmh="${MAIN_RES#*x}"
        local vmlw vmlh
        vmlw="$(logical_dim "$vmw" "$MAIN_SCALE")"
        vmlh="$(logical_dim "$vmh" "$MAIN_SCALE")"
        log "Hide-physical mode: creating 2K virtual primary $MAIN_VIRTUAL_NAME (${MAIN_RES}@${MAIN_HZ}, scale ${MAIN_SCALE}) before hiding ONLY $MAIN_OUTPUT (other physical outputs such as DP-* remain untouched)"
        create_headless_output "$MAIN_VIRTUAL_NAME" CREATED_MAIN
        center_output="$CREATED_MAIN"
        # If an untouched physical side output (e.g. DP-1 at x=3072) is bound as the
        # right/left panel, snap SCHORL-MAIN seamlessly flush against its edge so the
        # physical mouse glides across SCHORL-MAIN <-> DP-1 with zero gap.
        local desired_mx="$mx"
        local desired_my="$my"
        if [[ -n "$resolved_existing_side" ]]; then
            local sgeom
            sgeom="$(read_monitor_geom "$mon_json" "$resolved_existing_side")"
            if [[ -n "$sgeom" ]]; then
                local sx sy _sw _sh _ss _shz slw_ex _slh_ex
                read -r sx sy _sw _sh _ss _shz slw_ex _slh_ex <<<"$sgeom"
                if [[ "$SIDE_POS" == "right" ]]; then
                    desired_mx=$(( sx - vmlw ))
                    desired_my="$sy"
                else
                    desired_mx=$(( sx + slw_ex ))
                    desired_my="$sy"
                fi
            fi
        fi
        read -r anchor_x anchor_y <<<"$(avoid_monitor_overlaps "$mon_json" "${MAIN_OUTPUT},${MAIN_VIRTUAL_NAME},${SIDE_NAME},${BOTTOM_NAME}" "$desired_mx" "$desired_my" "$vmlw" "$vmlh" "down")"
        anchor_lw="$vmlw"
        anchor_lh="$vmlh"
        configure_created_output "$CREATED_MAIN" "$CREATED_MAIN_ID" "${MAIN_RES}@${MAIN_HZ},${anchor_x}x${anchor_y},${MAIN_SCALE}"
    fi

    local sw="${SIDE_RES%x*}"
    local sh="${SIDE_RES#*x}"
    local bw="${BOTTOM_RES%x*}"
    local bh="${BOTTOM_RES#*x}"
    local slw slh blw blh
    slw="$(logical_dim "$sw" "$SIDE_SCALE")"
    slh="$(logical_dim "$sh" "$SIDE_SCALE")"
    blw="$(logical_dim "$bw" "$BOTTOM_SCALE")"
    blh="$(logical_dim "$bh" "$BOTTOM_SCALE")"

    # Resolve side & bottom outputs: either an existing connected output (e.g. DP-1
    # projector) OR a newly created virtual headless output placed without overlapping
    # any existing physical display (DP-1/DP-2/DP-3, etc.).
    local side_panel_output=""
    local bottom_panel_output=""
    local skip_for_virtual="${MAIN_VIRTUAL_NAME},${SIDE_NAME},${BOTTOM_NAME}"
    if (( HIDE_PHYSICAL )); then
        skip_for_virtual="${MAIN_OUTPUT},${skip_for_virtual}"
    fi

    local side_x side_y bottom_x bottom_y
    if [[ -n "$resolved_existing_side" ]]; then
        side_panel_output="$resolved_existing_side"
    else
        if [[ "$SIDE_POS" == "right" ]]; then
            side_x=$(( anchor_x + anchor_lw ))
        else
            side_x=$(( anchor_x - slw ))
        fi
        side_y=$(( anchor_y + (anchor_lh - slh) / 2 ))
        read -r side_x side_y <<<"$(avoid_monitor_overlaps "$mon_json" "$skip_for_virtual" "$side_x" "$side_y" "$slw" "$slh" "$SIDE_POS")"
        create_headless_output "$SIDE_NAME" CREATED_SIDE
        side_panel_output="$CREATED_SIDE"
        configure_created_output "$CREATED_SIDE" "$CREATED_SIDE_ID" "${SIDE_RES}@${SIDE_HZ},${side_x}x${side_y},${SIDE_SCALE}"
    fi

    if [[ -n "$EXISTING_BOTTOM_OUTPUT" ]]; then
        jq -e --arg n "$EXISTING_BOTTOM_OUTPUT" 'any(.[]; .name == $n and (.disabled // false) == false)' <<<"$mon_json" >/dev/null 2>&1 \
            || die "--bottom-output '$EXISTING_BOTTOM_OUTPUT' not found among active Hyprland monitors"
        bottom_panel_output="$EXISTING_BOTTOM_OUTPUT"
        log "Using existing connected output '$bottom_panel_output' directly as bottom panel (not creating/removing virtual output)"
    else
        bottom_x=$(( anchor_x + (anchor_lw - blw) / 2 ))
        bottom_y=$(( anchor_y + anchor_lh ))
        read -r bottom_x bottom_y <<<"$(avoid_monitor_overlaps "$mon_json" "$skip_for_virtual" "$bottom_x" "$bottom_y" "$blw" "$blh" "down")"
        create_headless_output "$BOTTOM_NAME" CREATED_BOTTOM
        bottom_panel_output="$CREATED_BOTTOM"
        configure_created_output "$CREATED_BOTTOM" "$CREATED_BOTTOM_ID" "${BOTTOM_RES}@${BOTTOM_HZ},${bottom_x}x${bottom_y},${BOTTOM_SCALE}"
    fi

    log "Cockpit outputs: main=${center_output}(${anchor_lw}x${anchor_lh}@${anchor_x}x${anchor_y}), side=${side_panel_output}, bottom=${bottom_panel_output}"

    PANEL_SIDE="$side_panel_output"
    PANEL_BOTTOM="$bottom_panel_output"
    if (( ! DRY_RUN )); then
        if [[ -z "$CREATED_SIDE" ]]; then
            [[ "$(guard_request claim-physical "$PANEL_SIDE")" == owned ]] || die "Could not observe side panel lifetime"
        fi
        if [[ -z "$CREATED_BOTTOM" ]]; then
            [[ "$(guard_request claim-physical "$PANEL_BOTTOM")" == owned ]] || die "Could not observe bottom panel lifetime"
        fi
        save_state_file || return 1
    fi

    # Build multi-panel schorl-native invocation (2K main budget + side + bottom).
    local panel_args=(
        --mirror-panel "${center_output}:center:${MAIN_RES}"
        --mirror-panel "${side_panel_output}:${SIDE_POS}"
        --mirror-panel "${bottom_panel_output}:bottom"
        --cockpit-preset "cockpit-${SIDE_POS}"
        --resolution-mode "$RESOLUTION_MODE"
        --panel-width "$PANEL_WIDTH"
        --panel-distance "$PANEL_DISTANCE"
        --bind "$BIND_ADDR"
        --shader "$SHADER_PATH"
        --encoder "$ENCODER"
        --qp "$QP"
        --ctl-sock "$CTL_SOCK"
    )
    if [[ -n "$MAX_BITRATE_MBPS" ]]; then
        panel_args+=(--max-bitrate-mbps "$MAX_BITRATE_MBPS")
    fi
    if [[ -n "$LAN_INTERFACE" ]]; then
        panel_args+=(--lan-interface "$LAN_INTERFACE")
    fi
    panel_args+=(
        --on-disconnect-cmd "$SCRIPT_PATH park-physical"
        --on-reconnect-cmd "$SCRIPT_PATH resume-panels"
        --disconnect-restore-secs "$DISCONNECT_RESTORE_SECS"
    )

    log "Switching ${UNIT_NAME}.service to multi-panel cockpit mode (${BIND_ADDR}, encoder=${ENCODER})"
    local run_props=(
        --user
        --unit="$UNIT_NAME"
        --description="Schorl Quest 3 Multi-Panel VR Cockpit (${SIDE_POS}, main=${MAIN_RES})"
        --working-directory="$ROOT"
        --property=Type=notify
        --property=NotifyAccess=all
        --property=TimeoutStartSec=60s
        --property="ExecStopPost=$SCRIPT_PATH schedule-restore"
        --setenv="WAYLAND_DISPLAY=$display"
        --setenv="XDG_RUNTIME_DIR=$RUNTIME_DIR"
        --setenv="HYPRLAND_INSTANCE_SIGNATURE=${HYPRLAND_INSTANCE_SIGNATURE:-}"
        --setenv="SCHORL_FFMPEG=$FFMPEG_BIN"
        --setenv="SCHORL_BIN=$HOST_BIN"
        --setenv="SCHORL_STATE_DIR=$STATE_DIR"
    )
    sys_mut "$SYSTEMD_RUN_BIN" "${run_props[@]}" "${tls_props[@]}" \
        "$NIX_BIN" develop "$ROOT" --command "$HOST_BIN" "${panel_args[@]}" ||
        die "Cockpit host did not report listener readiness"

    if (( DRY_RUN )); then
        return 0
    fi
    "$SYSTEMCTL_BIN" --user is-active --quiet "${UNIT_NAME}.service" || die "Cockpit host stopped during startup"
    SERVICE_INVOCATION="$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=InvocationID --value)" ||
        die "Cockpit service invocation could not be confirmed"
    [[ "$SERVICE_INVOCATION" =~ ^[0-9a-f]{32}$ && "$SERVICE_INVOCATION" != 00000000000000000000000000000000 ]] ||
        die "Cockpit service invocation could not be confirmed"
    save_state_file
    trap - EXIT
    log "Cockpit UP complete (panels: ${center_output}, ${side_panel_output}, ${bottom_panel_output})."
}

cmd_down() {
    local orig_workdir="${ORIG_WORKDIR:-$ROOT}"
    local orig_exec="${ORIG_EXEC:-}"
    local main_out="$MAIN_OUTPUT"

    [[ -f "$STATE_FILE" ]] || return 0
    load_state_file || return 1
    verify_output_ownership && virtual_cleanup_confirmed &&
        physical_output_is_4k "$MAIN_OUTPUT" && physical_owned || return 1
    orig_workdir="${ORIG_WORKDIR:-$orig_workdir}"
    orig_exec="${ORIG_EXEC:-}"
    main_out="${MAIN_OUTPUT:-$main_out}"

    # 1. Stop multi-panel service first (disarms cockpit stream).
    stop_cockpit_service || return 1

    # 2. Restore physical 4K monitor, evacuate workspaces, and remove virtual outputs.
    cmd_restore_physical || return 1

    # 3. Restart original single-output 4K mirror service for seamless rollback.
    local -a restore_cmd=()
    if [[ -n "$orig_exec" ]]; then
        # Parse systemd quoted ExecStart tokens safely via bash eval array expansion
        # only when it contains no command substitution/subshell metacharacters.
        if [[ "$orig_exec" != *'$('* && "$orig_exec" != *'`'* && "$orig_exec" != *';'* && "$orig_exec" != *'|'* && "$orig_exec" != *'&'* ]]; then
            eval "restore_cmd=($orig_exec)"
        fi
    fi
    if (( ${#restore_cmd[@]} == 0 )); then
        restore_cmd=(
            "$NIX_BIN" develop "$orig_workdir" --command
            "$HOST_BIN"
            --bind "127.0.0.1:27189"
            --shader "$SHADER_PATH"
            --encoder "$ENCODER"
            --qp "$QP"
            --mirror-output "$main_out"
            --panel-width "$PANEL_WIDTH"
            --panel-distance "$PANEL_DISTANCE"
        )
    fi

    local listen_port=27189 i bind
    for (( i = 0; i < ${#restore_cmd[@]}; i++ )); do
        [[ "${restore_cmd[i]}" == --bind ]] || continue
        bind="${restore_cmd[i+1]:-}"
        listen_port="${bind##*:}"
    done
    [[ "$listen_port" =~ ^[0-9]{1,5}$ ]] && (( 10#$listen_port > 0 && 10#$listen_port <= 65535 )) || return 1
    listen_port=$((10#$listen_port))

    log "Restoring single-panel 4K mirror service on $main_out"
    sys_mut "$SYSTEMD_RUN_BIN" \
        --user \
        --unit="$UNIT_NAME" \
        --description="Schorl Quest 3 Pure-Black Hyprland Mirror" \
        --working-directory="$orig_workdir" \
        --property=Type=exec \
        --property="Restart=on-failure" \
        --property="RestartSec=2s" \
        --setenv="WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-1}" \
        --setenv="XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
        --setenv="SCHORL_FFMPEG=$FFMPEG_BIN" \
        "${restore_cmd[@]}" || return 1

    if (( DRY_RUN )); then return 0; fi
    if ! restored_listener_ready "$listen_port"; then
        log "Previous mirror PID and listening port could not be confirmed. Keeping cockpit state." >&2
        return 1
    fi
    physical_owned && physical_output_is_4k "$main_out" || return 1
    stop_output_guard || return 1
    rm -f "$STATE_FILE" || return 1
    log "Cockpit DOWN complete (physical ${main_out} 4K restored and single-panel mirror active)."
}

restored_listener_ready() {
    local port="$1" attempt state pid listening
    for attempt in 0 1 2 3 4 5; do
        state="$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=ActiveState --value)" || return 1
        case "$state" in failed|inactive) return 1 ;; esac
        pid="$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=MainPID --value)" || return 1
        if [[ "$state" == active && "$pid" =~ ^[1-9][0-9]*$ ]]; then
            listening="$("$SS_BIN" -H -ltnp "sport = :$port")" || return 1
            if [[ "$listening" == *",pid=$pid,fd="* ]] &&
                [[ "$("$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=MainPID --value)" == "$pid" ]] &&
                "$SYSTEMCTL_BIN" --user is-active --quiet "${UNIT_NAME}.service"; then
                return 0
            fi
        fi
        if (( attempt < 5 )); then wait_backoff 1000 "$attempt"; fi
    done
    return 1
}

cmd_status() {
    echo "=== Hyprland Monitors ==="
    list_monitors_json all 2>/dev/null | jq -r '.[] | "  \(.name): \(.width)x\(.height)@\(.refreshRate | round)Hz pos=\(.x)x\(.y) scale=\(.scale) disabled=\(.disabled) dpms=\(.dpmsStatus)"' || echo "  (hyprctl unavailable)"
    echo "=== Service (${UNIT_NAME}.service) ==="
    "$SYSTEMCTL_BIN" --user show "${UNIT_NAME}.service" --property=ActiveState,SubState,MainPID,Description --no-pager 2>/dev/null || echo "  (not running)"
    echo "=== Cockpit State ($STATE_FILE) ==="
    if [[ -f "$STATE_FILE" ]]; then
        cat "$STATE_FILE"
    else
        echo "  (no active cockpit state)"
    fi
    if [[ -S "$CTL_SOCK" && -x "$HOST_BIN" ]]; then
        echo "=== Live Control Socket ($CTL_SOCK) ==="
        "$HOST_BIN" --ctl-sock "$CTL_SOCK" --ctl status 2>/dev/null || echo "  (ctl query failed)"
    fi
}

main() {
    (( $# >= 1 )) || { usage; exit 1; }
    local subcmd="$1"
    shift
    local expected=""
    if [[ "$subcmd" == restore-session ]]; then
        expected="${1:-}"
        [[ "$expected" =~ ^[0-9a-f]{32}$ ]] || die "Invalid service invocation for restore-session"
        shift
    fi

    while (( $# > 0 )); do
        case "$1" in
            --dry-run) DRY_RUN=1; shift ;;
            --side) SIDE_POS="${2:?--side requires right|left}"; shift 2 ;;
            --main-output) MAIN_OUTPUT="${2:?--main-output requires NAME}"; shift 2 ;;
            --side-output) EXISTING_SIDE_OUTPUT="${2:?--side-output requires NAME}"; shift 2 ;;
            --bottom-output) EXISTING_BOTTOM_OUTPUT="${2:?--bottom-output requires NAME}"; shift 2 ;;
            --main-res) MAIN_RES="${2:?--main-res requires WxH}"; shift 2 ;;
            --main-hz) MAIN_HZ="${2:?--main-hz requires HZ}"; shift 2 ;;
            --main-scale) MAIN_SCALE="${2:?--main-scale requires SCALE}"; shift 2 ;;
            --side-res) SIDE_RES="${2:?--side-res requires WxH}"; shift 2 ;;
            --side-scale) SIDE_SCALE="${2:?--side-scale requires SCALE}"; shift 2 ;;
            --bottom-res) BOTTOM_RES="${2:?--bottom-res requires WxH}"; shift 2 ;;
            --bottom-scale) BOTTOM_SCALE="${2:?--bottom-scale requires SCALE}"; shift 2 ;;
            --side-name) SIDE_NAME="${2:?--side-name requires NAME}"; shift 2 ;;
            --bottom-name) BOTTOM_NAME="${2:?--bottom-name requires NAME}"; shift 2 ;;
            --hide-physical) HIDE_PHYSICAL=1; shift ;;
            --keep-physical) HIDE_PHYSICAL=0; shift ;;
            --hide-method) HIDE_METHOD="${2:?--hide-method requires disable|dpms}"; shift 2 ;;
            --bind) BIND_ADDR="${2:?--bind requires HOST:PORT}"; shift 2 ;;
            --lan-interface) LAN_INTERFACE="${2:?--lan-interface requires NAME}"; shift 2 ;;
            --encoder) ENCODER="${2:?--encoder requires auto|vaapi|x264}"; shift 2 ;;
            --qp) QP="${2:?--qp requires 10..32}"; shift 2 ;;
            --max-bitrate-mbps) MAX_BITRATE_MBPS="${2:?--max-bitrate-mbps requires N}"; shift 2 ;;
            --resolution-mode) RESOLUTION_MODE="${2:?--resolution-mode requires balanced|main-priority}"; shift 2 ;;
            --panel-width) PANEL_WIDTH="${2:?--panel-width requires meters}"; shift 2 ;;
            --panel-distance) PANEL_DISTANCE="${2:?--panel-distance requires meters}"; shift 2 ;;
            --disconnect-restore-secs) DISCONNECT_RESTORE_SECS="${2:?--disconnect-restore-secs requires secs}"; shift 2 ;;
            -h|--help) usage; exit 0 ;;
            *) die "unknown option: $1" ;;
        esac
    done

    if (( ! DRY_RUN )) && [[ "$subcmd" != status && -z "${XDG_RUNTIME_DIR:-}" && -z "${SCHORL_STATE_DIR:-}" ]]; then
        die "Set XDG_RUNTIME_DIR or the existing SCHORL_STATE_DIR to locate cockpit recovery state"
    fi
    ensure_hypr_sig
    if (( ! DRY_RUN )) && [[ "$subcmd" != status && "$subcmd" != schedule-restore ]]; then
        local operation_lock
        mkdir -p -m 700 "$STATE_DIR"
        exec {operation_lock}>"$STATE_DIR/operation.lock"
        flock -x "$operation_lock"
    fi
    case "$subcmd" in
        up) cmd_up ;;
        down) cmd_down ;;
        restore-physical) cmd_restore_physical ;;
        park-physical)
            [[ "${INVOCATION_ID:-}" =~ ^[0-9a-f]{32}$ ]] || return 1
            cmd_restore_physical park "$INVOCATION_ID"
            ;;
        resume-panels) cmd_resume_panels ;;
        schedule-restore) schedule_restore ;;
        restore-session) restore_session "$expected" ;;
        status) cmd_status ;;
        -h|--help) usage ;;
        *) die "unknown subcommand '$subcmd' (use up|down|restore-physical|status)" ;;
    esac
}

main "$@"

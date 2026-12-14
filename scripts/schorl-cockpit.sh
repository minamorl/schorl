#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# schorl-cockpit.sh — Multi-Panel VR Cockpit Switcher for Quest 3 + Hyprland
#
# Manages virtual headless side/bottom (and optional 2K virtual main) Hyprland
# outputs, configures seamless logical mouse edges around HDMI-A-1 (respecting
# HiDPI fractional scaling like 3840x2160 @ scale 1.25 -> 3072x1728), switches
# `schorl-quest-native.service` to multi-panel mode over USB + Wi-Fi LAN, and
# guarantees automatic 4K physical `HDMI-A-1` restoration on `down`, crash,
# `ExecStopPost`, or Quest 3 disconnect timeout.
# =============================================================================

SCRIPT_PATH="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")"
ROOT="${SCHORL_REPO_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)}"
HOST_BIN="${SCHORL_BIN:-$ROOT/target/release/schorl-native}"
SHADER_PATH="${SCHORL_SHADER:-$ROOT/shaders/pure_black_desktop.frag}"
UNIT_NAME="${SCHORL_UNIT_NAME:-schorl-quest-native}"
STATE_DIR="${SCHORL_STATE_DIR:-${XDG_RUNTIME_DIR:-/tmp}/schorl-cockpit}"
STATE_FILE="$STATE_DIR/state.env"
CTL_SOCK="${SCHORL_CTL_SOCK:-${XDG_RUNTIME_DIR:-/tmp}/schorl-native.ctl}"

HYPRCTL_BIN="${SCHORL_HYPRCTL:-hyprctl}"
SYSTEMCTL_BIN="${SCHORL_SYSTEMCTL:-systemctl}"
SYSTEMD_RUN_BIN="${SCHORL_SYSTEMD_RUN:-systemd-run}"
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
HIDE_METHOD="disable" # disable | dpms
BIND_ADDR="0.0.0.0:27189"
ENCODER="auto"
QP="16"
MAX_BITRATE_MBPS=""
RESOLUTION_MODE="balanced"
PANEL_WIDTH="2.35"
PANEL_DISTANCE="1.45"
DISCONNECT_RESTORE_SECS="15"
FALLBACK_MAIN_MODE="3840x2160@120"
FALLBACK_MAIN_POS="0x0"
FALLBACK_MAIN_SCALE="1.25"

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
  --hide-physical                  Create 2K virtual SCHORL-MAIN and hide physical HDMI-A-1 while VR is on
                                   (guaranteed automatic 4K HDMI-A-1 restore on down/exit/crash/disconnect)
  --hide-method disable|dpms       How --hide-physical hides HDMI-A-1 (default: disable)
  --bind HOST:PORT                 Host listen address (default: 0.0.0.0:27189 for USB + Wi-Fi LAN)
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
    "$HYPRCTL_BIN" "$@" >/dev/null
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

# Create a headless output safely, setting `CREATED_OUTPUT_NAME` to the actual
# created name. Handles both Hyprland >= 0.48 named headless outputs
# (`hyprctl output create headless NAME`) and fallback auto-named outputs
# (`HEADLESS-N`) detected by before/after diff.
CREATED_OUTPUT_NAME=""
create_headless_output() {
    local wanted="$1"
    local existing_json
    existing_json="$(list_monitors_json)"

    if jq -e --arg n "$wanted" 'any(.[]; .name == $n)' <<<"$existing_json" >/dev/null 2>&1; then
        CREATED_OUTPUT_NAME="$wanted"
        return 0
    fi

    if (( DRY_RUN )); then
        hypr_mut output create headless "$wanted"
        CREATED_OUTPUT_NAME="$wanted"
        return 0
    fi

    local before_names
    before_names="$(jq -r '.[].name' <<<"$existing_json" | sort)"

    if ! hypr_mut output create headless "$wanted" 2>/dev/null; then
        # Fallback for older Hyprland that only accepts 1 arg (`headless`)
        hypr_mut output create headless || die "failed to create headless output '$wanted'"
    fi

    local after_json=""
    local actual=""
    local attempt
    for attempt in 1 2 3 4 5 6 7 8 9 10; do
        after_json="$(list_monitors_json)"
        if jq -e --arg n "$wanted" 'any(.[]; .name == $n)' <<<"$after_json" >/dev/null 2>&1; then
            actual="$wanted"
            break
        fi
        local after_names
        after_names="$(jq -r '.[].name' <<<"$after_json" | sort)"
        local diff_name
        diff_name="$(comm -13 <(printf '%s\n' "$before_names") <(printf '%s\n' "$after_names") | head -n1 || true)"
        if [[ -n "$diff_name" ]]; then
            actual="$diff_name"
            break
        fi
        sleep 0.1
    done

    [[ -n "$actual" ]] || die "headless output '$wanted' did not appear in hyprctl monitors"
    CREATED_OUTPUT_NAME="$actual"
}

# Safely move all workspaces (preserving workspace IDs like Workspace 3 `paint`)
# from `src_output` onto `dst_output`.
evacuate_output_to() {
    local src_output="$1"
    local dst_output="$2"
    [[ "$src_output" == "$dst_output" ]] && return 0

    local ws_json
    ws_json="$(hypr_query -j workspaces 2>/dev/null || echo '[]')"
    local ws_ids
    ws_ids="$(jq -r --arg m "$src_output" '.[] | select(.monitor == $m and .id > 0) | .id' <<<"$ws_json")"
    local moved_any=0
    local ws_id
    for ws_id in $ws_ids; do
        log "Evacuating workspace $ws_id from $src_output -> $dst_output"
        hypr_mut dispatch moveworkspacetomonitor "$ws_id $dst_output" || true
        moved_any=1
    done

    # Only check for remaining orphan clients when NOT in dry-run (otherwise dry-run
    # hasn't moved the workspaces yet) and never collapse distinct numbered workspaces.
    if (( DRY_RUN )); then
        return 0
    fi
    if (( moved_any )); then
        sleep 0.05
    fi

    local mon_json
    mon_json="$(list_monitors_json 2>/dev/null || echo '[]')"
    local src_id dst_ws
    src_id="$(jq -r --arg m "$src_output" 'map(select(.name == $m)) | first | .id // empty' <<<"$mon_json")"
    dst_ws="$(jq -r --arg m "$dst_output" 'map(select(.name == $m)) | first | .activeWorkspace.id // 1' <<<"$mon_json")"
    if [[ -n "$src_id" ]]; then
        local clients_json
        clients_json="$(hypr_query -j clients 2>/dev/null || echo '[]')"
        local addrs
        addrs="$(jq -r --argjson mid "$src_id" '.[] | select(.monitor == $mid) | .address' <<<"$clients_json")"
        local addr
        for addr in $addrs; do
            log "Evacuating remaining window $addr from $src_output -> workspace $dst_ws ($dst_output)"
            hypr_mut dispatch movetoworkspacesilent "${dst_ws},address:${addr}" || true
        done
    fi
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
        hypr_mut eval "hl.device({name='touchdeck-usb-pen',output='${target_output}',relative_input=false,transform=0})" || true
    else
        hypr_mut keyword 'device[touchdeck-usb-pen]:output' "$target_output" || true
        hypr_mut keyword 'device[touchdeck-usb-pen]:relative_input' false || true
        hypr_mut keyword 'device[touchdeck-usb-pen]:transform' 0 || true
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
    mkdir -p "$STATE_DIR"
    chmod 700 "$STATE_DIR"
    {
        printf 'STATE_VERSION=1\n'
        printf 'MAIN_OUTPUT=%q\n' "$MAIN_OUTPUT"
        printf 'ORIG_MAIN_MODE=%q\n' "$ORIG_MAIN_MODE"
        printf 'ORIG_MAIN_POS=%q\n' "$ORIG_MAIN_POS"
        printf 'ORIG_MAIN_SCALE=%q\n' "$ORIG_MAIN_SCALE"
        printf 'HIDE_PHYSICAL=%q\n' "$HIDE_PHYSICAL"
        printf 'HIDE_METHOD=%q\n' "$HIDE_METHOD"
        printf 'PEN_REBOUND=%q\n' "$PEN_REBOUND"
        printf 'CREATED_MAIN=%q\n' "$CREATED_MAIN"
        printf 'CREATED_SIDE=%q\n' "$CREATED_SIDE"
        printf 'CREATED_BOTTOM=%q\n' "$CREATED_BOTTOM"
        printf 'ORIG_WORKDIR=%q\n' "$ORIG_WORKDIR"
        printf 'ORIG_EXEC=%q\n' "$ORIG_EXEC"
    } >"$STATE_FILE.tmp"
    chmod 600 "$STATE_FILE.tmp"
    mv "$STATE_FILE.tmp" "$STATE_FILE"
}

load_state_file() {
    if [[ -f "$STATE_FILE" ]]; then
        # shellcheck disable=SC1090
        source "$STATE_FILE"
        return 0
    fi
    return 1
}

# Guaranteed idempotent restoration of physical 4K `HDMI-A-1` and removal of
# virtual cockpit outputs. Safe to call from `down`, `ExecStopPost`, disconnect
# hooks, or trap handlers even if already restored.
cmd_restore_physical() {
    local main_out="$MAIN_OUTPUT"
    local orig_mode="$FALLBACK_MAIN_MODE"
    local orig_pos="$FALLBACK_MAIN_POS"
    local orig_scale="$FALLBACK_MAIN_SCALE"
    local hide_phys=0
    local pen_rebound=0
    local c_main="" c_side="" c_bottom=""

    if load_state_file; then
        main_out="${MAIN_OUTPUT:-$main_out}"
        orig_mode="${ORIG_MAIN_MODE:-$orig_mode}"
        orig_pos="${ORIG_MAIN_POS:-$orig_pos}"
        orig_scale="${ORIG_MAIN_SCALE:-$orig_scale}"
        hide_phys="${HIDE_PHYSICAL:-0}"
        pen_rebound="${PEN_REBOUND:-0}"
        c_main="${CREATED_MAIN:-}"
        c_side="${CREATED_SIDE:-}"
        c_bottom="${CREATED_BOTTOM:-}"
    fi

    local mon_all_json
    mon_all_json="$(list_monitors_json all 2>/dev/null || echo '[]')"
    local main_disabled
    main_disabled="$(jq -r --arg m "$main_out" 'map(select(.name == $m)) | first | .disabled // false' <<<"$mon_all_json")"
    local main_dpms
    main_dpms="$(jq -r --arg m "$main_out" 'map(select(.name == $m)) | first | .dpmsStatus // true' <<<"$mon_all_json")"
    local main_present
    main_present="$(jq -r --arg m "$main_out" 'any(.[]; .name == $m)' <<<"$mon_all_json")"

    # 1. ALWAYS re-enable physical 4K monitor FIRST before removing any virtual output!
    if [[ "$hide_phys" == "1" || "$main_disabled" == "true" || "$main_dpms" == "false" || "$main_present" == "false" ]]; then
        log "Restoring physical monitor ${main_out} -> ${orig_mode}, ${orig_pos}, scale ${orig_scale}"
        hypr_mut keyword monitor "${main_out},${orig_mode},${orig_pos},${orig_scale}" || true
        hypr_mut dispatch dpms on "${main_out}" || true
    fi

    # 2. Restore touchdeck-usb-pen mapping to physical HDMI-A-1 if we changed it.
    if [[ "$pen_rebound" == "1" ]]; then
        rebind_touchdeck_pen_if_present "$main_out"
    fi

    # 3. Collect all virtual outputs to evacuate & remove (recorded + well-known names).
    local mon_active_json
    mon_active_json="$(list_monitors_json 2>/dev/null || echo '[]')"
    local candidates=()
    local name
    for name in "$c_side" "$c_bottom" "$c_main" "$SIDE_NAME" "$BOTTOM_NAME" "$MAIN_VIRTUAL_NAME"; do
        [[ -n "$name" ]] || continue
        [[ "$name" == "$main_out" ]] && continue
        local dup=0 existing
        for existing in "${candidates[@]:-}"; do
            [[ "$existing" == "$name" ]] && dup=1
        done
        (( dup == 0 )) && candidates+=("$name")
    done

    for name in "${candidates[@]:-}"; do
        if (( DRY_RUN )) || jq -e --arg n "$name" 'any(.[]; .name == $n)' <<<"$mon_active_json" >/dev/null 2>&1; then
            evacuate_output_to "$name" "$main_out"
            log "Removing virtual output $name"
            hypr_mut output remove "$name" || true
        fi
    done

    # Mark physical as restored inside state file so repeat calls are fast no-ops.
    if [[ -f "$STATE_FILE" ]] && (( ! DRY_RUN )); then
        HIDE_PHYSICAL=0
        PEN_REBOUND=0
        CREATED_MAIN=""
        CREATED_SIDE=""
        CREATED_BOTTOM=""
        save_state_file
    fi
}

cmd_up() {
    validate_wxh "$MAIN_RES" "--main-res"
    validate_wxh "$SIDE_RES" "--side-res"
    validate_wxh "$BOTTOM_RES" "--bottom-res"
    validate_scale "$MAIN_SCALE" "--main-scale"
    validate_scale "$SIDE_SCALE" "--side-scale"
    validate_scale "$BOTTOM_SCALE" "--bottom-scale"
    [[ "$SIDE_POS" == "right" || "$SIDE_POS" == "left" ]] || die "--side must be right or left"
    [[ "$HIDE_METHOD" == "disable" || "$HIDE_METHOD" == "dpms" ]] || die "--hide-method must be disable or dpms"
    [[ "$RESOLUTION_MODE" == "balanced" || "$RESOLUTION_MODE" == "main-priority" ]] || die "--resolution-mode must be balanced or main-priority"
    [[ "$ENCODER" == "auto" || "$ENCODER" == "vaapi" || "$ENCODER" == "x264" ]] || die "--encoder must be auto|vaapi|x264"

    local mon_json
    mon_json="$(list_monitors_json)"
    local geom
    geom="$(read_monitor_geom "$mon_json" "$MAIN_OUTPUT")"
    [[ -n "$geom" ]] || die "primary output '$MAIN_OUTPUT' not found in hyprctl monitors"

    local mx my mw mh mscale mhz mlw mlh
    read -r mx my mw mh mscale mhz mlw mlh <<<"$geom"
    ORIG_MAIN_MODE="${mw}x${mh}@${mhz}"
    ORIG_MAIN_POS="${mx}x${my}"
    ORIG_MAIN_SCALE="${mscale}"

    # Preserve original single-monitor service spec once (idempotent across repeat `up`).
    ORIG_WORKDIR="$ROOT"
    ORIG_EXEC=""
    if load_state_file && [[ -n "${ORIG_EXEC:-}" ]]; then
        log "Preserving previously saved rollback service configuration"
    else
        capture_original_service_state
    fi

    CREATED_MAIN=""
    CREATED_SIDE=""
    CREATED_BOTTOM=""
    PEN_REBOUND=0

    # Safety rollback trap if anything fails mid-`up` (skipped during --dry-run).
    if (( ! DRY_RUN )); then
        trap 'echo "[schorl-cockpit] ERROR during up -> restoring physical monitor safely" >&2; cmd_restore_physical || true' ERR
    fi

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
        create_headless_output "$MAIN_VIRTUAL_NAME"
        CREATED_MAIN="$CREATED_OUTPUT_NAME"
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
        hypr_mut keyword monitor "${CREATED_MAIN},${MAIN_RES}@${MAIN_HZ},${anchor_x}x${anchor_y},${MAIN_SCALE}"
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
        create_headless_output "$SIDE_NAME"
        CREATED_SIDE="$CREATED_OUTPUT_NAME"
        side_panel_output="$CREATED_SIDE"
        hypr_mut keyword monitor "${CREATED_SIDE},${SIDE_RES}@${SIDE_HZ},${side_x}x${side_y},${SIDE_SCALE}"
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
        create_headless_output "$BOTTOM_NAME"
        CREATED_BOTTOM="$CREATED_OUTPUT_NAME"
        bottom_panel_output="$CREATED_BOTTOM"
        hypr_mut keyword monitor "${CREATED_BOTTOM},${BOTTOM_RES}@${BOTTOM_HZ},${bottom_x}x${bottom_y},${BOTTOM_SCALE}"
    fi

    log "Cockpit outputs: main=${center_output}(${anchor_lw}x${anchor_lh}@${anchor_x}x${anchor_y}), side=${side_panel_output}, bottom=${bottom_panel_output}"

    # Persist state BEFORE disabling physical monitor so crash recovery always has full metadata!
    save_state_file

    if (( HIDE_PHYSICAL )); then
        evacuate_output_to "$MAIN_OUTPUT" "$CREATED_MAIN"
        rebind_touchdeck_pen_if_present "$CREATED_MAIN"
        PEN_REBOUND=1
        save_state_file
        if [[ "$HIDE_METHOD" == "dpms" ]]; then
            log "Turning off physical monitor DPMS (ONLY $MAIN_OUTPUT): $MAIN_OUTPUT"
            hypr_mut dispatch dpms off "$MAIN_OUTPUT"
        else
            log "Disabling physical monitor scanout (ONLY $MAIN_OUTPUT; 4K auto-restored on exit/disconnect): $MAIN_OUTPUT"
            hypr_mut keyword monitor "${MAIN_OUTPUT},disable"
        fi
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
    if (( DISCONNECT_RESTORE_SECS > 0 )) && (( HIDE_PHYSICAL )); then
        panel_args+=(
            --on-disconnect-cmd "$SCRIPT_PATH restore-physical"
            --disconnect-restore-secs "$DISCONNECT_RESTORE_SECS"
        )
    fi

    log "Switching ${UNIT_NAME}.service to multi-panel cockpit mode (${BIND_ADDR}, encoder=${ENCODER})"
    sys_mut "$SYSTEMCTL_BIN" --user stop "${UNIT_NAME}.service" || true
    sys_mut "$SYSTEMCTL_BIN" --user reset-failed "${UNIT_NAME}.service" || true

    local run_props=(
        --user
        --unit="$UNIT_NAME"
        --description="Schorl Quest 3 Multi-Panel VR Cockpit (${SIDE_POS}, main=${MAIN_RES})"
        --working-directory="$ROOT"
        --property="Restart=on-failure"
        --property="RestartSec=2s"
        --property="ExecStopPost=$SCRIPT_PATH restore-physical"
        --setenv="WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-1}"
        --setenv="XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
        --setenv="HYPRLAND_INSTANCE_SIGNATURE=${HYPRLAND_INSTANCE_SIGNATURE:-}"
        --setenv="SCHORL_FFMPEG=$FFMPEG_BIN"
    )
    sys_mut "$SYSTEMD_RUN_BIN" "${run_props[@]}" \
        "$NIX_BIN" develop "$ROOT" --command "$HOST_BIN" "${panel_args[@]}"

    if (( ! DRY_RUN )); then
        trap - ERR
    fi
    log "Cockpit UP complete (panels: ${center_output}, ${side_panel_output}, ${bottom_panel_output}; Quest 3 reconnects automatically in <750ms)."
}

cmd_down() {
    local orig_workdir="$ROOT"
    local orig_exec=""
    local main_out="$MAIN_OUTPUT"

    if load_state_file; then
        orig_workdir="${ORIG_WORKDIR:-$orig_workdir}"
        orig_exec="${ORIG_EXEC:-}"
        main_out="${MAIN_OUTPUT:-$main_out}"
    fi

    # 1. Stop multi-panel service first (disarms cockpit stream).
    sys_mut "$SYSTEMCTL_BIN" --user stop "${UNIT_NAME}.service" || true
    sys_mut "$SYSTEMCTL_BIN" --user reset-failed "${UNIT_NAME}.service" || true

    # 2. Restore physical 4K monitor, evacuate workspaces, and remove virtual outputs.
    cmd_restore_physical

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

    log "Restoring single-panel 4K mirror service on $main_out"
    sys_mut "$SYSTEMD_RUN_BIN" \
        --user \
        --unit="$UNIT_NAME" \
        --description="Schorl Quest 3 Pure-Black Hyprland Mirror" \
        --working-directory="$orig_workdir" \
        --property="Restart=on-failure" \
        --property="RestartSec=2s" \
        --setenv="WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-1}" \
        --setenv="XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
        --setenv="SCHORL_FFMPEG=$FFMPEG_BIN" \
        "${restore_cmd[@]}"

    if (( ! DRY_RUN )); then
        rm -f "$STATE_FILE"
    fi
    log "Cockpit DOWN complete (physical ${main_out} 4K restored and single-panel mirror active)."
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

    ensure_hypr_sig
    case "$subcmd" in
        up) cmd_up ;;
        down) cmd_down ;;
        restore-physical) cmd_restore_physical ;;
        status) cmd_status ;;
        -h|--help) usage ;;
        *) die "unknown subcommand '$subcmd' (use up|down|restore-physical|status)" ;;
    esac
}

main "$@"

#!/usr/bin/env bash
set -euo pipefail

# Offline unit & mock integration test suite for scripts/schorl-cockpit.sh.
# Never touches real Hyprland, real systemd, or real hardware.

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="$ROOT/scripts/schorl-cockpit.sh"
TMPDIR_ROOT="$(mktemp -d -t schorl-cockpit-test.XXXXXX)"
trap 'rm -rf "$TMPDIR_ROOT"' EXIT

assert_contains() {
    local haystack="$1"
    local needle="$2"
    local msg="${3:-expected output to contain '$needle'}"
    if [[ "$haystack" != *"$needle"* ]]; then
        echo "FAIL: $msg" >&2
        echo "--- actual ---" >&2
        echo "$haystack" >&2
        exit 1
    fi
}

assert_not_contains() {
    local haystack="$1"
    local needle="$2"
    local msg="${3:-expected output NOT to contain '$needle'}"
    if [[ "$haystack" == *"$needle"* ]]; then
        echo "FAIL: $msg" >&2
        echo "--- actual ---" >&2
        echo "$haystack" >&2
        exit 1
    fi
}

make_mock_env() {
    local case_dir="$TMPDIR_ROOT/$1"
    local fallback_headless="${2:-0}"
    mkdir -p "$case_dir/bin" "$case_dir/state"

    cat >"$case_dir/monitors.json" <<'JSON'
[
  {
    "id": 0,
    "name": "HDMI-A-1",
    "width": 3840,
    "height": 2160,
    "refreshRate": 120.0,
    "x": 0,
    "y": 0,
    "scale": 1.25,
    "transform": 0,
    "disabled": false,
    "dpmsStatus": true,
    "activeWorkspace": {"id": 1, "name": "1"}
  }
]
JSON
    cat >"$case_dir/workspaces.json" <<'JSON'
[
  {"id": 1, "name": "1", "monitor": "HDMI-A-1", "monitorID": 0, "windows": 2},
  {"id": 3, "name": "3", "monitor": "HDMI-A-1", "monitorID": 0, "windows": 1}
]
JSON
    cat >"$case_dir/clients.json" <<'JSON'
[]
JSON
    cat >"$case_dir/devices.json" <<'JSON'
{"tablets": [{"address": "0x1", "name": "touchdeck-usb-pen"}]}
JSON
    : >"$case_dir/hypr.log"
    : >"$case_dir/sys.log"
    echo "1" >"$case_dir/next_headless"

    cat >"$case_dir/bin/hyprctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CASE_DIR="$case_dir"
FALLBACK_HEADLESS="$fallback_headless"
printf 'hyprctl %s\n' "\$*" >>"\$CASE_DIR/hypr.log"

case "\$*" in
    "-j monitors"|"-j monitors all")
        cat "\$CASE_DIR/monitors.json"
        ;;
    "-j workspaces")
        cat "\$CASE_DIR/workspaces.json"
        ;;
    "-j clients")
        cat "\$CASE_DIR/clients.json"
        ;;
    "-j devices")
        cat "\$CASE_DIR/devices.json"
        ;;
    "eval return true")
        echo "ok"
        ;;
    eval*)
        echo "ok"
        ;;
    "output create headless"*)
        wanted="\${4:-}"
        if [[ "\$FALLBACK_HEADLESS" == "1" || -z "\$wanted" ]]; then
            n="\$(cat "\$CASE_DIR/next_headless")"
            echo \$((n + 1)) >"\$CASE_DIR/next_headless"
            actual="HEADLESS-\$n"
        else
            actual="\$wanted"
        fi
        tmp="\$(mktemp)"
        jq --arg n "\$actual" '. + [{
            id: (. | length),
            name: \$n,
            width: 1920,
            height: 1080,
            refreshRate: 60.0,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
            disabled: false,
            dpmsStatus: true,
            activeWorkspace: {id: (10 + (. | length)), name: ((10 + (. | length)) | tostring)}
        }]' "\$CASE_DIR/monitors.json" >"\$tmp"
        mv "\$tmp" "\$CASE_DIR/monitors.json"
        # Simulate a workspace placed on the new output
        wtmp="\$(mktemp)"
        jq --arg n "\$actual" '. + [{id: (10 + (. | length)), name: "v", monitor: \$n, monitorID: 9, windows: 1}]' "\$CASE_DIR/workspaces.json" >"\$wtmp"
        mv "\$wtmp" "\$CASE_DIR/workspaces.json"
        echo "ok"
        ;;
    "output remove "*)
        target="\${3}"
        tmp="\$(mktemp)"
        jq --arg n "\$target" 'map(select(.name != \$n))' "\$CASE_DIR/monitors.json" >"\$tmp"
        mv "\$tmp" "\$CASE_DIR/monitors.json"
        echo "ok"
        ;;
    "keyword monitor "*)
        spec="\${3}"
        mon="\${spec%%,*}"
        rest="\${spec#*,}"
        tmp="\$(mktemp)"
        if [[ "\$rest" == "disable" ]]; then
            jq --arg n "\$mon" 'map(if .name == \$n then .disabled = true else . end)' "\$CASE_DIR/monitors.json" >"\$tmp"
        else
            jq --arg n "\$mon" 'map(if .name == \$n then .disabled = false | .dpmsStatus = true else . end)' "\$CASE_DIR/monitors.json" >"\$tmp"
        fi
        mv "\$tmp" "\$CASE_DIR/monitors.json"
        echo "ok"
        ;;
    "dispatch moveworkspacetomonitor "*)
        arg="\${3}"
        ws="\${arg%% *}"
        dst="\${arg#* }"
        wtmp="\$(mktemp)"
        jq --argjson id "\$ws" --arg dst "\$dst" 'map(if .id == \$id then .monitor = \$dst else . end)' "\$CASE_DIR/workspaces.json" >"\$wtmp"
        mv "\$wtmp" "\$CASE_DIR/workspaces.json"
        echo "ok"
        ;;
    "dispatch dpms "*)
        echo "ok"
        ;;
    *)
        echo "ok"
        ;;
esac
EOF
    chmod +x "$case_dir/bin/hyprctl"

    cat >"$case_dir/bin/systemctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CASE_DIR="$case_dir"
printf 'systemctl %s\n' "\$*" >>"\$CASE_DIR/sys.log"
if [[ "\$*" == *"cat "* ]]; then
    echo 'ExecStart="/run/current-system/sw/bin/nix" "develop" "/orig/repo" "--command" "/orig/bin/schorl-native" "--bind" "127.0.0.1:27189" "--mirror-output" "HDMI-A-1"'
elif [[ "\$*" == *"--property=WorkingDirectory "* ]]; then
    echo "/orig/repo"
else
    echo "ActiveState=active"
fi
EOF
    chmod +x "$case_dir/bin/systemctl"

    cat >"$case_dir/bin/systemd-run" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CASE_DIR="$case_dir"
printf 'systemd-run %s\n' "\$*" >>"\$CASE_DIR/sys.log"
EOF
    chmod +x "$case_dir/bin/systemd-run"

    echo "$case_dir"
}

run_cockpit() {
    local case_dir="$1"
    shift
    HYPRLAND_INSTANCE_SIGNATURE="mock-sig" \
    SCHORL_HYPRCTL="$case_dir/bin/hyprctl" \
    SCHORL_SYSTEMCTL="$case_dir/bin/systemctl" \
    SCHORL_SYSTEMD_RUN="$case_dir/bin/systemd-run" \
    SCHORL_STATE_DIR="$case_dir/state" \
    "$SCRIPT" "$@"
}

echo "[1/10] Syntax check (bash -n)"
bash -n "$SCRIPT"

echo "[2/10] Dry-run check: up right (keeps physical HDMI-A-1, exact HiDPI logical coords 3072x324 & 576x1728)"
c1="$(make_mock_env case1_dry)"
out1="$(run_cockpit "$c1" up --side right --dry-run)"
assert_contains "$out1" "SCHORL-SIDE,1920x1080@60,3072x324,1.0" "right side logical x=3072 y=324"
assert_contains "$out1" "SCHORL-BOTTOM,1920x720@60,576x1728,1.0" "bottom logical x=576 y=1728"
assert_contains "$out1" "--bind 0.0.0.0:27189" "Wi-Fi+USB wildcard bind"
assert_contains "$out1" "--encoder auto" "auto VAAPI encoder"
assert_not_contains "$(cat "$c1/hypr.log")" "output create" "dry-run must never mutate hyprctl"
assert_not_contains "$(cat "$c1/sys.log")" "systemd-run" "dry-run must never mutate systemd"

echo "[3/10] Live mock: up --side left + down rollback (evacuates workspaces & restores single 4K mirror)"
c2="$(make_mock_env case2_left)"
run_cockpit "$c2" up --side left >/dev/null
hlog2="$(cat "$c2/hypr.log")"
slog2="$(cat "$c2/sys.log")"
assert_contains "$hlog2" "keyword monitor SCHORL-SIDE,1920x1080@60,-1920x324,1.0" "left side at x=-1920"
assert_contains "$hlog2" "keyword monitor SCHORL-BOTTOM,1920x720@60,576x1728,1.0" "bottom at 576x1728"
assert_not_contains "$hlog2" "HDMI-A-1,disable" "standard mode must never disable HDMI-A-1"
assert_contains "$slog2" "ExecStopPost=$SCRIPT restore-physical" "ExecStopPost restore guard installed"

run_cockpit "$c2" down >/dev/null
hlog2_after="$(cat "$c2/hypr.log")"
slog2_after="$(cat "$c2/sys.log")"
assert_contains "$hlog2_after" "dispatch moveworkspacetomonitor" "workspaces evacuated on down"
assert_contains "$hlog2_after" "output remove SCHORL-SIDE" "side virtual output removed"
assert_contains "$hlog2_after" "output remove SCHORL-BOTTOM" "bottom virtual output removed"
assert_contains "$slog2_after" "/orig/bin/schorl-native --bind 127.0.0.1:27189 --mirror-output HDMI-A-1" "original single 4K service restored"

echo "[4/10] Live mock: up --hide-physical (2K virtual SCHORL-MAIN, safe ordering) + restore-physical auto-recovery"
c3="$(make_mock_env case3_hide)"
run_cockpit "$c3" up --hide-physical --side right >/dev/null
hlog3="$(cat "$c3/hypr.log")"
slog3="$(cat "$c3/sys.log")"
assert_contains "$hlog3" "output create headless SCHORL-MAIN" "2K virtual main created"
assert_contains "$hlog3" "keyword monitor SCHORL-MAIN,2560x1440@90,0x0,1.0" "2K virtual main at 0x0"
assert_contains "$hlog3" "keyword monitor SCHORL-SIDE,1920x1080@60,2560x180,1.0" "side seamlessly right of 2560x1440"
assert_contains "$hlog3" "keyword monitor SCHORL-BOTTOM,1920x720@60,320x1440,1.0" "bottom seamlessly below 2560x1440"
assert_contains "$hlog3" "keyword monitor HDMI-A-1,disable" "physical HDMI-A-1 disabled after SCHORL-MAIN ready"
assert_contains "$hlog3" "output='SCHORL-MAIN'" "touchdeck pen mapped to SCHORL-MAIN while physical hidden"
assert_contains "$slog3" "--on-disconnect-cmd $SCRIPT restore-physical" "Quest disconnect auto-restore armed"

# Verify ordering: SCHORL-MAIN created BEFORE HDMI-A-1 disabled
line_create="$(grep -n "output create headless SCHORL-MAIN" "$c3/hypr.log" | head -n1 | cut -d: -f1)"
line_disable="$(grep -n "keyword monitor HDMI-A-1,disable" "$c3/hypr.log" | head -n1 | cut -d: -f1)"
(( line_create < line_disable )) || { echo "FAIL: SCHORL-MAIN must be created before disabling HDMI-A-1" >&2; exit 1; }

# Simulate crash / Quest disconnect triggering `restore-physical` directly
run_cockpit "$c3" restore-physical >/dev/null
hlog3_rest="$(cat "$c3/hypr.log")"
assert_contains "$hlog3_rest" "keyword monitor HDMI-A-1,3840x2160@120,0x0,1.25" "physical HDMI-A-1 restored to exact 4K@120 scale 1.25"
assert_contains "$hlog3_rest" "dispatch dpms on HDMI-A-1" "physical DPMS turned back on"
assert_contains "$hlog3_rest" "output='HDMI-A-1'" "touchdeck pen restored to HDMI-A-1"
assert_contains "$hlog3_rest" "output remove SCHORL-MAIN" "SCHORL-MAIN cleaned up"
# Verify physical restored BEFORE removing SCHORL-MAIN
line_restore="$(grep -n "keyword monitor HDMI-A-1,3840x2160@120,0x0,1.25" "$c3/hypr.log" | head -n1 | cut -d: -f1)"
line_rm_main="$(grep -n "output remove SCHORL-MAIN" "$c3/hypr.log" | head -n1 | cut -d: -f1)"
(( line_restore < line_rm_main )) || { echo "FAIL: HDMI-A-1 must be restored before removing SCHORL-MAIN" >&2; exit 1; }

# Idempotent second call succeeds quietly
run_cockpit "$c3" restore-physical >/dev/null

echo "[5/10] Fallback auto-named HEADLESS-N detection"
c4="$(make_mock_env case4_fallback 1)"
run_cockpit "$c4" up --side right >/dev/null
assert_contains "$(cat "$c4/hypr.log")" "keyword monitor HEADLESS-1,1920x1080@60,3072x324,1.0" "detected HEADLESS-1"
assert_contains "$(cat "$c4/hypr.log")" "keyword monitor HEADLESS-2,1920x720@60,576x1728,1.0" "detected HEADLESS-2"
run_cockpit "$c4" down >/dev/null
assert_contains "$(cat "$c4/hypr.log")" "output remove HEADLESS-1" "removed HEADLESS-1"
assert_contains "$(cat "$c4/hypr.log")" "output remove HEADLESS-2" "removed HEADLESS-2"

echo "[6/10] Status command smoke test"
status_out="$(run_cockpit "$c4" status)"
assert_contains "$status_out" "HDMI-A-1: 3840x2160@120Hz" "status reports physical 4K"

echo "[7/10] Able-to-fail invalid arguments rejected cleanly"
if run_cockpit "$c4" up --side bogus --dry-run >/dev/null 2>&1; then
    echo "FAIL: invalid --side should have failed" >&2
    exit 1
fi
if run_cockpit "$c4" up --side-res notares --dry-run >/dev/null 2>&1; then
    echo "FAIL: invalid --side-res should have failed" >&2
    exit 1
fi
if run_cockpit "$c4" up --main-output DOES-NOT-EXIST --dry-run >/dev/null 2>&1; then
    echo "FAIL: missing primary output should have failed" >&2
    exit 1
fi

echo "[8/10] Default DP-1 projector unification: auto-uses connected DP-1 as right panel, never creates SCHORL-SIDE, never hides/removes DP-1"
c5="$(make_mock_env case5_dp1_auto_right)"
tmp_m="$(mktemp)"
jq '. + [{
    id: 1,
    name: "DP-1",
    width: 1920,
    height: 1080,
    refreshRate: 60.0,
    x: 3072,
    y: 0,
    scale: 1.0,
    transform: 0,
    disabled: false,
    dpmsStatus: true,
    activeWorkspace: {id: 5, name: "5"}
}]' "$c5/monitors.json" >"$tmp_m"
mv "$tmp_m" "$c5/monitors.json"
tmp_w="$(mktemp)"
jq '. + [{id: 5, name: "5", monitor: "DP-1", monitorID: 1, windows: 1}]' "$c5/workspaces.json" >"$tmp_w"
mv "$tmp_w" "$c5/workspaces.json"

run_cockpit "$c5" up --hide-physical --side right >/dev/null
hlog5="$(cat "$c5/hypr.log")"
slog5="$(cat "$c5/sys.log")"
assert_not_contains "$hlog5" "output create headless SCHORL-SIDE" "must NOT create virtual SCHORL-SIDE when DP-1 is connected"
assert_contains "$hlog5" "keyword monitor SCHORL-MAIN,2560x1440@90,512x0,1.0" "SCHORL-MAIN snapped flush against untouched DP-1 left edge (512+2560=3072)"
assert_contains "$hlog5" "keyword monitor SCHORL-BOTTOM,1920x720@60,832x1440,1.0" "SCHORL-BOTTOM centered seamlessly below SCHORL-MAIN"
assert_contains "$slog5" "--mirror-panel DP-1:right" "must auto-bind connected DP-1 as right panel"
assert_contains "$hlog5" "keyword monitor HDMI-A-1,disable" "only HDMI-A-1 is disabled"
assert_not_contains "$hlog5" "DP-1,disable" "DP-1 projector MUST NOT be disabled"
assert_not_contains "$hlog5" "dpms off DP-1" "DP-1 projector MUST NOT be turned off"
assert_not_contains "$hlog5" "moveworkspacetomonitor 5 " "DP-1 workspace 5 MUST NOT be evacuated"

run_cockpit "$c5" restore-physical >/dev/null
hlog5_after="$(cat "$c5/hypr.log")"
assert_not_contains "$hlog5_after" "output remove DP-1" "DP-1 projector MUST NEVER be removed"
assert_not_contains "$hlog5_after" "moveworkspacetomonitor 5 " "DP-1 workspace 5 remains untouched after restore"

echo "[9/10] Virtual side forced (--side-output virtual) shifts cleanly around connected DP-1 projector"
c6="$(make_mock_env case6_dp1_virtual_avoid)"
tmp_m="$(mktemp)"
jq '. + [{
    id: 1,
    name: "DP-1",
    width: 1920,
    height: 1080,
    refreshRate: 60.0,
    x: 3072,
    y: 0,
    scale: 1.0,
    transform: 0,
    disabled: false,
    dpmsStatus: true,
    activeWorkspace: {id: 5, name: "5"}
}]' "$c6/monitors.json" >"$tmp_m"
mv "$tmp_m" "$c6/monitors.json"

run_cockpit "$c6" up --hide-physical --side right --side-output virtual >/dev/null
hlog6="$(cat "$c6/hypr.log")"
# DP-1 occupies x=[3072..4992), y=[0..1080); virtual SCHORL-SIDE must shift cleanly past DP-1 to x=4992!
assert_contains "$hlog6" "keyword monitor SCHORL-SIDE,1920x1080@60,4992x180,1.0" "virtual side shifted past DP-1 projector"
assert_not_contains "$hlog6" "DP-1,disable" "DP-1 never disabled"
run_cockpit "$c6" down >/dev/null
assert_not_contains "$(cat "$c6/hypr.log")" "output remove DP-1" "DP-1 never removed on down"
assert_contains "$(cat "$c6/hypr.log")" "output remove SCHORL-SIDE" "virtual side removed on down"

echo "[10/10] Explicit --side-output DP-2 override directly mirrors DP-2 without creating/removing virtual side"
c7="$(make_mock_env case7_dp2_explicit)"
tmp_m="$(mktemp)"
jq '. + [{
    id: 2,
    name: "DP-2",
    width: 1920,
    height: 1080,
    refreshRate: 60.0,
    x: 3072,
    y: 0,
    scale: 1.0,
    transform: 0,
    disabled: false,
    dpmsStatus: true,
    activeWorkspace: {id: 6, name: "6"}
}]' "$c7/monitors.json" >"$tmp_m"
mv "$tmp_m" "$c7/monitors.json"

run_cockpit "$c7" up --side-output DP-2 --side right >/dev/null
assert_not_contains "$(cat "$c7/hypr.log")" "output create headless SCHORL-SIDE" "no virtual side created when --side-output DP-2 used"
assert_contains "$(cat "$c7/sys.log")" "--mirror-panel DP-2:right" "DP-2 passed directly to schorl-native"
run_cockpit "$c7" down >/dev/null
assert_not_contains "$(cat "$c7/hypr.log")" "output remove DP-2" "DP-2 never removed on down"

echo "ALL 10 SCHORL-COCKPIT SCRIPT TESTS PASSED!"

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
    mkdir -p "$case_dir/bin" "$case_dir/state" "$case_dir/claims"

    cat >"$case_dir/monitors.json" <<'JSON'
[
  {
    "id": 0,
    "name": "HDMI-A-1",
    "lifetime": "physical-original",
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
    : >"$case_dir/events.log"
    echo "1" >"$case_dir/next_headless"

    cat >"$case_dir/bin/hyprctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CASE_DIR="$case_dir"
FALLBACK_HEADLESS="$fallback_headless"
printf 'hyprctl %s\n' "\$*" | sed -E 's/(SCHORL-(MAIN|SIDE|BOTTOM))-[A-Za-z0-9]{16}/\1/g' >>"\$CASE_DIR/hypr.log"
printf 'hyprctl %s\n' "\$*" >>"\$CASE_DIR/events.log"

case "\$*" in
    "-j instances")
        echo '[{"instance":"mock-sig","wl_socket":"wayland-guard"}]'
        ;;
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
        if [[ "\$FALLBACK_HEADLESS" == "1" && -n "\$wanted" ]]; then
            echo "unsupported output name"
            exit 0
        fi
        n="\$(cat "\$CASE_DIR/next_headless")"
        echo \$((n + 1)) >"\$CASE_DIR/next_headless"
        if [[ "\$FALLBACK_HEADLESS" == "1" || -z "\$wanted" ]]; then
            actual="HEADLESS-\$n"
        else
            actual="\$wanted"
        fi
        tmp="\$(mktemp)"
        jq --arg n "\$actual" --arg lifetime "headless-\$n" '. + [{
            id: (. | length),
            name: \$n,
            lifetime: \$lifetime,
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
        if [[ -e "\$CASE_DIR/remove-without-effect" ]]; then echo "ok"; exit 0; fi
        tmp="\$(mktemp)"
        jq --arg n "\$target" 'map(select(.name != \$n))' "\$CASE_DIR/monitors.json" >"\$tmp"
        mv "\$tmp" "\$CASE_DIR/monitors.json"
        echo "ok"
        ;;
    "keyword monitor "*)
        spec="\${3}"
        mon="\${spec%%,*}"
        rest="\${spec#*,}"
        if [[ "\$mon" == "HDMI-A-1" && "\$rest" == 3840x2160@* ]]; then
            [[ ! -e "\$CASE_DIR/reject-4k" ]] || exit 1
            if [[ -e "\$CASE_DIR/reject-next-4k" ]]; then
                rm "\$CASE_DIR/reject-next-4k"
                exit 1
            fi
            if [[ -e "\$CASE_DIR/unconfirmed-4k" ]]; then
                echo "ok"
                exit 0
            fi
        fi
        tmp="\$(mktemp)"
        if [[ "\$rest" == "disable" ]]; then
            jq --arg n "\$mon" 'map(if .name == \$n then .disabled = true else . end)' "\$CASE_DIR/monitors.json" >"\$tmp"
        else
            mode="\${rest%%@*}"
            jq --arg n "\$mon" --argjson w "\${mode%x*}" --argjson h "\${mode#*x}" \
                'map(if .name == \$n then .disabled = false | .width = \$w | .height = \$h else . end)' \
                "\$CASE_DIR/monitors.json" >"\$tmp"
        fi
        mv "\$tmp" "\$CASE_DIR/monitors.json"
        echo "ok"
        ;;
    "dispatch moveworkspacetomonitor "*)
        if [[ -e "\$CASE_DIR/move-without-effect" ]]; then echo "ok"; exit 0; fi
        if [[ -e "\$CASE_DIR/move-rejected" ]]; then echo "invalid dispatcher target"; exit 0; fi
        arg="\${3}"
        ws="\${arg%% *}"
        dst="\${arg#* }"
        wtmp="\$(mktemp)"
        jq --argjson id "\$ws" --arg dst "\$dst" 'map(if .id == \$id then .monitor = \$dst else . end)' "\$CASE_DIR/workspaces.json" >"\$wtmp"
        mv "\$wtmp" "\$CASE_DIR/workspaces.json"
        echo "ok"
        ;;
    "dispatch dpms "*)
        if [[ "\$*" == "dispatch dpms on HDMI-A-1" && -e "\$CASE_DIR/unconfirmed-4k" ]]; then
            echo "ok"
            exit 0
        fi
        tmp="\$(mktemp)"
        jq --arg n "\${4}" --arg power "\${3}" \
            'map(if .name == \$n then .dpmsStatus = (\$power == "on") else . end)' \
            "\$CASE_DIR/monitors.json" >"\$tmp"
        mv "\$tmp" "\$CASE_DIR/monitors.json"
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
printf 'systemctl %s\n' "\$*" >>"\$CASE_DIR/events.log"
if [[ "\$*" == *" stop schorl-guard."* ]]; then
    rm -f "\$CASE_DIR/guard-alive"
    exit 0
fi
if [[ "\$*" == *" stop "* && -f "\$CASE_DIR/stop-post" && -f "\$CASE_DIR/invocation" ]]; then
    INVOCATION_ID="\$(cat "\$CASE_DIR/invocation")" "$SCRIPT" schedule-restore >/dev/null
    printf 'stop-post finished\n' >>"\$CASE_DIR/events.log"
fi
if [[ "\$*" == *"cat "* ]]; then
    echo 'ExecStart="/run/current-system/sw/bin/nix" "develop" "/orig/repo" "--command" "/orig/bin/schorl-native" "--bind" "127.0.0.1:27189" "--mirror-output" "HDMI-A-1"'
elif [[ "\$*" == *"--property=WorkingDirectory "* ]]; then
    echo "/orig/repo"
elif [[ "\$*" == *"--property=InvocationID "* ]]; then
    cat "\$CASE_DIR/invocation"
elif [[ "\$*" == *"--property=MainPID "* ]]; then
    echo 4242
elif [[ "\$*" == *"--property=ActiveState "* ]]; then
    if [[ -f "\$CASE_DIR/stopping" ]]; then echo deactivating; else echo active; fi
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
if [[ "\$*" == *"--output-guard"* ]]; then
    touch "\$CASE_DIR/guard-alive"
elif [[ "\$*" == *"--check-lan-config"* ]]; then
    [[ ! -e "\$CASE_DIR/bad-tls" ]]
elif [[ "\$*" == *"--no-block"* && "\$*" == *"restore-session"* ]]; then
    printf '%s\n' "\${!#}" >>"\$CASE_DIR/deferred"
elif [[ "\$*" == *"Type=notify"* ]]; then
    [[ ! -e "\$CASE_DIR/not-ready" ]] || exit 1
    if [[ -p "\$CASE_DIR/start-entered" ]]; then
        printf 'entered\n' >"\$CASE_DIR/start-entered"
        read -r release <"\$CASE_DIR/start-release"
    fi
    n=0
    [[ ! -f "\$CASE_DIR/invocation-count" ]] || read -r n <"\$CASE_DIR/invocation-count"
    printf '%d\n' "\$((n + 1))" >"\$CASE_DIR/invocation-count"
    printf '%032x\n' "\$((n + 1))" >"\$CASE_DIR/invocation"
fi
EOF
    chmod +x "$case_dir/bin/systemd-run"

    cat >"$case_dir/bin/host" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case_dir="$(cd -- "$(dirname -- "$0")/.." && pwd)"
[[ "$1" == --ctl-sock && "$3" == --ctl && -e "$case_dir/guard-alive" ]] || exit 1
epoch=eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee
if [[ -e "$case_dir/guard-disconnected" ]]; then
    echo unknown
    exit 0
fi
read -r command requested name <<<"$4"
if [[ "$command" == hello ]]; then
    echo "$epoch"
    exit 0
fi
[[ "$requested" == "$epoch" && "$name" =~ ^[A-Za-z0-9_.-]+$ ]] || exit 1
current="$(jq -r --arg n "$name" '.[] | select(.name == $n) | .lifetime' "$case_dir/monitors.json")"
claim="$case_dir/claims/$name"
case "$command" in
    prepare)
        [[ -z "$current" && ! -f "$claim" ]] || exit 1
        touch "$claim.pending"
        echo prepared
        ;;
    cancel)
        [[ -z "$current" && -f "$claim.pending" ]] || exit 1
        rm "$claim.pending"
        echo canceled
        ;;
    claim-created|claim-physical)
        if [[ ! -f "$claim" && -n "$current" && ( "$command" == claim-physical || -f "$claim.pending" ) ]]; then
            printf '%s\n' "$current" >"$claim"
        fi
        ;&
    check)
        if [[ -f "$case_dir/stop-during-check" && "$name" == "$(<"$case_dir/stop-during-check")" ]]; then
            touch "$case_dir/stopping"
        fi
        if [[ ! -f "$claim" ]]; then echo unknown
        elif [[ -z "$current" ]]; then echo absent
        elif [[ "$(<"$claim")" == "$current" ]]; then echo owned
        else echo changed
        fi
        ;;
    *) exit 1 ;;
esac
EOF
    chmod +x "$case_dir/bin/host"

    cat >"$case_dir/bin/ss" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CASE_DIR="$case_dir"
pid=4242
[[ ! -f "\$CASE_DIR/wrong-listener" ]] || pid=4343
printf 'LISTEN 0 16 127.0.0.1:27189 0.0.0.0:* users:(("mock",pid=%d,fd=4))\n' "\$pid"
EOF
    cat >"$case_dir/bin/sleep" <<'EOF'
#!/usr/bin/env bash
case_dir="$(cd -- "$(dirname -- "$0")/.." && pwd)"
if [[ -f "$case_dir/recover-on-wait.json" ]]; then
    mv "$case_dir/recover-on-wait.json" "$case_dir/monitors.json"
fi
exit 0
EOF
    chmod +x "$case_dir/bin/ss" "$case_dir/bin/sleep"

    echo "$case_dir"
}

run_cockpit() {
    local case_dir="$1"
    shift
    local invocation=""
    [[ ! -f "$case_dir/invocation" ]] || read -r invocation <"$case_dir/invocation"
    invocation="${MOCK_INVOCATION_ID:-$invocation}"
    PATH="$case_dir/bin:$PATH" INVOCATION_ID="$invocation" \
    HYPRLAND_INSTANCE_SIGNATURE="mock-sig" \
    SCHORL_HYPRCTL="$case_dir/bin/hyprctl" \
    SCHORL_SYSTEMCTL="$case_dir/bin/systemctl" \
    SCHORL_SYSTEMD_RUN="$case_dir/bin/systemd-run" \
    SCHORL_SS="$case_dir/bin/ss" \
    SCHORL_BIN="$case_dir/bin/host" \
    SCHORL_STATE_DIR="$case_dir/state" \
    "$SCRIPT" "$@"
}

retire_mock_virtuals() {
    local case_dir="$1" namespace
    namespace="$(sed -n 's/^OUTPUT_NAMESPACE=//p' "$case_dir/state/state.env")"
    [[ "$namespace" =~ ^[A-Za-z0-9]{16}$ ]]
    jq --arg suffix "-$namespace" 'map(select(.name | endswith($suffix) | not))' \
        "$case_dir/monitors.json" >"$case_dir/after-retire.json"
    mv "$case_dir/after-retire.json" "$case_dir/monitors.json"
}

echo "[1/10] Syntax check (bash -n)"
bash -n "$SCRIPT"

echo "[2/10] Dry-run check: up right (keeps physical HDMI-A-1, exact HiDPI logical coords 3072x324 & 576x1728)"
c1="$(make_mock_env case1_dry)"
out1="$(run_cockpit "$c1" up --side right --dry-run | sed 's/-preview//g')"
assert_contains "$out1" "SCHORL-SIDE,1920x1080@60,3072x324,1.0" "right side logical x=3072 y=324"
assert_contains "$out1" "SCHORL-BOTTOM,1920x720@60,576x1728,1.0" "bottom logical x=576 y=1728"
assert_contains "$out1" "--bind 127.0.0.1:27189" "USB loopback by default"
lan_cmd="$(run_cockpit "$c1" up --dry-run --bind 192.0.2.10:27189 --lan-interface enp4s0)"
assert_contains "$lan_cmd" "--bind 192.0.2.10:27189" "explicit LAN bind address"
assert_contains "$lan_cmd" "--lan-interface enp4s0" "designated interface reaches schorl-native"
if run_cockpit "$c1" up --dry-run --bind 0.0.0.0:27189 >/dev/null 2>&1; then
    echo "FAIL: unauthenticated wildcard bind accepted" >&2
    exit 1
fi
assert_contains "$out1" "--encoder auto" "auto VAAPI encoder"
assert_not_contains "$(cat "$c1/hypr.log")" "output create" "dry-run must never mutate hyprctl"
assert_not_contains "$(cat "$c1/sys.log")" "systemd-run" "dry-run must never mutate systemd"

echo "[3] Left layout, retained outputs, and rollback after external cleanup is confirmed"
c2="$(make_mock_env case2_left)"
run_cockpit "$c2" up --side left >/dev/null
hlog2="$(cat "$c2/hypr.log")"
slog2="$(cat "$c2/sys.log")"
assert_contains "$hlog2" "keyword monitor SCHORL-SIDE,1920x1080@60,-1920x324,1.0" "left side at x=-1920"
assert_contains "$hlog2" "keyword monitor SCHORL-BOTTOM,1920x720@60,576x1728,1.0" "bottom at 576x1728"
assert_not_contains "$hlog2" "dpms off HDMI-A-1" "standard mode keeps the physical display on"
assert_contains "$slog2" "ExecStopPost=$SCRIPT schedule-restore" "ExecStopPost schedules restoration outside its stop job"

if run_cockpit "$c2" down >"$c2/held" 2>&1; then
    echo 'FAIL: output removal without an ownership comparison was accepted' >&2
    exit 1
fi
assert_contains "$(<"$c2/held")" 'Cannot confirm safe removal' 'rollback is held before stopping the service'
[[ "$(<"$c2/sys.log")" == "$slog2" ]]
cmp "$c2/claims/HDMI-A-1" <(printf 'physical-original\n')
retire_mock_virtuals "$c2"
run_cockpit "$c2" down >/dev/null
hlog2_after="$(cat "$c2/hypr.log")"
slog2_after="$(cat "$c2/sys.log")"
assert_not_contains "$hlog2_after" 'output remove' 'cockpit never removes by name'
assert_contains "$slog2_after" "/orig/bin/schorl-native --bind 127.0.0.1:27189 --mirror-output HDMI-A-1" "original single 4K service restored"

echo "[4] Unrevocable DPMS off is rejected before service or display changes"
c3="$(make_mock_env case3_hide)"
if run_cockpit "$c3" up --hide-physical >"$c3/rejected" 2>&1; then
    echo 'FAIL: physical hiding was started' >&2
    exit 1
fi
assert_contains "$(<"$c3/rejected")" 'pending DPMS off cannot be revoked' 'physical hiding is unavailable'
[[ ! -s "$c3/sys.log" && ! -s "$c3/hypr.log" && ! -e "$c3/state/state.env" ]]
layout="$(run_cockpit "$c3" up --hide-physical --dry-run | sed 's/-preview//g')"
assert_contains "$layout" 'SCHORL-MAIN,2560x1440@90,0x0,1.0' 'hidden-screen geometry remains a dry-run preview'

echo "[5/10] Unnamed HEADLESS output is never adopted as a fallback"
c4="$(make_mock_env case4_fallback 1)"
"$c4/bin/hyprctl" output create headless >/dev/null
: >"$c4/hypr.log"
if run_cockpit "$c4" up --side right >"$c4/rejected" 2>&1; then
    echo 'FAIL: compositor without named headless support was accepted' >&2
    exit 1
fi
assert_contains "$(<"$c4/rejected")" 'unsupported output name' 'named output rejection is reported'
assert_not_contains "$(<"$c4/hypr.log")" $'output create headless\n' 'unnamed fallback was never requested'
assert_not_contains "$(<"$c4/hypr.log")" 'output remove' 'unowned output was left alone'
assert_contains "$(<"$c4/sys.log")" '/orig/bin/schorl-native --bind 127.0.0.1:27189' 'the prior mirror is restarted after named creation is rejected'
jq -e 'any(.[]; .name == "HEADLESS-1")' "$c4/monitors.json" >/dev/null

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

echo "[8] A connected DP-1 is observed and reused as the right panel"
c5="$(make_mock_env case5_dp1_auto_right)"
tmp_m="$(mktemp)"
jq '. + [{
    id: 1,
    name: "DP-1",
    lifetime: "projector",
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

run_cockpit "$c5" up --side right >/dev/null
run_cockpit "$c5" resume-panels >/dev/null
hlog5="$(cat "$c5/hypr.log")"
slog5="$(cat "$c5/sys.log")"
assert_not_contains "$hlog5" "output create headless SCHORL-SIDE" "must NOT create virtual SCHORL-SIDE when DP-1 is connected"
assert_contains "$hlog5" "keyword monitor SCHORL-BOTTOM,1920x720@60,576x1728,1.0" "bottom is centered below physical main"
assert_contains "$slog5" "--mirror-panel DP-1:right" "must auto-bind connected DP-1 as right panel"
assert_not_contains "$hlog5" "dispatch dpms off HDMI-A-1" "HDMI-A-1 remains on"
assert_not_contains "$hlog5" "dpms off DP-1" "DP-1 projector stays on"
assert_not_contains "$hlog5" "dpms off DP-1" "DP-1 projector MUST NOT be turned off"
assert_not_contains "$hlog5" "moveworkspacetomonitor 5 " "DP-1 workspace 5 MUST NOT be evacuated"

retire_mock_virtuals "$c5"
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

run_cockpit "$c6" up --side right --side-output virtual >/dev/null
hlog6="$(cat "$c6/hypr.log")"
# DP-1 occupies x=[3072..4992), y=[0..1080); virtual SCHORL-SIDE must shift cleanly past DP-1 to x=4992!
assert_contains "$hlog6" "keyword monitor SCHORL-SIDE,1920x1080@60,4992x324,1.0" "virtual side shifted past DP-1 projector"
assert_not_contains "$hlog6" "dpms off DP-1" "DP-1 stays on"
retire_mock_virtuals "$c6"
run_cockpit "$c6" down >/dev/null
assert_not_contains "$(cat "$c6/hypr.log")" "output remove DP-1" "DP-1 never removed on down"
assert_not_contains "$(cat "$c6/hypr.log")" "output remove SCHORL-SIDE" "down only confirms external removal"

echo "[10/10] Explicit --side-output DP-2 override directly mirrors DP-2 without creating/removing virtual side"
c7="$(make_mock_env case7_dp2_explicit)"
tmp_m="$(mktemp)"
jq '. + [{
    id: 2,
    name: "DP-2",
    lifetime: "right-display",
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
retire_mock_virtuals "$c7"
run_cockpit "$c7" down >/dev/null
assert_not_contains "$(cat "$c7/hypr.log")" "output remove DP-2" "DP-2 never removed on down"

echo "[11] Unconfirmed 4K preserves saved state without name-based monitor or power changes"
failure_case="$(make_mock_env unconfirmed_4k)"
run_cockpit "$failure_case" up >/dev/null
jq 'map(if .name == "HDMI-A-1" then .width = 2560 | .dpmsStatus = false else . end)' \
    "$failure_case/monitors.json" >"$failure_case/degraded.json"
mv "$failure_case/degraded.json" "$failure_case/monitors.json"
cp "$failure_case/state/state.env" "$failure_case/before.env"
: >"$failure_case/events.log"
if run_cockpit "$failure_case" restore-physical >"$failure_case/restore.log" 2>&1; then
    echo 'FAIL: unconfirmed 4K was accepted' >&2
    exit 1
fi
assert_contains "$(<"$failure_case/restore.log")" "Retaining virtual outputs" '4K confirmation is required'
if grep -Eq '^hyprctl (keyword|dispatch|output|eval) ' "$failure_case/events.log"; then
    echo 'FAIL: unconfirmed 4K allowed a name-based operation' >&2
    exit 1
fi
cmp "$failure_case/before.env" "$failure_case/state/state.env"

echo "[12] Disconnect parks three panels; reconnect verifies and rearms the same outputs"
c8="$(make_mock_env case8_park_resume)"
run_cockpit "$c8" up --side right >/dev/null
run_cockpit "$c8" resume-panels >/dev/null
run_cockpit "$c8" park-physical >/dev/null
assert_contains "$(<"$c8/state/state.env")" 'PARKED=1' 'parking state recorded'
run_cockpit "$c8" resume-panels >/dev/null
assert_contains "$(<"$c8/state/state.env")" 'PARKED=0' 'reconnect rearmed the cockpit'
jq -e 'any(.[]; .name == "HDMI-A-1" and .width == 3840 and .height == 2160 and .dpmsStatus) and
       ([.[] | select(.name | startswith("SCHORL-"))] | length == 2)' "$c8/monitors.json" >/dev/null
assert_not_contains "$(<"$c8/hypr.log")" 'dispatch dpms off' 'the physical monitor stays on at reconnect'

echo "[13/15] Repeated up waits for the previous ExecStopPost before making new outputs"
touch "$c8/stop-post"
old_namespace="$(sed -n 's/^OUTPUT_NAMESPACE=//p' "$c8/state/state.env")"
: >"$c8/events.log"
retire_mock_virtuals "$c8"
run_cockpit "$c8" up --keep-physical --side left >/dev/null
awk '/^stop-post finished$/ { stopped = 1 } /hyprctl output create/ { if (!stopped) exit 1; made = 1 } END { if (!made) exit 1 }' "$c8/events.log"
assert_contains "$(cat "$c8/state/state.env")" 'HIDE_PHYSICAL=0' 'repeated up uses the requested settings'
[[ "$(sed -n 's/^OUTPUT_NAMESPACE=//p' "$c8/state/state.env")" != "$old_namespace" ]]
old_invocation="$(tail -n 1 "$c8/deferred")"
before_stale="$(cat "$c8/hypr.log")"
run_cockpit "$c8" restore-session "$old_invocation" >/dev/null
[[ "$(cat "$c8/hypr.log")" == "$before_stale" ]]

echo "[14/15] TLS preflight precedes service stop; failed readiness rolls back without success"
c9="$(make_mock_env case9_lan_ready)"
touch "$c9/bad-tls"
if run_cockpit "$c9" up --bind 192.0.2.10:27189 --lan-interface enp4s0 >"$c9/out" 2>&1; then
    echo "FAIL: invalid TLS configuration accepted" >&2
    exit 1
fi
assert_not_contains "$(cat "$c9/sys.log")" 'systemctl --user stop ' 'TLS preflight failure leaves the previous service alone'
assert_not_contains "$(cat "$c9/hypr.log")" 'output create' 'TLS preflight failure leaves display state alone'
rm "$c9/bad-tls"
"$c9/bin/hyprctl" output create headless TEST-RIGHT >/dev/null
"$c9/bin/hyprctl" output create headless TEST-BOTTOM >/dev/null
touch "$c9/not-ready"
if SCHORL_TLS_CERT=mock-cert SCHORL_TLS_KEY=mock-key SCHORL_TLS_CLIENT_CA=mock-ca \
    run_cockpit "$c9" up --side-output TEST-RIGHT --bottom-output TEST-BOTTOM \
    --bind 192.0.2.10:27189 --lan-interface enp4s0 >"$c9/out" 2>&1; then
    echo "FAIL: host without readiness was accepted" >&2
    exit 1
fi
assert_not_contains "$(cat "$c9/out")" 'Cockpit UP complete' 'no success before READY=1'
assert_contains "$(cat "$c9/sys.log")" '--setenv=SCHORL_TLS_CERT --setenv=SCHORL_TLS_KEY --setenv=SCHORL_TLS_CLIENT_CA' 'caller certificate paths reach the transient service'
assert_contains "$(cat "$c9/sys.log")" '/orig/bin/schorl-native --bind 127.0.0.1:27189' 'original service is restored after failed readiness'
jq -e 'length == 3 and .[0].name == "HDMI-A-1" and .[0].disabled == false and .[0].dpmsStatus' "$c9/monitors.json" >/dev/null

echo "[15/15] USB verifies the explicit device model before deployment commands"
usb_case="$TMPDIR_ROOT/usb"
mkdir -p "$usb_case/bin"
cat >"$usb_case/bin/adb" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$ADB_LOG"
if [[ "$*" == *'getprop ro.product.model' ]]; then printf '%s\r\n' "$MOCK_MODEL"; fi
EOF
cat >"$usb_case/bin/nix" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$usb_case/bin/adb" "$usb_case/bin/nix"
export ADB_LOG="$usb_case/adb.log"
run_usb() {
    PATH="$usb_case/bin:$PATH" SCHORL_ADB="$usb_case/bin/adb" SCHORL_SKIP_INSTALL=1 \
        SCHORL_QUEST_SERIAL=mock-explicit MOCK_MODEL="$1" "$ROOT/scripts/run-quest-native.sh"
}
if run_usb 'Quest 3S' >"$usb_case/rejected.log" 2>&1; then
    echo "FAIL: non-Quest-3 explicit device accepted" >&2
    exit 1
fi
[[ "$(cat "$ADB_LOG")" == '-s mock-explicit shell getprop ro.product.model' ]]
: >"$ADB_LOG"
run_usb 'Quest 3' >/dev/null
assert_contains "$(cat "$ADB_LOG")" $'getprop ro.product.model\n-s mock-explicit reverse' 'model check comes before reverse'
assert_contains "$(cat "$ADB_LOG")" '-s mock-explicit shell am start' 'verified Quest 3 can launch'

echo "[16/19] Waiting, rejected session identity, and zero disconnect grace preserve 4K"
c10="$(make_mock_env case10_connection_gate)"
run_cockpit "$c10" up --disconnect-restore-secs 0 >/dev/null
assert_contains "$(cat "$c10/sys.log")" '--disconnect-restore-secs 0' 'zero grace is passed to the host'
assert_contains "$(cat "$c10/sys.log")" '--on-disconnect-cmd' 'zero grace still registers restoration'
if MOCK_INVOCATION_ID=ffffffffffffffffffffffffffffffff run_cockpit "$c10" resume-panels >"$c10/wrong-session" 2>&1; then
    echo 'FAIL: a different service invocation activated the cockpit' >&2
    exit 1
fi
assert_not_contains "$(cat "$c10/hypr.log")" 'dpms off HDMI-A-1' 'pending and unauthenticated sessions cannot hide the display'
run_cockpit "$c10" resume-panels >/dev/null
assert_not_contains "$(cat "$c10/hypr.log")" 'dpms off HDMI-A-1' 'physical display stays on after valid activation'
run_cockpit "$c10" park-physical >/dev/null
jq -e 'any(.[]; .name == "HDMI-A-1" and .width == 3840 and .height == 2160 and .disabled == false and .dpmsStatus)' "$c10/monitors.json" >/dev/null

echo "[17/19] Pre-existing names, unknown state, and replaced monitor identities remain untouched"
c11="$(make_mock_env case11_output_ownership)"
"$c11/bin/hyprctl" output create headless SCHORL-SIDE >/dev/null
before_unknown="$(cat "$c11/hypr.log")"
run_cockpit "$c11" restore-physical >/dev/null
[[ "$(cat "$c11/hypr.log")" == "$before_unknown" ]]
printf 'STATE_VERSION=2\nCOMPOSITOR_INSTANCE=mock-sig\nCREATED_SIDE=SCHORL-SIDE\nCREATED_SIDE_ID=1\n' >"$c11/state/state.env"
if run_cockpit "$c11" restore-physical >"$c11/unknown" 2>&1; then
    echo 'FAIL: an unattributed state was used for restoration' >&2
    exit 1
fi
[[ "$(cat "$c11/hypr.log")" == "$before_unknown" ]]
rm "$c11/state/state.env"
run_cockpit "$c11" up --side-output virtual >/dev/null
retire_mock_virtuals "$c11"
run_cockpit "$c11" down >/dev/null
jq -e 'length == 2 and any(.[]; .name == "SCHORL-SIDE" and .lifetime == "headless-1")' "$c11/monitors.json" >/dev/null

for case in recycled-id recycled-lifetime replaced-physical disconnected-registry; do
    replaced="$(make_mock_env "case11_$case")"
    run_cockpit "$replaced" up >/dev/null
    run_cockpit "$replaced" resume-panels >/dev/null
    case "$case" in
        recycled-id)
            filter='map(if (.name | startswith("SCHORL-SIDE-")) then .id = 99 else . end)'
            ;;
        recycled-lifetime)
            filter='map(if (.name | startswith("SCHORL-SIDE-")) then .lifetime = "recreated" else . end)'
            ;;
        replaced-physical)
            filter='map(if .name == "HDMI-A-1" then .lifetime = "replugged" else . end)'
            ;;
        disconnected-registry)
            touch "$replaced/guard-disconnected"
            filter='.'
            ;;
    esac
    jq "$filter" "$replaced/monitors.json" >"$replaced/replaced.json"
    mv "$replaced/replaced.json" "$replaced/monitors.json"
    cp "$replaced/state/state.env" "$replaced/before.env"
    : >"$replaced/events.log"
    if run_cockpit "$replaced" restore-session "$(<"$replaced/invocation")" >"$replaced/foreign" 2>&1; then
        echo "FAIL: $case was accepted as continuously owned" >&2
        exit 1
    fi
    if grep -Eq '^hyprctl (output|keyword|dispatch|eval) ' "$replaced/events.log"; then
        echo "FAIL: $case allowed a compositor mutation" >&2
        exit 1
    fi
    cmp "$replaced/before.env" "$replaced/state/state.env"
    printf '  %s: no compositor mutation, recovery state retained\n' "$case"
done

echo "[18] Present owned outputs block teardown and ownership transfer before service stop"
fail_case="$(make_mock_env case12_handoff_held)"
run_cockpit "$fail_case" up >/dev/null
cp "$fail_case/state/state.env" "$fail_case/before.env"
: >"$fail_case/events.log"
for operation in restore-physical down up; do
    if run_cockpit "$fail_case" "$operation" >"$fail_case/out" 2>&1; then
        echo "FAIL: $operation treated present outputs as removed" >&2
        exit 1
    fi
    assert_contains "$(<"$fail_case/out")" 'Cannot confirm safe removal' "$operation requires cleanup confirmation"
    cmp "$fail_case/before.env" "$fail_case/state/state.env"
done
if grep -Eq '^(systemctl --user stop |hyprctl (keyword|dispatch|output|eval) )' "$fail_case/events.log"; then
    echo 'FAIL: unconfirmed cleanup changed the display or stopped the service' >&2
    exit 1
fi

echo "[19/19] Rollback keeps state until the old service PID owns the expected listener"
c13="$(make_mock_env case13_rollback_listener)"
run_cockpit "$c13" up >/dev/null
retire_mock_virtuals "$c13"
touch "$c13/wrong-listener"
if run_cockpit "$c13" down >"$c13/incomplete" 2>&1; then
    echo 'FAIL: a listener owned by another PID was accepted' >&2
    exit 1
fi
assert_not_contains "$(cat "$c13/incomplete")" 'Cockpit DOWN complete' 'unconfirmed rollback is never reported complete'
assert_contains "$(cat "$c13/state/state.env")" 'ORIG_EXEC=' 'old service rollback data survives failure'
rm "$c13/wrong-listener"
run_cockpit "$c13" down >"$c13/restored"
assert_contains "$(cat "$c13/restored")" 'Cockpit DOWN complete' 'readiness-confirmed rollback succeeds'
[[ ! -f "$c13/state/state.env" ]]

echo "[20/20] Manual restoration waits for the same ownership lock as up"
c14="$(make_mock_env case14_owner_lock)"
mkfifo "$c14/start-entered" "$c14/start-release"
run_cockpit "$c14" up >"$c14/up.out" 2>&1 &
up_pid=$!
read -r entered <"$c14/start-entered"
[[ "$entered" == entered ]]
run_cockpit "$c14" restore-physical >"$c14/restore.out" 2>&1 &
restore_pid=$!
if flock -n "$c14/state/operation.lock" true; then
    echo 'FAIL: up released ownership while waiting for service readiness' >&2
    exit 1
fi
assert_not_contains "$(cat "$c14/hypr.log")" 'output remove' 'manual restore cannot remove startup outputs'
printf 'release\n' >"$c14/start-release"
wait "$up_pid"
if wait "$restore_pid"; then
    echo 'FAIL: queued restoration treated still present outputs as removed' >&2
    exit 1
fi
assert_contains "$(<"$c14/restore.out")" 'Cannot confirm safe removal' 'queued manual restore runs after up releases ownership'

echo "[21] Deferred restore observes a transient 4K failure within the same invocation"
c15="$(make_mock_env case15_deferred_retry)"
run_cockpit "$c15" up >/dev/null
run_cockpit "$c15" schedule-restore >/dev/null
retire_mock_virtuals "$c15"
cp "$c15/monitors.json" "$c15/recover-on-wait.json"
jq 'map(if .name == "HDMI-A-1" then .dpmsStatus = false else . end)' "$c15/monitors.json" >"$c15/degraded.json"
mv "$c15/degraded.json" "$c15/monitors.json"
run_cockpit "$c15" restore-session "$(<"$c15/deferred")" >"$c15/retry.log" 2>&1
assert_contains "$(<"$c15/retry.log")" 'Physical 4K is unconfirmed' 'first check saw the powered-off display'
assert_contains "$(<"$c15/state/state.env")" "SERVICE_INVOCATION=''" 'same notification confirmed restored display and cleanup'
assert_not_contains "$(<"$c15/hypr.log")" 'dispatch dpms' 'confirmation did not send a power command'

echo "[22] Deferred restore exhausts its retry budget and retains ownership records"
c16="$(make_mock_env case16_deferred_exhaustion)"
run_cockpit "$c16" up >/dev/null
cp "$c16/state/state.env" "$c16/before.env"
jq 'map(if .name == "HDMI-A-1" then .dpmsStatus = false else . end)' "$c16/monitors.json" >"$c16/degraded.json"
mv "$c16/degraded.json" "$c16/monitors.json"
if run_cockpit "$c16" restore-session "$(<"$c16/invocation")" >"$c16/retry.log" 2>&1; then
    echo 'FAIL: repeated 4K failure was accepted' >&2
    exit 1
fi
[[ "$(grep -c 'Physical 4K is unconfirmed' "$c16/retry.log")" == 6 ]]
grep '^{' "$c16/retry.log" | jq -e '.level == "error" and (.msg | contains("retries exhausted"))' >/dev/null
assert_not_contains "$(<"$c16/hypr.log")" 'output remove' 'retry exhaustion retains all outputs'
cmp "$c16/before.env" "$c16/state/state.env"

echo "[23] Reconnect rejects a missing, disabled, or replaced panel and an ending invocation"
c17="$(make_mock_env case17_resume_topology)"
run_cockpit "$c17" up >/dev/null
cp "$c17/monitors.json" "$c17/available.json"
cp "$c17/state/state.env" "$c17/before.env"
for panel in SIDE BOTTOM; do
    name="$(sed -n "s/^PANEL_$panel=//p" "$c17/before.env")"
    for condition in missing disabled replaced; do
        case "$condition" in
            missing) filter='map(select(.name != $name))' ;;
            disabled) filter='map(if .name == $name then .disabled = true else . end)' ;;
            replaced) filter='map(if .name == $name then .lifetime = "replacement-with-the-same-id" else . end)' ;;
        esac
        jq --arg name "$name" "$filter" "$c17/available.json" >"$c17/monitors.json"
        : >"$c17/events.log"
        if run_cockpit "$c17" resume-panels >"$c17/rejected" 2>&1; then
            echo "FAIL: reconnect accepted $condition $panel" >&2
            exit 1
        fi
        assert_contains "$(<"$c17/rejected")" "Cockpit panel $name is unavailable" "$panel must be observed"
        cmp "$c17/before.env" "$c17/state/state.env"
        if grep -Eq '^hyprctl (output|keyword|dispatch|eval) ' "$c17/events.log"; then
            echo "FAIL: reconnect with $condition $panel changed the display" >&2
            exit 1
        fi
        printf '  %s %s: reconnect held without display mutation\n' "$condition" "$panel"
    done
done
cp "$c17/available.json" "$c17/monitors.json"
sed -n 's/^PANEL_BOTTOM=//p' "$c17/before.env" >"$c17/stop-during-check"
if run_cockpit "$c17" resume-panels >"$c17/ending" 2>&1; then
    echo 'FAIL: an invocation ending during panel verification was accepted' >&2
    exit 1
fi
[[ -f "$c17/stopping" ]]
cmp "$c17/before.env" "$c17/state/state.env"
rm "$c17/stopping" "$c17/stop-during-check"
sed 's/^HIDE_PHYSICAL=0$/HIDE_PHYSICAL=1/' "$c17/before.env" >"$c17/state/state.env"
if run_cockpit "$c17" resume-panels >"$c17/legacy" 2>&1; then
    echo 'FAIL: valid panels enabled an unrevocable legacy DPMS request' >&2
    exit 1
fi
assert_contains "$(<"$c17/legacy")" 'Pending DPMS off cannot be revoked' 'legacy hide cannot issue an off request'
assert_not_contains "$(<"$c17/hypr.log")" 'dispatch dpms off' 'neither rejected nor legacy reconnect blanks the display'
cp "$c17/before.env" "$c17/state/state.env"
run_cockpit "$c17" resume-panels >/dev/null
assert_contains "$(<"$c17/state/state.env")" 'PARKED=0' 'a current reconnect with all panels can resume with 4K on'

echo "ALL 23 SCHORL-COCKPIT SCRIPT TESTS PASSED!"

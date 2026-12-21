# Quest host residency — making the Schorl three-panel stream persistent

## Purpose

The Quest 3 three-panel stream (center HDMI-A-1 + right + bottom headless
panels) has been running as a transient unit
(`schorl-quest-cursor-three-27189.service`), which disappears on reboot or
when the user manager restarts. This document declares the same stream as a
persistent user unit so it can be enabled once and survive reboots, with the
headless outputs created under fixed names instead of timestamped ones.

The declaration is a faithful copy of the transient unit that was verified
running on 2026-12-18/19 (binary build `f8d49866`, cursor overlay mode).
Only the changes listed under "Differences from the transient unit" are
intentional.

## Files

| File | Role |
| --- | --- |
| `deploy/schorl-quest-three.service` | systemd user unit for the streamer. Copied to `~/.config/systemd/user/`. |
| `deploy/schorl-quest-three-setup.sh` | `ExecStartPre`: waits for Hyprland, creates/configures the headless outputs idempotently, restores `adb reverse` best-effort. Copied to `/home/minamorl/.local/state/schorl/schorl-quest-three-setup.sh`, which is the path the unit references. |
| `deploy/schorl-quest-adb-reverse.service` | systemd user unit that keeps `adb reverse tcp:27189 tcp:27189` on the Quest while the streamer runs (`WantedBy=`/`PartOf=schorl-quest-three.service`). Copied to `~/.config/systemd/user/`. |
| `deploy/schorl-quest-adb-reverse.sh` | The loop that unit runs: wait for the Quest, add the reverse if missing, wait for disconnect (re-checking every 10 s). Copied to `/home/minamorl/.local/state/schorl/schorl-quest-adb-reverse.sh`. |
| `/home/minamorl/.local/state/schorl/schorl-native-current` | Stable symlink to the streamer binary (not in git). Point it at a new build to upgrade; the unit does not change. |

This repository is the source of the declaration; the runtime artifacts
are the copies under `~/.config/systemd/user/` and
`~/.local/state/schorl/`. Editing the repo files alone changes nothing at
runtime — re-copy them (see "Applying") after any change.

Stream parameters (unchanged from the transient unit): bind
`192.168.11.10:27189` on `enp4s0`, x264, QP 12, packed 3840x1440,
atlas 3072x1152, target 90 fps, cockpit-right preset, panel width 2.60,
panel distance 1.55, shader `pure_black_desktop.frag`.

### Center panel at exactly half of 4K (1920x1080)

The center panel is declared as `HDMI-A-1:center:1920x1080`, not
`2560x1440`. In the packed 3072x1152 atlas the center cell is at most
2032x1152, so `2560x1440` really meant "as large as the cell": 3840x2160
was resampled to 2032x1142, a 1.89:1 ratio. The host scaler
(`BilinearScaleCache` in `native_mirror.rs`) is a 2-tap bilinear with no
prefilter, so at 1.89:1 it skips source pixels unevenly. One-pixel
strokes of 4K text vanish or break, and small Japanese text becomes hard
to read in the headset (owner, 2026-12-21: 「やたら文字が見づらい」).

At exactly 2:1 the same scaler samples every destination pixel halfway
between two source pixels with 128/128 weights. That is an exact 2x2
box average: every stroke survives. It costs nothing, because the atlas
stays 3072x1152 and the center loses only 5.5% of its width.

An offline comparison used a synthetic 3840x2160 text card, the
scaler's exact fixed-point arithmetic, and libx264 with the host's
arguments. It was viewed at 2000 px across the panel. Error against
ideal sampling (1 - SSIM on the text region):

| Center size | How | 1 - SSIM |
| --- | --- | --- |
| 2032x1142 | packed atlas 3072x1152, previous | 0.034 |
| 1920x1080 | packed atlas 3072x1152, exact 2:1 (this) | 0.016 |
| 2544x1430 | packed atlas 3840x1440 | 0.030 |
| 2560x1440 | balanced atlas 3840x2160 (2.4x encode pixels) | 0.015 |
| 3840x2160 | single panel, no host resampling | 0.000 |

Revert: set the center back to `2560x1440` in
`deploy/schorl-quest-three.service`, re-copy it, `daemon-reload`, and
restart the unit. The unit as it was before this change is saved on the
host as
`~/.local/state/schorl/schorl-quest-three-unit-before-center1080-20261221.txt`.

The side panels are still resampled at about 1.25:1 (SCHORL-RIGHT
1280x720 to 1024x576, SCHORL-BOTTOM 1280x704 to 1024x560) and have the
same kind of stroke loss. Either give the scaler a box/area prefilter
for non-integer ratios, or size those headless outputs at 1:1 with
their atlas cells.

### Differences from the transient unit

- Headless output names are fixed: `SCHORL-RIGHT` / `SCHORL-BOTTOM`
  (the transient unit used timestamped names
  `SCHORL-RIGHT-20261218T050816Z` / `SCHORL-BOTTOM-20261218T050816Z`).
  Only the name part of `--mirror-panel` changed; sizes are unchanged
  (`right:1264x710`, `bottom:1280x704`).
- `ExecStart` uses the stable symlink
  `/home/minamorl/.local/state/schorl/schorl-native-current` instead of the
  per-build path.
- `ExecStartPre` (the setup script above) was added.
- `[Unit]` gains `After=`/`Wants=graphical-session.target`; `[Service]`
  gains `Restart=on-failure`, `RestartSec=5`; `[Install]` gains
  `WantedBy=graphical-session.target`. The user manager environment already
  carries `HYPRLAND_INSTANCE_SIGNATURE` and `WAYLAND_DISPLAY`, which the
  unit inherits.

### Headless output geometry

Verified with `hyprctl -j monitors`:

| Output | Mode | Position | Scale | Notes |
| --- | --- | --- | --- | --- |
| HDMI-A-1 | 3840x2160@120 | 0,0 | 1.25 | logical 3072x1728 |
| SCHORL-RIGHT | 1280x720@60 | 3072,0 | 1 | right of the logical center |
| SCHORL-BOTTOM | 1280x704@60 | 896,1728 | 1 | below the logical center |

The setup script creates each output with
`hyprctl output create headless <name>` if missing and always reapplies
`hyprctl keyword monitor "<name>,<mode>@60,<pos>,1"`.

## Applying (install)

Do this while the transient unit is still running; nothing here disturbs it.

```sh
# 1. Point the stable symlink at the currently verified build (f8d49866)
#    (ln -sf, so re-running this step is idempotent)
ln -sf /home/minamorl/.local/state/cc/schorl-cursor-20261218/schorl-native-cursor-overlay-f8d49866 \
      ~/.local/state/schorl/schorl-native-current

# 2. Install the runtime copies: the unit into the user unit directory and
#    the setup script into the state directory the unit's ExecStartPre
#    points at. Both copies are required; the repo files alone do not run.
cp deploy/schorl-quest-three.service ~/.config/systemd/user/
cp deploy/schorl-quest-three-setup.sh ~/.local/state/schorl/schorl-quest-three-setup.sh
chmod +x ~/.local/state/schorl/schorl-quest-three-setup.sh

# 3. Reload and enable (takes effect at the next graphical session / switch-over)
systemctl --user daemon-reload
systemctl --user enable schorl-quest-three.service

# 4. The adb reverse keeper (see "Keeping the USB path"): install, enable
#    (creates schorl-quest-three.service.wants/...), and start it now.
cp deploy/schorl-quest-adb-reverse.service ~/.config/systemd/user/
cp deploy/schorl-quest-adb-reverse.sh ~/.local/state/schorl/schorl-quest-adb-reverse.sh
chmod +x ~/.local/state/schorl/schorl-quest-adb-reverse.sh
systemctl --user daemon-reload
systemctl --user enable --now schorl-quest-adb-reverse.service
```

## Keeping the USB path (adb reverse keeper)

The Quest client tries `127.0.0.1:27189` first (USB, through
`adb reverse`) and falls back to the LAN address when that fails. The
reverse lives in the Quest's adbd and the host adb server, so it is lost
when the Quest reboots, when the cable is re-plugged, or when the host adb
server restarts. The setup script restores it only once, at streamer
start; after that, every reverse loss silently moves the headset to
Wi-Fi. Between 2026-12-19 and 2026-12-21 every connection was Wi-Fi for
this reason.

`schorl-quest-adb-reverse.service` closes that gap. It runs
`schorl-quest-adb-reverse.sh`, which loops:

1. `adb -s 2G0YC5ZG5V0BVF wait-for-device`;
2. if `tcp:27189 tcp:27189` is not in `adb reverse --list`, add it and log
   `reverse tcp:27189 tcp:27189 applied`;
3. `adb wait-for-disconnect` with a 10 s timeout, then back to 1. The
   timeout re-checks a reverse that was removed while the device stayed
   attached.

Details:

- The script uses the binary of the adb server that is already running.
  A client whose version differs from the server's kills and restarts the
  server, which would drop all reverses/forwards and disturb other adb
  users on the host.
- `KillMode=process`: if the loop forks a new adb server, stopping or
  restarting the unit leaves that server alive.
- `PartOf=`/`WantedBy=schorl-quest-three.service`: it starts and stops
  with the streamer. Stopping it leaves the last reverse in place, which
  is harmless.

Check: `journalctl --user -u schorl-quest-adb-reverse.service` and
`adb -s 2G0YC5ZG5V0BVF reverse --list` (expect
`UsbFfs tcp:27189 tcp:27189`). On the streamer side, a USB connection
logs `client connected from 127.0.0.1`; a LAN one logs the Quest's LAN
address.

Roll back only the keeper:

```sh
systemctl --user disable --now schorl-quest-adb-reverse.service
rm ~/.config/systemd/user/schorl-quest-adb-reverse.service \
   ~/.local/state/schorl/schorl-quest-adb-reverse.sh
systemctl --user daemon-reload
```

## Switching over from the transient unit

Both units bind the same address/port and mirror the same panels, so they
must not run at the same time. Switch deliberately, in one sitting:

```sh
# 1. Stop the transient unit
systemctl --user stop schorl-quest-cursor-three-27189.service

# 2. Remove the old timestamped headless outputs
hyprctl output remove SCHORL-RIGHT-20261218T050816Z
hyprctl output remove SCHORL-BOTTOM-20261218T050816Z

# 3. Start the persistent unit (ExecStartPre creates SCHORL-RIGHT / SCHORL-BOTTOM)
systemctl --user start schorl-quest-three.service

# 4. Verify: journal, outputs, and an actual Quest connection
journalctl --user -u schorl-quest-three.service -n 100 --no-pager
hyprctl monitors
# then connect from the Quest and confirm all three panels render
```

## Rolling back

```sh
systemctl --user stop schorl-quest-three.service
systemctl --user disable schorl-quest-adb-reverse.service schorl-quest-three.service
hyprctl output remove SCHORL-RIGHT
hyprctl output remove SCHORL-BOTTOM
```

Then re-create the timestamped outputs and re-start the transient unit
exactly as it was launched before (its definition is preserved in the
state snapshots under `~/.local/state/schorl/*-unit-*.txt`), or simply
reboot-free re-run the original launch command. Verify with
`hyprctl monitors` and a Quest connection as above.

## Known debt

- **Worktree paths**: `WorkingDirectory` and the `--shader` path in the
  unit still point into the `quest-lan-pairing-20261217` worktree
  (`/home/minamorl/repos/.worktrees/schorl/quest-lan-pairing-20261217`).
  When this stream moves to a permanent branch/checkout, update both
  places (2 spots) in `deploy/schorl-quest-three.service`.
- The `LD_LIBRARY_PATH` in the unit pins specific `/nix/store` paths
  (wayland, libxkbcommon); a Nix profile update that garbage-collects
  those store paths will break the unit until the paths are refreshed.

## logcat capture

Yui runs a logcat capture as the user unit
`quest-logcat-capture.service`: rotated stream files (20 MB splits) under
`~/.local/state/schorl/quest-logcat/stream/`. Note that this unit is
**transient, not persistent** (its FragmentPath is under
`/run/user/1000/systemd/transient/`): it disappears on reboot or when the
user session ends, and Yui starts it again each time. Making the capture
itself persistent is future work. The log covering the freeze
after the 2026-12-19 reboot was saved to
`~/.local/state/schorl/quest-logcat/freeze-20261219-0031-005100.log`.

Manual capture, when needed:

```sh
# adb lives in the nix android-tools store path if not on PATH:
ADB=$(ls -d /nix/store/*-android-tools-*/bin/adb 2>/dev/null | head -1)
# Quest 3 serial: 2G0YC5ZG5V0BVF
"$ADB" -s 2G0YC5ZG5V0BVF logcat -v threadtime -b main,system,crash,events
```

Note: rebooting the Quest drops `adb reverse tcp:27189 tcp:27189`.
Always address the Quest by serial — more than one adb device is attached
to this host, and a serial-less `adb reverse` fails with
"more than one device/emulator". At present (the persistent unit is not
installed yet) restore the reverse by hand:

```sh
"$ADB" -s 2G0YC5ZG5V0BVF reverse tcp:27189 tcp:27189
```

Once the residency in this document has been applied, the reverse keeper
(`schorl-quest-adb-reverse.service`, see "Keeping the USB path")
restores it within about 10 s of the Quest coming back, and restarting
`schorl-quest-three.service` also runs the same serial-addressed reverse
once from its setup script.

A short copy of just this section also lives on the host at
`~/.local/state/schorl/quest-logcat/README-capture.md` so it can be read
on site without waiting for this document.

## TLS

The LAN TLS settings come from the `EnvironmentFile`
`/home/minamorl/.local/state/schorl/lan-tls/schorl-lan.env`. The
certificate and key are referenced by file path inside the
`lan-tls` directory next to it. Their contents are secrets: do not copy
them into this repository, issues, or chat logs — paths and names only.

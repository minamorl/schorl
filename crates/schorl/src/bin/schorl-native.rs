//! `schorl-native` — Quest 3 native OpenXR shader-driven Linux multi-window &
//! multi-panel Hyprland cockpit host.
//!
//! Supports two modes over one unified `SCNL` v1 TCP protocol (`adb reverse`
//! USB wired or mutually authenticated LAN TLS with scoped UDP discovery):
//! 1. **Mirror / Multi-Panel Cockpit Mode** (`--mirror-output` / `--mirror-panel`):
//!    Captures one or more live Hyprland outputs (`HDMI-A-1`, `SCHORL-MAIN`,
//!    `SCHORL-SIDE`, `SCHORL-BOTTOM`, ...) via `ext-image-copy-capture-v1`
//!    with native cursor baking, packs them into a 16px-aligned BT.709
//!    `yuv420p` stream (single 1:1 or 4K asymmetric multi-panel atlas with
//!    2560x1440 exact 1:1 center budget), encodes via `h264_vaapi` (auto-selected
//!    whenever TouchDeck is inactive or in `--video-off` pen-only mode) or
//!    `libx264`, and arranges all panels in an ergonomic curved 3D cockpit.
//! 2. **Standalone Wayland Compositor Mode** (default when no `--mirror-*` flag):
//!    Runs `schorl-compositor::HeadlessSession` with up to 16 Wayland windows.
//!
//! # Usage
//! ```text
//! schorl-native [--bind 127.0.0.1:27189] [--lan-interface IFACE]
//!               [--encoder auto|vaapi|x264] [--qp 16] [--max-bitrate-mbps 40]
//!               [--atlas 3840x2160] [--mirror-output HDMI-A-1]
//!               [--mirror-panel OUTPUT[:ROLE][:WxH]]...
//!               [--cockpit-preset cockpit-right|cockpit-left|dual-side|single]
//!               [--resolution-mode balanced|main-priority]
//!               [--panel-width 2.35] [--panel-distance 1.45] [--max-size WxH|native]
//!               [--discovery-port 27190 | --no-discovery]
//!               [--on-disconnect-cmd CMD] [--disconnect-restore-secs 15]
//!               [--ctl <command...>]
//! ```

use std::collections::HashMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr as UnixSocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use schorl::StdoutJsonLogSink;
use schorl::launcher::add_browser_isolation;
use schorl::native_atlas::WindowAtlas;
use schorl::native_cockpit::{
    CTL_HELP, CockpitLayout, CockpitPreset, CtlCommand, DEFAULT_MAIN_DISTANCE_M,
    DEFAULT_MAIN_WIDTH_M, GrabOrientationAnchor, HeadAnchor, MirrorAtlas, MirrorControllerState,
    MirrorPanelSpec, PanelRole, ResolutionMode, compute_relative_grab_orientation,
    effective_capture_max_size, parse_ctl_command, parse_wxh_dims, ray_intersect_panel,
    slot_uv_rect,
};
use schorl::native_discovery::{DEFAULT_DISCOVERY_PORT, LanDiscoveryBeacon};
use schorl::native_encoder::{
    DEFAULT_GOP_FRAMES, DEFAULT_QUALITY_QP, DEFAULT_WIFI_MAX_BITRATE_MBPS, EncoderBackend,
    EncoderOptions, NativeH264Encoder, is_touchdeck_vcn_active,
};
use schorl::native_input::{NativeHostInput, NativeHostInputEvent};
use schorl::native_lan::{NativeListener, NativeStream};
use schorl::native_mirror::MirrorOutputCapture;
use schorl::native_protocol::{
    BTN_GRIP, BTN_PRIMARY, BTN_SECONDARY, BTN_TRIGGER, CURSOR_FLAG_ACTIVE, CURSOR_FLAG_PRESSED,
    ClientMessage, ControllerStatePacket, DEFAULT_PORT, HeadPosePacket, SceneWindowEntry,
    WIN_FLAG_FOCUSED, WIN_FLAG_GRABBED, WIN_FLAG_MAPPED, read_client_message, write_host_cursor,
    write_scene_layout, write_shader_source, write_video_frame,
};
use schorl::pixels::{ClientBuffer, relay};
use schorl_compositor::driver::HeadlessSession;
use schorl_compositor::journal::{Journal, Uuidv7IdGen};
use schorl_compositor::state::CompositorSetup;
use schorl_compositor::window::WindowId;
use schorl_core::id::TraceId;
use schorl_core::log::{Level, LogRecord};
use schorl_core::time::{Clock, SystemClock};
use schorl_input::{ButtonState, PointerButton};
use schorl_panel::cursor::PixelPoint;
use schorl_panel::math::{Pose, Quat, Vec3};
use schorl_panel::panel::PanelPose;

const DEFAULT_SHADER_SRC: &str = include_str!("../../../../shaders/default_world.frag");
const PURE_BLACK_SHADER_SRC: &str = include_str!("../../../../shaders/pure_black_desktop.frag");
const DEFAULT_ARC_RADIUS_M: f32 = 1.45;
const DEFAULT_WINDOW_HEIGHT_M: f32 = 0.78;
const WINDOW_ARC_GAP_M: f32 = 0.12;
const DEFAULT_DISCONNECT_RESTORE_SECS: u64 = 15;

fn default_ctl_sock_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("schorl-native.ctl");
    }
    PathBuf::from("/tmp/schorl-native.ctl")
}

#[derive(Debug)]
struct Config {
    bind: String,
    lan_interface: Option<String>,
    check_lan_config: bool,
    output_guard: bool,
    shader_path: Option<PathBuf>,
    encoder: Option<EncoderBackend>,
    qp: u8,
    /// `None` = auto (40 Mbps VBV when LAN-bound, uncapped on loopback);
    /// `Some(None)` = explicitly uncapped (`0`); `Some(Some(m))` = explicit cap.
    max_bitrate_mbps: Option<Option<u32>>,
    gop: u32,
    ffmpeg_bin: String,
    atlas_w: u32,
    atlas_h: u32,
    window_size: (i32, i32),
    enable_host_input: bool,
    exec_cmds: Vec<Vec<String>>,
    mirror_panels: Vec<MirrorPanelSpec>,
    cockpit_preset: Option<CockpitPreset>,
    resolution_mode: ResolutionMode,
    panel_width_m: f32,
    panel_distance_m: f32,
    max_size: Option<(u32, u32)>,
    ctl_sock: PathBuf,
    ctl_cmd: Option<String>,
    discovery_port: Option<u16>,
    on_disconnect_cmd: Option<String>,
    on_reconnect_cmd: Option<String>,
    disconnect_restore_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: format!("127.0.0.1:{DEFAULT_PORT}"),
            lan_interface: None,
            check_lan_config: false,
            output_guard: false,
            shader_path: None,
            encoder: None,
            qp: DEFAULT_QUALITY_QP,
            max_bitrate_mbps: None,
            gop: DEFAULT_GOP_FRAMES,
            ffmpeg_bin: std::env::var("SCHORL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned()),
            atlas_w: 3840,
            atlas_h: 2160,
            window_size: (1600, 1000),
            enable_host_input: true,
            exec_cmds: Vec::new(),
            mirror_panels: Vec::new(),
            cockpit_preset: None,
            resolution_mode: ResolutionMode::Balanced,
            panel_width_m: DEFAULT_MAIN_WIDTH_M,
            panel_distance_m: DEFAULT_MAIN_DISTANCE_M,
            max_size: None,
            ctl_sock: default_ctl_sock_path(),
            ctl_cmd: None,
            discovery_port: Some(DEFAULT_DISCOVERY_PORT),
            on_disconnect_cmd: None,
            on_reconnect_cmd: None,
            disconnect_restore_secs: DEFAULT_DISCONNECT_RESTORE_SECS,
        }
    }
}

impl Config {
    fn resolved_max_bitrate_mbps(&self) -> Option<u32> {
        match self.max_bitrate_mbps {
            Some(explicit) => explicit,
            None => {
                if self.lan_interface.is_some() {
                    Some(DEFAULT_WIFI_MAX_BITRATE_MBPS)
                } else {
                    None
                }
            }
        }
    }
}

fn parse_args() -> Result<Config, String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from<I>(iter: I) -> Result<Config, String>
where
    I: IntoIterator<Item = String>,
{
    let mut cfg = Config::default();
    let mut args = iter.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                cfg.bind = args.next().ok_or("--bind requires host:port")?;
            }
            "--lan-interface" => {
                let interface = args
                    .next()
                    .ok_or("--lan-interface requires an interface name")?;
                if interface.is_empty() || interface.starts_with('-') {
                    return Err("--lan-interface requires an interface name".into());
                }
                cfg.lan_interface = Some(interface);
            }
            "--check-lan-config" => cfg.check_lan_config = true,
            "--output-guard" => cfg.output_guard = true,
            "--shader" => {
                cfg.shader_path = Some(PathBuf::from(
                    args.next().ok_or("--shader requires a .frag file path")?,
                ));
            }
            "--encoder" => {
                let val = args.next().ok_or("--encoder requires auto|vaapi|x264")?;
                cfg.encoder = match val.as_str() {
                    "auto" => None,
                    "vaapi" => Some(EncoderBackend::Vaapi),
                    "x264" | "libx264" => Some(EncoderBackend::Libx264),
                    other => {
                        return Err(format!("unknown --encoder '{other}' (use auto|vaapi|x264)"));
                    }
                };
            }
            "--qp" => {
                let val = args.next().ok_or("--qp requires an integer 10..32")?;
                cfg.qp = val
                    .parse::<u8>()
                    .map_err(|_| "invalid --qp value")?
                    .clamp(10, 32);
            }
            "--max-bitrate-mbps" => {
                let val = args
                    .next()
                    .ok_or("--max-bitrate-mbps requires an integer Mbps (0 = uncapped)")?;
                let mbps: u32 = val
                    .parse()
                    .map_err(|_| "invalid --max-bitrate-mbps value")?;
                cfg.max_bitrate_mbps = if mbps == 0 {
                    Some(None)
                } else {
                    Some(Some(mbps.clamp(5, 200)))
                };
            }
            "--gop" => {
                let val = args.next().ok_or("--gop requires an integer 15..300")?;
                cfg.gop = val
                    .parse::<u32>()
                    .map_err(|_| "invalid --gop value")?
                    .clamp(15, 300);
            }
            "--ffmpeg" => {
                cfg.ffmpeg_bin = args.next().ok_or("--ffmpeg requires a path")?;
            }
            "--atlas" => {
                let val = args.next().ok_or("--atlas requires WxH")?;
                let (w, h) = parse_wxh_dims(&val, "--atlas")?;
                cfg.atlas_w = w;
                cfg.atlas_h = h;
            }
            "--window-size" => {
                let val = args.next().ok_or("--window-size requires WxH")?;
                let (w, h) = parse_wxh_dims(&val, "--window-size")?;
                cfg.window_size = (w as i32, h as i32);
            }
            "--mirror-output" => {
                let out = args
                    .next()
                    .ok_or("--mirror-output requires an output name (e.g. HDMI-A-1 or auto)")?;
                cfg.mirror_panels.push(MirrorPanelSpec::parse(&out)?);
            }
            "--mirror-panel" => {
                let raw = args
                    .next()
                    .ok_or("--mirror-panel requires OUTPUT[:ROLE][:WxH]")?;
                cfg.mirror_panels.push(MirrorPanelSpec::parse(&raw)?);
            }
            "--cockpit-preset" => {
                let val = args.next().ok_or(
                    "--cockpit-preset requires cockpit-right|cockpit-left|dual-side|single",
                )?;
                cfg.cockpit_preset = Some(CockpitPreset::parse(&val)?);
            }
            "--resolution-mode" => {
                let val = args
                    .next()
                    .ok_or("--resolution-mode requires balanced|main-priority")?;
                cfg.resolution_mode = ResolutionMode::parse(&val)?;
            }
            "--panel-width" => {
                let val = args
                    .next()
                    .ok_or("--panel-width requires meters (e.g. 2.35)")?;
                cfg.panel_width_m = val
                    .parse::<f32>()
                    .map_err(|_| "invalid --panel-width value")?
                    .clamp(0.60, 4.50);
            }
            "--panel-distance" => {
                let val = args
                    .next()
                    .ok_or("--panel-distance requires meters (e.g. 1.45)")?;
                cfg.panel_distance_m = val
                    .parse::<f32>()
                    .map_err(|_| "invalid --panel-distance value")?
                    .clamp(0.55, 5.00);
            }
            "--max-size" => {
                let val = args.next().ok_or("--max-size requires WxH or native")?;
                if val.eq_ignore_ascii_case("native") {
                    cfg.max_size = None;
                } else {
                    cfg.max_size = Some(parse_wxh_dims(&val, "--max-size")?);
                }
            }
            "--discovery-port" => {
                let val = args.next().ok_or("--discovery-port requires a UDP port")?;
                let port: u16 = val.parse().map_err(|_| "invalid --discovery-port value")?;
                cfg.discovery_port = if port == 0 { None } else { Some(port) };
            }
            "--no-discovery" => {
                cfg.discovery_port = None;
            }
            "--on-disconnect-cmd" => {
                cfg.on_disconnect_cmd = Some(
                    args.next()
                        .ok_or("--on-disconnect-cmd requires a shell command")?,
                );
            }
            "--on-reconnect-cmd" => {
                cfg.on_reconnect_cmd = Some(
                    args.next()
                        .ok_or("--on-reconnect-cmd requires a shell command")?,
                );
            }
            "--disconnect-restore-secs" => {
                let val = args
                    .next()
                    .ok_or("--disconnect-restore-secs requires seconds")?;
                cfg.disconnect_restore_secs = val
                    .parse::<u64>()
                    .map_err(|_| "invalid --disconnect-restore-secs value")?;
            }
            "--ctl-sock" => {
                cfg.ctl_sock = PathBuf::from(args.next().ok_or("--ctl-sock requires a path")?);
            }
            "--ctl" => {
                let rest: Vec<String> = args.collect();
                if rest.is_empty() {
                    return Err(format!("--ctl requires a command: {CTL_HELP}"));
                }
                cfg.ctl_cmd = Some(rest.join(" "));
                break;
            }
            "--no-host-input" => {
                cfg.enable_host_input = false;
            }
            "--exec" => {
                let cmd = args.next().ok_or("--exec requires a command string")?;
                let parts: Vec<String> = cmd.split_whitespace().map(str::to_owned).collect();
                if !parts.is_empty() {
                    cfg.exec_cmds.push(parts);
                }
            }
            "--" => {
                let rest: Vec<String> = args.collect();
                if !rest.is_empty() {
                    cfg.exec_cmds.push(rest);
                }
                break;
            }
            "-h" | "--help" => {
                return Err(format!(
                    "Usage: schorl-native [--bind 127.0.0.1:27189] [--lan-interface IFACE] [--shader world.frag] \
                     [--encoder auto|vaapi|x264] [--qp 16] [--max-bitrate-mbps 40] [--gop 60] \
                     [--mirror-output HDMI-A-1|auto] [--mirror-panel OUTPUT[:ROLE][:WxH]] \
                     [--cockpit-preset cockpit-right|cockpit-left|dual-side|single] \
                     [--resolution-mode balanced|main-priority] \
                     [--panel-width 2.35] [--panel-distance 1.45] [--max-size WxH|native] \
                     [--discovery-port 27190 | --no-discovery] \
                     [--on-disconnect-cmd CMD] [--on-reconnect-cmd CMD] [--disconnect-restore-secs 15] \
                     [--ctl-sock PATH] [--ctl <{CTL_HELP}>] \
                     [--atlas 3840x2160] [--window-size 1600x1000] [--exec 'foot'] [-- cmd args...]\n\
                     LAN requires the interface IPv4 address in --bind and PEM paths in \
                     SCHORL_TLS_CERT, SCHORL_TLS_KEY and SCHORL_TLS_CLIENT_CA."
                ));
            }
            other => {
                let mut rest = vec![other.to_owned()];
                rest.extend(args);
                cfg.exec_cmds.push(rest);
                break;
            }
        }
    }
    if let Some(first) = cfg.mirror_panels.first_mut()
        && first.max_size.is_none()
        && cfg.max_size.is_some()
    {
        first.max_size = cfg.max_size;
    }
    Ok(cfg)
}

#[derive(Debug, Clone)]
struct WindowVisualState {
    numeric_id: u32,
    pos: Vec3,
    quat: Quat,
    size_m: [f32; 2],
    last_generation: u64,
    mapped: bool,
}

#[derive(Debug, Clone)]
struct ActiveGrab {
    window_id: WindowId,
    hand: u8,
    distance: f32,
    pos_offset: Option<Vec3>,
    ori_anchor: Option<GrabOrientationAnchor>,
}

#[derive(Debug, Clone)]
struct ZoomSavedState {
    window_id: WindowId,
    pos: Vec3,
    quat: Quat,
    size_m: [f32; 2],
}

struct ConnectedClient {
    writer: NativeStream,
    rx: Receiver<io::Result<Option<ClientMessage>>>,
    reader_closed: Arc<AtomicBool>,
}

impl ConnectedClient {
    fn new(writer: NativeStream, mut reader: NativeStream) -> Self {
        let (tx, rx) = mpsc::channel();
        let reader_closed = Arc::new(AtomicBool::new(false));
        let closed = Arc::clone(&reader_closed);
        thread::spawn(move || {
            loop {
                let result = read_client_message(&mut reader);
                let ended = matches!(&result, Ok(None) | Err(_));
                if ended {
                    closed.store(true, Ordering::Release);
                }
                if tx.send(result).is_err() || ended {
                    break;
                }
            }
        });
        Self {
            writer,
            rx,
            reader_closed,
        }
    }

    fn reader_ended(&self) -> bool {
        self.reader_closed.load(Ordering::Acquire)
    }

    fn confirm_activation(&self, activate: impl FnOnce() -> bool) -> bool {
        !self.reader_ended() && activate() && !self.reader_ended()
    }
}

impl Drop for ConnectedClient {
    fn drop(&mut self) {
        self.writer.shutdown();
    }
}

fn start_encoder(cfg: &Config, w: u32, h: u32) -> io::Result<NativeH264Encoder> {
    let max_mbps = cfg.resolved_max_bitrate_mbps();
    let make_opts = |backend| EncoderOptions {
        backend,
        qp: cfg.qp,
        max_bitrate_mbps: max_mbps,
        gop: cfg.gop,
    };

    if let Some(backend) = cfg.encoder {
        return NativeH264Encoder::start_with_options(&cfg.ffmpeg_bin, w, h, make_opts(backend));
    }

    // Only avoid VAAPI when TouchDeck is actively streaming video on the shared VCN.
    // When TouchDeck is inactive OR running in `--video-off` pen-only mode, VCN usage
    // is 0% and `h264_vaapi` delivers rock-solid 60-90 FPS at ~3-5ms/frame!
    if is_touchdeck_vcn_active() {
        eprintln!(
            "[schorl-native] touchdeck-usb-session.service active with video -> selecting libx264 (0% VCN contention)"
        );
        return NativeH264Encoder::start_with_options(
            &cfg.ffmpeg_bin,
            w,
            h,
            make_opts(EncoderBackend::Libx264),
        );
    }

    if std::path::Path::new("/dev/dri/renderD128").exists() {
        let vaapi_opts = make_opts(EncoderBackend::Vaapi);
        match NativeH264Encoder::start_with_options(&cfg.ffmpeg_bin, w, h, vaapi_opts) {
            Ok(enc) => {
                eprintln!(
                    "[schorl-native] VCN available (TouchDeck inactive or video-off) -> selected h264_vaapi (max_bitrate={max_mbps:?} Mbps)"
                );
                return Ok(enc);
            }
            Err(e) => {
                eprintln!("[schorl-native] h264_vaapi spawn failed ({e}); falling back to libx264");
            }
        }
    }
    NativeH264Encoder::start_with_options(&cfg.ffmpeg_bin, w, h, make_opts(EncoderBackend::Libx264))
}

fn fallback_encoder_after_vaapi_error(
    cfg: &Config,
    w: u32,
    h: u32,
    yuv: &[u8],
) -> Option<(NativeH264Encoder, schorl::native_encoder::EncodedUnit)> {
    // If VBR VAAPI failed at encode time, first try CQP VAAPI before dropping to CPU libx264.
    if cfg.resolved_max_bitrate_mbps().is_some()
        && std::path::Path::new("/dev/dri/renderD128").exists()
        && let Ok(mut cqp_vaapi) = NativeH264Encoder::start_with_options(
            &cfg.ffmpeg_bin,
            w,
            h,
            EncoderOptions {
                backend: EncoderBackend::Vaapi,
                qp: cfg.qp,
                max_bitrate_mbps: None,
                gop: cfg.gop,
            },
        )
        && let Ok(unit) = cqp_vaapi.encode_yuv420p(yuv)
    {
        eprintln!("[schorl-native] switched h264_vaapi to CQP mode");
        return Some((cqp_vaapi, unit));
    }

    eprintln!("[schorl-native] switching encoder fallback to libx264");
    let opts = EncoderOptions {
        backend: EncoderBackend::Libx264,
        qp: cfg.qp,
        max_bitrate_mbps: cfg.resolved_max_bitrate_mbps(),
        gop: cfg.gop,
    };
    let mut sw = NativeH264Encoder::start_with_options(&cfg.ffmpeg_bin, w, h, opts).ok()?;
    let unit = sw.encode_yuv420p(yuv).ok()?;
    Some((sw, unit))
}

/// Extract horizontal yaw (radians, 0 along `-Z`, positive toward `+X`) from a unit quaternion.
fn forward_yaw_from_quat(q: [f32; 4]) -> f32 {
    let (qx, qy, qz, qw) = (q[0], q[1], q[2], q[3]);
    let fx = -2.0 * (qx * qz + qw * qy);
    let fz = -(1.0 - 2.0 * (qx * qx + qy * qy));
    fx.atan2(-fz)
}

/// Ergonomic non-overlapping arc placement around `anchor`, automatically
/// computing angular step from window physical width + `WINDOW_ARC_GAP_M`.
fn arc_pose_around(anchor: HeadAnchor, slot_index: usize, window_width_m: f32) -> (Vec3, Quat) {
    let radius = DEFAULT_ARC_RADIUS_M;
    let step_rad = (2.0 * ((window_width_m * 0.5 + WINDOW_ARC_GAP_M * 0.5) / radius).atan())
        .clamp(34.0f32.to_radians(), 54.0f32.to_radians());

    let rel_yaw = if slot_index == 0 {
        0.0
    } else {
        let ring = slot_index.div_ceil(2) as f32;
        if slot_index % 2 == 1 {
            ring * step_rad
        } else {
            -ring * step_rad
        }
    };
    let yaw = anchor.forward_yaw + rel_yaw;
    let pos = Vec3::new(
        anchor.pos.x + radius * yaw.sin(),
        anchor.pos.y.clamp(0.40, 2.40),
        anchor.pos.z - radius * yaw.cos(),
    );
    // Rotate window local +Z toward user at `anchor.pos`.
    let quat = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -yaw);
    (pos, quat)
}

fn recenter_all_windows(
    anchor: HeadAnchor,
    active_ids: &[WindowId],
    windows: &mut HashMap<WindowId, WindowVisualState>,
    compositor: &mut HeadlessSession,
) -> Option<WindowId> {
    let mut ordered: Vec<WindowId> = active_ids.to_vec();
    ordered.sort_by_key(|id| {
        let is_launcher = compositor.state().window_title(id).is_some_and(|t| {
            t.to_ascii_lowercase().contains("schorl launcher") || t == "schorl-launcher"
        });
        usize::from(is_launcher)
    });

    let max_w = ordered
        .iter()
        .filter_map(|id| windows.get(id).map(|w| w.size_m[0]))
        .fold(1.15f32, f32::max);
    for (idx, id) in ordered.iter().enumerate() {
        if let Some(st) = windows.get_mut(id) {
            let (pos, quat) = arc_pose_around(anchor, idx, max_w);
            st.pos = pos;
            st.quat = quat;
            let _ = compositor
                .state_mut()
                .windows_mut()
                .get_mut(id)
                .map(|w| w.set_plane_pose(PanelPose::world(Pose::new(st.pos, st.quat))));
        }
    }
    ordered.first().cloned()
}

fn spawn_client_cmd(argv: &[String], socket_name: &str) -> io::Result<Child> {
    let (prog, rest) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    let mut cmd = Command::new(prog);
    cmd.args(rest)
        .env("WAYLAND_DISPLAY", socket_name)
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1")
        .env_remove("DISPLAY");
    add_browser_isolation(&mut cmd, prog);
    cmd.spawn()
}

fn resolve_launcher_argv() -> Vec<String> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("schorl-launcher");
        if sibling.is_file() {
            return vec![sibling.to_string_lossy().into_owned()];
        }
    }
    vec!["schorl-launcher".to_owned()]
}

fn load_shader_text(path: Option<&PathBuf>, fallback: &str) -> (String, Option<SystemTime>) {
    if let Some(p) = path {
        match fs::read_to_string(p) {
            Ok(text) => {
                let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
                return (text, mtime);
            }
            Err(e) => {
                eprintln!(
                    "[schorl-native] failed reading shader {}: {e}; using built-in default",
                    p.display()
                );
            }
        }
    }
    (fallback.to_owned(), None)
}

/// Ray-plane intersection in window local space. Returns `(hit_t, local_u, local_v)`
/// where `local_u, local_v in [0, 1]` (`v=0` top, `v=1` bottom).
fn ray_intersect_window(
    origin: Vec3,
    dir: Vec3,
    win_pos: Vec3,
    win_quat: Quat,
    size_m: [f32; 2],
) -> Option<(f32, f32, f32)> {
    ray_intersect_panel(origin, dir, win_pos, win_quat, size_m)
}

fn update_host_input_title(
    host_input: Option<&NativeHostInput>,
    active_ids: &[WindowId],
    focused: Option<&WindowId>,
    compositor: &HeadlessSession,
    zoomed: bool,
) {
    let Some(hi) = host_input else {
        return;
    };
    let count = active_ids.len();
    let label = if let Some(fid) = focused {
        let idx = active_ids
            .iter()
            .position(|id| id == fid)
            .map_or(1, |i| i + 1);
        let name = compositor
            .state()
            .window_title(fid)
            .unwrap_or_else(|| "window".to_owned());
        let zoom_tag = if zoomed { " ZOOM" } else { "" };
        format!("[{idx}/{count}{zoom_tag}] {name}")
    } else {
        format!("[0/{count}] no window")
    };
    hi.set_title(&format!(
        "schorl-native {label} | F8:win F9:zoom F10:recenter C-A-t:term C-A-l:apps C-A-b:web"
    ));
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    if cfg.output_guard {
        return match schorl::native_output_guard::serve(&cfg.ctl_sock, notify_ready) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let record = LogRecord::new(
                    SystemClock.now_utc(),
                    Level::Error,
                    TraceId::unattributed(),
                    format!("Output ownership watch ended: {error}"),
                );
                eprintln!("{}", record.to_line());
                ExitCode::FAILURE
            }
        };
    }

    if cfg.check_lan_config {
        let result = cfg
            .lan_interface
            .as_deref()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--check-lan-config requires --lan-interface",
                )
            })
            .and_then(|interface| NativeListener::check_lan_config(&cfg.bind, interface));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("[schorl-native] LAN configuration check failed: {error}");
                ExitCode::FAILURE
            }
        };
    }

    if let Some(cmd) = cfg.ctl_cmd.as_deref() {
        return match send_ctl_command(&cfg.ctl_sock, cmd) {
            Ok(reply) => {
                print!("{reply}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!(
                    "[schorl-native] ctl failed ({}): {e}",
                    cfg.ctl_sock.display()
                );
                ExitCode::FAILURE
            }
        };
    }

    let result = if !cfg.mirror_panels.is_empty() {
        run_mirror_mode(cfg)
    } else {
        run(cfg)
    };
    if let Err(e) = result {
        eprintln!("[schorl-native] fatal: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn send_ctl_command(sock_path: &PathBuf, cmd: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(sock_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    writeln!(stream, "{cmd}")?;
    stream.flush()?;
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply)?;
    Ok(reply)
}

#[derive(Debug, Default)]
struct MirrorSharedFrame {
    generation: u64,
    width: u32,
    height: u32,
    yuv420p: Vec<u8>,
    last_capture_ms: f32,
    last_convert_ms: f32,
    output_name: String,
    backend: String,
    capture_count: u64,
    connected: bool,
}

struct MirrorCaptureWorker {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MirrorCaptureWorker {
    fn spawn(
        requested_output: String,
        max_size: Option<(u32, u32)>,
        shared: Arc<Mutex<MirrorSharedFrame>>,
        active: Arc<AtomicBool>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match MirrorOutputCapture::connect(&requested_output, max_size, true) {
                    Ok(mut cap) => {
                        let out_name = cap.output_name().to_owned();
                        let backend_name = cap.backend_kind().as_str().to_owned();
                        eprintln!(
                            "[schorl-native] mirror capture connected: output={out_name} backend={backend_name} cursor=baked max_size={max_size:?}"
                        );
                        if let Ok(mut g) = shared.lock() {
                            g.output_name = out_name.clone();
                            g.backend = backend_name.clone();
                            g.connected = true;
                        }
                        let mut got_initial = false;
                        while !stop_bg.load(Ordering::Relaxed) {
                            if got_initial && !active.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(30));
                                continue;
                            }
                            match cap.capture_next(Duration::from_millis(32)) {
                                Ok(Some(info)) => {
                                    got_initial = true;
                                    if let Ok(mut g) = shared.lock() {
                                        g.width = info.width;
                                        g.height = info.height;
                                        let src = cap.yuv420p();
                                        if g.yuv420p.len() != src.len() {
                                            g.yuv420p.resize(src.len(), 0);
                                        }
                                        g.yuv420p.copy_from_slice(src);
                                        g.last_capture_ms = info.capture_ms;
                                        g.last_convert_ms = info.convert_ms;
                                        g.generation = g.generation.wrapping_add(1);
                                        g.capture_count = g.capture_count.wrapping_add(1);
                                        g.connected = true;
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    eprintln!(
                                        "[schorl-native] mirror capture '{out_name}' interrupted ({e}); reconnecting..."
                                    );
                                    if let Ok(mut g) = shared.lock() {
                                        g.connected = false;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Ok(mut g) = shared.lock() {
                            g.connected = false;
                        }
                        eprintln!(
                            "[schorl-native] mirror capture connect '{requested_output}' failed ({e}); retrying in 500ms"
                        );
                        for _ in 0..10 {
                            if stop_bg.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MirrorCaptureWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct MirrorPanelRuntime {
    window_id: u32,
    requested_output: String,
    active_max_size: Option<(u32, u32)>,
    shared: Arc<Mutex<MirrorSharedFrame>>,
    worker: Option<MirrorCaptureWorker>,
    seen_gen: u64,
    frame_available: bool,
    scratch_yuv: Vec<u8>,
    stat_cap_start: u64,
    latest_cap_fps: f32,
}

impl MirrorPanelRuntime {
    fn new(
        window_id: u32,
        output: String,
        max_size: Option<(u32, u32)>,
        enabled: bool,
        capture_active: &Arc<AtomicBool>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(MirrorSharedFrame {
            output_name: output.clone(),
            ..MirrorSharedFrame::default()
        }));
        let worker = enabled.then(|| {
            MirrorCaptureWorker::spawn(
                output.clone(),
                max_size,
                Arc::clone(&shared),
                Arc::clone(capture_active),
            )
        });
        Self {
            window_id,
            requested_output: output,
            active_max_size: max_size,
            shared,
            worker,
            seen_gen: 0,
            frame_available: false,
            scratch_yuv: Vec::new(),
            stat_cap_start: 0,
            latest_cap_fps: 0.0,
        }
    }

    fn reconfigure(
        &mut self,
        output: &str,
        max_size: Option<(u32, u32)>,
        enabled: bool,
        capture_active: &Arc<AtomicBool>,
    ) -> bool {
        if !enabled {
            if let Some(w) = self.worker.take() {
                w.shutdown();
            }
            self.frame_available = false;
            return false;
        }
        let need_restart = self.worker.is_none()
            || self.requested_output != output
            || self.active_max_size != max_size;
        if need_restart {
            if let Some(w) = self.worker.take() {
                w.shutdown();
            }
            self.requested_output = output.to_owned();
            self.active_max_size = max_size;
            self.seen_gen = 0;
            self.frame_available = false;
            if let Ok(mut g) = self.shared.lock() {
                g.generation = 0;
                g.connected = false;
                g.output_name = output.to_owned();
            }
            self.worker = Some(MirrorCaptureWorker::spawn(
                self.requested_output.clone(),
                self.active_max_size,
                Arc::clone(&self.shared),
                Arc::clone(capture_active),
            ));
            return true;
        }
        false
    }
}

fn sync_mirror_topology(
    layout: &CockpitLayout,
    runtimes: &mut Vec<MirrorPanelRuntime>,
    mirror_atlas: &mut MirrorAtlas,
    capture_active: &Arc<AtomicBool>,
    panel_count_atomic: &Arc<AtomicUsize>,
) -> bool {
    let enabled_indices = layout.enabled_indices();
    let enabled_roles: Vec<PanelRole> = enabled_indices
        .iter()
        .map(|&i| layout.panels[i].role)
        .collect();
    let enabled_count = enabled_indices.len();
    panel_count_atomic.store(enabled_count, Ordering::Relaxed);

    let atlas_changed = if enabled_count >= 2 {
        mirror_atlas.configure(&enabled_roles, layout.resolution_mode)
    } else {
        false
    };

    // Align runtime vector with layout.panels by window_id.
    runtimes.retain(|rt| layout.panels.iter().any(|p| p.window_id == rt.window_id));
    let mut restarted_any = false;
    for (idx, panel) in layout.panels.iter().enumerate() {
        let desired_max = if !panel.enabled {
            panel.max_size_override
        } else if enabled_count >= 2 {
            let slot_pos = enabled_indices
                .iter()
                .position(|&ei| ei == idx)
                .unwrap_or(0);
            let budget = mirror_atlas.budgets().get(slot_pos).copied().unwrap_or(
                schorl::native_cockpit::AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: mirror_atlas.width(),
                    max_h: mirror_atlas.height(),
                },
            );
            effective_capture_max_size(budget, panel.role, enabled_count, panel.max_size_override)
        } else {
            panel.max_size_override
        };

        if let Some(rt) = runtimes.iter_mut().find(|r| r.window_id == panel.window_id) {
            if rt.reconfigure(&panel.output, desired_max, panel.enabled, capture_active) {
                restarted_any = true;
            }
        } else {
            runtimes.push(MirrorPanelRuntime::new(
                panel.window_id,
                panel.output.clone(),
                desired_max,
                panel.enabled,
                capture_active,
            ));
            restarted_any = true;
        }
    }

    // Keep runtimes in the same order as layout.panels.
    let order: HashMap<u32, usize> = layout
        .panels
        .iter()
        .enumerate()
        .map(|(i, p)| (p.window_id, i))
        .collect();
    runtimes.sort_by_key(|rt| order.get(&rt.window_id).copied().unwrap_or(usize::MAX));

    atlas_changed || restarted_any
}

fn run_cockpit_hook(cmd: &str, action: &str) -> bool {
    match Command::new("sh").args(["-c", cmd]).status() {
        Ok(st) if st.success() => {
            eprintln!("[schorl-native] {action} hook completed cleanly");
            true
        }
        Ok(st) => {
            eprintln!("[schorl-native] {action} hook exited with {st}");
            false
        }
        Err(e) => {
            eprintln!("[schorl-native] {action} hook failed to launch: {e}");
            false
        }
    }
}

#[derive(Default)]
struct RestoreRetry {
    due: Option<Instant>,
    failures: u32,
}

impl RestoreRetry {
    fn arm(&mut self, now: Instant, delay: Duration) {
        self.due = now.checked_add(delay);
        self.failures = 0;
    }

    fn poll(&mut self, now: Instant, restore: impl FnOnce() -> bool) {
        if self.due.is_none_or(|due| now < due) {
            return;
        }
        if restore() {
            self.due = None;
            return;
        }
        self.failures += 1;
        if self.failures > 5 {
            self.due = None;
            return;
        }
        let delay_ms = 1_000 << (self.failures - 1);
        let jitter_ms = RandomState::new().hash_one(self.failures) % (delay_ms / 4 + 1);
        self.due = Instant::now().checked_add(Duration::from_millis(delay_ms + jitter_ms));
    }
}

#[derive(Default)]
struct MirrorPresence {
    confirmed: bool,
    restore: RestoreRetry,
}

impl MirrorPresence {
    fn disconnect(&mut self, now: Instant, grace: Duration) {
        if std::mem::take(&mut self.confirmed) {
            self.restore.arm(now, grace);
        }
    }

    fn confirm(&mut self, pose: &HeadPosePacket, activate: impl FnOnce() -> bool) -> bool {
        if self.confirmed || !valid_head_pose(pose) {
            return true;
        }
        self.confirmed = activate();
        if self.confirmed {
            self.restore = RestoreRetry::default();
        } else {
            self.restore.arm(Instant::now(), Duration::ZERO);
        }
        self.confirmed
    }
}

fn valid_head_pose(pose: &HeadPosePacket) -> bool {
    pose.pos.iter().chain(&pose.quat).all(|v| v.is_finite())
        && (0.5..=1.5).contains(&pose.quat.iter().map(|v| v * v).sum::<f32>())
}

fn notify_ready() -> io::Result<()> {
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    notify_ready_to(&socket)
}

fn notify_ready_to(socket: &std::ffi::OsStr) -> io::Result<()> {
    let address = match socket.as_bytes().strip_prefix(b"@") {
        Some(name) => UnixSocketAddr::from_abstract_name(name)?,
        None => UnixSocketAddr::from_pathname(socket)?,
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

fn run_mirror_mode(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let listener = NativeListener::bind(&cfg.bind, cfg.lan_interface.as_deref())?;
    let mut layout = CockpitLayout::from_specs(
        &cfg.mirror_panels,
        cfg.panel_width_m,
        cfg.panel_distance_m,
        cfg.cockpit_preset,
        cfg.resolution_mode,
    );
    let mut mirror_atlas = MirrorAtlas::new(cfg.atlas_w, cfg.atlas_h);
    let capture_active = Arc::new(AtomicBool::new(false));
    let panel_count_atomic = Arc::new(AtomicUsize::new(layout.enabled_count()));
    let mut runtimes: Vec<MirrorPanelRuntime> = Vec::new();
    sync_mirror_topology(
        &layout,
        &mut runtimes,
        &mut mirror_atlas,
        &capture_active,
        &panel_count_atomic,
    );

    // Wait briefly for initial frame(s) so single-panel encoder starts at exact output resolution.
    let multi_initial = layout.enabled_count() >= 2;
    let (mut enc_w, mut enc_h) = (mirror_atlas.width(), mirror_atlas.height());
    if !multi_initial {
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(3) {
            if let Some(rt) = runtimes.first()
                && let Ok(g) = rt.shared.lock()
                && g.generation > 0
                && g.width >= 16
                && g.height >= 16
            {
                enc_w = g.width;
                enc_h = g.height;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    let local_addr = listener.local_addr()?;
    eprintln!(
        "[schorl-native] MIRROR MODE listening on tcp://{local_addr} (panels={}, preset={}, res_mode={})",
        layout.enabled_count(),
        layout.preset.as_str(),
        layout.resolution_mode.as_str()
    );

    let _discovery_beacon = if let (Some(dport), Some(interface), SocketAddr::V4(address)) =
        (cfg.discovery_port, cfg.lan_interface.as_deref(), local_addr)
    {
        Some(LanDiscoveryBeacon::spawn(
            address,
            dport,
            "mirror",
            Arc::clone(&panel_count_atomic),
            interface,
        )?)
    } else {
        None
    };

    let _ = fs::remove_file(&cfg.ctl_sock);
    let ctl_listener = match UnixListener::bind(&cfg.ctl_sock) {
        Ok(u) => {
            let _ = u.set_nonblocking(true);
            eprintln!("[schorl-native] control socket: {}", cfg.ctl_sock.display());
            Some(u)
        }
        Err(e) => {
            eprintln!(
                "[schorl-native] control socket bind failed ({}): {e}",
                cfg.ctl_sock.display()
            );
            None
        }
    };

    let mut encoder = start_encoder(&cfg, enc_w, enc_h)?;
    notify_ready()?;
    eprintln!(
        "[schorl-native] H.264 BT.709 mirror encoder ready: {} ({}x{}, qp={}, max_bitrate={:?} Mbps)",
        encoder.backend().as_str(),
        enc_w,
        enc_h,
        encoder.qp(),
        encoder.max_bitrate_mbps()
    );

    let (mut shader_src, mut shader_mtime) =
        load_shader_text(cfg.shader_path.as_ref(), PURE_BLACK_SHADER_SRC);
    let mut shader_id: u32 = 1;
    let mut last_shader_check = Instant::now();

    let mut head_anchor = HeadAnchor::default();
    let mut has_head_pose = false;
    let mut initial_head_centered = false;
    let mut last_head_pose_at: Option<Instant> = None;
    let mut last_centered_anchor: Option<HeadAnchor> = None;
    let mut settle_recenter_at: Option<Instant> = None;
    let mut settle_recenter_count: u8 = 0;

    let mut controller = MirrorControllerState::new();

    let mut client: Option<ConnectedClient> = None;
    let mut presence = MirrorPresence::default();
    let restore_delay = Duration::from_secs(cfg.disconnect_restore_secs);

    let mut frame_seq: u32 = 0;
    let mut single_local_yuv: Vec<u8> = Vec::new();
    let mut frame_dirty = false;
    let mut layout_dirty = true;
    let mut needs_keyframe = false;
    let mut needs_tail_flush = false;
    let started = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);

    // Rolling host capture/encode telemetry (1s window)
    let mut stat_window_start = Instant::now();
    let mut stat_enc_frames: u32 = 0;
    let mut latest_enc_fps: f32 = 0.0;
    let mut latest_disp_fps: f32 = 0.0;
    let mut latest_dec_fps: f32 = 0.0;
    let mut latest_gpu_ms: f32 = 0.0;

    loop {
        // 1. Control socket commands (backwards-compatible + multi-panel cockpit extensions)
        if let Some(ctl) = ctl_listener.as_ref() {
            while let Ok((mut conn, _)) = ctl.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone()?);
                if reader.read_line(&mut line).is_ok() {
                    let reply = match parse_ctl_command(&line) {
                        Ok(CtlCommand::Recenter) => {
                            controller.cancel_grab();
                            settle_recenter_at = None;
                            last_centered_anchor = Some(head_anchor);
                            layout_dirty = true;
                            let main_w = layout
                                .panels
                                .first()
                                .map_or(DEFAULT_MAIN_WIDTH_M, |p| p.width_m);
                            eprintln!(
                                "[schorl-native] ctl recentered {} panel(s) (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                                layout.enabled_count(),
                                head_anchor.pos.x,
                                head_anchor.pos.y,
                                head_anchor.pos.z,
                                head_anchor.forward_yaw.to_degrees()
                            );
                            format!(
                                "ok recentered panels={} width={main_w:.2}m dist={:.2}m\n",
                                layout.enabled_count(),
                                layout.distance_m
                            )
                        }
                        Ok(CtlCommand::SwitchOutput(name)) => {
                            if let Some(p0) = layout.panels.first_mut() {
                                p0.output = name.clone();
                            }
                            sync_mirror_topology(
                                &layout,
                                &mut runtimes,
                                &mut mirror_atlas,
                                &capture_active,
                                &panel_count_atomic,
                            );
                            needs_keyframe = true;
                            frame_dirty = true;
                            layout_dirty = true;
                            format!("ok switching mirror output to {name}\n")
                        }
                        Ok(CtlCommand::Size {
                            width_m,
                            distance_m,
                        }) => {
                            if let Some(p0) = layout.panels.first_mut() {
                                p0.width_m = width_m;
                            }
                            if let Some(d) = distance_m {
                                layout.distance_m = d;
                            }
                            layout_dirty = true;
                            let sz = layout
                                .panels
                                .first()
                                .map_or([width_m, width_m * 9.0 / 16.0], |p| p.size_m());
                            format!(
                                "ok size={:.2}x{:.2}m dist={:.2}m\n",
                                sz[0], sz[1], layout.distance_m
                            )
                        }
                        Ok(CtlCommand::MaxSize(ms)) => {
                            if let Some(p0) = layout.panels.first_mut() {
                                p0.max_size_override = ms;
                            }
                            sync_mirror_topology(
                                &layout,
                                &mut runtimes,
                                &mut mirror_atlas,
                                &capture_active,
                                &panel_count_atomic,
                            );
                            needs_keyframe = true;
                            frame_dirty = true;
                            layout_dirty = true;
                            format!("ok max-size={ms:?}\n")
                        }
                        Ok(CtlCommand::Preset(preset)) => {
                            controller.cancel_grab();
                            layout.apply_preset(preset);
                            sync_mirror_topology(
                                &layout,
                                &mut runtimes,
                                &mut mirror_atlas,
                                &capture_active,
                                &panel_count_atomic,
                            );
                            needs_keyframe = true;
                            frame_dirty = true;
                            layout_dirty = true;
                            format!(
                                "ok preset={} enabled={}\n",
                                preset.as_str(),
                                layout.enabled_count()
                            )
                        }
                        Ok(CtlCommand::PanelSize { target, width_m }) => {
                            if let Some(idx) = layout.find_panel(&target) {
                                layout.panels[idx].width_m = width_m;
                                let sz = layout.panels[idx].size_m();
                                layout_dirty = true;
                                format!(
                                    "ok panel={} size={:.2}x{:.2}m\n",
                                    layout.panels[idx].output, sz[0], sz[1]
                                )
                            } else {
                                format!("err panel '{target}' not found\n")
                            }
                        }
                        Ok(CtlCommand::PanelOffset { target, offset }) => {
                            if let Some(idx) = layout.find_panel(&target) {
                                layout.panels[idx].offset_m = offset;
                                layout_dirty = true;
                                format!(
                                    "ok panel={} offset=({:.2},{:.2},{:.2})\n",
                                    layout.panels[idx].output, offset.x, offset.y, offset.z
                                )
                            } else {
                                format!("err panel '{target}' not found\n")
                            }
                        }
                        Ok(CtlCommand::PanelAngle {
                            target,
                            yaw_deg,
                            pitch_deg,
                        }) => {
                            if let Some(idx) = layout.find_panel(&target) {
                                layout.panels[idx].yaw_deg = yaw_deg;
                                layout.panels[idx].pitch_deg = pitch_deg;
                                layout.clear_panel_custom_orientation(idx);
                                layout_dirty = true;
                                format!(
                                    "ok panel={} yaw={yaw_deg:.1} pitch={pitch_deg:.1}\n",
                                    layout.panels[idx].output
                                )
                            } else {
                                format!("err panel '{target}' not found\n")
                            }
                        }
                        Ok(CtlCommand::PanelMaxSize { target, max_size }) => {
                            if let Some(idx) = layout.find_panel(&target) {
                                layout.panels[idx].max_size_override = max_size;
                                sync_mirror_topology(
                                    &layout,
                                    &mut runtimes,
                                    &mut mirror_atlas,
                                    &capture_active,
                                    &panel_count_atomic,
                                );
                                needs_keyframe = true;
                                frame_dirty = true;
                                layout_dirty = true;
                                format!(
                                    "ok panel={} max-size={max_size:?}\n",
                                    layout.panels[idx].output
                                )
                            } else {
                                format!("err panel '{target}' not found\n")
                            }
                        }
                        Ok(CtlCommand::ResolutionMode(mode)) => {
                            layout.resolution_mode = mode;
                            sync_mirror_topology(
                                &layout,
                                &mut runtimes,
                                &mut mirror_atlas,
                                &capture_active,
                                &panel_count_atomic,
                            );
                            needs_keyframe = true;
                            frame_dirty = true;
                            layout_dirty = true;
                            format!("ok resolution-mode={}\n", mode.as_str())
                        }
                        Ok(CtlCommand::AddPanel(spec)) => match layout.add_panel(spec) {
                            Ok(idx) => {
                                let name = layout.panels[idx].output.clone();
                                let role = layout.panels[idx].role.as_str();
                                sync_mirror_topology(
                                    &layout,
                                    &mut runtimes,
                                    &mut mirror_atlas,
                                    &capture_active,
                                    &panel_count_atomic,
                                );
                                needs_keyframe = true;
                                frame_dirty = true;
                                layout_dirty = true;
                                format!(
                                    "ok added panel={name} role={role} total={}\n",
                                    layout.panels.len()
                                )
                            }
                            Err(msg) => format!("err {msg}\n"),
                        },
                        Ok(CtlCommand::RemovePanel(target)) => match layout.remove_panel(&target) {
                            Ok(removed) => {
                                controller.cancel_grab_if_window(removed.window_id);
                                sync_mirror_topology(
                                    &layout,
                                    &mut runtimes,
                                    &mut mirror_atlas,
                                    &capture_active,
                                    &panel_count_atomic,
                                );
                                needs_keyframe = true;
                                frame_dirty = true;
                                layout_dirty = true;
                                format!(
                                    "ok removed panel={} remaining={}\n",
                                    removed.output,
                                    layout.panels.len()
                                )
                            }
                            Err(msg) => format!("err {msg}\n"),
                        },
                        Ok(CtlCommand::Status) => format_mirror_status(
                            &layout,
                            &runtimes,
                            &mirror_atlas,
                            &encoder,
                            enc_w,
                            enc_h,
                            client.is_some(),
                            latest_enc_fps,
                            latest_disp_fps,
                            latest_dec_fps,
                            latest_gpu_ms,
                        ),
                        Err(msg) => format!("err {msg}\n"),
                    };
                    let _ = conn.write_all(reply.as_bytes());
                }
            }
        }

        // 2. Hot-reload shader file on change
        if let Some(path) = cfg.shader_path.as_ref()
            && last_shader_check.elapsed() >= Duration::from_millis(150)
        {
            last_shader_check = Instant::now();
            if let Ok(meta) = fs::metadata(path)
                && let Ok(mtime) = meta.modified()
                && shader_mtime != Some(mtime)
                && let Ok(new_src) = fs::read_to_string(path)
            {
                shader_mtime = Some(mtime);
                if new_src != shader_src {
                    shader_src = new_src;
                    shader_id += 1;
                    eprintln!(
                        "[schorl-native] hot-reloading shader #{shader_id} from {}",
                        path.display()
                    );
                    if let Some(c) = client.as_mut()
                        && let Err(e) = write_shader_source(&mut c.writer, shader_id, &shader_src)
                    {
                        eprintln!("[schorl-native] client disconnected on shader push: {e}");
                        client = None;
                        presence.disconnect(Instant::now(), restore_delay);
                    }
                }
            }
        }

        // 3. Accept incoming Quest 3 connection (USB wired or Wi-Fi LAN)
        match listener.accept() {
            Ok((stream, peer)) => match stream.try_clone() {
                Ok(reader_stream) => {
                    eprintln!("[schorl-native] Quest 3 client connected from {peer}");
                    let mut connected = ConnectedClient::new(stream, reader_stream);
                    let init_ok =
                        write_shader_source(&mut connected.writer, shader_id, &shader_src).is_ok()
                            && write_host_cursor(&mut connected.writer, 0, 0.5, 0.5, 0).is_ok();
                    if init_ok {
                        presence.disconnect(Instant::now(), restore_delay);
                        client = Some(connected);
                        controller.reset();
                        layout_dirty = true;
                        needs_keyframe = true;
                        frame_dirty = true;
                        initial_head_centered = false;
                        last_head_pose_at = None;
                        settle_recenter_at = None;
                    }
                }
                Err(e) => eprintln!("[schorl-native] stream clone failed: {e}"),
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => eprintln!("[schorl-native] accept error: {e}"),
        }

        // 4. Drain Quest 3 client messages
        let mut disconnect = false;
        let mut ctrl_events = Vec::new();
        let mut head_event: Option<HeadPosePacket> = None;
        if let Some(c) = client.as_ref() {
            loop {
                match c.rx.try_recv() {
                    Ok(Ok(Some(ClientMessage::Controller(ctrl)))) => ctrl_events.push(ctrl),
                    Ok(Ok(Some(ClientMessage::HeadPose(hp)))) => {
                        if valid_head_pose(&hp) {
                            head_event = Some(hp);
                        }
                    }
                    Ok(Ok(Some(ClientMessage::ReqKeyframe))) => {
                        needs_keyframe = true;
                    }
                    Ok(Ok(Some(ClientMessage::ShaderStatus(st)))) => {
                        if st.ok {
                            eprintln!("[quest3] shader #{} compiled & active!", st.shader_id);
                        } else {
                            eprintln!(
                                "[quest3] shader #{} COMPILE ERROR (kept previous):\n{}",
                                st.shader_id, st.log
                            );
                        }
                    }
                    Ok(Ok(Some(ClientMessage::Telemetry(tel)))) => {
                        latest_disp_fps = tel.display_fps;
                        latest_dec_fps = tel.decode_fps;
                        latest_gpu_ms = tel.gpu_frame_ms;
                        let primary_cap_fps = runtimes.first().map_or(0.0, |rt| rt.latest_cap_fps);
                        eprintln!(
                            "[quest3] display={:.1} fps  decode={:.1} fps  host_cap={:.1} fps  host_enc={:.1} fps  frame={:.2} ms  drops={}  shader=#{}  panels={}",
                            tel.display_fps,
                            tel.decode_fps,
                            primary_cap_fps,
                            latest_enc_fps,
                            tel.gpu_frame_ms,
                            tel.decode_drops,
                            tel.active_shader_id,
                            layout.enabled_count()
                        );
                    }
                    Ok(Ok(None)) => {
                        eprintln!("[schorl-native] Quest 3 client disconnected cleanly");
                        disconnect = true;
                        break;
                    }
                    Ok(Err(e)) => {
                        eprintln!("[schorl-native] Quest 3 read error: {e}");
                        disconnect = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnect = true;
                        break;
                    }
                }
            }
        }
        if disconnect || client.as_ref().is_some_and(ConnectedClient::reader_ended) {
            client = None;
            head_event = None;
            ctrl_events.clear();
            controller.reset();
            presence.disconnect(Instant::now(), restore_delay);
        }

        // A transport (including adb reverse) can connect before the headset is in use.
        if let Some(connected) = client.as_ref()
            && let Some(pose) = head_event.as_ref()
            && !presence.confirm(pose, || {
                connected.confirm_activation(|| {
                    cfg.on_reconnect_cmd
                        .as_deref()
                        .is_none_or(|cmd| run_cockpit_hook(cmd, "headset activation"))
                })
            })
        {
            client = None;
            head_event = None;
            ctrl_events.clear();
            controller.reset();
        }

        if !presence.confirmed
            && let Some(cmd) = cfg.on_disconnect_cmd.as_deref()
        {
            presence.restore.poll(Instant::now(), || {
                run_cockpit_hook(cmd, "physical 4K restore")
            });
        }

        // 5. Automatic mount/resume eye-level cockpit recenter + 0.65s settle recenter
        if let Some(hp) = head_event {
            let now = Instant::now();
            let resumed_after_gap = last_head_pose_at
                .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(1500));
            last_head_pose_at = Some(now);
            head_anchor = HeadAnchor {
                pos: Vec3::new(hp.pos[0], hp.pos[1], hp.pos[2]),
                forward_yaw: forward_yaw_from_quat(hp.quat),
            };
            has_head_pose = true;
            if !initial_head_centered || resumed_after_gap {
                initial_head_centered = true;
                last_centered_anchor = Some(head_anchor);
                settle_recenter_at = Some(now + Duration::from_millis(650));
                settle_recenter_count = 0;
                layout_dirty = true;
                eprintln!(
                    "[schorl-native] auto-centered {} cockpit panel(s) ({}, pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                    layout.enabled_count(),
                    if resumed_after_gap {
                        "mount/resume"
                    } else {
                        "initial"
                    },
                    head_anchor.pos.x,
                    head_anchor.pos.y,
                    head_anchor.pos.z,
                    head_anchor.forward_yaw.to_degrees()
                );
            }
        }

        if let Some(due) = settle_recenter_at
            && Instant::now() >= due
            && has_head_pose
        {
            let drifted = last_centered_anchor.is_none_or(|prev| {
                let dp = head_anchor.pos.sub(prev.pos).length();
                let mut dyaw = (head_anchor.forward_yaw - prev.forward_yaw).abs();
                if dyaw > std::f32::consts::PI {
                    dyaw = std::f32::consts::TAU - dyaw;
                }
                dp > 0.08 || dyaw > 10.0f32.to_radians()
            });
            if drifted {
                last_centered_anchor = Some(head_anchor);
                layout_dirty = true;
                eprintln!(
                    "[schorl-native] settle-recentered {} cockpit panel(s) (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                    layout.enabled_count(),
                    head_anchor.pos.x,
                    head_anchor.pos.y,
                    head_anchor.pos.z,
                    head_anchor.forward_yaw.to_degrees()
                );
                if settle_recenter_count < 2 {
                    settle_recenter_count += 1;
                    settle_recenter_at = Some(Instant::now() + Duration::from_millis(650));
                } else {
                    settle_recenter_at = None;
                }
            } else {
                settle_recenter_at = None;
            }
        }

        // 6. Quest controller multi-panel adjustment (B/Y clear custom orientations + recenter,
        //    Grip+Wrist+Stick move/rotate/distance/resize hit panel)
        for ctrl in ctrl_events {
            if controller.process_controller(
                &mut layout,
                &mut last_centered_anchor,
                head_anchor,
                has_head_pose,
                ctrl,
            ) {
                layout_dirty = true;
            }
        }

        // 7. Pull newly captured frames (zero-copy swap for single panel, planar YUV blit for multi)
        let enabled_indices = layout.enabled_indices();
        let multi_mode = enabled_indices.len() >= 2;
        let mut any_frame_ready = false;

        if !multi_mode {
            if let Some(&pidx) = enabled_indices.first()
                && let Some(rt) = runtimes.get_mut(pidx)
            {
                let mut new_dims: Option<(u32, u32)> = None;
                if let Ok(mut g) = rt.shared.lock() {
                    if g.generation > 0 && g.width >= 16 && g.height >= 16 && !g.yuv420p.is_empty()
                    {
                        if !rt.frame_available {
                            rt.frame_available = true;
                            layout_dirty = true;
                        }
                        if g.generation != rt.seen_gen || single_local_yuv.is_empty() {
                            new_dims = Some((g.width, g.height));
                            // Zero-copy pointer swap (< 1us lock hold instead of 12.4MB memcpy)
                            std::mem::swap(&mut single_local_yuv, &mut g.yuv420p);
                            rt.seen_gen = g.generation;
                            frame_dirty = true;
                        }
                    } else if !g.connected && rt.frame_available {
                        rt.frame_available = false;
                        layout_dirty = true;
                    }
                }
                if let Some((nw, nh)) = new_dims {
                    if layout.panels[pidx].pixel_w != nw || layout.panels[pidx].pixel_h != nh {
                        layout.panels[pidx].pixel_w = nw;
                        layout.panels[pidx].pixel_h = nh;
                        layout_dirty = true;
                    }
                    if nw != enc_w || nh != enc_h {
                        enc_w = nw;
                        enc_h = nh;
                        layout_dirty = true;
                        needs_keyframe = true;
                        encoder = start_encoder(&cfg, enc_w, enc_h)?;
                        eprintln!(
                            "[schorl-native] reconfigured mirror encoder -> {}x{} ({})",
                            enc_w,
                            enc_h,
                            encoder.backend().as_str()
                        );
                    }
                }
                any_frame_ready = rt.frame_available && !single_local_yuv.is_empty();
            }
        } else {
            // Ensure encoder matches fixed 16-aligned atlas dimensions (e.g. 3840x2160).
            let (aw, ah) = (mirror_atlas.width(), mirror_atlas.height());
            if enc_w != aw || enc_h != ah {
                enc_w = aw;
                enc_h = ah;
                needs_keyframe = true;
                layout_dirty = true;
                encoder = start_encoder(&cfg, enc_w, enc_h)?;
                eprintln!(
                    "[schorl-native] reconfigured multi-panel atlas encoder -> {}x{} ({})",
                    enc_w,
                    enc_h,
                    encoder.backend().as_str()
                );
            }

            for (slot_idx, &pidx) in enabled_indices.iter().enumerate() {
                if let Some(rt) = runtimes.get_mut(pidx) {
                    let mut swapped_frame: Option<(u32, u32)> = None;
                    let mut disconnected_now = false;
                    if let Ok(mut g) = rt.shared.lock() {
                        if g.generation > 0
                            && g.width >= 16
                            && g.height >= 16
                            && !g.yuv420p.is_empty()
                        {
                            if !rt.frame_available {
                                rt.frame_available = true;
                                layout_dirty = true;
                            }
                            if g.generation != rt.seen_gen {
                                std::mem::swap(&mut rt.scratch_yuv, &mut g.yuv420p);
                                rt.seen_gen = g.generation;
                                swapped_frame = Some((g.width, g.height));
                            }
                        } else if !g.connected && rt.frame_available {
                            rt.frame_available = false;
                            disconnected_now = true;
                            layout_dirty = true;
                        }
                    }
                    if disconnected_now {
                        mirror_atlas.clear_slot(slot_idx);
                        frame_dirty = true;
                    }
                    if let Some((sw, sh)) = swapped_frame {
                        if layout.panels[pidx].pixel_w != sw || layout.panels[pidx].pixel_h != sh {
                            layout.panels[pidx].pixel_w = sw;
                            layout.panels[pidx].pixel_h = sh;
                            layout_dirty = true;
                        }
                        if mirror_atlas.blit_yuv420p_slot(slot_idx, &rt.scratch_yuv, sw, sh) {
                            layout_dirty = true;
                        }
                        frame_dirty = true;
                    }
                    if rt.frame_available {
                        any_frame_ready = true;
                    }
                }
            }
        }

        // 8. Push multi-panel SCENE_LAYOUT whenever pose/size/grab/UV changes
        if layout_dirty && let Some(c) = client.as_mut() {
            let active_anchor = last_centered_anchor.unwrap_or(head_anchor);
            let poses = layout.compute_world_poses(active_anchor);
            let mut entries = Vec::with_capacity(poses.len());
            for (slot_idx, (pidx, pose)) in poses.into_iter().enumerate() {
                let mapped = runtimes.get(pidx).is_some_and(|rt| rt.frame_available);
                let mut flags = 0u32;
                if pidx == 0 {
                    flags |= WIN_FLAG_FOCUSED;
                }
                if mapped {
                    flags |= WIN_FLAG_MAPPED;
                }
                if controller.active_grab_window_id() == Some(pose.window_id) {
                    flags |= WIN_FLAG_GRABBED;
                }
                let uv_rect = if multi_mode {
                    mirror_atlas
                        .slot(slot_idx)
                        .map_or([0.0, 0.0, 1.0, 1.0], |s| s.uv_rect)
                } else {
                    slot_uv_rect(enc_w, enc_h, 0, 0, enc_w, enc_h)
                };
                entries.push(SceneWindowEntry {
                    window_id: pose.window_id,
                    pos: [pose.pos.x, pose.pos.y, pose.pos.z],
                    quat: [pose.quat.x, pose.quat.y, pose.quat.z, pose.quat.w],
                    size_m: pose.size_m,
                    uv_rect,
                    flags,
                    pixel_w: layout.panels[pidx].pixel_w,
                    pixel_h: layout.panels[pidx].pixel_h,
                });
            }
            if let Err(e) = write_scene_layout(&mut c.writer, &entries) {
                eprintln!("[schorl-native] layout write failed: {e}");
                client = None;
                presence.disconnect(Instant::now(), restore_delay);
            } else {
                layout_dirty = false;
            }
        }

        // 9. Encode & push VIDEO_FRAME (damage-driven: 0% CPU when static, 60-90Hz when active)
        let mut did_work = false;
        let encode_min_interval = if encoder.backend() == EncoderBackend::Vaapi {
            Duration::from_millis(9)
        } else {
            Duration::from_millis(14)
        };
        if any_frame_ready && let Some(c) = client.as_mut() {
            let interval_ok = last_encode.elapsed() >= encode_min_interval;
            let flush_tail = needs_tail_flush && !frame_dirty && interval_ok;
            if needs_keyframe || (frame_dirty && interval_ok) || flush_tail {
                let was_dirty = frame_dirty || needs_keyframe;
                if needs_keyframe {
                    if let Err(e) = encoder.reset_for_keyframe() {
                        eprintln!("[schorl-native] encoder reset failed: {e}");
                    }
                    needs_keyframe = false;
                }
                let yuv_slice: &[u8] = if multi_mode {
                    mirror_atlas.yuv420p()
                } else {
                    &single_local_yuv
                };
                let encoded = match encoder.encode_yuv420p(yuv_slice) {
                    Ok(u) => Some(u),
                    Err(e) if encoder.backend() == EncoderBackend::Vaapi => {
                        eprintln!("[schorl-native] h264_vaapi encode error ({e})");
                        if let Some((new_enc, u)) =
                            fallback_encoder_after_vaapi_error(&cfg, enc_w, enc_h, yuv_slice)
                        {
                            encoder = new_enc;
                            Some(u)
                        } else {
                            None
                        }
                    }
                    Err(e) => {
                        eprintln!("[schorl-native] mirror encode error: {e}");
                        None
                    }
                };
                if let Some(unit) = encoded {
                    did_work = true;
                    frame_dirty = false;
                    mirror_atlas.clear_dirty();
                    needs_tail_flush = was_dirty;
                    last_encode = Instant::now();
                    stat_enc_frames += 1;
                    frame_seq = frame_seq.wrapping_add(1);
                    let pts_us = started.elapsed().as_micros() as u64;
                    if let Err(e) = write_video_frame(
                        &mut c.writer,
                        enc_w as u16,
                        enc_h as u16,
                        frame_seq,
                        pts_us,
                        unit.is_keyframe,
                        &unit.annex_b,
                    ) {
                        eprintln!("[schorl-native] video write failed: {e}");
                        client = None;
                        presence.disconnect(Instant::now(), restore_delay);
                    }
                }
            }
        }

        capture_active.store(client.is_some(), Ordering::Relaxed);

        let stat_dt = stat_window_start.elapsed().as_secs_f32();
        if stat_dt >= 1.0 {
            for rt in &mut runtimes {
                let cap_now = rt.shared.lock().map(|g| g.capture_count).unwrap_or(0);
                rt.latest_cap_fps = (cap_now.saturating_sub(rt.stat_cap_start) as f32) / stat_dt;
                rt.stat_cap_start = cap_now;
            }
            latest_enc_fps = (stat_enc_frames as f32) / stat_dt;
            stat_enc_frames = 0;
            stat_window_start = Instant::now();
        }

        if !did_work {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_mirror_status(
    layout: &CockpitLayout,
    runtimes: &[MirrorPanelRuntime],
    atlas: &MirrorAtlas,
    encoder: &NativeH264Encoder,
    enc_w: u32,
    enc_h: u32,
    client_connected: bool,
    enc_fps: f32,
    disp_fps: f32,
    dec_fps: f32,
    gpu_ms: f32,
) -> String {
    let enabled_indices = layout.enabled_indices();
    let multi_mode = enabled_indices.len() >= 2;
    let p0_sz = layout.panels.first().map_or(
        [DEFAULT_MAIN_WIDTH_M, DEFAULT_MAIN_WIDTH_M * 9.0 / 16.0],
        |p| p.size_m(),
    );
    let (out0, back0, gen0, cap_ms0, conv_ms0, cap_fps0) = runtimes
        .first()
        .map(|rt| {
            let (o, b, g, cm, cvm) = rt
                .shared
                .lock()
                .map(|s| {
                    (
                        s.output_name.clone(),
                        s.backend.clone(),
                        s.generation,
                        s.last_capture_ms,
                        s.last_convert_ms,
                    )
                })
                .unwrap_or_default();
            (o, b, g, cm, cvm, rt.latest_cap_fps)
        })
        .unwrap_or_default();

    let mut out = format!(
        "mode={} preset={} res_mode={} panels={} output={out0} backend={back0} encoder={} res={enc_w}x{enc_h} qp={} \
         max_bitrate={:?} panel={:.2}x{:.2}m@{:.2}m client={client_connected} \
         cap_fps={cap_fps0:.1} enc_fps={enc_fps:.1} disp_fps={disp_fps:.1} dec_fps={dec_fps:.1} \
         gpu_ms={gpu_ms:.2} gen={gen0} cap_ms={cap_ms0:.1} conv_ms={conv_ms0:.1}\n",
        if multi_mode { "multi" } else { "single" },
        layout.preset.as_str(),
        layout.resolution_mode.as_str(),
        layout.enabled_count(),
        encoder.backend().as_str(),
        encoder.qp(),
        encoder.max_bitrate_mbps(),
        p0_sz[0],
        p0_sz[1],
        layout.distance_m,
    );

    if layout.panels.len() > 1 {
        for (idx, panel) in layout.panels.iter().enumerate() {
            let slot_desc = if !panel.enabled {
                "disabled".to_owned()
            } else if multi_mode {
                let slot_pos = enabled_indices
                    .iter()
                    .position(|&ei| ei == idx)
                    .unwrap_or(0);
                atlas.slot(slot_pos).map_or_else(
                    || "none".to_owned(),
                    |s| {
                        format!(
                            "{},{}@{}x{}(max={}x{})",
                            s.dst_x, s.dst_y, s.copy_w, s.copy_h, s.budget_w, s.budget_h
                        )
                    },
                )
            } else {
                format!("0,0@{enc_w}x{enc_h}")
            };
            let (conn, back, cap_ms, conv_ms, cap_fps) = runtimes
                .get(idx)
                .map(|rt| {
                    let (c, b, cm, cvm) = rt
                        .shared
                        .lock()
                        .map(|s| {
                            (
                                s.connected,
                                s.backend.clone(),
                                s.last_capture_ms,
                                s.last_convert_ms,
                            )
                        })
                        .unwrap_or_default();
                    (c, b, cm, cvm, rt.latest_cap_fps)
                })
                .unwrap_or_default();
            let sz = panel.size_m();
            out.push_str(&format!(
                "panel[{}] id={} output={} role={} enabled={} connected={} backend={back} \
                 res={}x{} atlas={slot_desc} size={:.2}x{:.2}m yaw={:.1} pitch={:.1} \
                 cap_fps={cap_fps:.1} cap_ms={cap_ms:.1} conv_ms={conv_ms:.1}\n",
                idx + 1,
                panel.window_id,
                panel.output,
                panel.role.as_str(),
                panel.enabled,
                conn,
                panel.pixel_w,
                panel.pixel_h,
                sz[0],
                sz[1],
                panel.yaw_deg,
                panel.pitch_deg,
            ));
        }
    }
    out
}

fn run(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let listener = NativeListener::bind(&cfg.bind, cfg.lan_interface.as_deref())?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let log: Arc<dyn schorl_core::log::LogSink> = Arc::new(StdoutJsonLogSink);
    let ids = Arc::new(Uuidv7IdGen);
    let journal = Journal::with_new_trace(Arc::clone(&clock), Arc::clone(&log), ids.as_ref())?;

    let (pixel_relay, inbox) = relay(Arc::clone(&clock));
    let mut setup = CompositorSetup::new(ids, journal);
    setup.importer = Box::new(pixel_relay);
    setup.default_window_size = cfg.window_size;
    // Advertise wl_shm only so GPU-capable clients (Firefox, Chromium, GTK4) render
    // cleanly into CPU-accessible buffers instead of sending unreadable dmabufs.
    setup.advertise_dmabuf = false;

    let mut compositor = HeadlessSession::start(setup)?;
    let socket_name = compositor.socket_name().to_owned();
    eprintln!("[schorl-native] Wayland compositor ready: WAYLAND_DISPLAY={socket_name}");

    let mut children: Vec<Child> = Vec::new();
    for argv in &cfg.exec_cmds {
        match spawn_client_cmd(argv, &socket_name) {
            Ok(child) => {
                eprintln!("[schorl-native] spawned client: {}", argv.join(" "));
                children.push(child);
            }
            Err(e) => {
                eprintln!("[schorl-native] failed to spawn {}: {e}", argv.join(" "));
            }
        }
    }

    let local_addr = listener.local_addr()?;
    eprintln!("[schorl-native] listening for Quest 3 native client on tcp://{local_addr}");
    eprintln!(
        "[schorl-native] USB shortcut: adb -s <QUEST_SERIAL> reverse tcp:{DEFAULT_PORT} tcp:{DEFAULT_PORT}"
    );

    let window_count_atomic = Arc::new(AtomicUsize::new(0));
    let _discovery_beacon = if let (Some(dport), Some(interface), SocketAddr::V4(address)) =
        (cfg.discovery_port, cfg.lan_interface.as_deref(), local_addr)
    {
        Some(LanDiscoveryBeacon::spawn(
            address,
            dport,
            "compositor",
            Arc::clone(&window_count_atomic),
            interface,
        )?)
    } else {
        None
    };

    let mut atlas = WindowAtlas::new(cfg.atlas_w, cfg.atlas_h);
    let mut encoder = start_encoder(&cfg, atlas.width(), atlas.height())?;
    eprintln!(
        "[schorl-native] H.264 BT.709 atlas encoder ready: {} ({}x{}, qp={})",
        encoder.backend().as_str(),
        atlas.width(),
        atlas.height(),
        encoder.qp()
    );

    let (mut shader_src, mut shader_mtime) =
        load_shader_text(cfg.shader_path.as_ref(), DEFAULT_SHADER_SRC);
    let mut shader_id: u32 = 1;
    let mut last_shader_check = Instant::now();

    let mut windows: HashMap<WindowId, WindowVisualState> = HashMap::new();
    let mut next_numeric_id: u32 = 1;
    let mut focused_window: Option<WindowId> = None;
    let mut grab: Option<ActiveGrab> = None;
    let mut zoom_saved: Option<ZoomSavedState> = None;
    let mut head_anchor = HeadAnchor::default();
    let mut has_head_pose = false;
    let mut initial_head_centered = false;
    let mut last_head_pose_at: Option<Instant> = None;
    let mut last_centered_anchor: Option<HeadAnchor> = None;
    let mut settle_recenter_at: Option<Instant> = None;
    let mut settle_recenter_count: u8 = 0;
    let mut host_cursor_uv: [f32; 2] = [0.5, 0.5];
    let mut host_cursor_pressed = false;
    let mut cursor_dirty = true;
    let mut cursor_urgent = false;
    let mut last_cursor_send = Instant::now() - Duration::from_secs(1);
    let mut prev_buttons: [u8; 2] = [0; 2];
    let mut last_ctrl_dir: [Option<Vec3>; 2] = [None, None];
    let mut last_host_input_at = Instant::now() - Duration::from_secs(10);

    let mut host_input = if cfg.enable_host_input {
        match NativeHostInput::open() {
            Ok(hi) => {
                eprintln!(
                    "[schorl-native] host keyboard/mouse/IME window enabled \
                     (F8: next win, Shift+F8: prev, F9: zoom, F10: recenter, C-A-t: foot, C-A-l: apps, C-A-b: chromium)"
                );
                Some(hi)
            }
            Err(e) => {
                eprintln!("[schorl-native] host keyboard window skipped ({e})");
                None
            }
        }
    } else {
        None
    };

    let mut client: Option<ConnectedClient> = None;
    let mut frame_seq: u32 = 0;
    let mut layout_dirty = true;
    let mut title_dirty = true;
    let mut needs_keyframe = false;
    let mut needs_tail_flush = false;
    let started = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut last_title_poll = Instant::now();

    loop {
        let elapsed = started.elapsed();
        let time_ms = u32::try_from(elapsed.as_millis() % u128::from(u32::MAX)).unwrap_or(0);

        // 1. Pump Wayland compositor + physical Linux keyboard/mouse/IME input
        compositor.turn(time_ms)?;
        let active_ids_pre: Vec<WindowId> = compositor
            .state()
            .windows()
            .iter()
            .map(|w| w.id().clone())
            .collect();

        if let Some(hi) = host_input.as_mut() {
            let mut close_req = false;
            for ev in hi.poll() {
                last_host_input_at = Instant::now();
                match ev {
                    NativeHostInputEvent::Key { keycode, state } => {
                        let _ = compositor.state_mut().press_key(keycode, state, time_ms);
                    }
                    NativeHostInputEvent::Motion { x, y } => {
                        host_cursor_uv = [(x as f32).clamp(0.0, 1.0), (y as f32).clamp(0.0, 1.0)];
                        cursor_dirty = true;
                        if let Some(fid) = focused_window.as_ref() {
                            let (pw, ph) = atlas
                                .cached_size(fid)
                                .unwrap_or((cfg.window_size.0 as u32, cfg.window_size.1 as u32));
                            let px = ((x * pw as f64).round() as i32)
                                .clamp(0, (pw as i32).saturating_sub(1));
                            let py = ((y * ph as f64).round() as i32)
                                .clamp(0, (ph as i32).saturating_sub(1));
                            let _ = compositor.state_mut().point_at_local(
                                fid,
                                PixelPoint { x: px, y: py },
                                time_ms,
                            );
                        }
                    }
                    NativeHostInputEvent::Button { button, state } => {
                        if button == PointerButton::Left {
                            host_cursor_pressed = state == ButtonState::Pressed;
                            cursor_dirty = true;
                            cursor_urgent = true;
                        }
                        let _ = compositor.state_mut().press_button(button, state, time_ms);
                    }
                    NativeHostInputEvent::Scroll {
                        horizontal,
                        vertical,
                    } => {
                        if compositor.state().pointer_target().is_none()
                            && let Some(fid) = focused_window.as_ref()
                        {
                            let _ = compositor.state_mut().point_at_local(
                                fid,
                                PixelPoint { x: 100, y: 100 },
                                time_ms,
                            );
                        }
                        let _ = compositor
                            .state_mut()
                            .scroll_pointer(horizontal, vertical, time_ms);
                    }
                    NativeHostInputEvent::ImePreedit {
                        text,
                        cursor_begin,
                        cursor_end,
                    } => {
                        compositor
                            .state()
                            .ime_preedit(text.as_deref(), cursor_begin, cursor_end);
                    }
                    NativeHostInputEvent::ImeCommit(text) => {
                        compositor.state().ime_commit(&text);
                    }
                    NativeHostInputEvent::FocusNextWindow => {
                        if !active_ids_pre.is_empty() {
                            let next_idx = focused_window
                                .as_ref()
                                .and_then(|f| active_ids_pre.iter().position(|id| id == f))
                                .map_or(0, |i| (i + 1) % active_ids_pre.len());
                            let next = active_ids_pre[next_idx].clone();
                            focused_window = Some(next.clone());
                            let _ = compositor.state_mut().focus_keyboard_on(Some(&next));
                            layout_dirty = true;
                            title_dirty = true;
                            cursor_dirty = true;
                            cursor_urgent = true;
                        }
                    }
                    NativeHostInputEvent::FocusPrevWindow => {
                        if !active_ids_pre.is_empty() {
                            let len = active_ids_pre.len();
                            let prev_idx = focused_window
                                .as_ref()
                                .and_then(|f| active_ids_pre.iter().position(|id| id == f))
                                .map_or(0, |i| (i + len - 1) % len);
                            let prev = active_ids_pre[prev_idx].clone();
                            focused_window = Some(prev.clone());
                            let _ = compositor.state_mut().focus_keyboard_on(Some(&prev));
                            layout_dirty = true;
                            title_dirty = true;
                            cursor_dirty = true;
                            cursor_urgent = true;
                        }
                    }
                    NativeHostInputEvent::ToggleZoomFocused => {
                        if let Some(saved) = zoom_saved.take() {
                            if let Some(st) = windows.get_mut(&saved.window_id) {
                                st.pos = saved.pos;
                                st.quat = saved.quat;
                                st.size_m = saved.size_m;
                                layout_dirty = true;
                                title_dirty = true;
                            }
                        } else if let Some(fid) = focused_window.as_ref()
                            && let Some(st) = windows.get_mut(fid)
                        {
                            zoom_saved = Some(ZoomSavedState {
                                window_id: fid.clone(),
                                pos: st.pos,
                                quat: st.quat,
                                size_m: st.size_m,
                            });
                            let yaw = head_anchor.forward_yaw;
                            let zoom_r = 1.05f32;
                            st.pos = Vec3::new(
                                head_anchor.pos.x + zoom_r * yaw.sin(),
                                head_anchor.pos.y.clamp(0.75, 2.05),
                                head_anchor.pos.z - zoom_r * yaw.cos(),
                            );
                            st.quat = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -yaw);
                            st.size_m = [st.size_m[0] * 1.15, st.size_m[1] * 1.15];
                            layout_dirty = true;
                            title_dirty = true;
                        }
                    }
                    NativeHostInputEvent::RecenterWindows => {
                        zoom_saved = None;
                        settle_recenter_at = None;
                        recenter_all_windows(
                            head_anchor,
                            &active_ids_pre,
                            &mut windows,
                            &mut compositor,
                        );
                        last_centered_anchor = Some(head_anchor);
                        layout_dirty = true;
                        title_dirty = true;
                        cursor_dirty = true;
                        cursor_urgent = true;
                        eprintln!(
                            "[schorl-native] hotkey F10 recentered {} windows (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                            active_ids_pre.len(),
                            head_anchor.pos.x,
                            head_anchor.pos.y,
                            head_anchor.pos.z,
                            head_anchor.forward_yaw.to_degrees()
                        );
                    }
                    NativeHostInputEvent::SpawnTerminal => {
                        let cmd = vec!["foot".to_owned()];
                        if let Ok(ch) = spawn_client_cmd(&cmd, &socket_name) {
                            eprintln!("[schorl-native] hotkey spawned: foot");
                            children.push(ch);
                        }
                    }
                    NativeHostInputEvent::SpawnLauncher => {
                        let cmd = resolve_launcher_argv();
                        if let Ok(ch) = spawn_client_cmd(&cmd, &socket_name) {
                            eprintln!("[schorl-native] hotkey spawned: schorl-launcher");
                            children.push(ch);
                        }
                    }
                    NativeHostInputEvent::SpawnBrowser => {
                        let cmd = vec!["chromium".to_owned()];
                        if let Ok(ch) = spawn_client_cmd(&cmd, &socket_name) {
                            eprintln!("[schorl-native] hotkey spawned: chromium (isolated wl_shm)");
                            children.push(ch);
                        }
                    }
                    NativeHostInputEvent::CloseRequested => close_req = true,
                }
            }
            if close_req {
                break;
            }
        }

        // 2. Sync active Wayland toplevels & pull newly committed pixel buffers
        let active_ids: Vec<WindowId> = compositor
            .state()
            .windows()
            .iter()
            .map(|w| w.id().clone())
            .collect();

        // Remove closed windows
        window_count_atomic.store(active_ids.len(), Ordering::Relaxed);
        let before_len = windows.len();
        windows.retain(|id, _| active_ids.contains(id));
        if windows.len() != before_len {
            layout_dirty = true;
            title_dirty = true;
            if focused_window
                .as_ref()
                .is_some_and(|f| !windows.contains_key(f))
            {
                focused_window = active_ids.first().cloned();
                let _ = compositor
                    .state_mut()
                    .focus_keyboard_on(focused_window.as_ref());
            }
            if grab
                .as_ref()
                .is_some_and(|g| !windows.contains_key(&g.window_id))
            {
                grab = None;
            }
            if zoom_saved
                .as_ref()
                .is_some_and(|z| !windows.contains_key(&z.window_id))
            {
                zoom_saved = None;
            }
        }

        // Register newly opened windows with non-overlapping ergonomic arc spacing
        for id in &active_ids {
            if !windows.contains_key(id) {
                let slot_idx = windows.len();
                let num_id = next_numeric_id;
                next_numeric_id += 1;
                let aspect = cfg.window_size.0 as f32 / cfg.window_size.1.max(1) as f32;
                let height_m = DEFAULT_WINDOW_HEIGHT_M;
                let width_m = height_m * aspect;
                let (pos, quat) = arc_pose_around(head_anchor, slot_idx, width_m);
                windows.insert(
                    id.clone(),
                    WindowVisualState {
                        numeric_id: num_id,
                        pos,
                        quat,
                        size_m: [width_m, height_m],
                        last_generation: 0,
                        mapped: false,
                    },
                );
                // Focus newly spawned window so user can type into it right away
                focused_window = Some(id.clone());
                let _ = compositor.state_mut().focus_keyboard_on(Some(id));
                layout_dirty = true;
                title_dirty = true;
                cursor_dirty = true;
                cursor_urgent = true;
                eprintln!(
                    "[schorl-native] mapped Wayland window #{num_id} ({}) slot={slot_idx}",
                    id.as_str()
                );
            }
        }

        // Pull newly committed frames from PixelInbox (damage-driven!)
        for id in &active_ids {
            let seen = windows.get(id).map_or(0, |w| w.last_generation);
            if let Some(frame) = inbox.take_newer_than(id, seen)
                && let Some(st) = windows.get_mut(id)
            {
                st.last_generation = frame.generation;
                match frame.buffer {
                    ClientBuffer::Shm(shm) => {
                        let aspect = shm.width_px() as f32 / shm.height_px().max(1) as f32;
                        let new_w = st.size_m[1] * aspect;
                        if (new_w - st.size_m[0]).abs() > 0.01 {
                            st.size_m[0] = new_w;
                            layout_dirty = true;
                        }
                        if !st.mapped {
                            st.mapped = true;
                            layout_dirty = true;
                            title_dirty = true;
                        }
                        atlas.update_window_frame(id, &shm);
                    }
                    ClientBuffer::Dmabuf(_) => {}
                }
            }
        }

        if atlas.reconcile(&active_ids) {
            layout_dirty = true;
        }

        if title_dirty || last_title_poll.elapsed() >= Duration::from_secs(2) {
            update_host_input_title(
                host_input.as_ref(),
                &active_ids,
                focused_window.as_ref(),
                &compositor,
                zoom_saved.is_some(),
            );
            title_dirty = false;
            last_title_poll = Instant::now();
        }

        // 3. Hot-reload shader file on change (check every 150ms)
        if let Some(path) = cfg.shader_path.as_ref()
            && last_shader_check.elapsed() >= Duration::from_millis(150)
        {
            last_shader_check = Instant::now();
            if let Ok(meta) = fs::metadata(path)
                && let Ok(mtime) = meta.modified()
                && shader_mtime != Some(mtime)
                && let Ok(new_src) = fs::read_to_string(path)
            {
                shader_mtime = Some(mtime);
                if new_src != shader_src {
                    shader_src = new_src;
                    shader_id += 1;
                    eprintln!(
                        "[schorl-native] hot-reloading shader #{shader_id} from {}",
                        path.display()
                    );
                    if let Some(c) = client.as_mut()
                        && let Err(e) = write_shader_source(&mut c.writer, shader_id, &shader_src)
                    {
                        eprintln!("[schorl-native] client disconnected on shader push: {e}");
                        client = None;
                    }
                }
            }
        }

        // 4. Accept incoming Quest 3 native connection (replaces stale client)
        match listener.accept() {
            Ok((stream, peer)) => match stream.try_clone() {
                Ok(reader_stream) => {
                    eprintln!("[schorl-native] Quest 3 client connected from {peer}");
                    let mut connected = ConnectedClient::new(stream, reader_stream);
                    let init_ok =
                        write_shader_source(&mut connected.writer, shader_id, &shader_src).is_ok();
                    if init_ok {
                        client = Some(connected);
                        layout_dirty = true;
                        cursor_dirty = true;
                        cursor_urgent = true;
                        needs_keyframe = true;
                        initial_head_centered = false;
                        last_head_pose_at = None;
                        settle_recenter_at = None;
                        atlas.mark_dirty();
                    }
                }
                Err(e) => eprintln!("[schorl-native] stream clone failed: {e}"),
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => eprintln!("[schorl-native] accept error: {e}"),
        }

        // 5. Drain messages from Quest 3 client
        let mut disconnect = false;
        let mut ctrl_events = Vec::new();
        let mut head_event: Option<HeadPosePacket> = None;
        if let Some(c) = client.as_ref() {
            loop {
                match c.rx.try_recv() {
                    Ok(Ok(Some(ClientMessage::Controller(ctrl)))) => ctrl_events.push(ctrl),
                    Ok(Ok(Some(ClientMessage::HeadPose(hp)))) => head_event = Some(hp),
                    Ok(Ok(Some(ClientMessage::ReqKeyframe))) => {
                        needs_keyframe = true;
                        atlas.mark_dirty();
                    }
                    Ok(Ok(Some(ClientMessage::ShaderStatus(st)))) => {
                        if st.ok {
                            eprintln!("[quest3] shader #{} compiled & active!", st.shader_id);
                        } else {
                            eprintln!(
                                "[quest3] shader #{} COMPILE ERROR (kept previous):\n{}",
                                st.shader_id, st.log
                            );
                        }
                    }
                    Ok(Ok(Some(ClientMessage::Telemetry(tel)))) => {
                        eprintln!(
                            "[quest3] display={:.1} fps  decode={:.1} fps  frame={:.2} ms  drops={}  shader=#{}",
                            tel.display_fps,
                            tel.decode_fps,
                            tel.gpu_frame_ms,
                            tel.decode_drops,
                            tel.active_shader_id
                        );
                    }
                    Ok(Ok(None)) => {
                        eprintln!("[schorl-native] Quest 3 client disconnected cleanly");
                        disconnect = true;
                        break;
                    }
                    Ok(Err(e)) => {
                        eprintln!("[schorl-native] Quest 3 read error: {e}");
                        disconnect = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnect = true;
                        break;
                    }
                }
            }
        }
        if disconnect {
            client = None;
            grab = None;
        }

        if let Some(hp) = head_event {
            let now = Instant::now();
            let resumed_after_gap = last_head_pose_at
                .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(1500));
            last_head_pose_at = Some(now);
            head_anchor = HeadAnchor {
                pos: Vec3::new(hp.pos[0], hp.pos[1], hp.pos[2]),
                forward_yaw: forward_yaw_from_quat(hp.quat),
            };
            has_head_pose = true;
            if (!initial_head_centered || resumed_after_gap) && !active_ids.is_empty() {
                if let Some(primary) =
                    recenter_all_windows(head_anchor, &active_ids, &mut windows, &mut compositor)
                {
                    focused_window = Some(primary.clone());
                    let _ = compositor.state_mut().focus_keyboard_on(Some(&primary));
                    title_dirty = true;
                }
                initial_head_centered = true;
                last_centered_anchor = Some(head_anchor);
                settle_recenter_at = Some(now + Duration::from_millis(650));
                settle_recenter_count = 0;
                layout_dirty = true;
                cursor_dirty = true;
                cursor_urgent = true;
                eprintln!(
                    "[schorl-native] auto-centered {} windows in front of Quest 3 head ({}, pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                    active_ids.len(),
                    if resumed_after_gap {
                        "mount/resume"
                    } else {
                        "initial"
                    },
                    head_anchor.pos.x,
                    head_anchor.pos.y,
                    head_anchor.pos.z,
                    head_anchor.forward_yaw.to_degrees()
                );
            }
        }

        if let Some(due) = settle_recenter_at
            && Instant::now() >= due
            && has_head_pose
            && !active_ids.is_empty()
        {
            let drifted = last_centered_anchor.is_none_or(|prev| {
                let dp = head_anchor.pos.sub(prev.pos).length();
                let mut dyaw = (head_anchor.forward_yaw - prev.forward_yaw).abs();
                if dyaw > std::f32::consts::PI {
                    dyaw = std::f32::consts::TAU - dyaw;
                }
                dp > 0.08 || dyaw > 10.0f32.to_radians()
            });
            if drifted {
                recenter_all_windows(head_anchor, &active_ids, &mut windows, &mut compositor);
                last_centered_anchor = Some(head_anchor);
                layout_dirty = true;
                cursor_dirty = true;
                cursor_urgent = true;
                eprintln!(
                    "[schorl-native] settle-recentered {} windows (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                    active_ids.len(),
                    head_anchor.pos.x,
                    head_anchor.pos.y,
                    head_anchor.pos.z,
                    head_anchor.forward_yaw.to_degrees()
                );
                if settle_recenter_count < 2 {
                    settle_recenter_count += 1;
                    settle_recenter_at = Some(Instant::now() + Duration::from_millis(650));
                } else {
                    settle_recenter_at = None;
                }
            } else {
                settle_recenter_at = None;
            }
        }

        // 6. Process Quest 3 controller rays (hover / click / right-click / scroll / grab+resize / recenter)
        let host_recently_active = last_host_input_at.elapsed() < Duration::from_millis(1500);
        for ctrl in ctrl_events {
            if handle_controller(
                ctrl,
                has_head_pose.then_some(head_anchor),
                host_recently_active,
                &active_ids,
                &mut windows,
                &atlas,
                &mut focused_window,
                &mut grab,
                &mut zoom_saved,
                &mut prev_buttons,
                &mut last_ctrl_dir,
                &mut compositor,
                time_ms,
            ) {
                layout_dirty = true;
                title_dirty = true;
                cursor_dirty = true;
                cursor_urgent = true;
            }
        }

        // 7. Push SCENE_LAYOUT whenever window geometry, focus, or UV slots change
        if layout_dirty && let Some(c) = client.as_mut() {
            let entries = build_layout_entries(
                &active_ids,
                &windows,
                &atlas,
                focused_window.as_ref(),
                grab.as_ref(),
            );
            if let Err(e) = write_scene_layout(&mut c.writer, &entries) {
                eprintln!("[schorl-native] layout write failed: {e}");
                client = None;
            } else {
                layout_dirty = false;
            }
        }

        // 7b. Push HOST_CURSOR at up to 120 Hz (zero video-encode delay!)
        if cursor_dirty
            && (cursor_urgent || last_cursor_send.elapsed() >= Duration::from_millis(8))
            && let Some(c) = client.as_mut()
        {
            let win_num_id = focused_window
                .as_ref()
                .and_then(|fid| windows.get(fid).map(|w| w.numeric_id))
                .unwrap_or(0);
            let mut cflags = 0u32;
            if win_num_id != 0 {
                cflags |= CURSOR_FLAG_ACTIVE;
            }
            if host_cursor_pressed {
                cflags |= CURSOR_FLAG_PRESSED;
            }
            if let Err(e) = write_host_cursor(
                &mut c.writer,
                win_num_id,
                host_cursor_uv[0],
                host_cursor_uv[1],
                cflags,
            ) {
                eprintln!("[schorl-native] cursor write failed: {e}");
                client = None;
            } else {
                cursor_dirty = false;
                cursor_urgent = false;
                last_cursor_send = Instant::now();
            }
        }

        // 8. Damage-driven 2D BT.709 YUV420p Atlas encode -> send VIDEO_FRAME (max 60 Hz, 0 Hz when static!)
        if let Some(c) = client.as_mut() {
            let interval_ok = last_encode.elapsed() >= Duration::from_millis(16);
            let flush_tail = needs_tail_flush && !atlas.is_dirty() && interval_ok;
            if needs_keyframe || (atlas.is_dirty() && interval_ok) || flush_tail {
                let was_dirty = atlas.is_dirty() || needs_keyframe;
                if needs_keyframe {
                    if let Err(e) = encoder.reset_for_keyframe() {
                        eprintln!("[schorl-native] encoder reset failed: {e}");
                    }
                    needs_keyframe = false;
                }

                let encode_result = encoder.encode_yuv420p(atlas.yuv420p());
                let unit = match encode_result {
                    Ok(u) => Some(u),
                    Err(e) if encoder.backend() == EncoderBackend::Vaapi => {
                        eprintln!("[schorl-native] h264_vaapi failed ({e}); switching to libx264");
                        match NativeH264Encoder::start_with_qp(
                            &cfg.ffmpeg_bin,
                            atlas.width(),
                            atlas.height(),
                            EncoderBackend::Libx264,
                            cfg.qp,
                        ) {
                            Ok(mut sw) => {
                                let u = sw.encode_yuv420p(atlas.yuv420p()).ok();
                                encoder = sw;
                                u
                            }
                            Err(e2) => {
                                eprintln!("[schorl-native] libx264 fallback failed: {e2}");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[schorl-native] encode error: {e}");
                        None
                    }
                };

                if let Some(unit) = unit {
                    atlas.clear_dirty();
                    needs_tail_flush = was_dirty;
                    last_encode = Instant::now();
                    frame_seq = frame_seq.wrapping_add(1);
                    let pts_us = started.elapsed().as_micros() as u64;
                    if let Err(e) = write_video_frame(
                        &mut c.writer,
                        atlas.width() as u16,
                        atlas.height() as u16,
                        frame_seq,
                        pts_us,
                        unit.is_keyframe,
                        &unit.annex_b,
                    ) {
                        eprintln!("[schorl-native] video write failed: {e}");
                        client = None;
                    }
                }
            }
        }

        // Cleanly sleep 2ms so idle loop uses ~0% CPU while keeping <4ms input latency
        thread::sleep(Duration::from_millis(2));
    }

    #[allow(unreachable_code)]
    {
        for mut child in children {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_controller(
    ctrl: ControllerStatePacket,
    head_anchor: Option<HeadAnchor>,
    host_recently_active: bool,
    active_ids: &[WindowId],
    windows: &mut HashMap<WindowId, WindowVisualState>,
    atlas: &WindowAtlas,
    focused_window: &mut Option<WindowId>,
    grab: &mut Option<ActiveGrab>,
    zoom_saved: &mut Option<ZoomSavedState>,
    prev_buttons: &mut [u8; 2],
    last_ctrl_dir: &mut [Option<Vec3>; 2],
    compositor: &mut HeadlessSession,
    time_ms: u32,
) -> bool {
    if ctrl.hand > 1 {
        return false;
    }
    let hand_idx = usize::from(ctrl.hand);
    let prev = prev_buttons[hand_idx];
    prev_buttons[hand_idx] = ctrl.buttons;

    let tracked_ray = ctrl
        .tracked_ray()
        .map(|(o, d)| (Vec3::new(o[0], o[1], o[2]), Vec3::new(d[0], d[1], d[2])));
    let tracked_quat = ctrl
        .tracked_aim_quat()
        .map(|q| Quat::new(q[0], q[1], q[2], q[3]));

    let mut changed_layout = false;

    // Secondary button (B/Y) newly pressed: clear custom orientations and recenter all windows
    // around real head pose (works even during controller tracking loss).
    let sec_now = (ctrl.buttons & BTN_SECONDARY) != 0;
    let sec_prev = (prev & BTN_SECONDARY) != 0;
    if sec_now && !sec_prev {
        let anchor = head_anchor.unwrap_or_else(|| {
            if let Some((origin, dir)) = tracked_ray {
                HeadAnchor {
                    pos: Vec3::new(origin.x, (origin.y + 0.14).clamp(0.85, 2.0), origin.z),
                    forward_yaw: dir.x.atan2(-dir.z),
                }
            } else {
                HeadAnchor::default()
            }
        });
        *grab = None;
        *zoom_saved = None;
        recenter_all_windows(anchor, active_ids, windows, compositor);
        return true;
    }

    // Handle active window grab (grip held): move + relative wrist orientation + distance + scale
    let grip_now = (ctrl.buttons & BTN_GRIP) != 0;
    let grip_prev = (prev & BTN_GRIP) != 0;

    if let Some(active) = grab.as_mut()
        && active.hand == ctrl.hand
    {
        if !grip_now {
            *grab = None;
            return true;
        }
        if let Some(st) = windows.get_mut(&active.window_id) {
            if let Some((origin, dir)) = tracked_ray {
                if ctrl.stick[0].is_finite() && ctrl.stick[0].abs() > 0.2 {
                    let sx = ctrl.stick[0].clamp(-1.0, 1.0);
                    let aspect = (st.size_m[0] / st.size_m[1].max(0.05)).clamp(0.3, 4.0);
                    let new_h = (st.size_m[1] * (1.0 + sx * 0.02)).clamp(0.40, 1.65);
                    st.size_m = [new_h * aspect, new_h];
                }
                let offset = match active.pos_offset {
                    Some(off) => {
                        if ctrl.stick[1].is_finite() && ctrl.stick[1].abs() > 0.15 {
                            let sy = ctrl.stick[1].clamp(-1.0, 1.0);
                            active.distance = (active.distance + sy * 0.028).clamp(0.55, 4.2);
                        }
                        off
                    }
                    None => {
                        let proj = st.pos.sub(origin).dot(dir).clamp(0.55, 4.2);
                        active.distance = proj;
                        let reanchored = st.pos.sub(origin.add(dir.scale(proj)));
                        active.pos_offset = Some(reanchored);
                        reanchored
                    }
                };
                st.pos = Vec3::new(
                    origin.x + dir.x * active.distance + offset.x,
                    origin.y + dir.y * active.distance + offset.y,
                    origin.z + dir.z * active.distance + offset.z,
                );
                changed_layout = true;
            } else {
                active.pos_offset = None;
            }

            if let Some(curr_q) = tracked_quat {
                match active.ori_anchor {
                    Some(anchor) => {
                        if let Some(next_q) =
                            compute_relative_grab_orientation(anchor, curr_q, st.quat)
                        {
                            st.quat = next_q;
                            changed_layout = true;
                        }
                    }
                    None => {
                        active.ori_anchor = Some(GrabOrientationAnchor {
                            start_ctrl_quat: curr_q,
                            start_panel_quat: st.quat,
                        });
                    }
                }
            } else {
                active.ori_anchor = None;
            }

            if changed_layout {
                let _ = compositor
                    .state_mut()
                    .windows_mut()
                    .get_mut(&active.window_id)
                    .map(|w| w.set_plane_pose(PanelPose::world(Pose::new(st.pos, st.quat))));
            }
        }
        return changed_layout;
    }

    let Some((origin, dir)) = tracked_ray else {
        return changed_layout;
    };
    let ray_moved = last_ctrl_dir[hand_idx].is_none_or(|prev_d| {
        let dot = prev_d.x * dir.x + prev_d.y * dir.y + prev_d.z * dir.z;
        dot < 0.99995
    });
    last_ctrl_dir[hand_idx] = Some(dir);

    // Raycast against all windows
    let mut best_hit: Option<(WindowId, f32, f32, f32)> = None;
    for id in active_ids {
        if let Some(st) = windows.get(id)
            && let Some((t, u, v)) = ray_intersect_window(origin, dir, st.pos, st.quat, st.size_m)
            && best_hit.as_ref().is_none_or(|b| t < b.1)
        {
            best_hit = Some((id.clone(), t, u, v));
        }
    }

    if let Some((hit_id, hit_t, u, v)) = best_hit {
        // Start grab if grip newly pressed
        if grip_now
            && !grip_prev
            && grab.is_none()
            && let Some(st) = windows.get(&hit_id)
        {
            let hit_pt = origin.add(dir.scale(hit_t));
            *zoom_saved = None;
            *grab = Some(ActiveGrab {
                window_id: hit_id.clone(),
                hand: ctrl.hand,
                distance: hit_t,
                pos_offset: Some(st.pos.sub(hit_pt)),
                ori_anchor: tracked_quat.map(|q| GrabOrientationAnchor {
                    start_ctrl_quat: q,
                    start_panel_quat: st.quat,
                }),
            });
            return true;
        }

        let buttons_changed = ctrl.buttons != prev;
        let stick_scrolling = (ctrl.stick[1].is_finite() && ctrl.stick[1].abs() > 0.2)
            || (ctrl.stick[0].is_finite() && ctrl.stick[0].abs() > 0.25);

        // Avoid fighting with the physical desktop mouse when controller is resting motionless
        if !host_recently_active || ray_moved || buttons_changed || stick_scrolling {
            let (pw, ph) = atlas.cached_size(&hit_id).unwrap_or((1600, 1000));
            let px = ((u * pw as f32).round() as i32).clamp(0, (pw as i32).saturating_sub(1));
            let py = ((v * ph as f32).round() as i32).clamp(0, (ph as i32).saturating_sub(1));
            let _ = compositor.state_mut().point_at_local(
                &hit_id,
                PixelPoint { x: px, y: py },
                time_ms,
            );
        }

        // Thumbstick scroll when pointing at a window (not gripping)
        if stick_scrolling {
            let sx = if ctrl.stick[0].is_finite() && ctrl.stick[0].abs() > 0.25 {
                f64::from(ctrl.stick[0].clamp(-1.0, 1.0)) * 18.0
            } else {
                0.0
            };
            let sy = if ctrl.stick[1].is_finite() && ctrl.stick[1].abs() > 0.2 {
                f64::from(-ctrl.stick[1].clamp(-1.0, 1.0)) * 24.0
            } else {
                0.0
            };
            let _ = compositor.state_mut().scroll_pointer(sx, sy, time_ms);
        }

        // Trigger -> left click + focus
        let trig_now = (ctrl.buttons & BTN_TRIGGER) != 0;
        let trig_prev = (prev & BTN_TRIGGER) != 0;
        if trig_now != trig_prev {
            if trig_now && focused_window.as_ref() != Some(&hit_id) {
                *focused_window = Some(hit_id.clone());
                let _ = compositor.state_mut().focus_keyboard_on(Some(&hit_id));
                changed_layout = true;
            }
            let state = if trig_now {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            let _ = compositor
                .state_mut()
                .press_button(PointerButton::Left, state, time_ms);
        }

        // Primary button (A / X) -> right click
        let pri_now = (ctrl.buttons & BTN_PRIMARY) != 0;
        let pri_prev = (prev & BTN_PRIMARY) != 0;
        if pri_now != pri_prev {
            let state = if pri_now {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            let _ = compositor
                .state_mut()
                .press_button(PointerButton::Right, state, time_ms);
        }
    }

    changed_layout
}

fn build_layout_entries(
    active_ids: &[WindowId],
    windows: &HashMap<WindowId, WindowVisualState>,
    atlas: &WindowAtlas,
    focused: Option<&WindowId>,
    grab: Option<&ActiveGrab>,
) -> Vec<SceneWindowEntry> {
    let mut out = Vec::with_capacity(active_ids.len().min(16));
    for id in active_ids.iter().take(16) {
        let Some(st) = windows.get(id) else {
            continue;
        };
        let uv_rect = atlas.slot(id).map_or([0.0, 0.0, 1.0, 1.0], |s| s.uv_rect);
        let (pw, ph) = atlas.cached_size(id).unwrap_or((1600, 1000));
        let mut flags = 0u32;
        if focused == Some(id) {
            flags |= WIN_FLAG_FOCUSED;
        }
        if st.mapped {
            flags |= WIN_FLAG_MAPPED;
        }
        if grab.is_some_and(|g| &g.window_id == id) {
            flags |= WIN_FLAG_GRABBED;
        }
        out.push(SceneWindowEntry {
            window_id: st.numeric_id,
            pos: [st.pos.x, st.pos.y, st.pos.z],
            quat: [st.quat.x, st.quat.y, st.quat.z, st.quat.w],
            size_m: st.size_m,
            uv_rect,
            flags,
            pixel_w: pw,
            pixel_h: ph,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn restore_retries_transient_failure_within_the_same_disconnect() {
        let mut retry = RestoreRetry::default();
        let now = Instant::now();
        let mut attempts = 0;
        retry.arm(now, Duration::from_secs(15));
        retry.poll(now, || panic!("restore ran before the grace period"));
        retry.poll(retry.due.unwrap(), || {
            attempts += 1;
            run_cockpit_hook("exit 1", "physical 4K restore test")
        });
        assert_eq!(retry.failures, 1);
        retry.poll(retry.due.unwrap() - Duration::from_millis(1), || {
            panic!("restore ran before retry backoff")
        });
        retry.poll(retry.due.unwrap(), || {
            attempts += 1;
            run_cockpit_hook("exit 0", "physical 4K restore test")
        });
        assert_eq!(attempts, 2);
        retry.poll(now + Duration::from_secs(600), || {
            panic!("restore retried after success")
        });
    }

    #[test]
    fn restore_stops_after_five_retries() {
        let mut retry = RestoreRetry::default();
        retry.arm(Instant::now(), Duration::from_secs(15));
        for _ in 0..6 {
            retry.poll(retry.due.unwrap(), || false);
        }
        assert!(retry.due.is_none());
    }

    #[test]
    fn invalid_or_missing_tracking_does_not_activate_the_physical_switch() {
        let mut presence = MirrorPresence::default();
        let now = Instant::now();
        presence.disconnect(now, Duration::ZERO);
        presence
            .restore
            .poll(now, || panic!("there was no active session to restore"));
        let invalid = HeadPosePacket {
            pos: [0.0, f32::NAN, 0.0],
            quat: [0.0, 0.0, 0.0, 1.0],
        };
        assert!(presence.confirm(&invalid, || panic!("invalid tracking activated the switch")));
        assert!(!presence.confirmed);
    }

    #[test]
    fn confirmed_headset_disconnect_with_zero_grace_restores_immediately() {
        let mut presence = MirrorPresence::default();
        let pose = HeadPosePacket {
            pos: [0.0; 3],
            quat: [0.0, 0.0, 0.0, 1.0],
        };
        assert!(presence.confirm(&pose, || true));
        assert!(presence.confirm(&pose, || panic!(
            "activation ran twice for the same connection"
        )));
        let now = Instant::now();
        presence.disconnect(now, Duration::ZERO);
        let mut restored = false;
        presence.restore.poll(now, || {
            restored = true;
            true
        });
        assert!(restored);
    }

    #[test]
    fn a_reader_that_ends_during_activation_invalidates_the_reply() {
        let (host, peer) = UnixStream::pair().unwrap();
        let host = NativeStream::Lan(host);
        let reader = host.try_clone().unwrap();
        let client = ConnectedClient::new(host, reader);
        assert!(client.confirm_activation(|| true));
        assert!(!client.confirm_activation(|| {
            drop(peer);
            assert!(matches!(
                client.rx.recv_timeout(Duration::from_secs(1)),
                Ok(Ok(None))
            ));
            true
        }));
        assert!(!client.confirm_activation(|| panic!("ended peer was allowed to activate")));
    }

    #[test]
    fn readiness_uses_the_service_notification_socket() {
        let name = format!("schorl-ready-{}", std::process::id());
        let address = UnixSocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let manager = UnixDatagram::bind_addr(&address).unwrap();
        manager
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let destination = format!("@{name}");
        notify_ready_to(std::ffi::OsStr::new(&destination)).unwrap();
        let mut message = [0; 64];
        let size = manager.recv(&mut message).unwrap();
        assert_eq!(&message[..size], b"READY=1");
    }

    #[test]
    fn cli_preserves_single_mirror_output_backwards_compatibility() {
        let cfg = parse_args_from(args(&[
            "--bind",
            "127.0.0.1:27189",
            "--mirror-output",
            "HDMI-A-1",
            "--panel-width",
            "2.35",
            "--panel-distance",
            "1.45",
            "--max-size",
            "2560x1440",
        ]))
        .expect("parse single");
        assert_eq!(cfg.mirror_panels.len(), 1);
        assert_eq!(cfg.mirror_panels[0].output, "HDMI-A-1");
        assert_eq!(cfg.mirror_panels[0].max_size, Some((2560, 1440)));
        assert_eq!(cfg.resolved_max_bitrate_mbps(), None);
    }

    #[test]
    fn cli_parses_multi_panel_cockpit_and_wifi_options() {
        let cfg = parse_args_from(args(&[
            "--bind",
            "192.0.2.10:27189",
            "--lan-interface",
            "enp4s0",
            "--encoder",
            "auto",
            "--mirror-panel",
            "SCHORL-MAIN:center:2560x1440",
            "--mirror-panel",
            "SCHORL-SIDE:right:1264x710",
            "--mirror-panel",
            "SCHORL-BOTTOM:bottom:1920x704",
            "--cockpit-preset",
            "cockpit-right",
            "--resolution-mode",
            "balanced",
            "--on-disconnect-cmd",
            "echo restore",
            "--disconnect-restore-secs",
            "12",
        ]))
        .expect("parse multi");
        assert_eq!(cfg.mirror_panels.len(), 3);
        assert_eq!(cfg.mirror_panels[0].role, Some(PanelRole::Center));
        assert_eq!(cfg.mirror_panels[1].role, Some(PanelRole::Right));
        assert_eq!(cfg.mirror_panels[2].role, Some(PanelRole::Bottom));
        assert_eq!(cfg.cockpit_preset, Some(CockpitPreset::CockpitRight));
        assert_eq!(cfg.lan_interface.as_deref(), Some("enp4s0"));
        assert_eq!(
            cfg.resolved_max_bitrate_mbps(),
            Some(DEFAULT_WIFI_MAX_BITRATE_MBPS)
        );
        assert_eq!(cfg.on_disconnect_cmd.as_deref(), Some("echo restore"));
        assert_eq!(cfg.disconnect_restore_secs, 12);
    }

    #[test]
    fn cli_rejects_invalid_mirror_panel_and_encoder() {
        assert!(parse_args_from(args(&["--mirror-panel", "HDMI-A-1:bogus"])).is_err());
        assert!(parse_args_from(args(&["--encoder", "unknown"])).is_err());
        assert!(parse_args_from(args(&["--resolution-mode", "bad"])).is_err());
        assert!(parse_args_from(args(&["--cockpit-preset", "bad"])).is_err());
    }

    #[test]
    fn standalone_controller_rotates_persists_recenters_and_preserves_clicks_and_other_hand() {
        use schorl::native_cockpit::{normalize_quat, quat_dot};
        use schorl::native_protocol::{
            CTRL_POSE_FLAGS_PRESENT, CTRL_POSE_ORIENTATION_TRACKED, CTRL_POSE_ORIENTATION_VALID,
            CTRL_POSE_POSITION_TRACKED, CTRL_POSE_POSITION_VALID,
        };
        use schorl_core::id::{Id, IdScheme};

        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let log: Arc<dyn schorl_core::log::LogSink> = Arc::new(StdoutJsonLogSink);
        let ids = Arc::new(Uuidv7IdGen);
        let journal = Journal::with_new_trace(Arc::clone(&clock), Arc::clone(&log), ids.as_ref())
            .expect("journal");
        let setup = CompositorSetup::new(ids, journal);
        let mut compositor = HeadlessSession::start(setup).expect("headless compositor");

        let win_id = WindowId::new(Id::new(IdScheme::Uuidv7, "win-rot-1").expect("id"));
        let active_ids = vec![win_id.clone()];
        let head = HeadAnchor::default();
        let (init_pos, init_quat) = arc_pose_around(head, 0, 1.25);
        let mut windows = HashMap::new();
        windows.insert(
            win_id.clone(),
            WindowVisualState {
                numeric_id: 1,
                pos: init_pos,
                quat: init_quat,
                size_m: [1.25, 0.78],
                last_generation: 0,
                mapped: true,
            },
        );
        let atlas = WindowAtlas::new(640, 360);
        let mut focused: Option<WindowId> = None;
        let mut grab: Option<ActiveGrab> = None;
        let mut zoom_saved: Option<ZoomSavedState> = None;
        let mut prev_buttons = [0u8; 2];
        let mut last_dir = [None, None];
        let flags = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_ORIENTATION_VALID
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_ORIENTATION_TRACKED
            | CTRL_POSE_POSITION_TRACKED;
        let origin = head.pos;

        // 1. Grab window with right hand and roll 90 deg around -Z (no grab jump!).
        let q0 = Quat::IDENTITY;
        let q_roll90 =
            Quat::from_axis_angle(Vec3::new(0.0, 0.0, -1.0), std::f32::consts::FRAC_PI_2);
        let pkt = |hand, buttons, pose_flags, dir: [f32; 3], q: Quat| ControllerStatePacket {
            hand,
            buttons,
            pose_flags,
            origin: [origin.x, origin.y, origin.z],
            dir,
            stick: [0.0, 0.0],
            aim_quat: [q.x, q.y, q.z, q.w],
        };

        assert!(handle_controller(
            pkt(1, BTN_GRIP, flags, [0.0, 0.0, -1.0], q0),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            10,
        ));
        assert!(grab.is_some());
        assert_eq!(windows[&win_id].quat, init_quat);

        assert!(handle_controller(
            pkt(1, BTN_GRIP, flags, [0.0, 0.0, -1.0], q_roll90),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            20,
        ));
        let rolled_quat = windows[&win_id].quat;
        assert!(quat_dot(normalize_quat(rolled_quat).unwrap(), q_roll90).abs() > 0.9999);

        // 2. While right hand holds grab, left hand trigger click still focuses the rotated window!
        assert!(handle_controller(
            pkt(0, BTN_TRIGGER, flags, [0.0, 0.0, -1.0], q0),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            30,
        ));
        assert_eq!(focused.as_ref(), Some(&win_id));
        assert_eq!(grab.as_ref().map(|g| g.hand), Some(1));

        // 3. Tracking loss freezes window orientation without drift.
        assert!(!handle_controller(
            pkt(
                1,
                BTN_GRIP,
                CTRL_POSE_FLAGS_PRESENT,
                [1.0, 0.0, 0.0],
                Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), 1.0),
            ),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            40,
        ));
        assert_eq!(windows[&win_id].quat, rolled_quat);

        // 4. Release persists rolled orientation; ray hit-test works at rotated coordinates.
        assert!(handle_controller(
            pkt(1, 0, flags, [0.0, 0.0, -1.0], q_roll90),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            50,
        ));
        assert!(grab.is_none());
        assert_eq!(windows[&win_id].quat, rolled_quat);
        // Aim at a point +0.50m above center (outside original 0.78m height, INSIDE 1.25m width rolled 90 deg!).
        let st = &windows[&win_id];
        let pt_up = Vec3::new(st.pos.x, st.pos.y + 0.50, st.pos.z);
        let d_up = pt_up.sub(origin);
        let d_up = d_up.scale(1.0 / d_up.length());
        assert!(
            ray_intersect_window(origin, d_up, st.pos, st.quat, st.size_m).is_some(),
            "ray must hit the 90-deg rolled window along its verticalized width"
        );

        // 5. B/Y clears custom orientation and recenters.
        assert!(handle_controller(
            pkt(1, BTN_SECONDARY, flags, [0.0, 0.0, -1.0], q0),
            Some(head),
            false,
            &active_ids,
            &mut windows,
            &atlas,
            &mut focused,
            &mut grab,
            &mut zoom_saved,
            &mut prev_buttons,
            &mut last_dir,
            &mut compositor,
            60,
        ));
        assert!(quat_dot(windows[&win_id].quat, init_quat).abs() > 0.9999);
    }
}

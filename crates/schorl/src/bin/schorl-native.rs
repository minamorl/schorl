//! `schorl-native` — Quest 3 native OpenXR shader-driven Linux multi-window host.
//!
//! Runs a standalone Wayland compositor (`schorl-compositor::HeadlessSession`),
//! packs committed Wayland windows into a damage-driven BT.709 `yuv420p` 2D
//! atlas (`3840x2160` default, 16px macroblock-aligned gutters, zero crop),
//! encodes to low-latency H.264 Annex-B (`libx264` auto-selected when TouchDeck
//! VCN 3.1.2 is active, or `h264_vaapi`), watches a hot-swappable GLSL ES 3.20
//! 3D world fragment shader (`--shader <path>`), and streams both over a single
//! TCP connection (`adb reverse tcp:27189 tcp:27189` or LAN) to the Quest 3
//! native OpenXR APK.
//!
//! # Usage
//! ```text
//! schorl-native [--bind 127.0.0.1:27189] [--shader shaders/default_world.frag]
//!               [--encoder auto|x264|vaapi] [--qp 16] [--atlas 3840x2160]
//!               [--window-size 1600x1000] [--exec 'foot'] [-- cmd args...]
//!   --mirror-output <HDMI-A-1|auto>  (headless pure-black Hyprland mirror)
//!   --panel-width 2.35 --panel-distance 1.45 [--max-size WxH]
//!   --ctl recenter | output <NAME> | size <W> [DIST] | max-size <WxH|native> | status
//! ```

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use schorl::launcher::add_browser_isolation;
use schorl::native_atlas::WindowAtlas;
use schorl::native_encoder::{
    DEFAULT_QUALITY_QP, EncoderBackend, NativeH264Encoder, is_touchdeck_vcn_active,
};
use schorl::native_input::{NativeHostInput, NativeHostInputEvent};
use schorl::native_mirror::MirrorOutputCapture;
use schorl::native_protocol::{
    BTN_GRIP, BTN_PRIMARY, BTN_SECONDARY, BTN_TRIGGER, CURSOR_FLAG_ACTIVE, CURSOR_FLAG_PRESSED,
    ClientMessage, ControllerStatePacket, DEFAULT_PORT, HeadPosePacket, SceneWindowEntry,
    WIN_FLAG_FOCUSED, WIN_FLAG_GRABBED, WIN_FLAG_MAPPED, read_client_message, write_host_cursor,
    write_scene_layout, write_shader_source, write_video_frame,
};
use schorl::pixels::{ClientBuffer, relay};
use schorl::StdoutJsonLogSink;
use schorl_compositor::driver::HeadlessSession;
use schorl_compositor::journal::{Journal, Uuidv7IdGen};
use schorl_compositor::state::CompositorSetup;
use schorl_compositor::window::WindowId;
use schorl_core::time::{Clock, SystemClock};
use schorl_input::{ButtonState, PointerButton};
use schorl_panel::cursor::PixelPoint;
use schorl_panel::math::{Pose, Quat, Vec3};
use schorl_panel::panel::PanelPose;

const DEFAULT_SHADER_SRC: &str = include_str!("../../../../shaders/default_world.frag");
const PURE_BLACK_SHADER_SRC: &str = include_str!("../../../../shaders/pure_black_desktop.frag");
const DEFAULT_ARC_RADIUS_M: f32 = 1.45;
const DEFAULT_EYE_HEIGHT_M: f32 = 1.32;
const DEFAULT_WINDOW_HEIGHT_M: f32 = 0.78;
const DEFAULT_MIRROR_WIDTH_M: f32 = 2.35;
const DEFAULT_MIRROR_DISTANCE_M: f32 = 1.45;
const WINDOW_ARC_GAP_M: f32 = 0.12;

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
    shader_path: Option<PathBuf>,
    encoder: Option<EncoderBackend>,
    qp: u8,
    ffmpeg_bin: String,
    atlas_w: u32,
    atlas_h: u32,
    window_size: (i32, i32),
    enable_host_input: bool,
    exec_cmds: Vec<Vec<String>>,
    mirror_output: Option<String>,
    panel_width_m: f32,
    panel_distance_m: f32,
    max_size: Option<(u32, u32)>,
    ctl_sock: PathBuf,
    ctl_cmd: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: format!("0.0.0.0:{DEFAULT_PORT}"),
            shader_path: None,
            encoder: None,
            qp: DEFAULT_QUALITY_QP,
            ffmpeg_bin: std::env::var("SCHORL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned()),
            atlas_w: 3840,
            atlas_h: 2160,
            window_size: (1600, 1000),
            enable_host_input: true,
            exec_cmds: Vec::new(),
            mirror_output: None,
            panel_width_m: DEFAULT_MIRROR_WIDTH_M,
            panel_distance_m: DEFAULT_MIRROR_DISTANCE_M,
            max_size: None,
            ctl_sock: default_ctl_sock_path(),
            ctl_cmd: None,
        }
    }
}

fn parse_wxh(val: &str, flag: &str) -> Result<(u32, u32), String> {
    let (w, h) = val
        .split_once('x')
        .ok_or_else(|| format!("{flag} must be WxH, e.g. 3840x2160"))?;
    let ww: u32 = w.parse().map_err(|_| format!("invalid width for {flag}"))?;
    let hh: u32 = h.parse().map_err(|_| format!("invalid height for {flag}"))?;
    if ww < 16 || hh < 16 {
        return Err(format!("{flag} dimensions too small"));
    }
    Ok((ww, hh))
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                cfg.bind = args.next().ok_or("--bind requires host:port")?;
            }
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
                        return Err(format!(
                            "unknown --encoder '{other}' (use auto|vaapi|x264)"
                        ));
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
            "--ffmpeg" => {
                cfg.ffmpeg_bin = args.next().ok_or("--ffmpeg requires a path")?;
            }
            "--atlas" => {
                let val = args.next().ok_or("--atlas requires WxH")?;
                let (w, h) = parse_wxh(&val, "--atlas")?;
                cfg.atlas_w = w;
                cfg.atlas_h = h;
            }
            "--window-size" => {
                let val = args.next().ok_or("--window-size requires WxH")?;
                let (w, h) = parse_wxh(&val, "--window-size")?;
                cfg.window_size = (w as i32, h as i32);
            }
            "--mirror-output" => {
                cfg.mirror_output = Some(
                    args.next()
                        .ok_or("--mirror-output requires an output name (e.g. HDMI-A-1 or auto)")?,
                );
            }
            "--panel-width" => {
                let val = args.next().ok_or("--panel-width requires meters (e.g. 2.35)")?;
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
                    cfg.max_size = Some(parse_wxh(&val, "--max-size")?);
                }
            }
            "--ctl-sock" => {
                cfg.ctl_sock = PathBuf::from(args.next().ok_or("--ctl-sock requires a path")?);
            }
            "--ctl" => {
                let rest: Vec<String> = args.collect();
                if rest.is_empty() {
                    return Err(
                        "--ctl requires a command: recenter | output <NAME|auto> | size <W> [DIST] | max-size <WxH|native> | status"
                            .to_owned(),
                    );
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
                return Err(
                    "Usage: schorl-native [--bind 0.0.0.0:27189] [--shader world.frag] \
                     [--encoder auto|x264|vaapi] [--qp 16] [--mirror-output HDMI-A-1|auto] \
                     [--panel-width 2.35] [--panel-distance 1.45] [--max-size WxH|native] \
                     [--ctl-sock PATH] [--ctl recenter|output|size|max-size|status] \
                     [--atlas 3840x2160] [--window-size 1600x1000] [--exec 'foot'] [-- cmd args...]"
                        .to_owned(),
                );
            }
            other => {
                let mut rest = vec![other.to_owned()];
                rest.extend(args);
                cfg.exec_cmds.push(rest);
                break;
            }
        }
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
    offset: Vec3,
}

#[derive(Debug, Clone)]
struct ZoomSavedState {
    window_id: WindowId,
    pos: Vec3,
    quat: Quat,
    size_m: [f32; 2],
}

#[derive(Debug, Clone, Copy)]
struct HeadAnchor {
    pos: Vec3,
    forward_yaw: f32,
}

impl Default for HeadAnchor {
    fn default() -> Self {
        Self {
            pos: Vec3::new(0.0, DEFAULT_EYE_HEIGHT_M, 0.0),
            forward_yaw: 0.0,
        }
    }
}

struct ConnectedClient {
    writer: TcpStream,
    rx: Receiver<io::Result<Option<ClientMessage>>>,
}

fn spawn_reader_thread(mut stream: TcpStream) -> Receiver<io::Result<Option<ClientMessage>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        loop {
            let res = read_client_message(&mut stream);
            let done = matches!(&res, Ok(None) | Err(_));
            if tx.send(res).is_err() || done {
                break;
            }
        }
    });
    rx
}

fn start_encoder(cfg: &Config, w: u32, h: u32) -> io::Result<NativeH264Encoder> {
    if let Some(backend) = cfg.encoder {
        return NativeH264Encoder::start_with_qp(&cfg.ffmpeg_bin, w, h, backend, cfg.qp);
    }
    // Preserve 2-CU RDNA2 VCN 3.1.2 headroom for TouchDeck USB 120 FPS when active.
    if is_touchdeck_vcn_active() {
        eprintln!(
            "[schorl-native] touchdeck-usb-session.service active -> selecting libx264 (0% VCN contention)"
        );
        return NativeH264Encoder::start_with_qp(
            &cfg.ffmpeg_bin,
            w,
            h,
            EncoderBackend::Libx264,
            cfg.qp,
        );
    }
    if std::path::Path::new("/dev/dri/renderD128").exists() {
        match NativeH264Encoder::start_with_qp(
            &cfg.ffmpeg_bin,
            w,
            h,
            EncoderBackend::Vaapi,
            cfg.qp,
        ) {
            Ok(enc) => return Ok(enc),
            Err(e) => {
                eprintln!("[schorl-native] h264_vaapi spawn failed ({e}); falling back to libx264");
            }
        }
    }
    NativeH264Encoder::start_with_qp(&cfg.ffmpeg_bin, w, h, EncoderBackend::Libx264, cfg.qp)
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
    // Keep coding windows (terminals, editors, browsers) in the primary center/right slots
    // and tuck `schorl-launcher` neatly onto the side.
    let mut ordered: Vec<WindowId> = active_ids.to_vec();
    ordered.sort_by_key(|id| {
        let is_launcher = compositor
            .state()
            .window_title(id)
            .is_some_and(|t| t.to_ascii_lowercase().contains("schorl launcher") || t == "schorl-launcher");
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
    let inv_q = win_quat.conjugate();
    let lro = inv_q.rotate(origin.sub(win_pos));
    let lrd = inv_q.rotate(dir);
    if lrd.z.abs() < 1e-5 {
        return None;
    }
    let t = -lro.z / lrd.z;
    if t <= 0.02 {
        return None;
    }
    let lx = lro.x + lrd.x * t;
    let ly = lro.y + lrd.y * t;
    let hw = size_m[0] * 0.5;
    let hh = size_m[1] * 0.5;
    if lx.abs() <= hw && ly.abs() <= hh {
        let u = (lx / size_m[0] + 0.5).clamp(0.0, 1.0);
        let v = (0.5 - ly / size_m[1]).clamp(0.0, 1.0);
        Some((t, u, v))
    } else {
        None
    }
}

fn normalize_vec3(v: Vec3) -> Vec3 {
    let len = (v.x * v.x + v.y * v.y + v.z * v.z).sqrt();
    if len > 1e-6 {
        Vec3::new(v.x / len, v.y / len, v.z / len)
    } else {
        Vec3::new(0.0, 0.0, -1.0)
    }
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

    if let Some(cmd) = cfg.ctl_cmd.as_deref() {
        return match send_ctl_command(&cfg.ctl_sock, cmd) {
            Ok(reply) => {
                print!("{reply}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("[schorl-native] ctl failed ({}): {e}", cfg.ctl_sock.display());
                ExitCode::FAILURE
            }
        };
    }

    let result = if cfg.mirror_output.is_some() {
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
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    let _ = reader.read_line(&mut reply)?;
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
                        }
                        let mut got_initial = false;
                        while !stop_bg.load(Ordering::Relaxed) {
                            if got_initial && !active.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(30));
                                continue;
                            }
                            match cap.capture_next(Duration::from_millis(40)) {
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
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    eprintln!(
                                        "[schorl-native] mirror capture interrupted ({e}); reconnecting..."
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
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

fn mirror_panel_pose(anchor: HeadAnchor, distance_m: f32) -> (Vec3, Quat) {
    let yaw = anchor.forward_yaw;
    let pos = Vec3::new(
        anchor.pos.x + distance_m * yaw.sin(),
        anchor.pos.y.clamp(0.40, 2.40),
        anchor.pos.z - distance_m * yaw.cos(),
    );
    let quat = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -yaw);
    (pos, quat)
}

fn mirror_panel_size(width_m: f32, pixel_w: u32, pixel_h: u32) -> [f32; 2] {
    let aspect = (pixel_w as f32 / pixel_h.max(1) as f32).clamp(0.4, 4.0);
    [width_m, width_m / aspect]
}

fn run_mirror_mode(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut target_output = cfg
        .mirror_output
        .clone()
        .unwrap_or_else(|| "auto".to_owned());
    let mut target_max_size = cfg.max_size;
    let shared = Arc::new(Mutex::new(MirrorSharedFrame::default()));
    let capture_active = Arc::new(AtomicBool::new(false));
    let mut worker = MirrorCaptureWorker::spawn(
        target_output.clone(),
        target_max_size,
        Arc::clone(&shared),
        Arc::clone(&capture_active),
    );

    // Wait briefly for first frame so encoder starts at exact native output resolution.
    let wait_start = Instant::now();
    let (mut enc_w, mut enc_h) = (cfg.atlas_w & !1, cfg.atlas_h & !1);
    while wait_start.elapsed() < Duration::from_secs(3) {
        if let Ok(g) = shared.lock()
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

    let listener = TcpListener::bind(&cfg.bind)?;
    listener.set_nonblocking(true)?;
    eprintln!(
        "[schorl-native] MIRROR MODE listening on tcp://{} (pure-black Hyprland desktop, zero dummy window)",
        listener.local_addr()?
    );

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
    eprintln!(
        "[schorl-native] H.264 BT.709 mirror encoder ready: {} ({}x{}, qp={})",
        encoder.backend().as_str(),
        enc_w,
        enc_h,
        encoder.qp()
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

    let mut panel_width_m = cfg.panel_width_m;
    let mut panel_distance_m = cfg.panel_distance_m;
    let (mut panel_pos, mut panel_quat) = mirror_panel_pose(head_anchor, panel_distance_m);
    let mut panel_size_m = mirror_panel_size(panel_width_m, enc_w, enc_h);
    let mut grab: Option<(u8, f32, Vec3)> = None;
    let mut prev_buttons: [u8; 2] = [0; 2];

    let mut client: Option<ConnectedClient> = None;
    let mut frame_seq: u32 = 0;
    let mut seen_gen: u64 = 0;
    let mut frame_available = false;
    let mut frame_dirty = false;
    let mut layout_dirty = true;
    let mut needs_keyframe = false;
    let mut needs_tail_flush = false;
    let mut local_yuv: Vec<u8> = Vec::new();
    let started = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);

    // Rolling host capture/encode telemetry (1s window)
    let mut stat_window_start = Instant::now();
    let mut stat_enc_frames: u32 = 0;
    let mut stat_cap_start_count: u64 = 0;
    let mut latest_enc_fps: f32 = 0.0;
    let mut latest_cap_fps: f32 = 0.0;
    let mut latest_disp_fps: f32 = 0.0;
    let mut latest_dec_fps: f32 = 0.0;
    let mut latest_gpu_ms: f32 = 0.0;

    loop {
        // 1. Control socket commands (recenter / output / size / max-size / status)
        if let Some(ctl) = ctl_listener.as_ref() {
            while let Ok((mut conn, _)) = ctl.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone()?);
                if reader.read_line(&mut line).is_ok() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let reply = match parts.as_slice() {
                        ["recenter"] => {
                            grab = None;
                            settle_recenter_at = None;
                            let (p, q) = mirror_panel_pose(head_anchor, panel_distance_m);
                            panel_pos = p;
                            panel_quat = q;
                            last_centered_anchor = Some(head_anchor);
                            layout_dirty = true;
                            eprintln!(
                                "[schorl-native] ctl recentered mirror panel (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                                head_anchor.pos.x,
                                head_anchor.pos.y,
                                head_anchor.pos.z,
                                head_anchor.forward_yaw.to_degrees()
                            );
                            format!(
                                "ok recentered width={panel_width_m:.2}m dist={panel_distance_m:.2}m\n"
                            )
                        }
                        ["output", name] => {
                            target_output = (*name).to_owned();
                            worker.shutdown();
                            worker = MirrorCaptureWorker::spawn(
                                target_output.clone(),
                                target_max_size,
                                Arc::clone(&shared),
                                Arc::clone(&capture_active),
                            );
                            needs_keyframe = true;
                            frame_dirty = true;
                            format!("ok switching mirror output to {target_output}\n")
                        }
                        ["size", w_str] => match w_str.parse::<f32>() {
                            Ok(w) => {
                                panel_width_m = w.clamp(0.60, 4.50);
                                panel_size_m = mirror_panel_size(panel_width_m, enc_w, enc_h);
                                layout_dirty = true;
                                format!("ok size={:.2}x{:.2}m\n", panel_size_m[0], panel_size_m[1])
                            }
                            Err(_) => "err invalid width\n".to_owned(),
                        },
                        ["size", w_str, d_str] => match (w_str.parse::<f32>(), d_str.parse::<f32>())
                        {
                            (Ok(w), Ok(d)) => {
                                panel_width_m = w.clamp(0.60, 4.50);
                                panel_distance_m = d.clamp(0.55, 5.00);
                                panel_size_m = mirror_panel_size(panel_width_m, enc_w, enc_h);
                                let (p, q) = mirror_panel_pose(head_anchor, panel_distance_m);
                                panel_pos = p;
                                panel_quat = q;
                                layout_dirty = true;
                                format!(
                                    "ok size={:.2}x{:.2}m dist={panel_distance_m:.2}m\n",
                                    panel_size_m[0], panel_size_m[1]
                                )
                            }
                            _ => "err invalid width/distance\n".to_owned(),
                        },
                        ["max-size", val] => {
                            let parsed = if val.eq_ignore_ascii_case("native") {
                                Ok(None)
                            } else {
                                parse_wxh(val, "max-size").map(Some)
                            };
                            match parsed {
                                Ok(ms) => {
                                    target_max_size = ms;
                                    worker.shutdown();
                                    worker = MirrorCaptureWorker::spawn(
                                        target_output.clone(),
                                        target_max_size,
                                        Arc::clone(&shared),
                                        Arc::clone(&capture_active),
                                    );
                                    needs_keyframe = true;
                                    frame_dirty = true;
                                    format!("ok max-size={target_max_size:?}\n")
                                }
                                Err(msg) => format!("err {msg}\n"),
                            }
                        }
                        ["status"] => {
                            let (out_n, back_n, frame_gen, cap_ms, conv_ms) = shared
                                .lock()
                                .map(|g| {
                                    (
                                        g.output_name.clone(),
                                        g.backend.clone(),
                                        g.generation,
                                        g.last_capture_ms,
                                        g.last_convert_ms,
                                    )
                                })
                                .unwrap_or_default();
                            format!(
                                "output={out_n} backend={back_n} encoder={} res={enc_w}x{enc_h} qp={} \
                                 panel={:.2}x{:.2}m@{panel_distance_m:.2}m client={} \
                                 cap_fps={latest_cap_fps:.1} enc_fps={latest_enc_fps:.1} \
                                 disp_fps={latest_disp_fps:.1} dec_fps={latest_dec_fps:.1} gpu_ms={latest_gpu_ms:.2} \
                                 gen={frame_gen} cap_ms={cap_ms:.1} conv_ms={conv_ms:.1}\n",
                                encoder.backend().as_str(),
                                encoder.qp(),
                                panel_size_m[0],
                                panel_size_m[1],
                                client.is_some()
                            )
                        }
                        _ => {
                            "err unknown command (use: recenter | output <NAME|auto> | size <W> [DIST] | max-size <WxH|native> | status)\n"
                                .to_owned()
                        }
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
                    }
                }
            }
        }

        // 3. Accept incoming Quest 3 connection
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                match stream.try_clone() {
                    Ok(reader_stream) => {
                        let _ = reader_stream.set_nonblocking(false);
                        let rx = spawn_reader_thread(reader_stream);
                        eprintln!("[schorl-native] Quest 3 client connected from {peer}");
                        let mut connected = ConnectedClient { writer: stream, rx };
                        // Push pure-black shader and explicitly disable shader cursor overlay
                        // (real OS cursor is baked directly into the mirrored Hyprland stream).
                        let init_ok =
                            write_shader_source(&mut connected.writer, shader_id, &shader_src)
                                .is_ok()
                                && write_host_cursor(&mut connected.writer, 0, 0.5, 0.5, 0).is_ok();
                        if init_ok {
                            client = Some(connected);
                            layout_dirty = true;
                            needs_keyframe = true;
                            frame_dirty = true;
                            initial_head_centered = false;
                            last_head_pose_at = None;
                            settle_recenter_at = None;
                        }
                    }
                    Err(e) => eprintln!("[schorl-native] stream clone failed: {e}"),
                }
            }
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
                    Ok(Ok(Some(ClientMessage::HeadPose(hp)))) => head_event = Some(hp),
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
                        eprintln!(
                            "[quest3] display={:.1} fps  decode={:.1} fps  host_cap={:.1} fps  host_enc={:.1} fps  frame={:.2} ms  drops={}  shader=#{}",
                            tel.display_fps,
                            tel.decode_fps,
                            latest_cap_fps,
                            latest_enc_fps,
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

        // 5. Automatic mount/resume eye-level recenter + 0.65s settle recenter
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
                let (p, q) = mirror_panel_pose(head_anchor, panel_distance_m);
                panel_pos = p;
                panel_quat = q;
                initial_head_centered = true;
                last_centered_anchor = Some(head_anchor);
                settle_recenter_at = Some(now + Duration::from_millis(650));
                settle_recenter_count = 0;
                layout_dirty = true;
                eprintln!(
                    "[schorl-native] auto-centered Hyprland panel ({}, pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
                    if resumed_after_gap { "mount/resume" } else { "initial" },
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
                let (p, q) = mirror_panel_pose(head_anchor, panel_distance_m);
                panel_pos = p;
                panel_quat = q;
                last_centered_anchor = Some(head_anchor);
                layout_dirty = true;
                eprintln!(
                    "[schorl-native] settle-recentered Hyprland panel (pos=({:.2},{:.2},{:.2}), yaw={:.0} deg)",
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

        // 6. Optional Quest controller panel adjustment (B/Y recenter, Grip+Stick move/resize)
        for ctrl in ctrl_events {
            let hand_idx = usize::from(ctrl.hand.min(1));
            let prev = prev_buttons[hand_idx];
            prev_buttons[hand_idx] = ctrl.buttons;

            let origin = Vec3::new(ctrl.origin[0], ctrl.origin[1], ctrl.origin[2]);
            let dir = normalize_vec3(Vec3::new(ctrl.dir[0], ctrl.dir[1], ctrl.dir[2]));

            if (ctrl.buttons & BTN_SECONDARY) != 0 && (prev & BTN_SECONDARY) == 0 {
                let anchor = if has_head_pose {
                    head_anchor
                } else {
                    HeadAnchor {
                        pos: Vec3::new(origin.x, (origin.y + 0.14).clamp(0.85, 2.0), origin.z),
                        forward_yaw: dir.x.atan2(-dir.z),
                    }
                };
                grab = None;
                let (p, q) = mirror_panel_pose(anchor, panel_distance_m);
                panel_pos = p;
                panel_quat = q;
                layout_dirty = true;
            }

            let grip_now = (ctrl.buttons & BTN_GRIP) != 0;
            let grip_prev = (prev & BTN_GRIP) != 0;
            if let Some((ghand, gdist, goff)) = grab.as_mut()
                && *ghand == ctrl.hand
            {
                if !grip_now {
                    grab = None;
                    layout_dirty = true;
                } else {
                    if ctrl.stick[1].abs() > 0.15 {
                        *gdist = (*gdist + ctrl.stick[1] * 0.03).clamp(0.55, 5.0);
                        panel_distance_m = *gdist;
                    }
                    if ctrl.stick[0].abs() > 0.2 {
                        panel_width_m =
                            (panel_width_m * (1.0 + ctrl.stick[0] * 0.02)).clamp(0.60, 4.50);
                        panel_size_m = mirror_panel_size(panel_width_m, enc_w, enc_h);
                    }
                    let target = Vec3::new(
                        origin.x + dir.x * *gdist + goff.x,
                        origin.y + dir.y * *gdist + goff.y,
                        origin.z + dir.z * *gdist + goff.z,
                    );
                    panel_pos = target;
                    let eye = if has_head_pose { head_anchor.pos } else { origin };
                    let face_yaw = (eye.x - target.x).atan2(eye.z - target.z);
                    panel_quat = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), face_yaw);
                    layout_dirty = true;
                }
            } else if grip_now
                && !grip_prev
                && grab.is_none()
                && let Some((hit_t, _, _)) =
                    ray_intersect_window(origin, dir, panel_pos, panel_quat, panel_size_m)
            {
                let hit_pt = Vec3::new(
                    origin.x + dir.x * hit_t,
                    origin.y + dir.y * hit_t,
                    origin.z + dir.z * hit_t,
                );
                grab = Some((ctrl.hand, hit_t, panel_pos.sub(hit_pt)));
                layout_dirty = true;
            }
        }

        // 7. Snapshot latest captured frame & detect output resolution changes
        if let Ok(g) = shared.lock()
            && g.generation > 0
            && g.width >= 16
            && g.height >= 16
            && !g.yuv420p.is_empty()
        {
            if !frame_available {
                frame_available = true;
                layout_dirty = true;
            }
            if g.generation != seen_gen || local_yuv.is_empty() {
                if g.width != enc_w || g.height != enc_h {
                    enc_w = g.width;
                    enc_h = g.height;
                    panel_size_m = mirror_panel_size(panel_width_m, enc_w, enc_h);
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
                if local_yuv.len() != g.yuv420p.len() {
                    local_yuv.resize(g.yuv420p.len(), 0);
                }
                local_yuv.copy_from_slice(&g.yuv420p);
                seen_gen = g.generation;
                frame_dirty = true;
            }
        }

        // 8. Push single-panel SCENE_LAYOUT when pose/size/grab/resolution changes
        if layout_dirty
            && let Some(c) = client.as_mut()
        {
            let mut flags = WIN_FLAG_FOCUSED;
            if frame_available {
                flags |= WIN_FLAG_MAPPED;
            }
            if grab.is_some() {
                flags |= WIN_FLAG_GRABBED;
            }
            let uv_rect = [
                0.5 / enc_w as f32,
                0.5 / enc_h as f32,
                (enc_w as f32 - 0.5) / enc_w as f32,
                (enc_h as f32 - 0.5) / enc_h as f32,
            ];
            let entry = SceneWindowEntry {
                window_id: 1,
                pos: [panel_pos.x, panel_pos.y, panel_pos.z],
                quat: [panel_quat.x, panel_quat.y, panel_quat.z, panel_quat.w],
                size_m: panel_size_m,
                uv_rect,
                flags,
                pixel_w: enc_w,
                pixel_h: enc_h,
            };
            if let Err(e) = write_scene_layout(&mut c.writer, &[entry]) {
                eprintln!("[schorl-native] layout write failed: {e}");
                client = None;
            } else {
                layout_dirty = false;
            }
        }

        // 9. Encode & push VIDEO_FRAME (damage-driven: 0% CPU when static, tail-flushes last cursor pos)
        if frame_available
            && !local_yuv.is_empty()
            && let Some(c) = client.as_mut()
        {
            let interval_ok = last_encode.elapsed() >= Duration::from_millis(12);
            let flush_tail = needs_tail_flush && !frame_dirty && interval_ok;
            if needs_keyframe || (frame_dirty && interval_ok) || flush_tail {
                let was_dirty = frame_dirty || needs_keyframe;
                if needs_keyframe {
                    if let Err(e) = encoder.reset_for_keyframe() {
                        eprintln!("[schorl-native] encoder reset failed: {e}");
                    }
                    needs_keyframe = false;
                }
                match encoder.encode_yuv420p(&local_yuv) {
                    Ok(unit) => {
                        frame_dirty = false;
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
                        }
                    }
                    Err(e) => {
                        eprintln!("[schorl-native] mirror encode error: {e}");
                    }
                }
            }
        }

        capture_active.store(client.is_some(), Ordering::Relaxed);

        let stat_dt = stat_window_start.elapsed().as_secs_f32();
        if stat_dt >= 1.0 {
            let cap_now = shared.lock().map(|g| g.capture_count).unwrap_or(0);
            latest_cap_fps = (cap_now.saturating_sub(stat_cap_start_count) as f32) / stat_dt;
            latest_enc_fps = (stat_enc_frames as f32) / stat_dt;
            stat_cap_start_count = cap_now;
            stat_enc_frames = 0;
            stat_window_start = Instant::now();
        }

        thread::sleep(Duration::from_millis(2));
    }
}

fn run(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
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

    let listener = TcpListener::bind(&cfg.bind)?;
    listener.set_nonblocking(true)?;
    eprintln!(
        "[schorl-native] listening for Quest 3 native client on tcp://{}",
        listener.local_addr()?
    );
    eprintln!(
        "[schorl-native] USB shortcut: adb -s <QUEST_SERIAL> reverse tcp:{DEFAULT_PORT} tcp:{DEFAULT_PORT}"
    );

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
                            let (pw, ph) = atlas.cached_size(fid).unwrap_or((
                                cfg.window_size.0 as u32,
                                cfg.window_size.1 as u32,
                            ));
                            let px = ((x * pw as f64).round() as i32)
                                .clamp(0, (pw as i32).saturating_sub(1));
                            let py = ((y * ph as f64).round() as i32)
                                .clamp(0, (ph as i32).saturating_sub(1));
                            let _ = compositor
                                .state_mut()
                                .point_at_local(fid, PixelPoint { x: px, y: py }, time_ms);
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
            Ok((stream, peer)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                match stream.try_clone() {
                    Ok(reader_stream) => {
                        let _ = reader_stream.set_nonblocking(false);
                        let rx = spawn_reader_thread(reader_stream);
                        eprintln!("[schorl-native] Quest 3 client connected from {peer}");
                        let mut connected = ConnectedClient { writer: stream, rx };
                        let init_ok =
                            write_shader_source(&mut connected.writer, shader_id, &shader_src)
                                .is_ok();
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
                }
            }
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
                    if resumed_after_gap { "mount/resume" } else { "initial" },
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
        if layout_dirty
            && let Some(c) = client.as_mut()
        {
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
    let hand_idx = usize::from(ctrl.hand.min(1));
    let prev = prev_buttons[hand_idx];
    prev_buttons[hand_idx] = ctrl.buttons;

    let origin = Vec3::new(ctrl.origin[0], ctrl.origin[1], ctrl.origin[2]);
    let dir = normalize_vec3(Vec3::new(ctrl.dir[0], ctrl.dir[1], ctrl.dir[2]));
    let ray_moved = last_ctrl_dir[hand_idx].is_none_or(|prev_d| {
        let dot = prev_d.x * dir.x + prev_d.y * dir.y + prev_d.z * dir.z;
        dot < 0.99995
    });
    last_ctrl_dir[hand_idx] = Some(dir);

    let mut changed_layout = false;

    // Secondary button (B/Y) newly pressed: recenter all windows around real head pose
    let sec_now = (ctrl.buttons & BTN_SECONDARY) != 0;
    let sec_prev = (prev & BTN_SECONDARY) != 0;
    if sec_now && !sec_prev {
        let anchor = head_anchor.unwrap_or(HeadAnchor {
            pos: Vec3::new(origin.x, (origin.y + 0.14).clamp(0.85, 2.0), origin.z),
            forward_yaw: dir.x.atan2(-dir.z),
        });
        *zoom_saved = None;
        recenter_all_windows(anchor, active_ids, windows, compositor);
        changed_layout = true;
    }

    // Handle active window grab (grip held): move + distance (stick Y) + scale (stick X)
    let grip_now = (ctrl.buttons & BTN_GRIP) != 0;
    let grip_prev = (prev & BTN_GRIP) != 0;

    if let Some(active) = grab.as_mut()
        && active.hand == ctrl.hand
    {
        if !grip_now {
            *grab = None;
            return true;
        }
        if ctrl.stick[1].abs() > 0.15 {
            active.distance = (active.distance + ctrl.stick[1] * 0.028).clamp(0.55, 4.2);
        }
        let target = Vec3::new(
            origin.x + dir.x * active.distance + active.offset.x,
            origin.y + dir.y * active.distance + active.offset.y,
            origin.z + dir.z * active.distance + active.offset.z,
        );
        if let Some(st) = windows.get_mut(&active.window_id) {
            if ctrl.stick[0].abs() > 0.2 {
                let aspect = (st.size_m[0] / st.size_m[1].max(0.05)).clamp(0.3, 4.0);
                let new_h = (st.size_m[1] * (1.0 + ctrl.stick[0] * 0.02)).clamp(0.40, 1.65);
                st.size_m = [new_h * aspect, new_h];
            }
            st.pos = target;
            let eye = head_anchor.map_or(origin, |h| h.pos);
            let dx = eye.x - target.x;
            let dz = eye.z - target.z;
            let face_yaw = dx.atan2(dz);
            st.quat = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), face_yaw);
            let _ = compositor
                .state_mut()
                .windows_mut()
                .get_mut(&active.window_id)
                .map(|w| w.set_plane_pose(PanelPose::world(Pose::new(st.pos, st.quat))));
            changed_layout = true;
        }
        return changed_layout;
    }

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
            let hit_pt = Vec3::new(
                origin.x + dir.x * hit_t,
                origin.y + dir.y * hit_t,
                origin.z + dir.z * hit_t,
            );
            *zoom_saved = None;
            *grab = Some(ActiveGrab {
                window_id: hit_id.clone(),
                hand: ctrl.hand,
                distance: hit_t,
                offset: st.pos.sub(hit_pt),
            });
            return true;
        }

        let buttons_changed = ctrl.buttons != prev;
        let stick_scrolling = ctrl.stick[1].abs() > 0.2 || ctrl.stick[0].abs() > 0.25;

        // Avoid fighting with the physical desktop mouse when controller is resting motionless
        if !host_recently_active || ray_moved || buttons_changed || stick_scrolling {
            let (pw, ph) = atlas.cached_size(&hit_id).unwrap_or((1600, 1000));
            let px = ((u * pw as f32).round() as i32).clamp(0, (pw as i32).saturating_sub(1));
            let py = ((v * ph as f32).round() as i32).clamp(0, (ph as i32).saturating_sub(1));
            let _ = compositor
                .state_mut()
                .point_at_local(&hit_id, PixelPoint { x: px, y: py }, time_ms);
        }

        // Thumbstick scroll when pointing at a window (not gripping)
        if stick_scrolling {
            let sx = if ctrl.stick[0].abs() > 0.25 {
                f64::from(ctrl.stick[0]) * 18.0
            } else {
                0.0
            };
            let sy = if ctrl.stick[1].abs() > 0.2 {
                f64::from(-ctrl.stick[1]) * 24.0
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

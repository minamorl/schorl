//! Hyprland IPC cursor tracker for the mirror-mode `MSG_HOST_CURSOR` overlay.
//!
//! The mirror captures outputs without painting the OS cursor
//! (`--cursor-mode overlay`); this module polls Hyprland's request socket
//! (`j/cursorpos`, `j/monitors`) at ~90 Hz and publishes which output the
//! cursor is on and where inside it (`u`, `v` in `0..=1`, top-left origin).
//! The Quest renders that position with its existing 90 Hz overlay, so the
//! cursor no longer waits for a capture/encode round trip.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Default poll period (~90 Hz, matching the Quest display rate).
pub const DEFAULT_POLL_PERIOD: Duration = Duration::from_micros(11_111);
const MONITOR_REFRESH: Duration = Duration::from_secs(1);
const MONITOR_REFRESH_MISS: Duration = Duration::from_millis(100);
const IPC_TIMEOUT: Duration = Duration::from_millis(50);

/// Minimal JSON value (enough for Hyprland's `j/` replies).
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn num(&self, key: &str) -> Option<f64> {
        match self.get(key)? {
            Self::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn parse(src: &str) -> Option<Self> {
        let mut p = JsonParser {
            s: src.as_bytes(),
            i: 0,
        };
        let v = p.value()?;
        p.ws();
        (p.i == p.s.len()).then_some(v)
    }
}

struct JsonParser<'a> {
    s: &'a [u8],
    i: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        let ok = self.s.get(self.i) == Some(&c);
        self.i += usize::from(ok);
        ok
    }
    fn lit(&mut self, word: &str, v: Json) -> Option<Json> {
        self.s[self.i..].starts_with(word.as_bytes()).then(|| {
            self.i += word.len();
            v
        })
    }
    fn value(&mut self) -> Option<Json> {
        self.ws();
        match *self.s.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(kv));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    kv.push((k, self.value()?));
                    if self.eat(b'}') {
                        return Some(Json::Obj(kv));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut arr = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Arr(arr));
                }
                loop {
                    arr.push(self.value()?);
                    if self.eat(b']') {
                        return Some(Json::Arr(arr));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.lit("true", Json::Bool(true)),
            b'f' => self.lit("false", Json::Bool(false)),
            b'n' => self.lit("null", Json::Null),
            _ => {
                let start = self.i;
                while self.i < self.s.len()
                    && matches!(
                        self.s[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i])
                    .ok()?
                    .parse()
                    .ok()
                    .map(Json::Num)
            }
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.s.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.s.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    let ch = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let hex = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            char::from_u32(u32::from_str_radix(hex, 16).ok()?).unwrap_or('\u{fffd}')
                        }
                        other => char::from(other),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                _ => out.push(c),
            }
        }
    }
}

/// One Hyprland output in logical (layout) coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorRect {
    /// Output name (e.g. `HDMI-A-1`).
    pub name: Arc<str>,
    /// Logical left edge.
    pub x: f64,
    /// Logical top edge.
    pub y: f64,
    /// Logical width (pixels / scale).
    pub w: f64,
    /// Logical height (pixels / scale).
    pub h: f64,
    /// Hyprland draws the cursor into this output's own image, so captures
    /// contain it even with `overlay_cursor = 0` (software cursor). Default
    /// rule: `make`, `model` and `serial` all empty (headless outputs — measured
    /// on Hyprland 0.56.2, 2026-12-18); see [`CursorOutputRule`] for overrides.
    pub video_cursor: bool,
}

/// Name overrides for [`MonitorRect::video_cursor`]. `video` wins over `overlay`
/// when a name is in both (a visible video cursor is the safe side).
#[derive(Debug, Clone, Default)]
pub struct CursorOutputRule {
    /// Outputs forced to keep the cursor in the video.
    pub video: Vec<String>,
    /// Outputs forced to the overlay (capture excludes the cursor).
    pub overlay: Vec<String>,
}

impl CursorOutputRule {
    /// Apply the overrides on top of the parsed default rule.
    pub fn apply(&self, monitors: &mut [MonitorRect]) {
        for m in monitors {
            if self.overlay.iter().any(|n| **n == *m.name) {
                m.video_cursor = false;
            }
            if self.video.iter().any(|n| **n == *m.name) {
                m.video_cursor = true;
            }
        }
    }
}

/// `overlay-capable=[A] video-cursor=[B,C]` for logs.
pub fn describe_cursor_outputs(monitors: &[MonitorRect]) -> String {
    let names = |video: bool| {
        monitors
            .iter()
            .filter(|m| m.video_cursor == video)
            .map(|m| &*m.name)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "overlay-capable=[{}] video-cursor=[{}]",
        names(false),
        names(true)
    )
}

/// Parse `j/cursorpos` (`{"x": 2261, "y": 832}`) into logical coordinates.
pub fn parse_cursorpos(reply: &str) -> Option<(f64, f64)> {
    let v = Json::parse(reply)?;
    Some((v.num("x")?, v.num("y")?))
}

/// Parse `j/monitors` into logical rectangles (pixel size / scale, rotated
/// sizes swapped for odd transforms). Disabled monitors are skipped.
pub fn parse_monitors(reply: &str) -> Option<Vec<MonitorRect>> {
    let Json::Arr(items) = Json::parse(reply)? else {
        return None;
    };
    Some(
        items
            .iter()
            .filter(|m| m.get("disabled") != Some(&Json::Bool(true)))
            .filter_map(|m| {
                let Some(Json::Str(name)) = m.get("name") else {
                    return None;
                };
                let scale = m.num("scale").filter(|s| *s > 0.0).unwrap_or(1.0);
                let (mut w, mut h) = (m.num("width")? / scale, m.num("height")? / scale);
                if m.num("transform").unwrap_or(0.0) as i64 % 2 == 1 {
                    std::mem::swap(&mut w, &mut h);
                }
                let (x, y) = (m.num("x")?, m.num("y")?);
                let video_cursor = ["make", "model", "serial"].iter().all(|k| {
                    matches!(m.get(k), None | Some(Json::Null))
                        || m.get(k) == Some(&Json::Str(String::new()))
                });
                (w > 0.0 && h > 0.0).then(|| MonitorRect {
                    name: Arc::from(name.as_str()),
                    x,
                    y,
                    w,
                    h,
                    video_cursor,
                })
            })
            .collect(),
    )
}

/// Map a logical cursor position to `(monitor index, u, v)`.
pub fn locate(monitors: &[MonitorRect], x: f64, y: f64) -> Option<(usize, f32, f32)> {
    monitors.iter().enumerate().find_map(|(i, m)| {
        let (du, dv) = ((x - m.x) / m.w, (y - m.y) / m.h);
        ((0.0..1.0).contains(&du) && (0.0..1.0).contains(&dv)).then_some((i, du as f32, dv as f32))
    })
}

/// Find Hyprland's request socket. Uses `HYPRLAND_INSTANCE_SIGNATURE` when
/// given; otherwise (systemd user units usually lack it) scans
/// `$XDG_RUNTIME_DIR/hypr/*/` and picks the instance whose `hyprland.lock`
/// names `wayland_display`, or the only instance if there is exactly one.
pub fn discover_socket(
    runtime_dir: &Path,
    signature: Option<&str>,
    wayland_display: Option<&str>,
) -> Option<PathBuf> {
    let hypr = runtime_dir.join("hypr");
    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
        let p = hypr.join(sig).join(".socket.sock");
        return p.exists().then_some(p);
    }
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&hypr)
        .ok()?
        .filter_map(|e| Some(e.ok()?.path().join(".socket.sock")))
        .filter(|p| p.exists())
        .collect();
    candidates.sort();
    if let Some(wd) = wayland_display.filter(|s| !s.is_empty()) {
        let by_display = candidates.iter().find(|p| {
            p.parent()
                .and_then(|d| std::fs::read_to_string(d.join("hyprland.lock")).ok())
                .is_some_and(|lock| lock.lines().any(|l| l.trim() == wd))
        });
        if let Some(p) = by_display {
            return Some(p.clone());
        }
    }
    (candidates.len() == 1).then(|| candidates.remove(0))
}

/// Discover the socket from the process environment.
pub fn discover_socket_from_env() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    discover_socket(
        Path::new(&runtime),
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
    )
}

/// One request/reply on Hyprland's request socket.
pub fn hypr_request(socket: &Path, cmd: &str) -> io::Result<String> {
    let mut s = UnixStream::connect(socket)?;
    s.set_read_timeout(Some(IPC_TIMEOUT))?;
    s.set_write_timeout(Some(IPC_TIMEOUT))?;
    s.write_all(cmd.as_bytes())?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

/// Latest cursor state published by the tracker.
#[derive(Debug, Clone)]
pub struct CursorSample {
    /// Increments only when `(output, u, v, video_cursor)` changes.
    pub seq: u64,
    /// Output under the cursor (`None` = not on any known output / IPC down).
    pub output: Option<Arc<str>>,
    /// Horizontal position inside `output`, `0` = left edge.
    pub u: f32,
    /// Vertical position inside `output`, `0` = top edge.
    pub v: f32,
    /// `output` keeps the cursor in its captured video ([`MonitorRect::video_cursor`]).
    pub video_cursor: bool,
    /// When the poller first observed this state.
    pub detected_at: Instant,
}

/// Background ~90 Hz Hyprland cursor poller.
#[derive(Debug)]
pub struct HyprCursorTracker {
    shared: Arc<Mutex<CursorSample>>,
    seq: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HyprCursorTracker {
    /// Probe the socket once (cursorpos + monitors must parse), then start
    /// polling. `on_change` runs on the poller thread after each new sample.
    pub fn spawn(
        socket: PathBuf,
        period: Duration,
        rule: CursorOutputRule,
        on_change: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        parse_cursorpos(&hypr_request(&socket, "j/cursorpos")?)
            .ok_or_else(|| bad("unparsable j/cursorpos"))?;
        let mut monitors = parse_monitors(&hypr_request(&socket, "j/monitors")?)
            .ok_or_else(|| bad("unparsable j/monitors"))?;
        rule.apply(&mut monitors);
        let mut described = describe_cursor_outputs(&monitors);
        eprintln!("[schorl-native] hyprland cursor outputs: {described}");

        let shared = Arc::new(Mutex::new(CursorSample {
            seq: 0,
            output: None,
            u: 0.5,
            v: 0.5,
            video_cursor: false,
            detected_at: Instant::now(),
        }));
        let seq = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared_bg, seq_bg, stop_bg) =
            (Arc::clone(&shared), Arc::clone(&seq), Arc::clone(&stop));
        let handle = thread::Builder::new()
            .name("schorl-hypr-cursor".to_owned())
            .spawn(move || {
                let mut socket = socket;
                let mut monitors = monitors;
                let mut monitors_at = Instant::now();
                let mut last: Option<(Option<Arc<str>>, f32, f32, bool)> = None;
                let mut failing = false;
                let mut next = Instant::now();
                while !stop_bg.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if next > now {
                        thread::sleep(next - now);
                    }
                    next += period;
                    let now = Instant::now();
                    if next < now {
                        next = now + period; // overran: resync instead of bursting
                    }
                    let state = match hypr_request(&socket, "j/cursorpos")
                        .ok()
                        .and_then(|r| parse_cursorpos(&r))
                    {
                        Some((x, y)) => {
                            if failing {
                                eprintln!("[schorl-native] hyprland cursor IPC recovered");
                                failing = false;
                            }
                            let mut hit = locate(&monitors, x, y);
                            let stale = monitors_at.elapsed()
                                >= if hit.is_none() { MONITOR_REFRESH_MISS } else { MONITOR_REFRESH };
                            if stale {
                                monitors_at = Instant::now();
                                if let Some(mut m) = hypr_request(&socket, "j/monitors")
                                    .ok()
                                    .and_then(|r| parse_monitors(&r))
                                {
                                    rule.apply(&mut m);
                                    let d = describe_cursor_outputs(&m);
                                    if d != described {
                                        eprintln!("[schorl-native] hyprland cursor outputs: {d}");
                                        described = d;
                                    }
                                    monitors = m;
                                    hit = locate(&monitors, x, y);
                                }
                            }
                            hit.map_or((None, 0.5, 0.5, false), |(i, u, v)| {
                                let m = &monitors[i];
                                (Some(Arc::clone(&m.name)), u, v, m.video_cursor)
                            })
                        }
                        None => {
                            if !failing {
                                eprintln!(
                                    "[schorl-native] hyprland cursor IPC failed ({}); hiding overlay cursor and retrying",
                                    socket.display()
                                );
                                failing = true;
                            }
                            if monitors_at.elapsed() >= MONITOR_REFRESH {
                                monitors_at = Instant::now();
                                if let Some(p) = discover_socket_from_env() {
                                    socket = p;
                                }
                            }
                            (None, 0.5, 0.5, false)
                        }
                    };
                    if last.as_ref() != Some(&state) {
                        let detected_at = Instant::now();
                        let n = seq_bg.load(Ordering::Relaxed) + 1;
                        if let Ok(mut g) = shared_bg.lock() {
                            *g = CursorSample {
                                seq: n,
                                output: state.0.clone(),
                                u: state.1,
                                v: state.2,
                                video_cursor: state.3,
                                detected_at,
                            };
                        }
                        seq_bg.store(n, Ordering::Release);
                        last = Some(state);
                        on_change();
                    }
                }
            })?;
        Ok(Self {
            shared,
            seq,
            stop,
            handle: Some(handle),
        })
    }

    /// Cheap change check (no lock).
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Snapshot of the most recent sample.
    pub fn latest(&self) -> CursorSample {
        self.shared
            .lock()
            .map_or_else(|e| e.into_inner().clone(), |g| g.clone())
    }
}

impl Drop for HyprCursorTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Nearest-rank percentile of an ascending-sorted slice (`p` in `0..=100`).
pub fn percentile(sorted: &[f32], p: f64) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shape of Hyprland 0.56.2 `j/monitors` (trimmed), as read on nixos 2026-12-18.
    const MONITORS: &str = r#"[{
        "id": 0, "name": "HDMI-A-1", "description": "x \"q\" é",
        "width": 3840, "height": 2160, "refreshRate": 120.00000,
        "x": 0, "y": 0,
        "activeWorkspace": {"id": 1, "name": "1"},
        "specialWorkspace": {"id": 0, "name": ""},
        "reserved": [0, 0, 0, 0], "scale": 1.25, "transform": 0,
        "focused": true, "dpmsStatus": true, "vrr": false, "disabled": false,
        "availableModes": ["3840x2160@120.00Hz", "1920x1080@60.00Hz"],
        "make": "Dell Inc.", "model": "DELL G3223Q", "serial": "72GDFP3"
    },{
        "id": 1, "name": "SCHORL-RIGHT-20261218T050816Z", "description": "",
        "make": "", "model": "", "serial": "",
        "width": 1280, "height": 720, "x": 3072, "y": 0, "scale": 1.00, "transform": 0,
        "disabled": false
    },{
        "id": 2, "name": "SCHORL-BOTTOM-20261218T050816Z",
        "width": 1280, "height": 704, "x": 896, "y": 1728, "scale": 1.00, "transform": 0,
        "disabled": false
    },{
        "id": 3, "name": "DP-9", "width": 100, "height": 100, "x": -5000, "y": 0,
        "scale": 1, "transform": 0, "disabled": true
    }]"#;

    #[test]
    fn parses_cursorpos_reply() {
        assert_eq!(
            parse_cursorpos("{\n    \"x\": 2261,\n    \"y\": 832\n}\n"),
            Some((2261.0, 832.0))
        );
        assert_eq!(parse_cursorpos("2261, 832"), None);
        assert_eq!(
            parse_cursorpos("{\"x\": -12.5, \"y\": 1e2}"),
            Some((-12.5, 100.0))
        );
    }

    #[test]
    fn parses_monitors_in_logical_coordinates() {
        let m = parse_monitors(MONITORS).unwrap();
        assert_eq!(m.len(), 3, "disabled monitor skipped");
        assert_eq!(&*m[0].name, "HDMI-A-1");
        assert_eq!((m[0].w, m[0].h), (3072.0, 1728.0));
        assert_eq!((m[1].x, m[1].w, m[1].h), (3072.0, 1280.0, 720.0));
        assert_eq!((m[2].x, m[2].y), (896.0, 1728.0));
        let rot = parse_monitors(
            r#"[{"name":"R","width":1920,"height":1080,"x":0,"y":0,"scale":2,"transform":1}]"#,
        )
        .unwrap();
        assert_eq!((rot[0].w, rot[0].h), (540.0, 960.0));
        assert!(parse_monitors("{}").is_none());
        assert!(parse_monitors("[{\"name\":\"x\"").is_none());
    }

    #[test]
    fn headless_outputs_keep_the_cursor_in_video_unless_overridden() {
        let mut m = parse_monitors(MONITORS).unwrap();
        let flags = |m: &[MonitorRect]| m.iter().map(|x| x.video_cursor).collect::<Vec<_>>();
        assert_eq!(
            flags(&m),
            [false, true, true],
            "make/model/serial empty or absent"
        );
        assert_eq!(
            describe_cursor_outputs(&m),
            "overlay-capable=[HDMI-A-1] video-cursor=[SCHORL-RIGHT-20261218T050816Z,SCHORL-BOTTOM-20261218T050816Z]"
        );
        let partial = parse_monitors(
            r#"[{"name":"P","width":10,"height":10,"x":0,"y":0,"make":"","model":"","serial":"S1"}]"#,
        )
        .unwrap();
        assert!(
            !partial[0].video_cursor,
            "any identity field means a real panel"
        );
        CursorOutputRule {
            video: vec!["HDMI-A-1".into(), "SCHORL-BOTTOM-20261218T050816Z".into()],
            overlay: vec!["SCHORL-RIGHT-20261218T050816Z".into(), "HDMI-A-1".into()],
        }
        .apply(&mut m);
        assert_eq!(flags(&m), [true, false, true], "video wins over overlay");
    }

    #[test]
    fn locates_cursor_on_three_panels() {
        let m = parse_monitors(MONITORS).unwrap();
        let (i, u, v) = locate(&m, 1536.0, 864.0).unwrap();
        assert_eq!((i, u, v), (0, 0.5, 0.5));
        let (i, u, v) = locate(&m, 3072.0 + 640.0, 0.0).unwrap();
        assert_eq!((i, u, v), (1, 0.5, 0.0));
        let (i, u, v) = locate(&m, 896.0, 1728.0 + 352.0).unwrap();
        assert_eq!((i, u, v), (2, 0.0, 0.5));
        assert!(
            locate(&m, 0.0, 1728.0).is_none(),
            "gap left of bottom panel"
        );
        assert!(
            locate(&m, 3072.0 + 1280.0, 10.0).is_none(),
            "right edge is exclusive"
        );
    }

    #[test]
    fn discovers_socket_by_wayland_display() {
        let dir = std::env::temp_dir().join(format!("schorl-hypr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (sig, wd) in [("aaa", "wayland-0"), ("bbb", "wayland-1")] {
            let d = dir.join("hypr").join(sig);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(".socket.sock"), b"").unwrap();
            std::fs::write(d.join("hyprland.lock"), format!("4089447\n{wd}\n")).unwrap();
        }
        let pick = |sig, wd| discover_socket(&dir, sig, wd);
        assert!(
            pick(None, Some("wayland-1"))
                .unwrap()
                .ends_with("bbb/.socket.sock")
        );
        assert!(
            pick(Some("aaa"), Some("wayland-1"))
                .unwrap()
                .ends_with("aaa/.socket.sock")
        );
        assert!(pick(Some("zzz"), None).is_none());
        assert!(
            pick(None, Some("wayland-9")).is_none(),
            "ambiguous without a match"
        );
        std::fs::remove_dir_all(dir.join("hypr").join("aaa")).unwrap();
        assert!(
            pick(None, None).unwrap().ends_with("bbb/.socket.sock"),
            "single instance"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nearest_rank_percentiles() {
        let v: Vec<f32> = (1..=100).map(|x| x as f32).collect();
        assert_eq!(percentile(&v, 50.0), 50.0);
        assert_eq!(percentile(&v, 99.0), 99.0);
        assert_eq!(percentile(&[7.0], 99.0), 7.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
    }

    /// Read-only check against the live compositor (never moves the cursor):
    /// `cargo test -p schorl --lib live_hyprland -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a running Hyprland session"]
    fn live_hyprland_ipc_round_trip_and_tracker() {
        let sock = discover_socket_from_env().expect("hyprland socket");
        let monitors = parse_monitors(&hypr_request(&sock, "j/monitors").unwrap()).unwrap();
        let mut ms: Vec<f32> = (0..270)
            .map(|_| {
                let t = Instant::now();
                parse_cursorpos(&hypr_request(&sock, "j/cursorpos").unwrap()).unwrap();
                t.elapsed().as_secs_f32() * 1000.0
            })
            .collect();
        ms.sort_by(f32::total_cmp);
        eprintln!(
            "socket={} monitors={:?} cursorpos_ms p50={:.3} p99={:.3} max={:.3}",
            sock.display(),
            monitors
                .iter()
                .map(|m| format!(
                    "{}@{},{} {}x{} video_cursor={}",
                    m.name, m.x, m.y, m.w, m.h, m.video_cursor
                ))
                .collect::<Vec<_>>(),
            percentile(&ms, 50.0),
            percentile(&ms, 99.0),
            ms[ms.len() - 1],
        );
        let tracker = HyprCursorTracker::spawn(
            sock,
            DEFAULT_POLL_PERIOD,
            CursorOutputRule::default(),
            || {},
        )
        .unwrap();
        thread::sleep(Duration::from_millis(300));
        let s = tracker.latest();
        eprintln!(
            "tracker sample: seq={} output={:?} u={:.4} v={:.4} video_cursor={}",
            s.seq, s.output, s.u, s.v, s.video_cursor
        );
        assert!(s.seq >= 1 && s.output.is_some());
    }
}

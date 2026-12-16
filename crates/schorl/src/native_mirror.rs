//! Live Wayland output mirror capture (`ext-image-copy-capture-v1` with
//! `zwlr-screencopy-manager-v1` fallback) for Quest 3 pure-black Hyprland
//! desktop mode.
//!
//! Key performance and UX design choices:
//! - Uses `Options::PaintCursors` (`ext-image-copy-capture-v1`) or
//!   `overlay_cursor = 1` (`zwlr-screencopy-v1`) so Hyprland composites the real
//!   desktop cursor (arrow, I-beam, hand, resize, etc.) directly into the stream.
//! - Reuses a single persistent `mmap`'d `wl_shm` buffer across frames (zero
//!   per-frame `memfd_create` / `ftruncate` / 33 MiB `read()` copies).
//! - Damage-driven capture: blocks in the compositor when static (0% CPU) and
//!   wakes immediately when pixels or cursor change.
//! - Converts only compositor-reported damaged rectangles (2px chroma-aligned,
//!   parallelized across CPU cores via `std::thread::scope` for large regions)
//!   directly from `wl_shm` into planar BT.709 `yuv420p` (I420).

use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use memmap2::MmapMut;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

const BT709_BLACK_Y: u8 = 16;
const BT709_NEUTRAL_UV: u8 = 128;
const PARALLEL_PIXEL_THRESHOLD: usize = 200_000;

/// Active Wayland capture protocol backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorBackend {
    /// Modern `ext_image_copy_capture_v1` with persistent session and damage rects.
    ExtImageCopy,
    /// Fallback `zwlr_screencopy_manager_v1` v3 with `copy_with_damage`.
    WlrScreencopy,
}

impl MirrorBackend {
    /// Human-readable name for logs and telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExtImageCopy => "ext-image-copy",
            Self::WlrScreencopy => "wlr-screencopy",
        }
    }
}

/// Rectangle in buffer pixel coordinates (origin top-left).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    /// Left X coordinate in pixels.
    pub x: u32,
    /// Top Y coordinate in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Telemetry emitted for each newly captured desktop frame.
#[derive(Debug, Clone, Copy)]
pub struct MirrorFrameInfo {
    /// Output YUV420p frame width (even).
    pub width: u32,
    /// Output YUV420p frame height (even).
    pub height: u32,
    /// Number of compositor damage rectangles applied.
    pub damage_rects: usize,
    /// Whether the entire frame was converted (first frame, resize, or scaled).
    pub full_frame: bool,
    /// Time spent waiting for compositor copy completion (ms).
    pub capture_ms: f32,
    /// Time spent converting damaged pixels to BT.709 `yuv420p` (ms).
    pub convert_ms: f32,
}

#[derive(Debug)]
struct OutputEntry {
    global_name: u32,
    output: wl_output::WlOutput,
    name: Option<String>,
}

#[derive(Debug, Default)]
struct ExtSessionConstraints {
    width: u32,
    height: u32,
    shm_formats: Vec<wl_shm::Format>,
    done: bool,
    stopped: bool,
}

#[derive(Debug, Default)]
struct ExtFramePending {
    ready: bool,
    failed: Option<ext_image_copy_capture_frame_v1::FailureReason>,
    y_invert: bool,
    damage: Vec<DamageRect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WlrBufferSpec {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug, Default)]
struct WlrFramePending {
    shm: Option<WlrBufferSpec>,
    buffer_done: bool,
    ready: bool,
    failed: bool,
    y_invert: bool,
    damage: Vec<DamageRect>,
}

#[derive(Debug, Default)]
struct MirrorWaylandState {
    outputs: Vec<OutputEntry>,
    ext_constraints: ExtSessionConstraints,
    ext_frame: ExtFramePending,
    wlr_frame: WlrFramePending,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for MirrorWaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                let bound =
                    registry.bind::<wl_output::WlOutput, u32, Self>(name, version.min(4), qh, name);
                state.outputs.push(OutputEntry {
                    global_name: name,
                    output: bound,
                    name: None,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|e| e.global_name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for MirrorWaylandState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state
                .outputs
                .iter_mut()
                .find(|e| e.global_name == *global_name)
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for MirrorWaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.ext_constraints.width = width;
                state.ext_constraints.height = height;
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(fmt),
            } => {
                state.ext_constraints.shm_formats.push(fmt);
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                state.ext_constraints.done = true;
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                state.ext_constraints.stopped = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for MirrorWaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(t),
            } => {
                state.ext_frame.y_invert = matches!(t, wl_output::Transform::Flipped180);
            }
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    state.ext_frame.damage.push(DamageRect {
                        x: x.max(0) as u32,
                        y: y.max(0) as u32,
                        width: width as u32,
                        height: height as u32,
                    });
                }
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                state.ext_frame.ready = true;
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                let r = match reason {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(_) => ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                };
                state.ext_frame.failed = Some(r);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for MirrorWaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } if shm_format_is_bgra(fmt).is_some() => {
                state.wlr_frame.shm = Some(WlrBufferSpec {
                    format: fmt,
                    width,
                    height,
                    stride,
                });
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.wlr_frame.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                state.wlr_frame.y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    state.wlr_frame.damage.push(DamageRect {
                        x,
                        y,
                        width,
                        height,
                    });
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.wlr_frame.ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.wlr_frame.failed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(MirrorWaylandState: ignore wl_shm::WlShm);
delegate_noop!(MirrorWaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(MirrorWaylandState: ignore wl_buffer::WlBuffer);
delegate_noop!(MirrorWaylandState: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(MirrorWaylandState: ignore ExtImageCaptureSourceV1);
delegate_noop!(MirrorWaylandState: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(MirrorWaylandState: ignore ZwlrScreencopyManagerV1);

/// Returns `Some(true)` for BGRX/BGRA (`Xrgb8888`/`Argb8888`) and `Some(false)`
/// for RGBX/RGBA (`Xbgr8888`/`Abgr8888`) in little-endian memory.
pub const fn shm_format_is_bgra(format: wl_shm::Format) -> Option<bool> {
    match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => Some(true),
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => Some(false),
        _ => None,
    }
}

fn pick_best_shm_format(formats: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    const PREFERENCE: [wl_shm::Format; 4] = [
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
    ];
    PREFERENCE
        .into_iter()
        .find(|&wanted| formats.contains(&wanted))
}

/// Persistent `mmap`'d `wl_shm` buffer reused across captured frames.
struct PersistentShmBuffer {
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    is_bgra: bool,
    _file: File,
    mmap: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

impl PersistentShmBuffer {
    fn allocate(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<MirrorWaylandState>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> io::Result<Self> {
        let is_bgra = shm_format_is_bgra(format).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "unsupported wl_shm format")
        })?;
        let size = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "shm size overflow"))?;
        let fd = memfd_create("schorl-mirror-shm", MemfdFlags::CLOEXEC)
            .map_err(|e| io::Error::other(format!("memfd_create failed: {e}")))?;
        ftruncate(&fd, size as u64)
            .map_err(|e| io::Error::other(format!("ftruncate failed: {e}")))?;
        let file = File::from(fd);
        // SAFETY: `file` is a freshly created anonymous memfd sized to `size` bytes
        // exclusively shared with the trusted Wayland compositor via `wl_shm_pool`.
        // We only read from `mmap` after the compositor delivers the `ready` event
        // and before submitting the next capture request.
        let mmap = unsafe { MmapMut::map_mut(&file)? };
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            width,
            height,
            stride,
            format,
            is_bgra,
            _file: file,
            mmap,
            pool,
            buffer,
        })
    }

    fn matches(&self, width: u32, height: u32, stride: u32, format: wl_shm::Format) -> bool {
        self.width == width
            && self.height == height
            && self.stride == stride
            && self.format == format
    }
}

impl Drop for PersistentShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

enum CaptureBackendState {
    Ext {
        _source_mgr: ExtOutputImageCaptureSourceManagerV1,
        _capture_mgr: ExtImageCopyCaptureManagerV1,
        source: ExtImageCaptureSourceV1,
        session: ExtImageCopyCaptureSessionV1,
        in_flight: Option<ExtImageCopyCaptureFrameV1>,
        first_frame_done: bool,
    },
    Wlr {
        manager: ZwlrScreencopyManagerV1,
        in_flight: Option<ZwlrScreencopyFrameV1>,
        first_frame_done: bool,
    },
}

impl Drop for CaptureBackendState {
    fn drop(&mut self) {
        match self {
            Self::Ext {
                source,
                session,
                in_flight,
                ..
            } => {
                if let Some(f) = in_flight.take() {
                    f.destroy();
                }
                session.destroy();
                source.destroy();
            }
            Self::Wlr { in_flight, .. } => {
                if let Some(f) = in_flight.take() {
                    f.destroy();
                }
            }
        }
    }
}

/// Live Wayland desktop output mirror capturer writing directly into BT.709
/// planar `yuv420p` (I420).
pub struct MirrorOutputCapture {
    conn: Connection,
    queue: EventQueue<MirrorWaylandState>,
    state: MirrorWaylandState,
    shm: wl_shm::WlShm,
    wl_output: wl_output::WlOutput,
    output_name: String,
    overlay_cursor: bool,
    max_size: Option<(u32, u32)>,
    backend: CaptureBackendState,
    shm_buf: Option<PersistentShmBuffer>,
    yuv_w: u32,
    yuv_h: u32,
    yuv420p: Vec<u8>,
}

impl std::fmt::Debug for MirrorOutputCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorOutputCapture")
            .field("output_name", &self.output_name)
            .field("backend", &self.backend_kind())
            .field("yuv_w", &self.yuv_w)
            .field("yuv_h", &self.yuv_h)
            .field("overlay_cursor", &self.overlay_cursor)
            .finish_non_exhaustive()
    }
}

impl MirrorOutputCapture {
    /// Connect to the host Wayland compositor (`WAYLAND_DISPLAY`) and begin a
    /// live capture session for `requested_output` (or `"auto"`).
    pub fn connect(
        requested_output: &str,
        max_size: Option<(u32, u32)>,
        overlay_cursor: bool,
    ) -> io::Result<Self> {
        Self::connect_with_backend(requested_output, max_size, overlay_cursor, None)
    }

    /// Connect with an optional forced capture backend (`ExtImageCopy` or
    /// `WlrScreencopy`) — useful for benchmarks and diagnostics.
    pub fn connect_with_backend(
        requested_output: &str,
        max_size: Option<(u32, u32)>,
        overlay_cursor: bool,
        forced_backend: Option<MirrorBackend>,
    ) -> io::Result<Self> {
        let conn = Connection::connect_to_env()
            .map_err(|e| io::Error::other(format!("Wayland connect failed: {e}")))?;
        let (globals, mut queue) = registry_queue_init::<MirrorWaylandState>(&conn)
            .map_err(|e| io::Error::other(format!("Wayland registry init failed: {e}")))?;
        let qh = queue.handle();

        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=2, ())
            .map_err(|e| io::Error::other(format!("wl_shm unavailable: {e}")))?;

        let mut state = MirrorWaylandState::default();
        let registry = globals.registry().clone();
        for g in globals.contents().clone_list() {
            if g.interface == wl_output::WlOutput::interface().name {
                let bound = registry.bind::<wl_output::WlOutput, u32, MirrorWaylandState>(
                    g.name,
                    g.version.min(4),
                    &qh,
                    g.name,
                );
                state.outputs.push(OutputEntry {
                    global_name: g.name,
                    output: bound,
                    name: None,
                });
            }
        }
        // Two roundtrips ensure all `wl_output.name` events have arrived.
        for _ in 0..2 {
            queue
                .roundtrip(&mut state)
                .map_err(|e| io::Error::other(format!("Wayland roundtrip failed: {e}")))?;
        }

        let available: Vec<String> = state
            .outputs
            .iter()
            .filter_map(|e| e.name.clone())
            .collect();
        let chosen_name = select_output_name(requested_output, &available).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Wayland output '{requested_output}' not found (available: {})",
                    available.join(", ")
                ),
            )
        })?;
        let wl_output = state
            .outputs
            .iter()
            .find(|e| e.name.as_deref() == Some(chosen_name.as_str()))
            .map(|e| e.output.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "chosen wl_output vanished"))?;

        let try_ext = forced_backend != Some(MirrorBackend::WlrScreencopy);
        let try_wlr = forced_backend != Some(MirrorBackend::ExtImageCopy);

        let backend = if try_ext
            && let (Ok(source_mgr), Ok(capture_mgr)) = (
                globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ()),
                globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ()),
            ) {
            let source = source_mgr.create_source(&wl_output, &qh, ());
            let opts = if overlay_cursor {
                ext_image_copy_capture_manager_v1::Options::PaintCursors
            } else {
                ext_image_copy_capture_manager_v1::Options::empty()
            };
            let session = capture_mgr.create_session(&source, opts, &qh, ());
            // Wait for initial `buffer_size` + `shm_format` + `done`
            let deadline = Instant::now() + Duration::from_secs(3);
            pump_queue_until(&conn, &mut queue, &mut state, deadline, |s| {
                s.ext_constraints.done || s.ext_constraints.stopped
            })?;
            if state.ext_constraints.stopped {
                return Err(io::Error::other(
                    "ext_image_copy_capture session stopped immediately",
                ));
            }
            if !state.ext_constraints.done {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for ext_image_copy_capture constraints",
                ));
            }
            CaptureBackendState::Ext {
                _source_mgr: source_mgr,
                _capture_mgr: capture_mgr,
                source,
                session,
                in_flight: None,
                first_frame_done: false,
            }
        } else if try_wlr
            && let Ok(manager) = globals.bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 3..=3, ())
        {
            CaptureBackendState::Wlr {
                manager,
                in_flight: None,
                first_frame_done: false,
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "compositor offers neither ext_image_copy_capture_v1 nor zwlr_screencopy_manager_v1 v3",
            ));
        };

        let mut cap = Self {
            conn,
            queue,
            state,
            shm,
            wl_output,
            output_name: chosen_name,
            overlay_cursor,
            max_size,
            backend,
            shm_buf: None,
            yuv_w: 0,
            yuv_h: 0,
            yuv420p: Vec::new(),
        };

        // Pre-allocate persistent buffer & YUV plane when constraints are already known.
        if let CaptureBackendState::Ext { .. } = &cap.backend {
            cap.ensure_ext_buffer()?;
        }

        Ok(cap)
    }

    /// Name of the currently captured Wayland output (e.g. `"HDMI-A-1"`).
    pub fn output_name(&self) -> &str {
        &self.output_name
    }

    /// Active capture protocol backend.
    pub const fn backend_kind(&self) -> MirrorBackend {
        match self.backend {
            CaptureBackendState::Ext { .. } => MirrorBackend::ExtImageCopy,
            CaptureBackendState::Wlr { .. } => MirrorBackend::WlrScreencopy,
        }
    }

    /// Current even YUV420p dimensions `(width, height)`.
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.yuv_w, self.yuv_h)
    }

    /// Planar BT.709 `yuv420p` (I420) frame bytes (`width * height * 3 / 2`).
    pub fn yuv420p(&self) -> &[u8] {
        &self.yuv420p
    }

    /// Raw `wl_shm` slice `(bytes, width, height, stride, is_bgra)` of the most
    /// recently captured frame (for diagnostics and cursor verification).
    pub fn raw_shm_frame(&self) -> Option<(&[u8], u32, u32, u32, bool)> {
        self.shm_buf
            .as_ref()
            .map(|b| (&b.mmap[..], b.width, b.height, b.stride, b.is_bgra))
    }

    /// Capture the next damaged frame, waiting up to `timeout`.
    ///
    /// Returns `Ok(None)` when the output remained static for `timeout`
    /// (zero CPU idle wait; the in-flight compositor capture remains armed so
    /// no frame is lost between polls!).
    pub fn capture_next(&mut self, timeout: Duration) -> io::Result<Option<MirrorFrameInfo>> {
        match self.backend {
            CaptureBackendState::Ext { .. } => self.capture_next_ext(timeout),
            CaptureBackendState::Wlr { .. } => self.capture_next_wlr(timeout),
        }
    }

    fn ensure_ext_buffer(&mut self) -> io::Result<bool> {
        let w = self.state.ext_constraints.width;
        let h = self.state.ext_constraints.height;
        if w < 2 || h < 2 {
            return Err(io::Error::other(format!(
                "invalid capture dimensions {w}x{h}"
            )));
        }
        let fmt =
            pick_best_shm_format(&self.state.ext_constraints.shm_formats).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "no supported wl_shm format advertised by ext_image_copy_capture: {:?}",
                        self.state.ext_constraints.shm_formats
                    ),
                )
            })?;
        let stride = w
            .checked_mul(4)
            .ok_or_else(|| io::Error::other("stride overflow"))?;
        let reallocated = !self
            .shm_buf
            .as_ref()
            .is_some_and(|b| b.matches(w, h, stride, fmt));
        if reallocated {
            let qh = self.queue.handle();
            self.shm_buf = Some(PersistentShmBuffer::allocate(
                &self.shm, &qh, w, h, stride, fmt,
            )?);
        }
        let (dst_w, dst_h) = compute_target_dims(w, h, self.max_size);
        if dst_w != self.yuv_w || dst_h != self.yuv_h {
            self.yuv_w = dst_w;
            self.yuv_h = dst_h;
            let y_len = (dst_w as usize) * (dst_h as usize);
            let uv_len = (dst_w as usize / 2) * (dst_h as usize / 2);
            self.yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
            self.yuv420p[..y_len].fill(BT709_BLACK_Y);
            return Ok(true);
        }
        Ok(reallocated)
    }

    fn capture_next_ext(&mut self, timeout: Duration) -> io::Result<Option<MirrorFrameInfo>> {
        if self.state.ext_constraints.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ext_image_copy_capture session stopped",
            ));
        }

        let t0 = Instant::now();
        let mut force_full = self.ensure_ext_buffer()?;
        let qh = self.queue.handle();

        // Arm a new frame request only if one isn't already waiting in the compositor.
        let need_arm = matches!(
            &self.backend,
            CaptureBackendState::Ext {
                in_flight: None,
                ..
            }
        );
        if need_arm {
            self.state.ext_frame = ExtFramePending::default();
            let buf = self
                .shm_buf
                .as_ref()
                .ok_or_else(|| io::Error::other("missing persistent shm buffer"))?;
            if let CaptureBackendState::Ext {
                session,
                in_flight,
                first_frame_done,
                ..
            } = &mut self.backend
            {
                let frame = session.create_frame(&qh, ());
                frame.attach_buffer(&buf.buffer);
                if !*first_frame_done || force_full {
                    frame.damage_buffer(0, 0, buf.width as i32, buf.height as i32);
                    force_full = true;
                }
                frame.capture();
                *in_flight = Some(frame);
            }
        }

        let deadline = Instant::now() + timeout;
        let completed = pump_queue_until(
            &self.conn,
            &mut self.queue,
            &mut self.state,
            deadline,
            |s| s.ext_frame.ready || s.ext_frame.failed.is_some() || s.ext_constraints.stopped,
        )?;
        if !completed {
            return Ok(None);
        }

        // Destroy completed/failed frame object immediately per protocol spec.
        if let CaptureBackendState::Ext { in_flight, .. } = &mut self.backend
            && let Some(f) = in_flight.take()
        {
            f.destroy();
        }

        if self.state.ext_constraints.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ext_image_copy_capture session stopped",
            ));
        }
        if let Some(reason) = self.state.ext_frame.failed.take() {
            if reason == ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints {
                // Reallocate buffer on next call after updated constraints arrive.
                self.shm_buf = None;
                if let CaptureBackendState::Ext {
                    first_frame_done, ..
                } = &mut self.backend
                {
                    *first_frame_done = false;
                }
                return Ok(None);
            }
            return Err(io::Error::other(format!(
                "ext_image_copy_capture frame failed: {reason:?}"
            )));
        }

        let capture_ms = t0.elapsed().as_secs_f32() * 1000.0;
        let t_conv = Instant::now();

        let first_frame = matches!(
            &self.backend,
            CaptureBackendState::Ext {
                first_frame_done: false,
                ..
            }
        );
        if let CaptureBackendState::Ext {
            first_frame_done, ..
        } = &mut self.backend
        {
            *first_frame_done = true;
        }

        let y_invert = self.state.ext_frame.y_invert;
        let damage = std::mem::take(&mut self.state.ext_frame.damage);
        let shm = self
            .shm_buf
            .as_ref()
            .ok_or_else(|| io::Error::other("missing shm buffer on ready"))?;

        let one_to_one =
            !y_invert && self.yuv_w == (shm.width & !1) && self.yuv_h == (shm.height & !1);
        let full_frame = force_full || first_frame || damage.is_empty() || !one_to_one;
        let damage_rects = if full_frame { 1 } else { damage.len() };

        if full_frame {
            convert_full_to_yuv420p(
                &shm.mmap,
                shm.width,
                shm.height,
                shm.stride,
                shm.is_bgra,
                y_invert,
                &mut self.yuv420p,
                self.yuv_w,
                self.yuv_h,
            );
        } else {
            for rect in &damage {
                convert_rect_1to1_to_yuv420p(
                    &shm.mmap,
                    shm.stride,
                    shm.is_bgra,
                    *rect,
                    &mut self.yuv420p,
                    self.yuv_w,
                    self.yuv_h,
                );
            }
        }

        let convert_ms = t_conv.elapsed().as_secs_f32() * 1000.0;
        Ok(Some(MirrorFrameInfo {
            width: self.yuv_w,
            height: self.yuv_h,
            damage_rects,
            full_frame,
            capture_ms,
            convert_ms,
        }))
    }

    fn capture_next_wlr(&mut self, timeout: Duration) -> io::Result<Option<MirrorFrameInfo>> {
        let t0 = Instant::now();
        let qh = self.queue.handle();
        let deadline = Instant::now() + timeout;

        let need_arm = matches!(
            &self.backend,
            CaptureBackendState::Wlr {
                in_flight: None,
                ..
            }
        );
        if need_arm {
            self.state.wlr_frame = WlrFramePending::default();
            let frame = if let CaptureBackendState::Wlr { manager, .. } = &self.backend {
                manager.capture_output(i32::from(self.overlay_cursor), &self.wl_output, &qh, ())
            } else {
                unreachable!()
            };

            let got_buf = pump_queue_until(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                deadline,
                |s| s.wlr_frame.buffer_done || s.wlr_frame.failed,
            )?;
            if !got_buf {
                frame.destroy();
                return Ok(None);
            }
            if self.state.wlr_frame.failed {
                frame.destroy();
                return Err(io::Error::other("wlr-screencopy refused capture"));
            }
            let spec = self.state.wlr_frame.shm.ok_or_else(|| {
                io::Error::other("wlr-screencopy offered no supported wl_shm format")
            })?;
            let reallocated = !self
                .shm_buf
                .as_ref()
                .is_some_and(|b| b.matches(spec.width, spec.height, spec.stride, spec.format));
            if reallocated {
                self.shm_buf = Some(PersistentShmBuffer::allocate(
                    &self.shm,
                    &qh,
                    spec.width,
                    spec.height,
                    spec.stride,
                    spec.format,
                )?);
            }
            let (dst_w, dst_h) = compute_target_dims(spec.width, spec.height, self.max_size);
            if dst_w != self.yuv_w || dst_h != self.yuv_h {
                self.yuv_w = dst_w;
                self.yuv_h = dst_h;
                let y_len = (dst_w as usize) * (dst_h as usize);
                let uv_len = (dst_w as usize / 2) * (dst_h as usize / 2);
                self.yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
                self.yuv420p[..y_len].fill(BT709_BLACK_Y);
            }
            let buf = self
                .shm_buf
                .as_ref()
                .ok_or_else(|| io::Error::other("missing shm buffer"))?;
            let use_damage = matches!(
                &self.backend,
                CaptureBackendState::Wlr {
                    first_frame_done: true,
                    ..
                }
            ) && !reallocated;
            if use_damage {
                frame.copy_with_damage(&buf.buffer);
            } else {
                frame.copy(&buf.buffer);
            }
            if let CaptureBackendState::Wlr { in_flight, .. } = &mut self.backend {
                *in_flight = Some(frame);
            }
        }

        let completed = pump_queue_until(
            &self.conn,
            &mut self.queue,
            &mut self.state,
            deadline,
            |s| s.wlr_frame.ready || s.wlr_frame.failed,
        )?;
        if !completed {
            return Ok(None);
        }

        if let CaptureBackendState::Wlr { in_flight, .. } = &mut self.backend
            && let Some(f) = in_flight.take()
        {
            f.destroy();
        }

        if self.state.wlr_frame.failed {
            return Err(io::Error::other("wlr-screencopy copy failed"));
        }

        let capture_ms = t0.elapsed().as_secs_f32() * 1000.0;
        let t_conv = Instant::now();

        let first_frame = matches!(
            &self.backend,
            CaptureBackendState::Wlr {
                first_frame_done: false,
                ..
            }
        );
        if let CaptureBackendState::Wlr {
            first_frame_done, ..
        } = &mut self.backend
        {
            *first_frame_done = true;
        }

        let y_invert = self.state.wlr_frame.y_invert;
        let damage = std::mem::take(&mut self.state.wlr_frame.damage);
        let shm = self
            .shm_buf
            .as_ref()
            .ok_or_else(|| io::Error::other("missing shm buffer on ready"))?;

        let one_to_one =
            !y_invert && self.yuv_w == (shm.width & !1) && self.yuv_h == (shm.height & !1);
        let full_frame = first_frame || damage.is_empty() || !one_to_one;
        let damage_rects = if full_frame { 1 } else { damage.len() };

        if full_frame {
            convert_full_to_yuv420p(
                &shm.mmap,
                shm.width,
                shm.height,
                shm.stride,
                shm.is_bgra,
                y_invert,
                &mut self.yuv420p,
                self.yuv_w,
                self.yuv_h,
            );
        } else {
            for rect in &damage {
                convert_rect_1to1_to_yuv420p(
                    &shm.mmap,
                    shm.stride,
                    shm.is_bgra,
                    *rect,
                    &mut self.yuv420p,
                    self.yuv_w,
                    self.yuv_h,
                );
            }
        }

        let convert_ms = t_conv.elapsed().as_secs_f32() * 1000.0;
        Ok(Some(MirrorFrameInfo {
            width: self.yuv_w,
            height: self.yuv_h,
            damage_rects,
            full_frame,
            capture_ms,
            convert_ms,
        }))
    }
}

/// Choose the target Wayland output name. `"auto"` prefers `HDMI-A-1`, then
/// any non-TouchDeck, non-headless physical monitor.
pub fn select_output_name(requested: &str, available: &[String]) -> Option<String> {
    if requested.eq_ignore_ascii_case("auto") {
        if let Some(hdmi) = available.iter().find(|n| n.as_str() == "HDMI-A-1") {
            return Some(hdmi.clone());
        }
        if let Some(phys) = available
            .iter()
            .find(|n| !n.starts_with("TouchDeck") && !n.starts_with("HEADLESS"))
        {
            return Some(phys.clone());
        }
        return available.first().cloned();
    }
    available.iter().find(|n| n.as_str() == requested).cloned()
}

/// Compute even output dimensions fitting `(src_w, src_h)` into `max_size`
/// while preserving aspect ratio (1:1 when already within bounds).
pub fn compute_target_dims(src_w: u32, src_h: u32, max_size: Option<(u32, u32)>) -> (u32, u32) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    let Some((mw, mh)) = max_size else {
        return (sw, sh);
    };
    let mw = (mw & !1).max(2);
    let mh = (mh & !1).max(2);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }
    let scale = (mw as f64 / sw as f64).min(mh as f64 / sh as f64);
    let out_w = (((sw as f64 * scale).round() as u32).clamp(2, mw)) & !1;
    let out_h = (((sh as f64 * scale).round() as u32).clamp(2, mh)) & !1;
    (out_w.max(2), out_h.max(2))
}

fn pump_queue_until(
    conn: &Connection,
    queue: &mut EventQueue<MirrorWaylandState>,
    state: &mut MirrorWaylandState,
    deadline: Instant,
    done: fn(&MirrorWaylandState) -> bool,
) -> io::Result<bool> {
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|e| io::Error::other(format!("Wayland dispatch failed: {e}")))?;
        if done(state) {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        queue
            .flush()
            .map_err(|e| io::Error::other(format!("Wayland flush failed: {e}")))?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(now);
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as _,
            tv_nsec: remaining.subsec_nanos() as _,
        };
        let mut fds = [PollFd::from_borrowed_fd(conn.as_fd(), PollFlags::IN)];
        let ready = poll(&mut fds, Some(&timeout))
            .map_err(|e| io::Error::other(format!("Wayland poll failed: {e}")))?;
        if ready == 0 {
            drop(guard);
            return Ok(false);
        }
        guard
            .read()
            .map_err(|e| io::Error::other(format!("Wayland socket read failed: {e}")))?;
    }
}

#[inline(always)]
fn rgb_to_y_bt709(r: i32, g: i32, b: i32) -> u8 {
    (16 + ((187 * r + 629 * g + 63 * b + 512) >> 10)).clamp(16, 235) as u8
}

#[inline(always)]
fn rgb_to_uv_bt709(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (128 + ((-103 * r - 347 * g + 450 * b + 512) >> 10)).clamp(16, 240) as u8;
    let v = (128 + ((450 * r - 409 * g - 41 * b + 512) >> 10)).clamp(16, 240) as u8;
    (u, v)
}

/// Convert a single 1:1 rectangle from `wl_shm` directly into BT.709 `yuv420p`,
/// parallelized across cores when large.
pub fn convert_rect_1to1_to_yuv420p(
    src: &[u8],
    src_stride: u32,
    is_bgra: bool,
    rect: DamageRect,
    yuv: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let x0 = ((rect.x as usize) & !1).min(dw);
    let y0 = ((rect.y as usize) & !1).min(dh);
    let x1 = (((rect.x as usize).saturating_add(rect.width as usize) + 1) & !1).min(dw);
    let y1 = (((rect.y as usize).saturating_add(rect.height as usize) + 1) & !1).min(dh);
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let y_len = dw * dh;
    let uv_w = dw / 2;
    let uv_len = uv_w * (dh / 2);
    let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

    let area = (x1 - x0) * (y1 - y0);
    let threads = if area >= PARALLEL_PIXEL_THRESHOLD {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4)
    } else {
        1
    };

    let stride = src_stride as usize;
    if threads <= 1 {
        convert_1to1_band(
            src, stride, is_bgra, dw, uv_w, x0, x1, y0, y1, y_plane, u_plane, v_plane,
        );
        return;
    }

    let row_pairs_total = (y1 - y0) / 2;
    let pairs_per_chunk = row_pairs_total.div_ceil(threads).max(1);
    let rows_per_chunk = pairs_per_chunk * 2;

    let mut y_rest = &mut y_plane[y0 * dw..y1 * dw];
    let mut u_rest = &mut u_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w];
    let mut v_rest = &mut v_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w];

    std::thread::scope(|scope| {
        let mut cur_y = y0;
        while cur_y < y1 {
            let next_y = (cur_y + rows_per_chunk).min(y1);
            let rows = next_y - cur_y;
            let (y_chunk, y_tail) = y_rest.split_at_mut(rows * dw);
            let (u_chunk, u_tail) = u_rest.split_at_mut((rows / 2) * uv_w);
            let (v_chunk, v_tail) = v_rest.split_at_mut((rows / 2) * uv_w);
            y_rest = y_tail;
            u_rest = u_tail;
            v_rest = v_tail;

            scope.spawn(move || {
                convert_1to1_slice(
                    src, stride, is_bgra, dw, uv_w, x0, x1, cur_y, rows, y_chunk, u_chunk, v_chunk,
                );
            });
            cur_y = next_y;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn convert_1to1_band(
    src: &[u8],
    stride: usize,
    is_bgra: bool,
    dw: usize,
    uv_w: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) {
    let rows = y1 - y0;
    convert_1to1_slice(
        src,
        stride,
        is_bgra,
        dw,
        uv_w,
        x0,
        x1,
        y0,
        rows,
        &mut y_plane[y0 * dw..y1 * dw],
        &mut u_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
        &mut v_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
    );
}

#[allow(clippy::too_many_arguments)]
fn convert_1to1_slice(
    src: &[u8],
    stride: usize,
    is_bgra: bool,
    dw: usize,
    uv_w: usize,
    x0: usize,
    x1: usize,
    start_y: usize,
    rows: usize,
    y_chunk: &mut [u8],
    u_chunk: &mut [u8],
    v_chunk: &mut [u8],
) {
    for rel_y in (0..rows).step_by(2) {
        let sy0 = start_y + rel_y;
        let sy1 = sy0 + 1;
        let s0_off = sy0 * stride;
        let s1_off = sy1 * stride;
        if s1_off + x1 * 4 > src.len() {
            break;
        }
        let s0 = &src[s0_off + x0 * 4..s0_off + x1 * 4];
        let s1 = &src[s1_off + x0 * 4..s1_off + x1 * 4];
        let pairs = (x1 - x0) / 2;
        let (y0_full, y1_full) = y_chunk[rel_y * dw..(rel_y + 2) * dw].split_at_mut(dw);
        let y0_row = &mut y0_full[x0..x1];
        let y1_row = &mut y1_full[x0..x1];
        let uv_off = (rel_y / 2) * uv_w + x0 / 2;
        let u_row = &mut u_chunk[uv_off..uv_off + pairs];
        let v_row = &mut v_chunk[uv_off..uv_off + pairs];

        if is_bgra {
            for (((((c0, c1), dy0), dy1), du), dv) in s0
                .chunks_exact(8)
                .zip(s1.chunks_exact(8))
                .zip(y0_row.chunks_exact_mut(2))
                .zip(y1_row.chunks_exact_mut(2))
                .zip(u_row.iter_mut())
                .zip(v_row.iter_mut())
            {
                let b00 = c0[0] as i32;
                let g00 = c0[1] as i32;
                let r00 = c0[2] as i32;
                let b01 = c0[4] as i32;
                let g01 = c0[5] as i32;
                let r01 = c0[6] as i32;
                let b10 = c1[0] as i32;
                let g10 = c1[1] as i32;
                let r10 = c1[2] as i32;
                let b11 = c1[4] as i32;
                let g11 = c1[5] as i32;
                let r11 = c1[6] as i32;

                dy0[0] = rgb_to_y_bt709(r00, g00, b00);
                dy0[1] = rgb_to_y_bt709(r01, g01, b01);
                dy1[0] = rgb_to_y_bt709(r10, g10, b10);
                dy1[1] = rgb_to_y_bt709(r11, g11, b11);

                let (u, v) = rgb_to_uv_bt709(
                    (r00 + r01 + r10 + r11 + 2) >> 2,
                    (g00 + g01 + g10 + g11 + 2) >> 2,
                    (b00 + b01 + b10 + b11 + 2) >> 2,
                );
                *du = u;
                *dv = v;
            }
        } else {
            for (((((c0, c1), dy0), dy1), du), dv) in s0
                .chunks_exact(8)
                .zip(s1.chunks_exact(8))
                .zip(y0_row.chunks_exact_mut(2))
                .zip(y1_row.chunks_exact_mut(2))
                .zip(u_row.iter_mut())
                .zip(v_row.iter_mut())
            {
                let r00 = c0[0] as i32;
                let g00 = c0[1] as i32;
                let b00 = c0[2] as i32;
                let r01 = c0[4] as i32;
                let g01 = c0[5] as i32;
                let b01 = c0[6] as i32;
                let r10 = c1[0] as i32;
                let g10 = c1[1] as i32;
                let b10 = c1[2] as i32;
                let r11 = c1[4] as i32;
                let g11 = c1[5] as i32;
                let b11 = c1[6] as i32;

                dy0[0] = rgb_to_y_bt709(r00, g00, b00);
                dy0[1] = rgb_to_y_bt709(r01, g01, b01);
                dy1[0] = rgb_to_y_bt709(r10, g10, b10);
                dy1[1] = rgb_to_y_bt709(r11, g11, b11);

                let (u, v) = rgb_to_uv_bt709(
                    (r00 + r01 + r10 + r11 + 2) >> 2,
                    (g00 + g01 + g10 + g11 + 2) >> 2,
                    (b00 + b01 + b10 + b11 + 2) >> 2,
                );
                *du = u;
                *dv = v;
            }
        }
    }
}

/// Convert a full `wl_shm` frame into BT.709 `yuv420p` (fast 1:1 path or scaled
/// / Y-inverted path), parallelized across CPU cores.
#[allow(clippy::too_many_arguments)]
pub fn convert_full_to_yuv420p(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    is_bgra: bool,
    y_invert: bool,
    yuv: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    if !y_invert && dst_w == (src_w & !1) && dst_h == (src_h & !1) {
        convert_rect_1to1_to_yuv420p(
            src,
            src_stride,
            is_bgra,
            DamageRect {
                x: 0,
                y: 0,
                width: dst_w,
                height: dst_h,
            },
            yuv,
            dst_w,
            dst_h,
        );
        return;
    }

    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let y_len = dw * dh;
    let uv_w = dw / 2;
    let uv_len = uv_w * (dh / 2);
    let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

    let threads = if dw * dh >= PARALLEL_PIXEL_THRESHOLD {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4)
    } else {
        1
    };
    let rows_per_chunk = (dh / 2).div_ceil(threads).max(1) * 2;
    let stride = src_stride as usize;

    let mut y_rest = y_plane;
    let mut u_rest = u_plane;
    let mut v_rest = v_plane;

    std::thread::scope(|scope| {
        let mut cur_y = 0usize;
        while cur_y < dh {
            let next_y = (cur_y + rows_per_chunk).min(dh);
            let rows = next_y - cur_y;
            let (y_chunk, y_tail) = y_rest.split_at_mut(rows * dw);
            let (u_chunk, u_tail) = u_rest.split_at_mut((rows / 2) * uv_w);
            let (v_chunk, v_tail) = v_rest.split_at_mut((rows / 2) * uv_w);
            y_rest = y_tail;
            u_rest = u_tail;
            v_rest = v_tail;

            scope.spawn(move || {
                let sw_i = src_w as usize;
                let sh_i = src_h as usize;
                let scale_x_fp = ((src_w as u64) << 16) / (dw as u64);
                let scale_y_fp = ((src_h as u64) << 16) / (dh as u64);
                for rel_y in (0..rows).step_by(2) {
                    let dy0 = cur_y + rel_y;
                    let dy1 = dy0 + 1;
                    let fy0 = (dy0 as u64) * scale_y_fp + (scale_y_fp >> 1);
                    let fy1 = (dy1 as u64) * scale_y_fp + (scale_y_fp >> 1);
                    let y0_off = rel_y * dw;
                    let y1_off = (rel_y + 1) * dw;
                    let uv_off = (rel_y / 2) * uv_w;

                    for dx in (0..dw).step_by(2) {
                        let fx0 = (dx as u64) * scale_x_fp + (scale_x_fp >> 1);
                        let fx1 = ((dx + 1) as u64) * scale_x_fp + (scale_x_fp >> 1);
                        let (r00, g00, b00) = sample_px_bilinear(
                            src, stride, sw_i, sh_i, fx0, fy0, is_bgra, y_invert,
                        );
                        let (r01, g01, b01) = sample_px_bilinear(
                            src, stride, sw_i, sh_i, fx1, fy0, is_bgra, y_invert,
                        );
                        let (r10, g10, b10) = sample_px_bilinear(
                            src, stride, sw_i, sh_i, fx0, fy1, is_bgra, y_invert,
                        );
                        let (r11, g11, b11) = sample_px_bilinear(
                            src, stride, sw_i, sh_i, fx1, fy1, is_bgra, y_invert,
                        );

                        y_chunk[y0_off + dx] = rgb_to_y_bt709(r00, g00, b00);
                        y_chunk[y0_off + dx + 1] = rgb_to_y_bt709(r01, g01, b01);
                        y_chunk[y1_off + dx] = rgb_to_y_bt709(r10, g10, b10);
                        y_chunk[y1_off + dx + 1] = rgb_to_y_bt709(r11, g11, b11);

                        let (u, v) = rgb_to_uv_bt709(
                            (r00 + r01 + r10 + r11 + 2) >> 2,
                            (g00 + g01 + g10 + g11 + 2) >> 2,
                            (b00 + b01 + b10 + b11 + 2) >> 2,
                        );
                        u_chunk[uv_off + dx / 2] = u;
                        v_chunk[uv_off + dx / 2] = v;
                    }
                }
            });
            cur_y = next_y;
        }
    });
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn sample_px_bilinear(
    src: &[u8],
    stride: usize,
    src_w: usize,
    src_h: usize,
    fx_fp: u64,
    fy_fp: u64,
    is_bgra: bool,
    y_invert: bool,
) -> (i32, i32, i32) {
    // Center-aligned 16.16 fixed-point bilinear filter for crisp downscaled text.
    let cx = fx_fp.saturating_sub(32768);
    let cy = fy_fp.saturating_sub(32768);
    let x0 = ((cx >> 16) as usize).min(src_w.saturating_sub(1));
    let y0_raw = ((cy >> 16) as usize).min(src_h.saturating_sub(1));
    let x1 = (x0 + 1).min(src_w.saturating_sub(1));
    let y1_raw = (y0_raw + 1).min(src_h.saturating_sub(1));
    let wx = ((cx >> 8) & 0xFF) as i32;
    let wy = ((cy >> 8) & 0xFF) as i32;
    let iwx = 256 - wx;
    let iwy = 256 - wy;

    let (y0, y1) = if y_invert {
        (
            src_h.saturating_sub(1).saturating_sub(y0_raw),
            src_h.saturating_sub(1).saturating_sub(y1_raw),
        )
    } else {
        (y0_raw, y1_raw)
    };

    let (r00, g00, b00) = sample_px(src, stride, x0, y0, is_bgra);
    let (r01, g01, b01) = sample_px(src, stride, x1, y0, is_bgra);
    let (r10, g10, b10) = sample_px(src, stride, x0, y1, is_bgra);
    let (r11, g11, b11) = sample_px(src, stride, x1, y1, is_bgra);

    let r0 = (r00 * iwx + r01 * wx + 128) >> 8;
    let r1 = (r10 * iwx + r11 * wx + 128) >> 8;
    let g0 = (g00 * iwx + g01 * wx + 128) >> 8;
    let g1 = (g10 * iwx + g11 * wx + 128) >> 8;
    let b0 = (b00 * iwx + b01 * wx + 128) >> 8;
    let b1 = (b10 * iwx + b11 * wx + 128) >> 8;

    (
        (r0 * iwy + r1 * wy + 128) >> 8,
        (g0 * iwy + g1 * wy + 128) >> 8,
        (b0 * iwy + b1 * wy + 128) >> 8,
    )
}

#[inline(always)]
fn sample_px(src: &[u8], stride: usize, x: usize, y: usize, is_bgra: bool) -> (i32, i32, i32) {
    let off = y * stride + x * 4;
    if off + 2 >= src.len() {
        return (0, 0, 0);
    }
    if is_bgra {
        (src[off + 2] as i32, src[off + 1] as i32, src[off] as i32)
    } else {
        (src[off] as i32, src[off + 1] as i32, src[off + 2] as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_output_selection_prefers_hdmi_and_skips_touchdeck() {
        let outputs = vec![
            "TouchDeck-USB".to_owned(),
            "DP-1".to_owned(),
            "HDMI-A-1".to_owned(),
        ];
        assert_eq!(
            select_output_name("auto", &outputs),
            Some("HDMI-A-1".to_owned())
        );
        assert_eq!(
            select_output_name("DP-1", &outputs),
            Some("DP-1".to_owned())
        );
        assert_eq!(select_output_name("MISSING", &outputs), None);

        let without_hdmi = vec!["TouchDeck-USB".to_owned(), "DP-1".to_owned()];
        assert_eq!(
            select_output_name("auto", &without_hdmi),
            Some("DP-1".to_owned())
        );
    }

    #[test]
    fn target_dims_preserve_1to1_and_aspect_ratio() {
        assert_eq!(compute_target_dims(3840, 2160, None), (3840, 2160));
        assert_eq!(compute_target_dims(1920, 1080, None), (1920, 1080));
        assert_eq!(
            compute_target_dims(3840, 2160, Some((2560, 1440))),
            (2560, 1440)
        );
        assert_eq!(
            compute_target_dims(1920, 1080, Some((3840, 2160))),
            (1920, 1080)
        );
    }

    #[test]
    fn incremental_damage_rect_updates_only_target_region_in_bt709() {
        let (w, h) = (16u32, 16u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        let mut yuv = vec![BT709_NEUTRAL_UV; (w * h * 3 / 2) as usize];
        yuv[..(w * h) as usize].fill(BT709_BLACK_Y);

        // Paint pure white inside a 4x4 rect at (4, 4)
        for y in 4..8 {
            for x in 4..8 {
                let off = ((y * w + x) * 4) as usize;
                src[off..off + 4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
            }
        }
        convert_rect_1to1_to_yuv420p(
            &src,
            w * 4,
            true,
            DamageRect {
                x: 4,
                y: 4,
                width: 4,
                height: 4,
            },
            &mut yuv,
            w,
            h,
        );

        // Inside rect -> BT.709 white Y=235; outside -> untouched black Y=16
        assert_eq!(yuv[0], BT709_BLACK_Y);
        assert_eq!(yuv[(4 * w + 4) as usize], 235);
        assert_eq!(yuv[(7 * w + 7) as usize], 235);
        assert_eq!(yuv[(8 * w + 8) as usize], BT709_BLACK_Y);
    }

    #[test]
    fn bilinear_downscale_produces_smooth_luma_without_oob() {
        // 16x16 white-on-left / black-on-right image downscaled to 8x8
        let (sw, sh) = (16u32, 16u32);
        let (dw, dh) = (8u32, 8u32);
        let mut src = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh {
            for x in 0..(sw / 2) {
                let off = ((y * sw + x) * 4) as usize;
                src[off..off + 4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
            }
        }
        let mut yuv = vec![0u8; (dw * dh * 3 / 2) as usize];
        convert_full_to_yuv420p(&src, sw, sh, sw * 4, true, false, &mut yuv, dw, dh);
        assert_eq!(yuv[0], 235, "left half should remain BT.709 white");
        assert_eq!(
            yuv[7], BT709_BLACK_Y,
            "right half should remain BT.709 black"
        );
        // Verify neutral chroma on monochrome content
        let y_len = (dw * dh) as usize;
        assert!(yuv[y_len..].iter().all(|&c| c == BT709_NEUTRAL_UV));
    }
}

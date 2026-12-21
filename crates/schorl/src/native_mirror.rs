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

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
    /// Time spent immediately re-arming the next capture buffer before conversion (ms).
    pub rearm_ms: f32,
    /// Time spent converting damaged pixels to BT.709 `yuv420p` (ms).
    pub convert_ms: f32,
    /// Monotonic instant when the compositor delivered the frame `ready` event.
    pub ready_at: Instant,
    /// Compositor monotonic presentation timestamp in nanoseconds (if provided).
    pub presentation_time_ns: Option<u64>,
    /// Number of destination pixels converted for this frame.
    pub damaged_pixels: u64,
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
    presentation_time_ns: Option<u64>,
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
    presentation_time_ns: Option<u64>,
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
            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.ext_frame.presentation_time_ns = Some(
                    secs.saturating_mul(1_000_000_000)
                        .saturating_add(u64::from(tv_nsec)),
                );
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
            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.wlr_frame.presentation_time_ns = Some(
                    secs.saturating_mul(1_000_000_000)
                        .saturating_add(u64::from(tv_nsec)),
                );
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

#[derive(Debug, Clone, Default)]
struct SlotDamageState {
    full: bool,
    rects: Vec<DamageRect>,
}

/// Tracks accumulated compositor damage independently for two ping-pong `wl_shm`
/// buffers so the next `ext-image-copy-capture` frame can be armed immediately
/// after `ready` (before pixel conversion finishes).
#[derive(Debug, Clone)]
struct PingPongDamageTracker {
    slots: [SlotDamageState; 2],
}

impl Default for PingPongDamageTracker {
    fn default() -> Self {
        Self {
            slots: [
                SlotDamageState {
                    full: true,
                    rects: Vec::new(),
                },
                SlotDamageState {
                    full: true,
                    rects: Vec::new(),
                },
            ],
        }
    }
}

impl PingPongDamageTracker {
    fn reset_all(&mut self) {
        for slot in &mut self.slots {
            slot.full = true;
            slot.rects.clear();
        }
    }

    fn clamp_rect(rect: DamageRect, width: u32, height: u32) -> Option<DamageRect> {
        if rect.x >= width || rect.y >= height || rect.width == 0 || rect.height == 0 {
            return None;
        }
        let w = rect.width.min(width - rect.x);
        let h = rect.height.min(height - rect.y);
        (w > 0 && h > 0).then_some(DamageRect {
            x: rect.x,
            y: rect.y,
            width: w,
            height: h,
        })
    }

    /// Return clamped, strictly non-empty `damage_buffer` rectangles required to
    /// bring `slot` up to date on its next capture, clearing `slot`'s pending list.
    fn take_arm_damage(&mut self, slot: usize, width: u32, height: u32) -> Vec<DamageRect> {
        let state = &mut self.slots[slot & 1];
        if state.full {
            state.rects.clear();
            return vec![DamageRect {
                x: 0,
                y: 0,
                width,
                height,
            }];
        }
        let mut out = Vec::with_capacity(state.rects.len());
        for rect in state.rects.drain(..) {
            if let Some(clamped) = Self::clamp_rect(rect, width, height) {
                out.push(clamped);
            }
        }
        out
    }

    /// Update slot damage states once `completed_slot` finishes capturing.
    ///
    /// Per `ext-image-copy-capture-v1`, `compositor_damage` describes every region
    /// changed since the previous `ready` event in the session, which is the exact
    /// stale delta accumulated against the alternate buffer (`1 - completed_slot`).
    fn on_ready(
        &mut self,
        completed_slot: usize,
        compositor_damage: &[DamageRect],
        is_first_frame: bool,
        width: u32,
        height: u32,
    ) {
        let done = completed_slot & 1;
        let other = 1 - done;
        self.slots[done].full = false;
        self.slots[done].rects.clear();

        if self.slots[other].full {
            return;
        }
        if is_first_frame || compositor_damage.is_empty() {
            self.slots[other].full = true;
            self.slots[other].rects.clear();
            return;
        }
        for &rect in compositor_damage {
            if let Some(clamped) = Self::clamp_rect(rect, width, height) {
                if clamped.x == 0
                    && clamped.y == 0
                    && clamped.width == width
                    && clamped.height == height
                {
                    self.slots[other].full = true;
                    self.slots[other].rects.clear();
                    return;
                }
                self.slots[other].rects.push(clamped);
                if self.slots[other].rects.len() > 64 {
                    self.slots[other].full = true;
                    self.slots[other].rects.clear();
                    return;
                }
            }
        }
    }
}

struct ExtShmPair {
    buffers: [PersistentShmBuffer; 2],
    damage: PingPongDamageTracker,
    last_ready_slot: usize,
}

impl ExtShmPair {
    fn allocate(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<MirrorWaylandState>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> io::Result<Self> {
        let b0 = PersistentShmBuffer::allocate(shm, qh, width, height, stride, format)?;
        let b1 = PersistentShmBuffer::allocate(shm, qh, width, height, stride, format)?;
        Ok(Self {
            buffers: [b0, b1],
            damage: PingPongDamageTracker::default(),
            last_ready_slot: 0,
        })
    }

    fn matches(&self, width: u32, height: u32, stride: u32, format: wl_shm::Format) -> bool {
        self.buffers[0].matches(width, height, stride, format)
    }
}

enum CaptureBackendState {
    Ext {
        _source_mgr: ExtOutputImageCaptureSourceManagerV1,
        _capture_mgr: ExtImageCopyCaptureManagerV1,
        source: ExtImageCaptureSourceV1,
        session: ExtImageCopyCaptureSessionV1,
        in_flight: Option<(ExtImageCopyCaptureFrameV1, usize)>,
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
                if let Some((f, _)) = in_flight.take() {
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
    ext_shm: Option<ExtShmPair>,
    wlr_shm_buf: Option<PersistentShmBuffer>,
    scale_cache: Option<BilinearScaleCache>,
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
            ext_shm: None,
            wlr_shm_buf: None,
            scale_cache: None,
            yuv_w: 0,
            yuv_h: 0,
            yuv420p: Vec::new(),
        };

        // Pre-allocate ping-pong persistent buffers & YUV plane when constraints are already known.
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
        if let Some(ext) = self.ext_shm.as_ref() {
            let b = &ext.buffers[ext.last_ready_slot & 1];
            return Some((&b.mmap[..], b.width, b.height, b.stride, b.is_bgra));
        }
        self.wlr_shm_buf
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
            .ext_shm
            .as_ref()
            .is_some_and(|b| b.matches(w, h, stride, fmt));
        if reallocated {
            let qh = self.queue.handle();
            self.ext_shm = Some(ExtShmPair::allocate(&self.shm, &qh, w, h, stride, fmt)?);
            self.scale_cache = None;
        }
        let (dst_w, dst_h) = compute_target_dims(w, h, self.max_size);
        if dst_w != self.yuv_w || dst_h != self.yuv_h {
            self.yuv_w = dst_w;
            self.yuv_h = dst_h;
            let y_len = (dst_w as usize) * (dst_h as usize);
            let uv_len = (dst_w as usize / 2) * (dst_h as usize / 2);
            self.yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
            self.yuv420p[..y_len].fill(BT709_BLACK_Y);
            self.scale_cache = None;
            return Ok(true);
        }
        Ok(reallocated)
    }

    fn arm_ext_slot(&mut self, slot: usize, force_full_buffer: bool) -> io::Result<()> {
        let qh = self.queue.handle();
        let ext = self
            .ext_shm
            .as_mut()
            .ok_or_else(|| io::Error::other("missing persistent ext shm buffers"))?;
        let slot = slot & 1;
        if force_full_buffer {
            ext.damage.slots[slot].full = true;
            ext.damage.slots[slot].rects.clear();
        }
        let width = ext.buffers[slot].width;
        let height = ext.buffers[slot].height;
        let arm_rects = ext.damage.take_arm_damage(slot, width, height);

        self.state.ext_frame = ExtFramePending::default();
        if let CaptureBackendState::Ext {
            session, in_flight, ..
        } = &mut self.backend
        {
            let frame = session.create_frame(&qh, ());
            frame.attach_buffer(&ext.buffers[slot].buffer);
            for rect in arm_rects {
                frame.damage_buffer(
                    rect.x as i32,
                    rect.y as i32,
                    rect.width as i32,
                    rect.height as i32,
                );
            }
            frame.capture();
            *in_flight = Some((frame, slot));
        }
        Ok(())
    }

    fn ext_constraints_match_current(&self) -> bool {
        let Some(ext) = self.ext_shm.as_ref() else {
            return false;
        };
        let w = self.state.ext_constraints.width;
        let h = self.state.ext_constraints.height;
        let Some(stride) = w.checked_mul(4) else {
            return false;
        };
        let Some(fmt) = pick_best_shm_format(&self.state.ext_constraints.shm_formats) else {
            return false;
        };
        ext.matches(w, h, stride, fmt)
    }

    fn capture_next_ext(&mut self, timeout: Duration) -> io::Result<Option<MirrorFrameInfo>> {
        if self.state.ext_constraints.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ext_image_copy_capture session stopped",
            ));
        }

        let t0 = Instant::now();
        let need_arm = matches!(
            &self.backend,
            CaptureBackendState::Ext {
                in_flight: None,
                ..
            }
        );
        let mut force_full = false;
        if need_arm {
            force_full = self.ensure_ext_buffer()?;
            let first_frame_done = matches!(
                &self.backend,
                CaptureBackendState::Ext {
                    first_frame_done: true,
                    ..
                }
            );
            let slot = self
                .ext_shm
                .as_ref()
                .map_or(0, |ext| 1 - (ext.last_ready_slot & 1));
            self.arm_ext_slot(slot, !first_frame_done || force_full)?;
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
        let completed_slot = if let CaptureBackendState::Ext { in_flight, .. } = &mut self.backend
            && let Some((f, slot)) = in_flight.take()
        {
            f.destroy();
            slot
        } else {
            0
        };

        if self.state.ext_constraints.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ext_image_copy_capture session stopped",
            ));
        }
        if let Some(reason) = self.state.ext_frame.failed.take() {
            if reason == ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints {
                // Reallocate ping-pong buffers on next call after updated constraints arrive.
                self.ext_shm = None;
                self.scale_cache = None;
                if let CaptureBackendState::Ext {
                    first_frame_done, ..
                } = &mut self.backend
                {
                    *first_frame_done = false;
                }
                return Ok(None);
            }
            if let Some(ext) = self.ext_shm.as_mut() {
                ext.damage.reset_all();
            }
            return Err(io::Error::other(format!(
                "ext_image_copy_capture frame failed: {reason:?}"
            )));
        }

        let ready_at = Instant::now();
        let capture_ms = ready_at.duration_since(t0).as_secs_f32() * 1000.0;
        let y_invert = self.state.ext_frame.y_invert;
        let presentation_time_ns = self.state.ext_frame.presentation_time_ns;
        let damage = std::mem::take(&mut self.state.ext_frame.damage);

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

        let (buf_w, buf_h) = {
            let ext = self
                .ext_shm
                .as_mut()
                .ok_or_else(|| io::Error::other("missing ext shm buffers on ready"))?;
            let bw = ext.buffers[completed_slot & 1].width;
            let bh = ext.buffers[completed_slot & 1].height;
            ext.damage
                .on_ready(completed_slot, &damage, first_frame, bw, bh);
            ext.last_ready_slot = completed_slot & 1;
            (bw, bh)
        };

        // Immediately arm the alternate ping-pong buffer and flush over the Wayland
        // socket BEFORE converting pixels, so compositor capture overlaps conversion.
        let t_rearm = Instant::now();
        if !self.state.ext_constraints.stopped && self.ext_constraints_match_current() {
            let next_slot = 1 - (completed_slot & 1);
            if self.arm_ext_slot(next_slot, false).is_ok() {
                let _ = self.queue.flush();
            }
        }
        let rearm_ms = t_rearm.elapsed().as_secs_f32() * 1000.0;

        let t_conv = Instant::now();
        let (full_frame, damage_rects, damaged_pixels) = self.convert_completed_buffer(
            completed_slot & 1,
            buf_w,
            buf_h,
            y_invert,
            force_full || first_frame,
            &damage,
        )?;
        let convert_ms = t_conv.elapsed().as_secs_f32() * 1000.0;

        Ok(Some(MirrorFrameInfo {
            width: self.yuv_w,
            height: self.yuv_h,
            damage_rects,
            full_frame,
            capture_ms,
            rearm_ms,
            convert_ms,
            ready_at,
            presentation_time_ns,
            damaged_pixels,
        }))
    }

    fn convert_completed_buffer(
        &mut self,
        slot: usize,
        buf_w: u32,
        buf_h: u32,
        y_invert: bool,
        force_full: bool,
        damage: &[DamageRect],
    ) -> io::Result<(bool, usize, u64)> {
        let one_to_one = !y_invert && self.yuv_w == (buf_w & !1) && self.yuv_h == (buf_h & !1);
        let can_incremental = !force_full && !damage.is_empty() && !y_invert;

        if one_to_one {
            let ext = self
                .ext_shm
                .as_ref()
                .ok_or_else(|| io::Error::other("missing ext shm buffer"))?;
            let shm = &ext.buffers[slot];
            let dw = self.yuv_w as usize;
            let dh = self.yuv_h as usize;
            if !can_incremental {
                convert_rect_1to1_to_yuv420p(
                    &shm.mmap,
                    shm.stride,
                    shm.is_bgra,
                    DamageRect {
                        x: 0,
                        y: 0,
                        width: self.yuv_w,
                        height: self.yuv_h,
                    },
                    &mut self.yuv420p,
                    self.yuv_w,
                    self.yuv_h,
                );
                return Ok((true, 1, (dw * dh) as u64));
            }
            let raw_rects: Vec<(usize, usize, usize, usize)> = damage
                .iter()
                .filter_map(|r| clamp_even_dst_rect(*r, dw, dh))
                .collect();
            let merged = coalesce_dst_rects(&raw_rects, dw, dh);
            if merged.is_empty() {
                return Ok((false, 0, 0));
            }
            let is_full = merged.len() == 1 && merged[0] == (0, dw, 0, dh);
            let mut pixels = 0u64;
            for &(x0, x1, y0, y1) in &merged {
                pixels += ((x1 - x0) * (y1 - y0)) as u64;
                convert_rect_1to1_to_yuv420p(
                    &shm.mmap,
                    shm.stride,
                    shm.is_bgra,
                    DamageRect {
                        x: x0 as u32,
                        y: y0 as u32,
                        width: (x1 - x0) as u32,
                        height: (y1 - y0) as u32,
                    },
                    &mut self.yuv420p,
                    self.yuv_w,
                    self.yuv_h,
                );
            }
            return Ok((is_full, merged.len(), pixels));
        }

        // Scaled or Y-inverted path using cached bilinear LUT (and incremental damage mapping
        // whenever `!y_invert`).
        let (stride, is_bgra) = {
            let ext = self
                .ext_shm
                .as_ref()
                .ok_or_else(|| io::Error::other("missing ext shm buffer"))?;
            let shm = &ext.buffers[slot];
            (shm.stride, shm.is_bgra)
        };
        let cache_matches = self
            .scale_cache
            .as_ref()
            .is_some_and(|c| c.matches(buf_w, buf_h, stride, self.yuv_w, self.yuv_h, y_invert));
        if !cache_matches {
            self.scale_cache = Some(BilinearScaleCache::build(
                buf_w, buf_h, stride, self.yuv_w, self.yuv_h, y_invert,
            ));
        }
        let cache = self.scale_cache.as_ref().expect("scale cache initialized");
        let ext = self
            .ext_shm
            .as_ref()
            .ok_or_else(|| io::Error::other("missing ext shm buffer"))?;
        let shm = &ext.buffers[slot];
        let dw = self.yuv_w as usize;
        let dh = self.yuv_h as usize;

        if !can_incremental {
            cache.convert_region(&shm.mmap, is_bgra, 0, dw, 0, dh, &mut self.yuv420p);
            return Ok((true, 1, (dw * dh) as u64));
        }

        let mapped: Vec<(usize, usize, usize, usize)> = damage
            .iter()
            .filter_map(|&r| cache.map_src_damage(r))
            .collect();
        let merged = coalesce_dst_rects(&mapped, dw, dh);
        if merged.is_empty() {
            return Ok((false, 0, 0));
        }
        let is_full = merged.len() == 1 && merged[0] == (0, dw, 0, dh);
        let mut pixels = 0u64;
        for &(dx0, dx1, dy0, dy1) in &merged {
            pixels += ((dx1 - dx0) * (dy1 - dy0)) as u64;
            cache.convert_region(&shm.mmap, is_bgra, dx0, dx1, dy0, dy1, &mut self.yuv420p);
        }
        Ok((is_full, merged.len(), pixels))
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
                .wlr_shm_buf
                .as_ref()
                .is_some_and(|b| b.matches(spec.width, spec.height, spec.stride, spec.format));
            if reallocated {
                self.wlr_shm_buf = Some(PersistentShmBuffer::allocate(
                    &self.shm,
                    &qh,
                    spec.width,
                    spec.height,
                    spec.stride,
                    spec.format,
                )?);
                self.scale_cache = None;
            }
            let (dst_w, dst_h) = compute_target_dims(spec.width, spec.height, self.max_size);
            if dst_w != self.yuv_w || dst_h != self.yuv_h {
                self.yuv_w = dst_w;
                self.yuv_h = dst_h;
                let y_len = (dst_w as usize) * (dst_h as usize);
                let uv_len = (dst_w as usize / 2) * (dst_h as usize / 2);
                self.yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
                self.yuv420p[..y_len].fill(BT709_BLACK_Y);
                self.scale_cache = None;
            }
            let buf = self
                .wlr_shm_buf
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

        let ready_at = Instant::now();
        let capture_ms = ready_at.duration_since(t0).as_secs_f32() * 1000.0;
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
        let presentation_time_ns = self.state.wlr_frame.presentation_time_ns;
        let damage = std::mem::take(&mut self.state.wlr_frame.damage);
        let (buf_w, buf_h, stride, is_bgra) = {
            let shm = self
                .wlr_shm_buf
                .as_ref()
                .ok_or_else(|| io::Error::other("missing shm buffer on ready"))?;
            (shm.width, shm.height, shm.stride, shm.is_bgra)
        };

        let one_to_one = !y_invert && self.yuv_w == (buf_w & !1) && self.yuv_h == (buf_h & !1);
        let can_incremental = !first_frame && !damage.is_empty() && !y_invert;
        let dw = self.yuv_w as usize;
        let dh = self.yuv_h as usize;

        let (full_frame, damage_rects, damaged_pixels) = if one_to_one {
            let shm = self.wlr_shm_buf.as_ref().expect("wlr shm");
            if !can_incremental {
                convert_rect_1to1_to_yuv420p(
                    &shm.mmap,
                    stride,
                    is_bgra,
                    DamageRect {
                        x: 0,
                        y: 0,
                        width: self.yuv_w,
                        height: self.yuv_h,
                    },
                    &mut self.yuv420p,
                    self.yuv_w,
                    self.yuv_h,
                );
                (true, 1, (dw * dh) as u64)
            } else {
                let raw_rects: Vec<(usize, usize, usize, usize)> = damage
                    .iter()
                    .filter_map(|r| clamp_even_dst_rect(*r, dw, dh))
                    .collect();
                let merged = coalesce_dst_rects(&raw_rects, dw, dh);
                let is_full = merged.len() == 1 && merged[0] == (0, dw, 0, dh);
                let mut pixels = 0u64;
                for &(x0, x1, y0, y1) in &merged {
                    pixels += ((x1 - x0) * (y1 - y0)) as u64;
                    convert_rect_1to1_to_yuv420p(
                        &shm.mmap,
                        stride,
                        is_bgra,
                        DamageRect {
                            x: x0 as u32,
                            y: y0 as u32,
                            width: (x1 - x0) as u32,
                            height: (y1 - y0) as u32,
                        },
                        &mut self.yuv420p,
                        self.yuv_w,
                        self.yuv_h,
                    );
                }
                (is_full, merged.len(), pixels)
            }
        } else {
            let cache_matches = self
                .scale_cache
                .as_ref()
                .is_some_and(|c| c.matches(buf_w, buf_h, stride, self.yuv_w, self.yuv_h, y_invert));
            if !cache_matches {
                self.scale_cache = Some(BilinearScaleCache::build(
                    buf_w, buf_h, stride, self.yuv_w, self.yuv_h, y_invert,
                ));
            }
            let cache = self.scale_cache.as_ref().expect("scale cache");
            let shm = self.wlr_shm_buf.as_ref().expect("wlr shm");
            if !can_incremental {
                cache.convert_region(&shm.mmap, is_bgra, 0, dw, 0, dh, &mut self.yuv420p);
                (true, 1, (dw * dh) as u64)
            } else {
                let mapped: Vec<(usize, usize, usize, usize)> = damage
                    .iter()
                    .filter_map(|&r| cache.map_src_damage(r))
                    .collect();
                let merged = coalesce_dst_rects(&mapped, dw, dh);
                let is_full = merged.len() == 1 && merged[0] == (0, dw, 0, dh);
                let mut pixels = 0u64;
                for &(dx0, dx1, dy0, dy1) in &merged {
                    pixels += ((dx1 - dx0) * (dy1 - dy0)) as u64;
                    cache.convert_region(&shm.mmap, is_bgra, dx0, dx1, dy0, dy1, &mut self.yuv420p);
                }
                (is_full, merged.len(), pixels)
            }
        };

        let convert_ms = t_conv.elapsed().as_secs_f32() * 1000.0;
        Ok(Some(MirrorFrameInfo {
            width: self.yuv_w,
            height: self.yuv_h,
            damage_rects,
            full_frame,
            capture_ms,
            rearm_ms: 0.0,
            convert_ms,
            ready_at,
            presentation_time_ns,
            damaged_pixels,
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

/// Persistent worker pool for parallel row-band pixel conversion without
/// spawning/destroying OS threads on every frame.
struct ConvertBatch {
    run_chunk: fn(*const (), usize),
    ctx: *const (),
    next_chunk: AtomicUsize,
    total_chunks: usize,
    remaining: AtomicUsize,
    done_mu: Mutex<()>,
    done_cv: Condvar,
}

// SAFETY: `ctx` points to an immutable/disjointly-addressed context on the caller's stack,
// and `BatchGuard::drop` guarantees every worker finishes before `ctx` goes out of scope.
unsafe impl Send for ConvertBatch {}
unsafe impl Sync for ConvertBatch {}

impl ConvertBatch {
    fn drain(&self) {
        loop {
            let idx = self.next_chunk.fetch_add(1, Ordering::AcqRel);
            if idx >= self.total_chunks {
                break;
            }
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.run_chunk)(self.ctx, idx);
            }));
            if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _g = self.done_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.done_cv.notify_all();
            }
        }
    }
}

struct ConvertPool {
    workers: usize,
    queue: Arc<(Mutex<VecDeque<Arc<ConvertBatch>>>, Condvar)>,
}

impl ConvertPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<ConvertPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let total_threads = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 6))
                .unwrap_or(4);
            let workers = total_threads.saturating_sub(1).max(1);
            let queue = Arc::new((
                Mutex::new(VecDeque::<Arc<ConvertBatch>>::new()),
                Condvar::new(),
            ));
            for idx in 0..workers {
                let q = Arc::clone(&queue);
                let _ = std::thread::Builder::new()
                    .name(format!("schorl-conv-{idx}"))
                    .spawn(move || {
                        loop {
                            let batch = {
                                let mut g = q.0.lock().unwrap_or_else(|e| e.into_inner());
                                while g.is_empty() {
                                    g = q.1.wait(g).unwrap_or_else(|e| e.into_inner());
                                }
                                g.pop_front()
                            };
                            if let Some(batch) = batch {
                                batch.drain();
                            }
                        }
                    });
            }
            Self { workers, queue }
        })
    }

    fn max_parallelism(&self) -> usize {
        self.workers + 1
    }

    fn execute_chunks(&self, total_chunks: usize, ctx: *const (), run_chunk: fn(*const (), usize)) {
        if total_chunks <= 1 {
            if total_chunks == 1 {
                run_chunk(ctx, 0);
            }
            return;
        }
        let batch = Arc::new(ConvertBatch {
            run_chunk,
            ctx,
            next_chunk: AtomicUsize::new(0),
            total_chunks,
            remaining: AtomicUsize::new(total_chunks),
            done_mu: Mutex::new(()),
            done_cv: Condvar::new(),
        });
        struct BatchGuard<'a>(&'a ConvertBatch);
        impl Drop for BatchGuard<'_> {
            fn drop(&mut self) {
                let mut g = self.0.done_mu.lock().unwrap_or_else(|e| e.into_inner());
                while self.0.remaining.load(Ordering::Acquire) > 0 {
                    g = self.0.done_cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        let _guard = BatchGuard(&batch);
        let helpers = (total_chunks - 1).min(self.workers);
        {
            let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..helpers {
                q.push_back(Arc::clone(&batch));
            }
            if helpers == 1 {
                self.queue.1.notify_one();
            } else {
                self.queue.1.notify_all();
            }
        }
        batch.drain();
    }
}

fn clamp_even_dst_rect(
    rect: DamageRect,
    dst_w: usize,
    dst_h: usize,
) -> Option<(usize, usize, usize, usize)> {
    let x0 = ((rect.x as usize) & !1).min(dst_w);
    let y0 = ((rect.y as usize) & !1).min(dst_h);
    let x1 = (((rect.x as usize).saturating_add(rect.width as usize) + 1) & !1).min(dst_w);
    let y1 = (((rect.y as usize).saturating_add(rect.height as usize) + 1) & !1).min(dst_h);
    (x1 > x0 && y1 > y0).then_some((x0, x1, y0, y1))
}

/// Coalesce overlapping or nearly-contiguous destination rectangles so multi-rect
/// compositor damage never re-converts the same pixels twice.
fn coalesce_dst_rects(
    rects: &[(usize, usize, usize, usize)],
    dst_w: usize,
    dst_h: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let mut out: Vec<(usize, usize, usize, usize)> = rects
        .iter()
        .copied()
        .filter(|&(x0, x1, y0, y1)| x1 > x0 && y1 > y0)
        .collect();
    if out.len() <= 1 {
        return out;
    }

    let full_area = dst_w.saturating_mul(dst_h);
    let mut merged_any = true;
    while merged_any && out.len() > 1 {
        merged_any = false;
        'outer: for i in 0..out.len() {
            for j in (i + 1)..out.len() {
                let a = out[i];
                let b = out[j];
                let ux0 = a.0.min(b.0);
                let ux1 = a.1.max(b.1);
                let uy0 = a.2.min(b.2);
                let uy1 = a.3.max(b.3);
                let overlaps_or_touches = a.0 <= b.1 && b.0 <= a.1 && a.2 <= b.3 && b.2 <= a.3;
                let area_a = (a.1 - a.0) * (a.3 - a.2);
                let area_b = (b.1 - b.0) * (b.3 - b.2);
                let union_area = (ux1 - ux0) * (uy1 - uy0);
                if overlaps_or_touches || union_area <= area_a + area_b + 16_384 {
                    out[i] = (ux0, ux1, uy0, uy1);
                    out.swap_remove(j);
                    merged_any = true;
                    break 'outer;
                }
            }
        }
    }

    let total_area: usize = out
        .iter()
        .map(|&(x0, x1, y0, y1)| (x1 - x0) * (y1 - y0))
        .sum();
    if full_area > 0 && total_area * 100 >= full_area * 65 {
        return vec![(0, dst_w, 0, dst_h)];
    }
    out
}

#[derive(Debug, Clone, Copy)]
struct AxisTap {
    p0: u32,
    p1: u32,
    off0: usize,
    off1: usize,
    w0: i32,
    w1: i32,
}

#[derive(Debug)]
struct BilinearScaleCache {
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    dst_w: u32,
    dst_h: u32,
    y_invert: bool,
    x_taps: Vec<AxisTap>,
    y_taps: Vec<AxisTap>,
}

impl BilinearScaleCache {
    fn build(
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        dst_w: u32,
        dst_h: u32,
        y_invert: bool,
    ) -> Self {
        let sw = src_w as usize;
        let sh = src_h as usize;
        let dw = dst_w as usize;
        let dh = dst_h as usize;
        let stride = src_stride as usize;
        let scale_x_fp = ((src_w as u64) << 16) / (dst_w.max(1) as u64);
        let scale_y_fp = ((src_h as u64) << 16) / (dst_h.max(1) as u64);

        let mut x_taps = Vec::with_capacity(dw);
        for dx in 0..dw {
            let fx_fp = (dx as u64) * scale_x_fp + (scale_x_fp >> 1);
            let cx = fx_fp.saturating_sub(32768);
            let x0 = ((cx >> 16) as usize).min(sw.saturating_sub(1));
            let x1 = (x0 + 1).min(sw.saturating_sub(1));
            let wx = ((cx >> 8) & 0xFF) as i32;
            x_taps.push(AxisTap {
                p0: x0 as u32,
                p1: x1 as u32,
                off0: x0 * 4,
                off1: x1 * 4,
                w0: 256 - wx,
                w1: wx,
            });
        }

        let mut y_taps = Vec::with_capacity(dh);
        for dy in 0..dh {
            let fy_fp = (dy as u64) * scale_y_fp + (scale_y_fp >> 1);
            let cy = fy_fp.saturating_sub(32768);
            let y0_raw = ((cy >> 16) as usize).min(sh.saturating_sub(1));
            let y1_raw = (y0_raw + 1).min(sh.saturating_sub(1));
            let wy = ((cy >> 8) & 0xFF) as i32;
            let (y0, y1) = if y_invert {
                (
                    sh.saturating_sub(1).saturating_sub(y0_raw),
                    sh.saturating_sub(1).saturating_sub(y1_raw),
                )
            } else {
                (y0_raw, y1_raw)
            };
            y_taps.push(AxisTap {
                p0: y0 as u32,
                p1: y1 as u32,
                off0: y0 * stride,
                off1: y1 * stride,
                w0: 256 - wy,
                w1: wy,
            });
        }

        Self {
            src_w,
            src_h,
            src_stride,
            dst_w,
            dst_h,
            y_invert,
            x_taps,
            y_taps,
        }
    }

    fn matches(
        &self,
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        dst_w: u32,
        dst_h: u32,
        y_invert: bool,
    ) -> bool {
        self.src_w == src_w
            && self.src_h == src_h
            && self.src_stride == src_stride
            && self.dst_w == dst_w
            && self.dst_h == dst_h
            && self.y_invert == y_invert
    }

    /// Map a source-coordinate damage rectangle into the minimal even-aligned
    /// destination rectangle `(dx0, dx1, dy0, dy1)` whose bilinear support overlaps it.
    fn map_src_damage(&self, rect: DamageRect) -> Option<(usize, usize, usize, usize)> {
        if self.y_invert || rect.width == 0 || rect.height == 0 {
            return Some((0, self.dst_w as usize, 0, self.dst_h as usize));
        }
        if rect.x >= self.src_w || rect.y >= self.src_h {
            return None;
        }
        let sx0 = rect.x;
        let sx1 = rect.x.saturating_add(rect.width).min(self.src_w);
        let sy0 = rect.y;
        let sy1 = rect.y.saturating_add(rect.height).min(self.src_h);
        if sx1 <= sx0 || sy1 <= sy0 {
            return None;
        }

        let dw = self.dst_w as usize;
        let dh = self.dst_h as usize;
        let dx_start = self.x_taps.partition_point(|t| t.p1 < sx0);
        let dx_end = self.x_taps.partition_point(|t| t.p0 < sx1);
        let dy_start = self.y_taps.partition_point(|t| t.p1 < sy0);
        let dy_end = self.y_taps.partition_point(|t| t.p0 < sy1);

        let dx0 = (dx_start & !1).min(dw);
        let dx1 = ((dx_end + 1) & !1).min(dw);
        let dy0 = (dy_start & !1).min(dh);
        let dy1 = ((dy_end + 1) & !1).min(dh);
        (dx1 > dx0 && dy1 > dy0).then_some((dx0, dx1, dy0, dy1))
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_region(
        &self,
        src: &[u8],
        is_bgra: bool,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
        yuv: &mut [u8],
    ) {
        let dw = self.dst_w as usize;
        let dh = self.dst_h as usize;
        let x0 = (x0 & !1).min(dw);
        let x1 = (x1 & !1).min(dw);
        let y0 = (y0 & !1).min(dh);
        let y1 = (y1 & !1).min(dh);
        if x1 <= x0 || y1 <= y0 {
            return;
        }

        let y_len = dw * dh;
        let uv_w = dw / 2;
        let uv_len = uv_w * (dh / 2);
        let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
        let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

        let area = (x1 - x0) * (y1 - y0);
        let pool = ConvertPool::global();
        let row_pairs_total = (y1 - y0) / 2;
        let chunks = if area >= PARALLEL_PIXEL_THRESHOLD && row_pairs_total >= 4 {
            pool.max_parallelism().min(row_pairs_total)
        } else {
            1
        };

        if chunks <= 1 {
            if is_bgra {
                self.convert_band::<true>(
                    src,
                    x0,
                    x1,
                    y0,
                    y1 - y0,
                    &mut y_plane[y0 * dw..y1 * dw],
                    &mut u_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
                    &mut v_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
                );
            } else {
                self.convert_band::<false>(
                    src,
                    x0,
                    x1,
                    y0,
                    y1 - y0,
                    &mut y_plane[y0 * dw..y1 * dw],
                    &mut u_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
                    &mut v_plane[(y0 / 2) * uv_w..(y1 / 2) * uv_w],
                );
            }
            return;
        }

        let rows_per_chunk = row_pairs_total.div_ceil(chunks).max(1) * 2;
        let actual_chunks = (y1 - y0).div_ceil(rows_per_chunk);
        struct ScaledCtx<'a> {
            cache: &'a BilinearScaleCache,
            src: &'a [u8],
            is_bgra: bool,
            dw: usize,
            uv_w: usize,
            x0: usize,
            x1: usize,
            y0: usize,
            y1: usize,
            rows_per_chunk: usize,
            y_ptr: *mut u8,
            u_ptr: *mut u8,
            v_ptr: *mut u8,
        }
        fn run_scaled(ctx_ptr: *const (), chunk_idx: usize) {
            // SAFETY: `ctx_ptr` points to a valid `ScaledCtx` on the caller's stack,
            // and each `chunk_idx` maps to a strictly disjoint even row range `[cy0..cy1]`.
            unsafe {
                let ctx = &*(ctx_ptr as *const ScaledCtx<'_>);
                let cy0 = ctx.y0 + chunk_idx * ctx.rows_per_chunk;
                if cy0 >= ctx.y1 {
                    return;
                }
                let cy1 = (cy0 + ctx.rows_per_chunk).min(ctx.y1);
                let rows = cy1 - cy0;
                let y_slice =
                    std::slice::from_raw_parts_mut(ctx.y_ptr.add(cy0 * ctx.dw), rows * ctx.dw);
                let u_slice = std::slice::from_raw_parts_mut(
                    ctx.u_ptr.add((cy0 / 2) * ctx.uv_w),
                    (rows / 2) * ctx.uv_w,
                );
                let v_slice = std::slice::from_raw_parts_mut(
                    ctx.v_ptr.add((cy0 / 2) * ctx.uv_w),
                    (rows / 2) * ctx.uv_w,
                );
                if ctx.is_bgra {
                    ctx.cache.convert_band::<true>(
                        ctx.src, ctx.x0, ctx.x1, cy0, rows, y_slice, u_slice, v_slice,
                    );
                } else {
                    ctx.cache.convert_band::<false>(
                        ctx.src, ctx.x0, ctx.x1, cy0, rows, y_slice, u_slice, v_slice,
                    );
                }
            }
        }

        let ctx = ScaledCtx {
            cache: self,
            src,
            is_bgra,
            dw,
            uv_w,
            x0,
            x1,
            y0,
            y1,
            rows_per_chunk,
            y_ptr: y_plane.as_mut_ptr(),
            u_ptr: u_plane.as_mut_ptr(),
            v_ptr: v_plane.as_mut_ptr(),
        };
        pool.execute_chunks(actual_chunks, (&raw const ctx).cast(), run_scaled);
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_band<const IS_BGRA: bool>(
        &self,
        src: &[u8],
        x0: usize,
        x1: usize,
        start_y: usize,
        rows: usize,
        y_chunk: &mut [u8],
        u_chunk: &mut [u8],
        v_chunk: &mut [u8],
    ) {
        let dw = self.dst_w as usize;
        let uv_w = dw / 2;
        let row_bytes = (self.src_w as usize).saturating_mul(4);
        let x_taps = &self.x_taps[x0..x1];
        let pairs = (x1 - x0) / 2;

        for rel_y in (0..rows).step_by(2) {
            let yt0 = self.y_taps[start_y + rel_y];
            let yt1 = self.y_taps[start_y + rel_y + 1];
            let (y0_full, y1_full) = y_chunk[rel_y * dw..(rel_y + 2) * dw].split_at_mut(dw);
            let y0_row = &mut y0_full[x0..x1];
            let y1_row = &mut y1_full[x0..x1];
            let uv_off = (rel_y / 2) * uv_w + x0 / 2;
            let u_row = &mut u_chunk[uv_off..uv_off + pairs];
            let v_row = &mut v_chunk[uv_off..uv_off + pairs];

            let rows_in_bounds = yt0.off0 + row_bytes <= src.len()
                && yt0.off1 + row_bytes <= src.len()
                && yt1.off0 + row_bytes <= src.len()
                && yt1.off1 + row_bytes <= src.len();

            if rows_in_bounds {
                let r_a0 = &src[yt0.off0..yt0.off0 + row_bytes];
                let r_a1 = &src[yt0.off1..yt0.off1 + row_bytes];
                let r_b0 = &src[yt1.off0..yt1.off0 + row_bytes];
                let r_b1 = &src[yt1.off1..yt1.off1 + row_bytes];

                for ((((xt_pair, dy0), dy1), du), dv) in x_taps
                    .chunks_exact(2)
                    .zip(y0_row.chunks_exact_mut(2))
                    .zip(y1_row.chunks_exact_mut(2))
                    .zip(u_row.iter_mut())
                    .zip(v_row.iter_mut())
                {
                    let xt0 = &xt_pair[0];
                    let xt1 = &xt_pair[1];
                    let (r00, g00, b00) =
                        blend_tap_fast::<IS_BGRA>(r_a0, r_a1, xt0, yt0.w0, yt0.w1);
                    let (r01, g01, b01) =
                        blend_tap_fast::<IS_BGRA>(r_a0, r_a1, xt1, yt0.w0, yt0.w1);
                    let (r10, g10, b10) =
                        blend_tap_fast::<IS_BGRA>(r_b0, r_b1, xt0, yt1.w0, yt1.w1);
                    let (r11, g11, b11) =
                        blend_tap_fast::<IS_BGRA>(r_b0, r_b1, xt1, yt1.w0, yt1.w1);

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
                for ((((xt_pair, dy0), dy1), du), dv) in x_taps
                    .chunks_exact(2)
                    .zip(y0_row.chunks_exact_mut(2))
                    .zip(y1_row.chunks_exact_mut(2))
                    .zip(u_row.iter_mut())
                    .zip(v_row.iter_mut())
                {
                    let xt0 = &xt_pair[0];
                    let xt1 = &xt_pair[1];
                    let (r00, g00, b00) = blend_tap_checked::<IS_BGRA>(src, xt0, &yt0);
                    let (r01, g01, b01) = blend_tap_checked::<IS_BGRA>(src, xt1, &yt0);
                    let (r10, g10, b10) = blend_tap_checked::<IS_BGRA>(src, xt0, &yt1);
                    let (r11, g11, b11) = blend_tap_checked::<IS_BGRA>(src, xt1, &yt1);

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
}

#[inline(always)]
fn blend_tap_fast<const IS_BGRA: bool>(
    row0: &[u8],
    row1: &[u8],
    xt: &AxisTap,
    wy0: i32,
    wy1: i32,
) -> (i32, i32, i32) {
    let o0 = xt.off0;
    let o1 = xt.off1;
    let wx0 = xt.w0;
    let wx1 = xt.w1;
    let (r00, g00, b00, r01, g01, b01, r10, g10, b10, r11, g11, b11) = if IS_BGRA {
        (
            row0[o0 + 2] as i32,
            row0[o0 + 1] as i32,
            row0[o0] as i32,
            row0[o1 + 2] as i32,
            row0[o1 + 1] as i32,
            row0[o1] as i32,
            row1[o0 + 2] as i32,
            row1[o0 + 1] as i32,
            row1[o0] as i32,
            row1[o1 + 2] as i32,
            row1[o1 + 1] as i32,
            row1[o1] as i32,
        )
    } else {
        (
            row0[o0] as i32,
            row0[o0 + 1] as i32,
            row0[o0 + 2] as i32,
            row0[o1] as i32,
            row0[o1 + 1] as i32,
            row0[o1 + 2] as i32,
            row1[o0] as i32,
            row1[o0 + 1] as i32,
            row1[o0 + 2] as i32,
            row1[o1] as i32,
            row1[o1 + 1] as i32,
            row1[o1 + 2] as i32,
        )
    };

    let r0 = (r00 * wx0 + r01 * wx1 + 128) >> 8;
    let r1 = (r10 * wx0 + r11 * wx1 + 128) >> 8;
    let g0 = (g00 * wx0 + g01 * wx1 + 128) >> 8;
    let g1 = (g10 * wx0 + g11 * wx1 + 128) >> 8;
    let b0 = (b00 * wx0 + b01 * wx1 + 128) >> 8;
    let b1 = (b10 * wx0 + b11 * wx1 + 128) >> 8;

    (
        (r0 * wy0 + r1 * wy1 + 128) >> 8,
        (g0 * wy0 + g1 * wy1 + 128) >> 8,
        (b0 * wy0 + b1 * wy1 + 128) >> 8,
    )
}

#[inline(always)]
fn sample_at_checked<const IS_BGRA: bool>(src: &[u8], off: usize) -> (i32, i32, i32) {
    if off + 2 >= src.len() {
        return (0, 0, 0);
    }
    if IS_BGRA {
        (src[off + 2] as i32, src[off + 1] as i32, src[off] as i32)
    } else {
        (src[off] as i32, src[off + 1] as i32, src[off + 2] as i32)
    }
}

#[inline(always)]
fn blend_tap_checked<const IS_BGRA: bool>(
    src: &[u8],
    xt: &AxisTap,
    yt: &AxisTap,
) -> (i32, i32, i32) {
    let (r00, g00, b00) = sample_at_checked::<IS_BGRA>(src, yt.off0 + xt.off0);
    let (r01, g01, b01) = sample_at_checked::<IS_BGRA>(src, yt.off0 + xt.off1);
    let (r10, g10, b10) = sample_at_checked::<IS_BGRA>(src, yt.off1 + xt.off0);
    let (r11, g11, b11) = sample_at_checked::<IS_BGRA>(src, yt.off1 + xt.off1);

    let r0 = (r00 * xt.w0 + r01 * xt.w1 + 128) >> 8;
    let r1 = (r10 * xt.w0 + r11 * xt.w1 + 128) >> 8;
    let g0 = (g00 * xt.w0 + g01 * xt.w1 + 128) >> 8;
    let g1 = (g10 * xt.w0 + g11 * xt.w1 + 128) >> 8;
    let b0 = (b00 * xt.w0 + b01 * xt.w1 + 128) >> 8;
    let b1 = (b10 * xt.w0 + b11 * xt.w1 + 128) >> 8;

    (
        (r0 * yt.w0 + r1 * yt.w1 + 128) >> 8,
        (g0 * yt.w0 + g1 * yt.w1 + 128) >> 8,
        (b0 * yt.w0 + b1 * yt.w1 + 128) >> 8,
    )
}

/// Convert a single 1:1 rectangle from `wl_shm` directly into BT.709 `yuv420p`,
/// parallelized across persistent worker threads when large.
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
    let pool = ConvertPool::global();
    let row_pairs_total = (y1 - y0) / 2;
    let chunks = if area >= PARALLEL_PIXEL_THRESHOLD && row_pairs_total >= 4 {
        pool.max_parallelism().min(row_pairs_total)
    } else {
        1
    };

    let stride = src_stride as usize;
    if chunks <= 1 {
        convert_1to1_band(
            src, stride, is_bgra, dw, uv_w, x0, x1, y0, y1, y_plane, u_plane, v_plane,
        );
        return;
    }

    let pairs_per_chunk = row_pairs_total.div_ceil(chunks).max(1);
    let rows_per_chunk = pairs_per_chunk * 2;
    let actual_chunks = (y1 - y0).div_ceil(rows_per_chunk);

    struct OneToOneCtx<'a> {
        src: &'a [u8],
        stride: usize,
        is_bgra: bool,
        dw: usize,
        uv_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
        rows_per_chunk: usize,
        y_ptr: *mut u8,
        u_ptr: *mut u8,
        v_ptr: *mut u8,
    }
    fn run_1to1(ctx_ptr: *const (), chunk_idx: usize) {
        // SAFETY: `ctx_ptr` points to `OneToOneCtx` on caller's stack and each chunk
        // writes exclusively to its own disjoint even row band `[cy0..cy1]`.
        unsafe {
            let ctx = &*(ctx_ptr as *const OneToOneCtx<'_>);
            let cy0 = ctx.y0 + chunk_idx * ctx.rows_per_chunk;
            if cy0 >= ctx.y1 {
                return;
            }
            let cy1 = (cy0 + ctx.rows_per_chunk).min(ctx.y1);
            let rows = cy1 - cy0;
            let y_chunk =
                std::slice::from_raw_parts_mut(ctx.y_ptr.add(cy0 * ctx.dw), rows * ctx.dw);
            let u_chunk = std::slice::from_raw_parts_mut(
                ctx.u_ptr.add((cy0 / 2) * ctx.uv_w),
                (rows / 2) * ctx.uv_w,
            );
            let v_chunk = std::slice::from_raw_parts_mut(
                ctx.v_ptr.add((cy0 / 2) * ctx.uv_w),
                (rows / 2) * ctx.uv_w,
            );
            convert_1to1_slice(
                ctx.src,
                ctx.stride,
                ctx.is_bgra,
                ctx.dw,
                ctx.uv_w,
                ctx.x0,
                ctx.x1,
                cy0,
                rows,
                y_chunk,
                u_chunk,
                v_chunk,
            );
        }
    }

    let ctx = OneToOneCtx {
        src,
        stride,
        is_bgra,
        dw,
        uv_w,
        x0,
        x1,
        y0,
        y1,
        rows_per_chunk,
        y_ptr: y_plane.as_mut_ptr(),
        u_ptr: u_plane.as_mut_ptr(),
        v_ptr: v_plane.as_mut_ptr(),
    };
    pool.execute_chunks(actual_chunks, (&raw const ctx).cast(), run_1to1);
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
/// / Y-inverted path), parallelized across persistent worker threads.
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

    let cache = BilinearScaleCache::build(src_w, src_h, src_stride, dst_w, dst_h, y_invert);
    cache.convert_region(src, is_bgra, 0, dst_w as usize, 0, dst_h as usize, yuv);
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

    #[test]
    fn ping_pong_damage_tracker_propagates_deltas_to_alternate_buffer() {
        let mut tracker = PingPongDamageTracker::default();
        // Frame 0 on slot 0: must request full damage
        assert_eq!(
            tracker.take_arm_damage(0, 1920, 1080),
            vec![DamageRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }]
        );
        tracker.on_ready(0, &[], true, 1920, 1080);

        // Frame 1 on slot 1: still never captured -> must request full damage
        assert_eq!(
            tracker.take_arm_damage(1, 1920, 1080),
            vec![DamageRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }]
        );
        let d1 = DamageRect {
            x: 100,
            y: 200,
            width: 320,
            height: 180,
        };
        tracker.on_ready(1, &[d1], false, 1920, 1080);

        // Frame 2 on slot 0: only stale by d1 (slot 0 held frame 0, slot 1 got frame 1)
        assert_eq!(tracker.take_arm_damage(0, 1920, 1080), vec![d1]);
        let d2 = DamageRect {
            x: 1800,
            y: 1000,
            width: 200,  // extends past 1920 -> must be clamped to 120!
            height: 200, // extends past 1080 -> must be clamped to 80!
        };
        tracker.on_ready(0, &[d2], false, 1920, 1080);

        // Frame 3 on slot 1: stale by clamped d2
        assert_eq!(
            tracker.take_arm_damage(1, 1920, 1080),
            vec![DamageRect {
                x: 1800,
                y: 1000,
                width: 120,
                height: 80,
            }]
        );
    }

    #[test]
    fn scaled_damage_rect_is_bit_exact_with_full_frame_bilinear_conversion() {
        // Test realistic cockpit non-integer scale ratios:
        // 1920x1080 -> 1264x710 (scaled down to 192x108 -> 126x70) and 192x72 -> 188x70
        for &(sw, sh, dw, dh, is_bgra) in &[
            (192u32, 108u32, 126u32, 70u32, true),
            (192u32, 72u32, 188u32, 70u32, false),
            (384u32, 216u32, 256u32, 144u32, true),
        ] {
            let stride = sw * 4;
            let mut src = vec![0u8; (stride * sh) as usize];
            for y in 0..sh {
                for x in 0..sw {
                    let off = (y * stride + x * 4) as usize;
                    src[off] = ((x * 7 + y * 3) & 0xFF) as u8;
                    src[off + 1] = ((x * 5 + y * 11) & 0xFF) as u8;
                    src[off + 2] = ((x * 13 + y * 17) & 0xFF) as u8;
                    src[off + 3] = 255;
                }
            }
            let cache = BilinearScaleCache::build(sw, sh, stride, dw, dh, false);
            let mut yuv_inc = vec![0u8; (dw * dh * 3 / 2) as usize];
            cache.convert_region(&src, is_bgra, 0, dw as usize, 0, dh as usize, &mut yuv_inc);

            // Patch a small interior + edge damage rect in `src`
            let patch = DamageRect {
                x: 37,
                y: 19,
                width: 41,
                height: 23,
            };
            for y in patch.y..(patch.y + patch.height) {
                for x in patch.x..(patch.x + patch.width) {
                    let off = (y * stride + x * 4) as usize;
                    src[off] = 240;
                    src[off + 1] = 80;
                    src[off + 2] = 190;
                }
            }

            let (dx0, dx1, dy0, dy1) = cache.map_src_damage(patch).expect("mapped damage");
            assert!(
                (dx1 - dx0) * (dy1 - dy0) < (dw as usize * dh as usize) / 2,
                "partial damage must not degenerate to full frame"
            );
            cache.convert_region(&src, is_bgra, dx0, dx1, dy0, dy1, &mut yuv_inc);

            let mut yuv_full = vec![0u8; (dw * dh * 3 / 2) as usize];
            convert_full_to_yuv420p(&src, sw, sh, stride, is_bgra, false, &mut yuv_full, dw, dh);
            assert_eq!(
                yuv_inc, yuv_full,
                "incremental scaled damage must match full-frame bilinear bit-for-bit ({sw}x{sh}->{dw}x{dh})"
            );
        }
    }

    #[test]
    fn coalesce_dst_rects_merges_overlaps_and_collapses_near_full() {
        let merged = coalesce_dst_rects(&[(0, 100, 0, 100), (50, 150, 50, 150)], 1920, 1080);
        assert_eq!(merged, vec![(0, 150, 0, 150)]);

        // A single clean rect is kept exact rather than needlessly expanding work.
        let single = coalesce_dst_rects(&[(0, 1920, 0, 800)], 1920, 1080);
        assert_eq!(single, vec![(0, 1920, 0, 800)]);

        // Multiple disjoint rects covering >= 65% of the frame collapse into one full pass.
        let near_full = coalesce_dst_rects(&[(0, 1920, 0, 500), (0, 1920, 700, 1080)], 1920, 1080);
        assert_eq!(near_full, vec![(0, 1920, 0, 1080)]);
    }
}

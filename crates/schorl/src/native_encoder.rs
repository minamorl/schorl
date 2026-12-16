//! Zero-delay H.264 Annex-B video encoder backed by `ffmpeg` (`libx264` or
//! `h264_vaapi`) with explicit BT.709 VUI color metadata and automatic TouchDeck
//! VCN 3.1.2 coexistence detection.
//!
//! Consumes planar BT.709 `yuv420p` (I420) directly from `WindowAtlas` (cutting
//! pipe bandwidth 2.67x vs `bgr0` and removing `swscale` CPU overhead) and uses
//! FLV container framing (`-f flv -flush_packets 1 pipe:1`) so every written
//! frame produces exactly one complete length-delimited H.264 Access Unit with
//! zero next-frame buffering delay.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

/// Target Linux pipe capacity (1 MiB) for raw 4K YUV/NV12 stdin streaming.
const STDIN_PIPE_BYTES: usize = 1024 * 1024;
/// Target Linux pipe capacity (256 KiB) for encoded H.264 FLV stdout streaming.
const STDOUT_PIPE_BYTES: usize = 256 * 1024;

/// Maximum frames allowed concurrently in-flight inside [`PipelinedH264Encoder`].
///
/// Keeping this strictly bounded to `2` allows `stdin` raw-frame piping and
/// filter/hwupload to overlap with active encoding while capping pipeline depth
/// to at most one extra frame slot.
pub const DEFAULT_MAX_IN_FLIGHT: usize = 2;

#[cfg(target_os = "linux")]
fn try_enlarge_pipe(fd: std::os::fd::RawFd, bytes: usize) {
    // Verified from `/usr/include/x86_64-linux-gnu/bits/fcntl-linux.h`.
    const F_SETPIPE_SZ: std::ffi::c_int = 1031;
    unsafe extern "C" {
        fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
    }
    // SAFETY: `fd` is a valid open pipe descriptor owned by the caller; `F_SETPIPE_SZ`
    // is best-effort and safely returns an error (ignored) if above `pipe-max-size`.
    let _ = unsafe { fcntl(fd, F_SETPIPE_SZ, bytes as std::ffi::c_int) };
}

#[cfg(not(target_os = "linux"))]
fn try_enlarge_pipe(_fd: std::os::fd::RawFd, _bytes: usize) {}

/// Interleave planar `yuv420p` U and V planes into packed NV12 chroma (`[U0, V0, ...]`).
pub fn interleave_uv_to_nv12(u_plane: &[u8], v_plane: &[u8], dst_uv: &mut [u8]) {
    for ((&u, &v), pair) in u_plane
        .iter()
        .zip(v_plane.iter())
        .zip(dst_uv.chunks_exact_mut(2))
    {
        pair[0] = u;
        pair[1] = v;
    }
}

fn write_raw_frame_to_stdin(
    stdin: &mut ChildStdin,
    yuv: &[u8],
    width: u32,
    height: u32,
    input_nv12: bool,
    nv12_uv_scratch: &mut Vec<u8>,
) -> io::Result<()> {
    if !input_nv12 {
        stdin.write_all(yuv)?;
        return Ok(());
    }
    let y_len = (width as usize) * (height as usize);
    let uv_len = ((width as usize) / 2) * ((height as usize) / 2);
    if nv12_uv_scratch.len() != uv_len * 2 {
        nv12_uv_scratch.resize(uv_len * 2, 128);
    }
    interleave_uv_to_nv12(
        &yuv[y_len..y_len + uv_len],
        &yuv[y_len + uv_len..y_len + 2 * uv_len],
        nv12_uv_scratch,
    );
    stdin.write_all(&yuv[..y_len])?;
    stdin.write_all(nv12_uv_scratch)?;
    Ok(())
}

/// Selected host H.264 encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderBackend {
    /// Hardware VAAPI H.264 on `/dev/dri/renderD128` (zero B-frames, low latency).
    Vaapi,
    /// Software `libx264` ultrafast zerolatency (zero VCN contention with TouchDeck).
    Libx264,
}

impl EncoderBackend {
    /// Human-readable label for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vaapi => "h264_vaapi",
            Self::Libx264 => "libx264",
        }
    }
}

/// Default quantization parameter (`QP` / `CRF`) tuned for razor-sharp terminal
/// and editor typography over USB (`adb reverse`) and LAN Wi-Fi.
pub const DEFAULT_QUALITY_QP: u8 = 16;

/// Default keyframe interval (frames at 60 fps -> 1.0s recovery on Wi-Fi).
pub const DEFAULT_GOP_FRAMES: u32 = 60;

/// Default VBV ceiling (Mbps) applied automatically when listening on LAN/Wi-Fi
/// (`0.0.0.0` / non-loopback) to eliminate wireless burst stutter while keeping
/// 4K desktop typography razor-sharp.
pub const DEFAULT_WIFI_MAX_BITRATE_MBPS: u32 = 40;

/// Full H.264 encoder configuration options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderOptions {
    /// Hardware VAAPI or CPU `libx264`.
    pub backend: EncoderBackend,
    /// Quantization parameter / CRF (`10..=32`).
    pub qp: u8,
    /// Optional VBV max bitrate cap in Mbps (`None` = uncapped CQP/CRF).
    pub max_bitrate_mbps: Option<u32>,
    /// Keyframe (IDR) interval in frames (`15..=300`).
    pub gop: u32,
}

impl EncoderOptions {
    /// Build default options for `backend` and `qp`.
    pub const fn new(backend: EncoderBackend, qp: u8) -> Self {
        Self {
            backend,
            qp,
            max_bitrate_mbps: None,
            gop: DEFAULT_GOP_FRAMES,
        }
    }
}

/// Pure classifier for whether `touchdeck-usb-session.service` is actively
/// consuming the shared RDNA2 VCN 3.1.2 hardware video encoder.
///
/// When TouchDeck runs in `--video-off` / `--pen-only` mode, VCN utilization is
/// 0% and `h264_vaapi` is safe to select for 60 FPS 4K Quest 3 streaming.
pub fn touchdeck_unit_uses_vcn(active_state: &str, description: &str, exec_start: &str) -> bool {
    let active = matches!(
        active_state.trim().to_ascii_lowercase().as_str(),
        "active" | "activating" | "reloading"
    );
    if !active {
        return false;
    }
    let desc_lower = description.to_ascii_lowercase();
    if desc_lower.contains("video-off")
        || desc_lower.contains("video off")
        || desc_lower.contains("pen-only")
        || desc_lower.contains("pen only")
    {
        return false;
    }
    let has_video_off_flag = exec_start
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | ',' | '[' | ']' | '='))
        .any(|tok| tok == "--video-off" || tok == "--pen-only");
    !has_video_off_flag
}

/// Inspect `touchdeck-usb-session.service` via `systemctl --user show` and
/// return `true` ONLY when it is actively encoding video on the shared VCN
/// (returns `false` when inactive OR running in `--video-off` pen-only mode).
pub fn is_touchdeck_vcn_active() -> bool {
    let Ok(output) = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "touchdeck-usb-session.service",
            "--property=ActiveState,Description,ExecStart",
            "--no-pager",
        ])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut active_state = "";
    let mut description = "";
    let mut exec_start = "";
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("ActiveState=") {
            active_state = v;
        } else if let Some(v) = line.strip_prefix("Description=") {
            description = v;
        } else if let Some(v) = line.strip_prefix("ExecStart=") {
            exec_start = v;
        }
    }
    touchdeck_unit_uses_vcn(active_state, description, exec_start)
}

/// One encoded H.264 Annex-B Access Unit emitted by [`NativeH264Encoder`].
#[derive(Debug, Clone)]
pub struct EncodedUnit {
    /// `true` when this unit is an IDR keyframe (with SPS + PPS prepended).
    pub is_keyframe: bool,
    /// Complete Annex-B byte stream (`00 00 00 01` prefixed NAL units).
    pub annex_b: Vec<u8>,
}

/// Reusable FLV H.264 Access Unit reader avoiding per-frame tag buffer allocation.
struct FlvH264Reader {
    stdout: BufReader<ChildStdout>,
    header_read: bool,
    sps_pps_annex_b: Vec<u8>,
    nal_len_size: usize,
    tag_scratch: Vec<u8>,
}

impl FlvH264Reader {
    fn new(stdout: ChildStdout) -> Self {
        Self {
            stdout: BufReader::with_capacity(STDOUT_PIPE_BYTES, stdout),
            header_read: false,
            sps_pps_annex_b: Vec::new(),
            nal_len_size: 4,
            tag_scratch: Vec::with_capacity(256 * 1024),
        }
    }

    fn read_next_unit(&mut self) -> io::Result<EncodedUnit> {
        // FLV file header (9 bytes + 4-byte PreviousTagSize0) precedes the first tag.
        if !self.header_read {
            let mut flv_hdr = [0u8; 13];
            self.stdout.read_exact(&mut flv_hdr)?;
            if &flv_hdr[0..3] != b"FLV" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected FLV header: {:02x?}", &flv_hdr[0..4]),
                ));
            }
            self.header_read = true;
        }

        loop {
            let mut tag_hdr = [0u8; 11];
            self.stdout.read_exact(&mut tag_hdr)?;
            let tag_type = tag_hdr[0] & 0x1F;
            let data_size = ((tag_hdr[1] as usize) << 16)
                | ((tag_hdr[2] as usize) << 8)
                | (tag_hdr[3] as usize);

            if self.tag_scratch.len() < data_size {
                self.tag_scratch.resize(data_size, 0);
            }
            let data = &mut self.tag_scratch[..data_size];
            if data_size > 0 {
                self.stdout.read_exact(data)?;
            }
            let mut prev_size = [0u8; 4];
            self.stdout.read_exact(&mut prev_size)?;

            if tag_type != 9 || data_size < 5 {
                // Skip script metadata / non-video tags.
                continue;
            }

            let frame_type = (data[0] >> 4) & 0x0F;
            let codec_id = data[0] & 0x0F;
            let avc_packet_type = data[1];
            if codec_id != 7 {
                continue;
            }

            if avc_packet_type == 0 {
                let (nal_len_size, sps_pps) = parse_avc_decoder_config(&data[5..data_size])?;
                self.nal_len_size = nal_len_size;
                self.sps_pps_annex_b = sps_pps;
                continue;
            }

            if avc_packet_type == 1 {
                let is_keyframe = frame_type == 1;
                let annex_b = avcc_to_annex_b(
                    &data[5..data_size],
                    self.nal_len_size,
                    if is_keyframe {
                        Some(&self.sps_pps_annex_b)
                    } else {
                        None
                    },
                )?;
                return Ok(EncodedUnit {
                    is_keyframe,
                    annex_b,
                });
            }
        }
    }
}

/// Persistent low-latency `ffmpeg` H.264 encoder process.
pub struct NativeH264Encoder {
    ffmpeg_bin: String,
    width: u32,
    height: u32,
    options: EncoderOptions,
    input_nv12: bool,
    child: Child,
    stdin: ChildStdin,
    reader: FlvH264Reader,
    nv12_uv_scratch: Vec<u8>,
    frames_encoded: u64,
}

impl std::fmt::Debug for NativeH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeH264Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("backend", &self.options.backend)
            .field("qp", &self.options.qp)
            .field("max_bitrate_mbps", &self.options.max_bitrate_mbps)
            .field("gop", &self.options.gop)
            .field("input_nv12", &self.input_nv12)
            .field("frames_encoded", &self.frames_encoded)
            .finish_non_exhaustive()
    }
}

impl NativeH264Encoder {
    /// Start an encoder for `width x height` planar BT.709 `yuv420p` frames.
    pub fn start(
        ffmpeg_bin: impl Into<String>,
        width: u32,
        height: u32,
        backend: EncoderBackend,
    ) -> io::Result<Self> {
        Self::start_with_qp(ffmpeg_bin, width, height, backend, DEFAULT_QUALITY_QP)
    }

    /// Start an encoder with an explicit `qp` / `crf` quality value (`10..=32`).
    pub fn start_with_qp(
        ffmpeg_bin: impl Into<String>,
        width: u32,
        height: u32,
        backend: EncoderBackend,
        qp: u8,
    ) -> io::Result<Self> {
        Self::start_with_options(ffmpeg_bin, width, height, EncoderOptions::new(backend, qp))
    }

    /// Start an encoder with full [`EncoderOptions`] (including optional Wi-Fi VBV cap).
    pub fn start_with_options(
        ffmpeg_bin: impl Into<String>,
        width: u32,
        height: u32,
        mut options: EncoderOptions,
    ) -> io::Result<Self> {
        let ffmpeg_bin = ffmpeg_bin.into();
        options.qp = options.qp.clamp(10, 32);
        options.gop = options.gop.clamp(15, 300);
        options.max_bitrate_mbps = options
            .max_bitrate_mbps
            .filter(|&m| m > 0)
            .map(|m| m.clamp(5, 200));
        let input_nv12 = options.backend == EncoderBackend::Vaapi;
        let mut child = spawn_ffmpeg_with_pix_fmt(&ffmpeg_bin, width, height, options, input_nv12)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("ffmpeg stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("ffmpeg stdout unavailable"))?;
        try_enlarge_pipe(stdin.as_raw_fd(), STDIN_PIPE_BYTES);
        try_enlarge_pipe(stdout.as_raw_fd(), STDOUT_PIPE_BYTES);
        Ok(Self {
            ffmpeg_bin,
            width,
            height,
            options,
            input_nv12,
            child,
            stdin,
            reader: FlvH264Reader::new(stdout),
            nv12_uv_scratch: Vec::new(),
            frames_encoded: 0,
        })
    }

    /// Which encoder backend is active.
    pub const fn backend(&self) -> EncoderBackend {
        self.options.backend
    }

    /// Active QP / CRF quality setting.
    pub const fn qp(&self) -> u8 {
        self.options.qp
    }

    /// Active VBV bitrate ceiling in Mbps (if configured).
    pub const fn max_bitrate_mbps(&self) -> Option<u32> {
        self.options.max_bitrate_mbps
    }

    /// Restart the `ffmpeg` pipeline so the very next [`Self::encode_yuv420p`] call
    /// emits a fresh SPS + PPS + IDR keyframe immediately.
    pub fn reset_for_keyframe(&mut self) -> io::Result<()> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let restarted = Self::start_with_options(
            self.ffmpeg_bin.clone(),
            self.width,
            self.height,
            self.options,
        )?;
        *self = restarted;
        Ok(())
    }

    /// Encode one `width * height * 3 / 2` planar BT.709 `yuv420p` frame and
    /// synchronously return its Annex-B Access Unit.
    pub fn encode_yuv420p(&mut self, yuv: &[u8]) -> io::Result<EncodedUnit> {
        let expected = (self.width as usize) * (self.height as usize) * 3 / 2;
        if yuv.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("yuv420p len {} != expected {}", yuv.len(), expected),
            ));
        }

        write_raw_frame_to_stdin(
            &mut self.stdin,
            yuv,
            self.width,
            self.height,
            self.input_nv12,
            &mut self.nv12_uv_scratch,
        )?;
        if self.frames_encoded == 0 {
            // Prime ffmpeg's 1-frame rawvideo pipeline so the initial IDR flushes immediately.
            write_raw_frame_to_stdin(
                &mut self.stdin,
                yuv,
                self.width,
                self.height,
                self.input_nv12,
                &mut self.nv12_uv_scratch,
            )?;
        }
        self.stdin.flush()?;

        let unit = self.reader.read_next_unit()?;
        self.frames_encoded += 1;
        Ok(unit)
    }
}

impl Drop for NativeH264Encoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Host-side per-frame timing attribution carried across [`PipelinedH264Encoder`].
#[derive(Debug, Clone, Copy)]
pub struct EncodeFrameStamp {
    /// Monotonic instant when the earliest dirty panel finished capture (`ready_at`).
    pub capture_ready_at: Instant,
    /// Monotonic instant when atlas assembly handed the frame to the encoder mailbox.
    pub submitted_at: Instant,
    /// Time spent blitting dirty panels into the atlas buffer (ms).
    pub blit_ms: f32,
    /// Monotonic instant when the writer thread began piping raw bytes to `ffmpeg`.
    pub pipe_start_at: Instant,
    /// Time spent writing raw YUV/NV12 bytes to `ffmpeg` stdin (ms).
    pub pipe_write_ms: f32,
    /// Whether this frame was a tail-flush duplicate to drain ffmpeg's 1-frame internal buffer.
    pub is_tail_flush: bool,
}

/// One encoded H.264 Access Unit emitted by [`PipelinedH264Encoder`] with
/// per-stage attribution timings.
#[derive(Debug)]
pub struct PipelinedEncodedFrame {
    /// Encoded H.264 Annex-B Access Unit.
    pub unit: EncodedUnit,
    /// Frame timing stamps from capture through pipe write.
    pub stamp: EncodeFrameStamp,
    /// Monotonic instant when the encoded unit finished reading and AVCC->Annex-B conversion.
    pub encoded_at: Instant,
    /// Time elapsed from `pipe_start_at` until `encoded_at` (ms).
    pub encode_ms: f32,
    /// Encoder backend that produced this unit.
    pub backend: EncoderBackend,
    /// Remaining frames in-flight inside `ffmpeg` immediately after this unit completed.
    pub in_flight_after: usize,
}

/// Output item emitted by [`PipelinedH264Encoder`]'s reader thread.
#[derive(Debug)]
pub enum PipelinedEncoderEvent {
    /// A newly encoded H.264 Annex-B Access Unit.
    Frame(PipelinedEncodedFrame),
    /// The underlying `ffmpeg` pipeline terminated or failed.
    Error(io::Error),
}

struct PendingSubmission {
    buf_tag: usize,
    yuv: Vec<u8>,
    stamp: EncodeFrameStamp,
}

struct PipelineShared {
    pending: Option<PendingSubmission>,
    recycled_yuv: Vec<(usize, Vec<u8>)>,
    in_flight: VecDeque<(u64, EncodeFrameStamp)>,
    next_seq: u64,
    stop: bool,
    failed: bool,
    max_in_flight: usize,
    coalesced_submissions: u64,
    event_notify: Option<Arc<(Mutex<u64>, Condvar)>>,
}

fn signal_event_notify(notify: Option<&Arc<(Mutex<u64>, Condvar)>>) {
    if let Some(pair) = notify {
        let mut seq = pair.0.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        pair.1.notify_one();
    }
}

/// Pipelined asynchronous `ffmpeg` H.264 encoder decoupling `stdin` raw-frame
/// piping, `ffmpeg` encoding, and `stdout` FLV->Annex-B reading across dedicated
/// threads while strictly bounding in-flight depth (`<= max_in_flight`) and
/// superseding stale unsubmitted frames in a 1-slot latest-frame mailbox.
pub struct PipelinedH264Encoder {
    width: u32,
    height: u32,
    options: EncoderOptions,
    max_in_flight: usize,
    shared: Arc<(Mutex<PipelineShared>, Condvar)>,
    child: Arc<Mutex<Child>>,
    writer_handle: Option<JoinHandle<()>>,
    reader_handle: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<PipelinedEncoderEvent>,
    frames_submitted: AtomicU64,
    stopped: AtomicBool,
}

impl std::fmt::Debug for PipelinedH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelinedH264Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("backend", &self.options.backend)
            .field("qp", &self.options.qp)
            .field("max_bitrate_mbps", &self.options.max_bitrate_mbps)
            .field("gop", &self.options.gop)
            .field("max_in_flight", &self.max_in_flight)
            .finish_non_exhaustive()
    }
}

impl PipelinedH264Encoder {
    /// Start a pipelined encoder with `max_in_flight` bounded to `1..=4`
    /// (typically [`DEFAULT_MAX_IN_FLIGHT`] = `2`) and output channel capacity `output_bound`.
    pub fn start(
        ffmpeg_bin: impl Into<String>,
        width: u32,
        height: u32,
        mut options: EncoderOptions,
        max_in_flight: usize,
        output_bound: usize,
    ) -> io::Result<Self> {
        let ffmpeg_bin = ffmpeg_bin.into();
        options.qp = options.qp.clamp(10, 32);
        options.gop = options.gop.clamp(15, 300);
        options.max_bitrate_mbps = options
            .max_bitrate_mbps
            .filter(|&m| m > 0)
            .map(|m| m.clamp(5, 200));
        let max_in_flight = max_in_flight.clamp(1, 4);
        let output_bound = output_bound.clamp(1, 4);
        let input_nv12 = options.backend == EncoderBackend::Vaapi;

        let mut child = spawn_ffmpeg_with_pix_fmt(&ffmpeg_bin, width, height, options, input_nv12)?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("ffmpeg stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("ffmpeg stdout unavailable"))?;
        try_enlarge_pipe(stdin.as_raw_fd(), STDIN_PIPE_BYTES);
        try_enlarge_pipe(stdout.as_raw_fd(), STDOUT_PIPE_BYTES);

        let shared = Arc::new((
            Mutex::new(PipelineShared {
                pending: None,
                recycled_yuv: Vec::with_capacity(4),
                in_flight: VecDeque::with_capacity(max_in_flight + 1),
                next_seq: 1,
                stop: false,
                failed: false,
                max_in_flight,
                coalesced_submissions: 0,
                event_notify: None,
            }),
            Condvar::new(),
        ));
        let child_arc = Arc::new(Mutex::new(child));
        let (tx, rx) = mpsc::sync_channel(output_bound);

        // Writer thread: pulls latest pending frame when in-flight < max_in_flight,
        // reserves its in-flight slot BEFORE writing to stdin (eliminating any
        // reader/writer race), streams raw YUV/NV12 to ffmpeg stdin, and immediately
        // recycles the YUV buffer.
        let shared_w = Arc::clone(&shared);
        let tx_w = tx.clone();
        let writer_handle = thread::Builder::new()
            .name("schorl-enc-in".to_owned())
            .spawn(move || {
                let mut nv12_scratch = Vec::new();
                let mut written_frames = 0u64;
                loop {
                    let item = {
                        let mut g = shared_w.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !g.stop
                            && !g.failed
                            && (g.pending.is_none() || g.in_flight.len() >= g.max_in_flight)
                        {
                            g = shared_w.1.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                        if g.stop || g.failed {
                            break;
                        }
                        g.pending.take().map(|mut req| {
                            let seq = g.next_seq;
                            g.next_seq = g.next_seq.wrapping_add(1);
                            req.stamp.pipe_start_at = Instant::now();
                            g.in_flight.push_back((seq, req.stamp));
                            (seq, req)
                        })
                    };
                    let Some((seq, req)) = item else {
                        continue;
                    };

                    let t_pipe = req.stamp.pipe_start_at;
                    let write_res = (|| -> io::Result<()> {
                        write_raw_frame_to_stdin(
                            &mut stdin,
                            &req.yuv,
                            width,
                            height,
                            input_nv12,
                            &mut nv12_scratch,
                        )?;
                        if written_frames == 0 {
                            // Prime ffmpeg's 1-frame rawvideo pipeline so initial IDR flushes immediately.
                            write_raw_frame_to_stdin(
                                &mut stdin,
                                &req.yuv,
                                width,
                                height,
                                input_nv12,
                                &mut nv12_scratch,
                            )?;
                        }
                        stdin.flush()
                    })();
                    let pipe_write_ms = t_pipe.elapsed().as_secs_f32() * 1000.0;

                    match write_res {
                        Ok(()) => {
                            written_frames += 1;
                            let notify = {
                                let mut g = shared_w.0.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some((_, st)) =
                                    g.in_flight.iter_mut().find(|(s, _)| *s == seq)
                                {
                                    st.pipe_write_ms = pipe_write_ms;
                                }
                                if g.recycled_yuv.len() < 4 {
                                    g.recycled_yuv.push((req.buf_tag, req.yuv));
                                }
                                shared_w.1.notify_all();
                                g.event_notify.clone()
                            };
                            signal_event_notify(notify.as_ref());
                        }
                        Err(e) => {
                            let notify = {
                                let mut g = shared_w.0.lock().unwrap_or_else(|e| e.into_inner());
                                g.failed = true;
                                g.in_flight.retain(|(s, _)| *s != seq);
                                if g.recycled_yuv.len() < 4 {
                                    g.recycled_yuv.push((req.buf_tag, req.yuv));
                                }
                                shared_w.1.notify_all();
                                g.event_notify.clone()
                            };
                            let _ = tx_w.try_send(PipelinedEncoderEvent::Error(e));
                            signal_event_notify(notify.as_ref());
                            break;
                        }
                    }
                }
                drop(stdin);
            })?;

        // Reader thread: reads FLV H.264 tags continuously and emits Annex-B units
        // with per-stage timing attribution as soon as each frame completes.
        let shared_r = Arc::clone(&shared);
        let backend = options.backend;
        let reader_handle = thread::Builder::new()
            .name("schorl-enc-out".to_owned())
            .spawn(move || {
                let mut reader = FlvH264Reader::new(stdout);
                loop {
                    match reader.read_next_unit() {
                        Ok(unit) => {
                            let encoded_at = Instant::now();
                            let (stamp, in_flight_after, stopping, notify) = {
                                let mut g = shared_r.0.lock().unwrap_or_else(|e| e.into_inner());
                                let st = g.in_flight.pop_front().map_or(
                                    EncodeFrameStamp {
                                        capture_ready_at: encoded_at,
                                        submitted_at: encoded_at,
                                        blit_ms: 0.0,
                                        pipe_start_at: encoded_at,
                                        pipe_write_ms: 0.0,
                                        is_tail_flush: false,
                                    },
                                    |(_, st)| st,
                                );
                                let left = g.in_flight.len();
                                let stop = g.stop;
                                let notify = g.event_notify.clone();
                                shared_r.1.notify_all();
                                (st, left, stop, notify)
                            };
                            if stopping {
                                break;
                            }
                            let encode_ms =
                                encoded_at.duration_since(stamp.pipe_start_at).as_secs_f32()
                                    * 1000.0;
                            let frame = PipelinedEncodedFrame {
                                unit,
                                stamp,
                                encoded_at,
                                encode_ms,
                                backend,
                                in_flight_after,
                            };
                            if tx.send(PipelinedEncoderEvent::Frame(frame)).is_err() {
                                break;
                            }
                            signal_event_notify(notify.as_ref());
                        }
                        Err(e) => {
                            let (stopping, notify) = {
                                let mut g = shared_r.0.lock().unwrap_or_else(|e| e.into_inner());
                                let s = g.stop;
                                g.failed = true;
                                shared_r.1.notify_all();
                                (s, g.event_notify.clone())
                            };
                            if !stopping {
                                let _ = tx.try_send(PipelinedEncoderEvent::Error(e));
                                signal_event_notify(notify.as_ref());
                            }
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            width,
            height,
            options,
            max_in_flight,
            shared,
            child: child_arc,
            writer_handle: Some(writer_handle),
            reader_handle: Some(reader_handle),
            rx,
            frames_submitted: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
        })
    }

    /// Active encoder backend.
    pub const fn backend(&self) -> EncoderBackend {
        self.options.backend
    }

    /// Active QP / CRF quality setting.
    pub const fn qp(&self) -> u8 {
        self.options.qp
    }

    /// Active VBV bitrate ceiling in Mbps (if configured).
    pub const fn max_bitrate_mbps(&self) -> Option<u32> {
        self.options.max_bitrate_mbps
    }

    /// Configured `(width, height)`.
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Maximum bounded in-flight frame depth.
    pub const fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    /// Submit `(buf_tag, yuv)` into the 1-slot latest-frame mailbox.
    ///
    /// Never blocks on `ffmpeg`. If a previous unsubmitted frame was still waiting
    /// in the mailbox, returns that superseded `(buf_tag, Vec<u8>)` immediately
    /// for reuse so stale frames never accumulate latency or memory.
    pub fn submit_latest(
        &self,
        buf_tag: usize,
        yuv: Vec<u8>,
        stamp: EncodeFrameStamp,
    ) -> io::Result<Option<(usize, Vec<u8>)>> {
        let expected = (self.width as usize) * (self.height as usize) * 3 / 2;
        if yuv.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("yuv420p len {} != expected {}", yuv.len(), expected),
            ));
        }
        let mut g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.failed || g.stop {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pipelined encoder is not running",
            ));
        }
        let replaced = g
            .pending
            .replace(PendingSubmission {
                buf_tag,
                yuv,
                stamp,
            })
            .map(|old| {
                g.coalesced_submissions += 1;
                (old.buf_tag, old.yuv)
            });
        self.frames_submitted.fetch_add(1, Ordering::Relaxed);
        self.shared.1.notify_all();
        Ok(replaced)
    }

    /// Pop a previously submitted `(buf_tag, yuv)` recycled by the writer thread
    /// after `stdin.write_all` completed.
    pub fn pop_recycled_yuv(&self) -> Option<(usize, Vec<u8>)> {
        let mut g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        g.recycled_yuv.pop()
    }

    /// Drain all recycled `(buf_tag, yuv)` buffers back into `out`.
    pub fn drain_recycled_yuv(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        let mut g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        out.append(&mut g.recycled_yuv);
    }

    /// Non-blocking poll for the next encoded frame or error event.
    pub fn try_recv(&self) -> Result<PipelinedEncoderEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    /// Blocking receive with timeout (used in tests and synchronous callers).
    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<PipelinedEncoderEvent, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Current `(in_flight_count, has_pending_mailbox, coalesced_total)` snapshot.
    pub fn queue_stats(&self) -> (usize, bool, u64) {
        let g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.in_flight.len(),
            g.pending.is_some(),
            g.coalesced_submissions,
        )
    }

    /// Whether the writer can immediately accept and begin piping a new frame
    /// without coalescing or waiting on in-flight capacity.
    pub fn has_capacity(&self) -> bool {
        let g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        !g.failed && !g.stop && g.pending.is_none() && g.in_flight.len() < g.max_in_flight
    }

    /// Attach an optional `(Mutex<u64>, Condvar)` wakeup signal notified whenever
    /// an encoded frame or error is produced or a YUV buffer is recycled.
    pub fn set_event_notify(&self, notify: Arc<(Mutex<u64>, Condvar)>) {
        let mut g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        g.event_notify = Some(notify);
    }

    /// Cleanly stop worker threads and terminate `ffmpeg`.
    pub fn shutdown(&mut self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut g = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            g.stop = true;
            g.pending = None;
            self.shared.1.notify_all();
        }
        if let Ok(mut ch) = self.child.lock() {
            let _ = ch.kill();
        }
        // Drain channel so reader cannot block on `sync_channel::send` during shutdown.
        while self.rx.try_recv().is_ok() {}
        if let Some(h) = self.writer_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Ok(mut ch) = self.child.lock() {
            let _ = ch.wait();
        }
    }
}

impl Drop for PipelinedH264Encoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Build the exact `ffmpeg` argument vector for `(width, height, options)`.
pub fn build_ffmpeg_args(width: u32, height: u32, options: EncoderOptions) -> Vec<String> {
    build_ffmpeg_args_with_input_nv12(width, height, options, false)
}

/// Build the `ffmpeg` argument vector with explicit `yuv420p` vs `nv12` rawvideo
/// input layout (enabling zero-swscale NV12 upload on `h264_vaapi`) and explicit
/// BT.709 TV-range color metadata before `-i` so FFmpeg does not auto-insert a
/// failing `auto_scale` filter around `hwupload`.
pub fn build_ffmpeg_args_with_input_nv12(
    width: u32,
    height: u32,
    options: EncoderOptions,
    input_nv12: bool,
) -> Vec<String> {
    let size = format!("{width}x{height}");
    let qp_str = options.qp.clamp(10, 32).to_string();
    let gop_str = options.gop.clamp(15, 300).to_string();
    let pix_fmt = if input_nv12 { "nv12" } else { "yuv420p" };
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-fflags",
        "nobuffer+flush_packets",
        "-flags",
        "low_delay",
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt,
        "-s",
        &size,
        "-r",
        "60",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
        "-i",
        "pipe:0",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    match options.backend {
        EncoderBackend::Vaapi => {
            args.extend(
                [
                    "-vaapi_device",
                    "/dev/dri/renderD128",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "h264_vaapi",
                    "-profile:v",
                    "high",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            if let Some(max_mbps) = options.max_bitrate_mbps {
                let avg_mbps = (max_mbps * 3 / 4).max(5);
                let buf_mbps = (max_mbps / 2).max(4);
                args.extend([
                    "-rc_mode".to_owned(),
                    "VBR".to_owned(),
                    "-b:v".to_owned(),
                    format!("{avg_mbps}M"),
                    "-maxrate".to_owned(),
                    format!("{max_mbps}M"),
                    "-bufsize".to_owned(),
                    format!("{buf_mbps}M"),
                ]);
            } else {
                args.extend([
                    "-rc_mode".to_owned(),
                    "CQP".to_owned(),
                    "-qp".to_owned(),
                    qp_str,
                ]);
            }
            args.extend([
                "-bf".to_owned(),
                "0".to_owned(),
                "-g".to_owned(),
                gop_str,
                "-async_depth".to_owned(),
                "1".to_owned(),
            ]);
        }
        EncoderBackend::Libx264 => {
            args.extend(
                [
                    "-c:v",
                    "libx264",
                    "-profile:v",
                    "high",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-x264-params",
                    "sliced-threads=1:rc-lookahead=0:sync-lookahead=0:bframes=0:repeat-headers=1:colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
                    "-crf",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            args.push(qp_str);
            if let Some(max_mbps) = options.max_bitrate_mbps {
                let buf_mbps = (max_mbps / 2).max(4);
                args.extend([
                    "-maxrate".to_owned(),
                    format!("{max_mbps}M"),
                    "-bufsize".to_owned(),
                    format!("{buf_mbps}M"),
                ]);
            }
            args.extend(["-bf".to_owned(), "0".to_owned(), "-g".to_owned(), gop_str]);
        }
    }

    args.extend(
        [
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-color_range",
            "tv",
            "-fps_mode",
            "passthrough",
            "-avioflags",
            "direct",
            "-flvflags",
            "no_duration_filesize",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-flush_packets",
            "1",
            "-f",
            "flv",
            "pipe:1",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    args
}

fn spawn_ffmpeg_with_pix_fmt(
    ffmpeg_bin: &str,
    width: u32,
    height: u32,
    options: EncoderOptions,
    input_nv12: bool,
) -> io::Result<Child> {
    let args = build_ffmpeg_args_with_input_nv12(width, height, options, input_nv12);
    Command::new(ffmpeg_bin)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

/// Parse an ISO 14496-15 `AVCDecoderConfigurationRecord` into `(nal_len_size, annex_b_sps_pps)`.
pub fn parse_avc_decoder_config(buf: &[u8]) -> io::Result<(usize, Vec<u8>)> {
    if buf.len() < 7 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "AVCDecoderConfigurationRecord too short",
        ));
    }
    let nal_len_size = ((buf[4] & 0x03) as usize) + 1;
    let num_sps = (buf[5] & 0x1F) as usize;
    let mut off = 6usize;
    let mut out = Vec::new();

    for _ in 0..num_sps {
        if off + 2 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated SPS"));
        }
        let len = u16::from_be_bytes([buf[off], buf[off + 1]]) as usize;
        off += 2;
        if off + len > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated SPS body",
            ));
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&buf[off..off + len]);
        off += len;
    }

    if off >= buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing PPS count",
        ));
    }
    let num_pps = buf[off] as usize;
    off += 1;
    for _ in 0..num_pps {
        if off + 2 > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated PPS"));
        }
        let len = u16::from_be_bytes([buf[off], buf[off + 1]]) as usize;
        off += 2;
        if off + len > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated PPS body",
            ));
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&buf[off..off + len]);
        off += len;
    }

    Ok((nal_len_size, out))
}

/// Convert length-prefixed AVCC NALU list to Annex-B, optionally prepending cached SPS/PPS.
pub fn avcc_to_annex_b(
    avcc: &[u8],
    nal_len_size: usize,
    prepend_sps_pps: Option<&[u8]>,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(avcc.len() + prepend_sps_pps.map_or(0, |s| s.len()) + 16);
    let mut has_sps = false;
    let mut has_pps = false;

    let mut off = 0usize;
    let mut nals = Vec::new();
    while off + nal_len_size <= avcc.len() {
        let mut nal_len = 0usize;
        for b in &avcc[off..off + nal_len_size] {
            nal_len = (nal_len << 8) | (*b as usize);
        }
        off += nal_len_size;
        if nal_len == 0 || off + nal_len > avcc.len() {
            break;
        }
        let nal = &avcc[off..off + nal_len];
        let nal_type = nal[0] & 0x1F;
        if nal_type == 7 {
            has_sps = true;
        } else if nal_type == 8 {
            has_pps = true;
        }
        nals.push(nal);
        off += nal_len;
    }

    if let Some(sps_pps) = prepend_sps_pps
        && !(has_sps && has_pps)
        && !sps_pps.is_empty()
    {
        out.extend_from_slice(sps_pps);
    }

    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }

    if out.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty H.264 access unit",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avc_config_and_annex_b_conversion_roundtrip() {
        let sps = [0x67u8, 0x42, 0x00, 0x1f];
        let pps = [0x68u8, 0xce, 0x3c, 0x80];
        let mut cfg = vec![1, 0x42, 0x00, 0x1f, 0xff, 0xe1];
        cfg.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(&sps);
        cfg.push(1);
        cfg.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(&pps);

        let (nal_len_size, sps_pps) = parse_avc_decoder_config(&cfg).expect("parse cfg");
        assert_eq!(nal_len_size, 4);
        assert_eq!(&sps_pps[0..4], &[0, 0, 0, 1]);
        assert_eq!(sps_pps[4] & 0x1F, 7);

        let idr = [0x65u8, 0x88, 0x84, 0x00];
        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&idr);

        let annex_b = avcc_to_annex_b(&avcc, nal_len_size, Some(&sps_pps)).expect("convert");
        assert_eq!(&annex_b[0..sps_pps.len()], &sps_pps[..]);
        assert_eq!(&annex_b[sps_pps.len()..sps_pps.len() + 4], &[0, 0, 0, 1]);
        assert_eq!(annex_b[sps_pps.len() + 4] & 0x1F, 5);
    }

    #[test]
    fn touchdeck_vcn_detection_allows_vaapi_in_video_off_mode() {
        // Real video-off service unit string observed on nixos
        assert!(!touchdeck_unit_uses_vcn(
            "active",
            "TouchDeck USB Video-Off Pen-Only Mode (HDMI-A-1)",
            "{ path=/.../touchdeck-usb ; argv[]=/.../touchdeck-usb --video-off --target-output HDMI-A-1 }"
        ));
        // Flag-only detection even with generic description
        assert!(!touchdeck_unit_uses_vcn(
            "active",
            "TouchDeck USB Session",
            "argv[]=/usr/bin/touchdeck-usb --pen-only --target-output HDMI-A-1"
        ));
        // Inactive service never consumes VCN
        assert!(!touchdeck_unit_uses_vcn(
            "inactive",
            "TouchDeck USB 120FPS Display",
            "argv[]=/usr/bin/touchdeck-usb --output TouchDeck-USB"
        ));
        // Active full video streaming TouchDeck DOES consume VCN -> keep libx264
        assert!(touchdeck_unit_uses_vcn(
            "active",
            "TouchDeck USB 120FPS Display",
            "argv[]=/usr/bin/touchdeck-usb --output TouchDeck-USB --fps 120"
        ));
    }

    #[test]
    fn ffmpeg_args_configure_vaapi_and_wifi_vbv_properly() {
        let vaapi_cqp =
            build_ffmpeg_args(3840, 2160, EncoderOptions::new(EncoderBackend::Vaapi, 16));
        assert!(vaapi_cqp.windows(2).any(|w| w == ["-rc_mode", "CQP"]));
        assert!(vaapi_cqp.windows(2).any(|w| w == ["-qp", "16"]));
        assert!(vaapi_cqp.windows(2).any(|w| w == ["-colorspace", "bt709"]));

        let vaapi_wifi = build_ffmpeg_args(
            3840,
            2160,
            EncoderOptions {
                backend: EncoderBackend::Vaapi,
                qp: 16,
                max_bitrate_mbps: Some(40),
                gop: 60,
            },
        );
        assert!(vaapi_wifi.windows(2).any(|w| w == ["-rc_mode", "VBR"]));
        assert!(vaapi_wifi.windows(2).any(|w| w == ["-maxrate", "40M"]));
        assert!(vaapi_wifi.windows(2).any(|w| w == ["-bufsize", "20M"]));
        assert!(vaapi_wifi.windows(2).any(|w| w == ["-g", "60"]));

        let x264_wifi = build_ffmpeg_args(
            3840,
            2160,
            EncoderOptions {
                backend: EncoderBackend::Libx264,
                qp: 16,
                max_bitrate_mbps: Some(36),
                gop: 60,
            },
        );
        assert!(x264_wifi.windows(2).any(|w| w == ["-crf", "16"]));
        assert!(x264_wifi.windows(2).any(|w| w == ["-maxrate", "36M"]));
        assert!(x264_wifi.windows(2).any(|w| w == ["-bufsize", "18M"]));

        let vaapi_nv12 = build_ffmpeg_args_with_input_nv12(
            3840,
            2160,
            EncoderOptions::new(EncoderBackend::Vaapi, 16),
            true,
        );
        assert!(vaapi_nv12.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        let input_idx = vaapi_nv12
            .iter()
            .position(|a| a == "-i")
            .expect("-i flag present");
        let before_input = &vaapi_nv12[..input_idx];
        let after_input = &vaapi_nv12[input_idx + 2..];
        for pair in [
            ["-color_primaries", "bt709"],
            ["-color_trc", "bt709"],
            ["-colorspace", "bt709"],
            ["-color_range", "tv"],
        ] {
            assert!(
                before_input.windows(2).any(|w| w == pair),
                "raw NV12 input missing {pair:?} before -i"
            );
            assert!(
                after_input.windows(2).any(|w| w == pair),
                "output VUI missing {pair:?} after -i"
            );
        }
    }

    #[test]
    fn interleave_uv_to_nv12_packs_chroma_pairs_in_order() {
        let u = [10u8, 20, 30, 40];
        let v = [110u8, 120, 130, 140];
        let mut dst = [0u8; 8];
        interleave_uv_to_nv12(&u, &v, &mut dst);
        assert_eq!(dst, [10, 110, 20, 120, 30, 130, 40, 140]);
    }

    #[test]
    fn pipelined_encoder_emits_idr_and_respects_ring_bounds() {
        let ffmpeg = std::env::var("SCHORL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
        let (w, h) = (320u32, 180u32);
        let frame_len = (w as usize) * (h as usize) * 3 / 2;
        let opts = EncoderOptions::new(EncoderBackend::Libx264, 16);
        let mut enc = PipelinedH264Encoder::start(&ffmpeg, w, h, opts, DEFAULT_MAX_IN_FLIGHT, 2)
            .expect("start pipelined libx264");

        // Submit 6 distinct moving frames and verify bounded in-flight depth and valid Annex-B output
        let mut received = 0usize;
        let mut got_idr = false;
        let mut pool: Vec<(usize, Vec<u8>)> = (0..3).map(|t| (t, vec![128u8; frame_len])).collect();
        for i in 0..6u8 {
            let (tag, mut buf) = pool
                .pop()
                .or_else(|| enc.pop_recycled_yuv())
                .unwrap_or_else(|| (0, vec![128u8; frame_len]));
            buf[..(w * h) as usize].fill(20 + i.wrapping_mul(30));
            let now = Instant::now();
            let stamp = EncodeFrameStamp {
                capture_ready_at: now,
                submitted_at: now,
                blit_ms: 0.1,
                pipe_start_at: now,
                pipe_write_ms: 0.0,
                is_tail_flush: false,
            };
            if let Some(reused) = enc.submit_latest(tag, buf, stamp).expect("submit") {
                pool.push(reused);
            }
            let (in_flight, _, _) = enc.queue_stats();
            assert!(
                in_flight <= DEFAULT_MAX_IN_FLIGHT,
                "in_flight {in_flight} exceeded bound {DEFAULT_MAX_IN_FLIGHT}"
            );
            // Receive the encoded unit to advance pipeline
            match enc
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("recv encoded unit")
            {
                PipelinedEncoderEvent::Frame(f) => {
                    assert!(!f.unit.annex_b.is_empty());
                    assert!(f.in_flight_after <= DEFAULT_MAX_IN_FLIGHT);
                    assert!(f.encode_ms >= 0.0);
                    if i == 0 {
                        assert!(f.unit.is_keyframe, "first frame must be an IDR keyframe");
                        got_idr = true;
                    }
                    received += 1;
                }
                PipelinedEncoderEvent::Error(e) => panic!("unexpected encoder error: {e}"),
            }
            if let Some(recycled) = enc.pop_recycled_yuv() {
                pool.push(recycled);
            }
        }
        assert!(got_idr);
        assert_eq!(received, 6);
        enc.shutdown();
    }

    #[test]
    fn pipelined_encoder_coalesces_stale_frames_and_bounds_in_flight_under_burst() {
        let ffmpeg = std::env::var("SCHORL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
        let (w, h) = (320u32, 180u32);
        let frame_len = (w as usize) * (h as usize) * 3 / 2;
        let opts = EncoderOptions::new(EncoderBackend::Libx264, 16);
        let mut enc = PipelinedH264Encoder::start(&ffmpeg, w, h, opts, DEFAULT_MAX_IN_FLIGHT, 2)
            .expect("start pipelined libx264");
        let notify = Arc::new((Mutex::new(0u64), Condvar::new()));
        enc.set_event_notify(Arc::clone(&notify));

        let mut pool: Vec<(usize, Vec<u8>)> = (0..3).map(|t| (t, vec![128u8; frame_len])).collect();
        let mut produced = 0usize;
        for i in 0..16u8 {
            enc.drain_recycled_yuv(&mut pool);
            let (tag, mut buf) = pool.pop().expect("3-buffer ring never exhausts");
            buf[..(w * h) as usize].fill(20 + i.wrapping_mul(11));
            let now = Instant::now();
            let stamp = EncodeFrameStamp {
                capture_ready_at: now,
                submitted_at: now,
                blit_ms: 0.25,
                pipe_start_at: now,
                pipe_write_ms: 0.0,
                is_tail_flush: false,
            };
            if let Some(superseded) = enc.submit_latest(tag, buf, stamp).expect("submit") {
                pool.push(superseded);
            }
            let (in_flight, _, _) = enc.queue_stats();
            assert!(in_flight <= DEFAULT_MAX_IN_FLIGHT);
            while let Ok(ev) = enc.try_recv() {
                match ev {
                    PipelinedEncoderEvent::Frame(f) => {
                        assert!(f.in_flight_after <= DEFAULT_MAX_IN_FLIGHT);
                        assert!(!f.unit.annex_b.is_empty());
                        produced += 1;
                    }
                    PipelinedEncoderEvent::Error(e) => panic!("unexpected error: {e}"),
                }
            }
        }
        // Drain remaining in-flight frames
        while let Ok(ev) = enc.recv_timeout(std::time::Duration::from_millis(250)) {
            match ev {
                PipelinedEncoderEvent::Frame(f) => {
                    assert!(!f.unit.annex_b.is_empty());
                    produced += 1;
                }
                PipelinedEncoderEvent::Error(e) => panic!("unexpected error: {e}"),
            }
        }
        enc.drain_recycled_yuv(&mut pool);
        assert!(produced >= 1, "at least one frame must be emitted");
        assert!(
            *notify.0.lock().unwrap() > 0,
            "event_notify must fire when frames complete or recycle"
        );
        enc.shutdown();
    }

    #[test]
    #[ignore]
    fn benchmark_4k_pipelined_x264_throughput() {
        let ffmpeg = std::env::var("SCHORL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
        let (w, h) = (3840u32, 2160u32);
        let frame_len = (w as usize) * (h as usize) * 3 / 2;
        let opts = EncoderOptions::new(EncoderBackend::Libx264, 12);
        let mut enc = PipelinedH264Encoder::start(&ffmpeg, w, h, opts, DEFAULT_MAX_IN_FLIGHT, 2)
            .expect("start 4K pipelined libx264");

        // Pre-populate 3 distinct 4K frames in a bounded 3-buffer ring (simulating moving right+bottom).
        let mut pool: Vec<(usize, Vec<u8>)> = (0..3)
            .map(|t| {
                let mut b = vec![128u8; frame_len];
                let y_len = (w * h) as usize;
                b[..y_len].fill(24);
                (t, b)
            })
            .collect();

        let total_frames = 90usize;
        let start = Instant::now();
        let mut submitted = 0usize;
        let mut received = 0usize;
        let mut pipe_sum = 0.0f64;
        let mut enc_sum = 0.0f64;
        let mut bytes_total = 0u64;

        while received < total_frames {
            enc.drain_recycled_yuv(&mut pool);
            if submitted < total_frames
                && enc.has_capacity()
                && let Some((tag, mut buf)) = pool.pop()
            {
                // Animate bottom strip + right strip to simulate 2-panel 60fps material.
                let val = 30u8.wrapping_add((submitted as u8).wrapping_mul(7));
                for y in 0..710usize {
                    let row = y * (w as usize) + 2576;
                    buf[row..row + 1264].fill(val);
                }
                for y in 1456..2160usize {
                    let row = y * (w as usize);
                    buf[row..row + 1876].fill(val.wrapping_add(80));
                }
                let now = Instant::now();
                let stamp = EncodeFrameStamp {
                    capture_ready_at: now,
                    submitted_at: now,
                    blit_ms: 0.0,
                    pipe_start_at: now,
                    pipe_write_ms: 0.0,
                    is_tail_flush: false,
                };
                if let Some(old) = enc.submit_latest(tag, buf, stamp).expect("submit") {
                    pool.push(old);
                }
                submitted += 1;
            }
            match enc.recv_timeout(std::time::Duration::from_millis(2)) {
                Ok(PipelinedEncoderEvent::Frame(f)) => {
                    pipe_sum += f64::from(f.stamp.pipe_write_ms);
                    enc_sum += f64::from(f.encode_ms);
                    bytes_total += f.unit.annex_b.len() as u64;
                    received += 1;
                }
                Ok(PipelinedEncoderEvent::Error(e)) => panic!("encode error: {e}"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("encoder disconnected"),
            }
        }
        let elapsed = start.elapsed().as_secs_f64();
        let fps = (received as f64) / elapsed;
        let mbps = (bytes_total as f64) * 8.0 / elapsed / 1_000_000.0;
        let avg_pipe = pipe_sum / (received as f64);
        let avg_enc = enc_sum / (received as f64);
        let (_, _, coalesced) = enc.queue_stats();
        eprintln!(
            "[bench-4k-x264-qp12] frames={received} elapsed={elapsed:.3}s fps={fps:.1} mbps={mbps:.2} avg_pipe_ms={avg_pipe:.2} avg_enc_ms={avg_enc:.2} coalesced={coalesced}"
        );
        enc.shutdown();
    }
}

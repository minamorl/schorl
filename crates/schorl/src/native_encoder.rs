//! Zero-delay H.264 Annex-B video encoder backed by `ffmpeg` (`libx264` or
//! `h264_vaapi`) with explicit BT.709 VUI color metadata and automatic TouchDeck
//! VCN 3.1.2 coexistence detection.
//!
//! Consumes planar BT.709 `yuv420p` (I420) directly from `WindowAtlas` (cutting
//! pipe bandwidth 2.67x vs `bgr0` and removing `swscale` CPU overhead) and uses
//! FLV container framing (`-f flv -flush_packets 1 pipe:1`) so every written
//! frame produces exactly one complete length-delimited H.264 Access Unit with
//! zero next-frame buffering delay.

use std::io::{self, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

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

/// Persistent low-latency `ffmpeg` H.264 encoder process.
pub struct NativeH264Encoder {
    ffmpeg_bin: String,
    width: u32,
    height: u32,
    options: EncoderOptions,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    sps_pps_annex_b: Vec<u8>,
    nal_len_size: usize,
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
        let mut child = spawn_ffmpeg(&ffmpeg_bin, width, height, options)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("ffmpeg stdin unavailable"))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("ffmpeg stdout unavailable"))?,
        );
        Ok(Self {
            ffmpeg_bin,
            width,
            height,
            options,
            child,
            stdin,
            stdout,
            sps_pps_annex_b: Vec::new(),
            nal_len_size: 4,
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

        self.stdin.write_all(yuv)?;
        if self.frames_encoded == 0 {
            // Prime ffmpeg's 1-frame rawvideo pipeline so the initial IDR flushes immediately.
            self.stdin.write_all(yuv)?;
        }
        self.stdin.flush()?;

        // FLV file header (9 bytes + 4-byte PreviousTagSize0) precedes the first tag.
        if self.frames_encoded == 0 {
            let mut flv_hdr = [0u8; 13];
            self.stdout.read_exact(&mut flv_hdr)?;
            if &flv_hdr[0..3] != b"FLV" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected FLV header: {:02x?}", &flv_hdr[0..4]),
                ));
            }
        }

        loop {
            let mut tag_hdr = [0u8; 11];
            self.stdout.read_exact(&mut tag_hdr)?;
            let tag_type = tag_hdr[0] & 0x1F;
            let data_size = ((tag_hdr[1] as usize) << 16)
                | ((tag_hdr[2] as usize) << 8)
                | (tag_hdr[3] as usize);

            let mut data = vec![0u8; data_size];
            if data_size > 0 {
                self.stdout.read_exact(&mut data)?;
            }
            let mut prev_size = [0u8; 4];
            self.stdout.read_exact(&mut prev_size)?;

            if tag_type != 9 || data.len() < 5 {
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
                let (nal_len_size, sps_pps) = parse_avc_decoder_config(&data[5..])?;
                self.nal_len_size = nal_len_size;
                self.sps_pps_annex_b = sps_pps;
                continue;
            }

            if avc_packet_type == 1 {
                let is_keyframe = frame_type == 1;
                let annex_b = avcc_to_annex_b(
                    &data[5..],
                    self.nal_len_size,
                    if is_keyframe {
                        Some(&self.sps_pps_annex_b)
                    } else {
                        None
                    },
                )?;
                self.frames_encoded += 1;
                return Ok(EncodedUnit {
                    is_keyframe,
                    annex_b,
                });
            }
        }
    }
}

impl Drop for NativeH264Encoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Build the exact `ffmpeg` argument vector for `(width, height, options)`.
pub fn build_ffmpeg_args(width: u32, height: u32, options: EncoderOptions) -> Vec<String> {
    let size = format!("{width}x{height}");
    let qp_str = options.qp.clamp(10, 32).to_string();
    let gop_str = options.gop.clamp(15, 300).to_string();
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
        "yuv420p",
        "-s",
        &size,
        "-r",
        "60",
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

fn spawn_ffmpeg(
    ffmpeg_bin: &str,
    width: u32,
    height: u32,
    options: EncoderOptions,
) -> io::Result<Child> {
    let args = build_ffmpeg_args(width, height, options);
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
    }
}

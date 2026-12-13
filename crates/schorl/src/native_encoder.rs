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
/// and editor typography over USB (`adb reverse`).
pub const DEFAULT_QUALITY_QP: u8 = 16;

/// Check whether `touchdeck-usb-session.service` is currently active and using
/// the shared 2-CU RDNA2 VCN 3.1.2 hardware encoder.
pub fn is_touchdeck_vcn_active() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "touchdeck-usb-session.service"])
        .status()
        .is_ok_and(|s| s.success())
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
    backend: EncoderBackend,
    qp: u8,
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
            .field("backend", &self.backend)
            .field("qp", &self.qp)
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
        let ffmpeg_bin = ffmpeg_bin.into();
        let qp = qp.clamp(10, 32);
        let mut child = spawn_ffmpeg(&ffmpeg_bin, width, height, backend, qp)?;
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
            backend,
            qp,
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
        self.backend
    }

    /// Active QP / CRF quality setting.
    pub const fn qp(&self) -> u8 {
        self.qp
    }

    /// Restart the `ffmpeg` pipeline so the very next [`Self::encode_yuv420p`] call
    /// emits a fresh SPS + PPS + IDR keyframe immediately.
    pub fn reset_for_keyframe(&mut self) -> io::Result<()> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let restarted = Self::start_with_qp(
            self.ffmpeg_bin.clone(),
            self.width,
            self.height,
            self.backend,
            self.qp,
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

fn spawn_ffmpeg(
    ffmpeg_bin: &str,
    width: u32,
    height: u32,
    backend: EncoderBackend,
    qp: u8,
) -> io::Result<Child> {
    let size = format!("{width}x{height}");
    let qp_str = qp.to_string();
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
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
    ]);

    match backend {
        EncoderBackend::Vaapi => {
            cmd.args([
                "-vaapi_device",
                "/dev/dri/renderD128",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
                "-profile:v",
                "high",
                "-rc_mode",
                "CQP",
                "-qp",
                &qp_str,
                "-bf",
                "0",
                "-g",
                "120",
                "-async_depth",
                "1",
            ]);
        }
        EncoderBackend::Libx264 => {
            cmd.args([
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
                &qp_str,
                "-bf",
                "0",
                "-g",
                "120",
            ]);
        }
    }

    cmd.args([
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
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit());

    cmd.spawn()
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
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated SPS body"));
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&buf[off..off + len]);
        off += len;
    }

    if off >= buf.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing PPS count"));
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
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated PPS body"));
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
}

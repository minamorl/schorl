//! Wire protocol (`SCNL` v1) between the Linux `schorl-native` host and the
//! Quest 3 native OpenXR shader client.
//!
//! All multi-byte integers and IEEE-754 floats are encoded in big-endian byte
//! order so both Rust (host) and Kotlin/C++ (Quest 3) share one unambiguous
//! framing layout over a single TCP stream (`adb reverse tcp:27189 tcp:27189`
//! or LAN).

use std::io::{self, IoSlice, Read, Write};

/// 4-byte framing magic `"SCNL"`.
pub const MAGIC: [u8; 4] = *b"SCNL";

/// Maximum accepted payload size for a single wire frame (16 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Default TCP port for `schorl-native`.
pub const DEFAULT_PORT: u16 = 27189;

/// Host -> Quest: H.264 Annex-B Access Unit for the 2D window atlas.
pub const MSG_VIDEO_FRAME: u8 = 0x01;
/// Host -> Quest: 3D transforms and atlas UV rectangles for active windows.
pub const MSG_SCENE_LAYOUT: u8 = 0x02;
/// Host -> Quest: Live hot-swappable GLSL ES 3.20 fragment shader source.
pub const MSG_SHADER_SOURCE: u8 = 0x03;
/// Host -> Quest: Low-latency host mouse cursor overlay on a focused VR window.
pub const MSG_HOST_CURSOR: u8 = 0x04;

/// Quest -> Host: Controller aim ray, buttons, thumbstick, and aim quaternion.
pub const MSG_CONTROLLER_STATE: u8 = 0x81;
/// Quest -> Host: Request an immediate SPS+PPS+IDR keyframe from the encoder.
pub const MSG_REQ_KEYFRAME: u8 = 0x82;
/// Quest -> Host: Result and compiler log for the latest pushed shader.
pub const MSG_SHADER_STATUS: u8 = 0x83;
/// Quest -> Host: Periodic Quest presentation/decode telemetry.
pub const MSG_CLIENT_TELEMETRY: u8 = 0x84;
/// Quest -> Host: HMD head pose in STAGE/LOCAL space (`pos[3]`, `quat[4]`).
pub const MSG_HEAD_POSE: u8 = 0x85;

/// Flag bit on [`MSG_VIDEO_FRAME`] indicating SPS+PPS+IDR keyframe.
pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;

/// Shader payload format: raw UTF-8 GLSL ES 3.20 fragment shader source.
pub const SHADER_FORMAT_GLSL_ES_320: u8 = 1;

/// Window flags bitmask in [`SceneWindowEntry`].
pub const WIN_FLAG_FOCUSED: u32 = 1 << 0;
/// Window has received at least one pixel buffer from its Wayland client.
pub const WIN_FLAG_MAPPED: u32 = 1 << 1;
/// Window is currently grabbed by a Quest controller.
pub const WIN_FLAG_GRABBED: u32 = 1 << 2;

/// Host cursor flags bitmask in [`MSG_HOST_CURSOR`].
pub const CURSOR_FLAG_ACTIVE: u32 = 1 << 0;
/// Host left mouse button is currently pressed.
pub const CURSOR_FLAG_PRESSED: u32 = 1 << 1;

/// Controller button bitmask in [`ControllerStatePacket`].
pub const BTN_TRIGGER: u8 = 1 << 0;
/// Grip / squeeze button bit.
pub const BTN_GRIP: u8 = 1 << 1;
/// Primary face button (A / X).
pub const BTN_PRIMARY: u8 = 1 << 2;
/// Secondary face button (B / Y) — used for recentering.
pub const BTN_SECONDARY: u8 = 1 << 3;

/// OpenXR 1.1 `XrSpaceLocationFlagBits` bitmask carried in `0x81` payload byte 2.
///
/// Legacy clients leave byte 2 as `0` (`CTRL_POSE_FLAGS_PRESENT` unset). New clients
/// set `CTRL_POSE_FLAGS_PRESENT` together with the exact OpenXR 1.1 validity and
/// active-tracking bits so the host freezes pose updates on tracking loss while old
/// hosts continue reading the unchanged 52-byte `0x81` packet without error.
pub const CTRL_POSE_ORIENTATION_VALID: u8 = 1 << 0;
/// OpenXR `XR_SPACE_LOCATION_POSITION_VALID_BIT`.
pub const CTRL_POSE_POSITION_VALID: u8 = 1 << 1;
/// OpenXR `XR_SPACE_LOCATION_ORIENTATION_TRACKED_BIT`.
pub const CTRL_POSE_ORIENTATION_TRACKED: u8 = 1 << 2;
/// OpenXR `XR_SPACE_LOCATION_POSITION_TRACKED_BIT`.
pub const CTRL_POSE_POSITION_TRACKED: u8 = 1 << 3;
/// Presence marker distinguishing explicit OpenXR tracking bits from legacy `0`.
pub const CTRL_POSE_FLAGS_PRESENT: u8 = 1 << 7;

/// One window entry inside [`MSG_SCENE_LAYOUT`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneWindowEntry {
    /// Numeric window ID (1..=N).
    pub window_id: u32,
    /// World-space center position in meters (STAGE space, Y-up, -Z forward).
    pub pos: [f32; 3],
    /// Unit quaternion `(x, y, z, w)` orienting window local +Z toward user.
    pub quat: [f32; 4],
    /// Physical width and height in meters.
    pub size_m: [f32; 2],
    /// Normalized atlas UV rect `(u0, v0, u1, v1)` where `v0` is top, `v1` is bottom.
    pub uv_rect: [f32; 4],
    /// Bitmask of `WIN_FLAG_*`.
    pub flags: u32,
    /// Native Wayland surface pixel width.
    pub pixel_w: u32,
    /// Native Wayland surface pixel height.
    pub pixel_h: u32,
}

/// Decoded controller input packet sent by Quest 3 (`0x81`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerStatePacket {
    /// `0` = left hand, `1` = right hand.
    pub hand: u8,
    /// Bitmask of `BTN_*`.
    pub buttons: u8,
    /// Optional OpenXR 1.1 `XrSpaceLocationFlagBits` (`CTRL_POSE_*`) from payload byte 2.
    /// Zero when sent by an older client that did not populate location flags.
    pub pose_flags: u8,
    /// World-space aim ray origin in meters.
    pub origin: [f32; 3],
    /// World-space unit aim ray direction.
    pub dir: [f32; 3],
    /// Thumbstick `(x, y)` in `[-1.0, 1.0]`.
    pub stick: [f32; 2],
    /// Controller aim orientation quaternion `(x, y, z, w)`.
    pub aim_quat: [f32; 4],
}

impl ControllerStatePacket {
    /// Whether the sender explicitly reported OpenXR location validity/tracking bits.
    pub const fn has_explicit_pose_flags(&self) -> bool {
        (self.pose_flags & CTRL_POSE_FLAGS_PRESENT) != 0
    }

    /// Whether the aim ray (`origin` + `dir`) is valid and actively tracked.
    ///
    /// When `CTRL_POSE_FLAGS_PRESENT` is set, both position and orientation must be
    /// valid and actively tracked (the aim ray direction is derived from aim orientation).
    /// Legacy clients (`pose_flags == 0`) are accepted when `origin` and `dir` are finite
    /// and non-degenerate.
    pub fn tracked_ray(&self) -> Option<([f32; 3], [f32; 3])> {
        if self.has_explicit_pose_flags() {
            const REQUIRED: u8 = CTRL_POSE_POSITION_VALID
                | CTRL_POSE_POSITION_TRACKED
                | CTRL_POSE_ORIENTATION_VALID
                | CTRL_POSE_ORIENTATION_TRACKED;
            if (self.pose_flags & REQUIRED) != REQUIRED {
                return None;
            }
        }
        if !self.origin.iter().chain(&self.dir).all(|v| v.is_finite()) {
            return None;
        }
        let len_sq =
            self.dir[0] * self.dir[0] + self.dir[1] * self.dir[1] + self.dir[2] * self.dir[2];
        if !len_sq.is_finite() || len_sq <= 1e-10 {
            return None;
        }
        let inv = len_sq.sqrt().recip();
        Some((
            self.origin,
            [self.dir[0] * inv, self.dir[1] * inv, self.dir[2] * inv],
        ))
    }

    /// Return the normalized controller orientation quaternion `(x, y, z, w)` when
    /// orientation is valid, actively tracked, finite, and near unit length.
    ///
    /// Returns `None` on tracking loss, NaN/Inf, zero quaternion, or wild non-unit input.
    pub fn tracked_aim_quat(&self) -> Option<[f32; 4]> {
        if self.has_explicit_pose_flags() {
            const REQUIRED: u8 = CTRL_POSE_ORIENTATION_VALID | CTRL_POSE_ORIENTATION_TRACKED;
            if (self.pose_flags & REQUIRED) != REQUIRED {
                return None;
            }
        }
        if !self.aim_quat.iter().all(|v| v.is_finite()) {
            return None;
        }
        let len_sq: f32 = self.aim_quat.iter().map(|v| v * v).sum();
        if !len_sq.is_finite() || !(0.5..=1.5).contains(&len_sq) {
            return None;
        }
        let inv = len_sq.sqrt().recip();
        Some([
            self.aim_quat[0] * inv,
            self.aim_quat[1] * inv,
            self.aim_quat[2] * inv,
            self.aim_quat[3] * inv,
        ])
    }
}

/// Shader compile status returned by Quest 3 (`0x83`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaderStatusPacket {
    /// Shader ID assigned by host.
    pub shader_id: u32,
    /// `true` when compiled, linked, and activated.
    pub ok: bool,
    /// Compiler/linker log (empty on clean success).
    pub log: String,
}

/// Optional backward-compatible Quest 3 extended pipeline telemetry (`0x84`,
/// bytes `20..40` when sent by an instrumented Quest client).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientTelemetryExt {
    /// Socket receive rate of `VIDEO_FRAME` packets on Quest (fps).
    pub recv_fps: f32,
    /// `SurfaceTexture` -> GL atlas blit/mipmap update rate on Quest (fps).
    pub atlas_blit_fps: f32,
    /// Mean Quest receive-to-decode completion duration (ms).
    pub decode_ms: f32,
    /// Mean Quest GL atlas blit + mipmap duration (ms).
    pub blit_ms: f32,
    /// Received video stream throughput on Quest (Mbps).
    pub recv_mbps: f32,
}

/// Periodic Quest 3 presentation and decode telemetry (`0x84`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientTelemetryPacket {
    /// Actual OpenXR `xrEndFrame` presented FPS on Quest 3.
    pub display_fps: f32,
    /// Actual `MediaCodec` decoded & blitted atlas FPS.
    pub decode_fps: f32,
    /// Mean Quest render frame submission duration in milliseconds.
    pub gpu_frame_ms: f32,
    /// Cumulative decoder frame drops.
    pub decode_drops: u32,
    /// Currently active shader ID.
    pub active_shader_id: u32,
    /// Optional extended receive/decode/atlas metrics (`None` for legacy 20-byte clients).
    pub ext: Option<ClientTelemetryExt>,
}

/// HMD head pose sent by Quest 3 (`0x85`) for head-relative workspace placement
/// and accurate recentering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadPosePacket {
    /// Head center position in meters (STAGE/LOCAL space, Y-up).
    pub pos: [f32; 3],
    /// Head orientation unit quaternion `(x, y, z, w)`.
    pub quat: [f32; 4],
}

/// Messages received by the host from the Quest 3 client.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// Controller ray & buttons (`0x81`).
    Controller(ControllerStatePacket),
    /// Keyframe request (`0x82`).
    ReqKeyframe,
    /// Live shader compile result (`0x83`).
    ShaderStatus(ShaderStatusPacket),
    /// Periodic telemetry (`0x84`).
    Telemetry(ClientTelemetryPacket),
    /// HMD head pose (`0x85`).
    HeadPose(HeadPosePacket),
}

fn write_all_two_slices(writer: &mut impl Write, first: &[u8], second: &[u8]) -> io::Result<()> {
    let mut off1 = 0usize;
    let mut off2 = 0usize;
    while off1 < first.len() || off2 < second.len() {
        let written = if off1 < first.len() && off2 < second.len() {
            let bufs = [IoSlice::new(&first[off1..]), IoSlice::new(&second[off2..])];
            writer.write_vectored(&bufs)?
        } else if off1 < first.len() {
            writer.write(&first[off1..])?
        } else {
            writer.write(&second[off2..])?
        };
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole vectored SCNL packet",
            ));
        }
        let rem1 = first.len() - off1;
        if written <= rem1 {
            off1 += written;
        } else {
            off1 = first.len();
            off2 += written - rem1;
        }
    }
    Ok(())
}

/// Write a framed `SCNL` packet to `writer` using a single vectored write.
pub fn write_packet(
    writer: &mut impl Write,
    msg_type: u8,
    flags: u8,
    payload: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload exceeds u32"))?;
    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&MAGIC);
    header[4] = msg_type;
    header[5] = flags;
    header[6..8].copy_from_slice(&0u16.to_be_bytes());
    header[8..12].copy_from_slice(&len.to_be_bytes());
    write_all_two_slices(writer, &header, payload)
}

/// Encode and write a `0x01 VIDEO_FRAME` packet with zero payload allocation/copy.
pub fn write_video_frame(
    writer: &mut impl Write,
    width: u16,
    height: u16,
    seq: u32,
    pts_us: u64,
    is_keyframe: bool,
    annex_b: &[u8],
) -> io::Result<()> {
    let payload_len = 20usize
        .checked_add(annex_b.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "video payload exceeds u32"))?;
    let mut hdr = [0u8; 32];
    hdr[0..4].copy_from_slice(&MAGIC);
    hdr[4] = MSG_VIDEO_FRAME;
    hdr[5] = 0;
    hdr[6..8].copy_from_slice(&0u16.to_be_bytes());
    hdr[8..12].copy_from_slice(&payload_len.to_be_bytes());
    hdr[12..14].copy_from_slice(&width.to_be_bytes());
    hdr[14..16].copy_from_slice(&height.to_be_bytes());
    hdr[16..20].copy_from_slice(&seq.to_be_bytes());
    hdr[20..28].copy_from_slice(&pts_us.to_be_bytes());
    hdr[28] = if is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 };
    write_all_two_slices(writer, &hdr, annex_b)
}

/// Encode and write a `0x02 SCENE_LAYOUT` packet.
pub fn write_scene_layout(writer: &mut impl Write, windows: &[SceneWindowEntry]) -> io::Result<()> {
    let count = windows.len().min(16);
    let mut payload = Vec::with_capacity(4 + count * 68);
    payload.extend_from_slice(&(count as u32).to_be_bytes());
    for w in &windows[..count] {
        payload.extend_from_slice(&w.window_id.to_be_bytes());
        for v in w.pos {
            payload.extend_from_slice(&v.to_be_bytes());
        }
        for v in w.quat {
            payload.extend_from_slice(&v.to_be_bytes());
        }
        for v in w.size_m {
            payload.extend_from_slice(&v.to_be_bytes());
        }
        for v in w.uv_rect {
            payload.extend_from_slice(&v.to_be_bytes());
        }
        payload.extend_from_slice(&w.flags.to_be_bytes());
        payload.extend_from_slice(&w.pixel_w.to_be_bytes());
        payload.extend_from_slice(&w.pixel_h.to_be_bytes());
    }
    write_packet(writer, MSG_SCENE_LAYOUT, 0, &payload)
}

/// Encode and write a `0x03 SHADER_SOURCE` packet.
pub fn write_shader_source(
    writer: &mut impl Write,
    shader_id: u32,
    glsl_source: &str,
) -> io::Result<()> {
    let bytes = glsl_source.as_bytes();
    let mut payload = Vec::with_capacity(8 + bytes.len());
    payload.extend_from_slice(&shader_id.to_be_bytes());
    payload.push(SHADER_FORMAT_GLSL_ES_320);
    payload.extend_from_slice(&[0u8; 3]);
    payload.extend_from_slice(bytes);
    write_packet(writer, MSG_SHADER_SOURCE, 0, &payload)
}

/// Encode and write a `0x04 HOST_CURSOR` packet (16-byte payload).
pub fn write_host_cursor(
    writer: &mut impl Write,
    window_id: u32,
    u: f32,
    v: f32,
    flags: u32,
) -> io::Result<()> {
    let mut payload = Vec::with_capacity(16);
    payload.extend_from_slice(&window_id.to_be_bytes());
    payload.extend_from_slice(&u.to_be_bytes());
    payload.extend_from_slice(&v.to_be_bytes());
    payload.extend_from_slice(&flags.to_be_bytes());
    write_packet(writer, MSG_HOST_CURSOR, 0, &payload)
}

/// Encode and write a `0x81 CONTROLLER_STATE` packet (fixed 52-byte payload).
pub fn write_controller_state(
    writer: &mut impl Write,
    packet: &ControllerStatePacket,
) -> io::Result<()> {
    let mut payload = Vec::with_capacity(52);
    payload.push(packet.hand);
    payload.push(packet.buttons);
    payload.push(packet.pose_flags);
    payload.push(0);
    for v in packet.origin {
        payload.extend_from_slice(&v.to_be_bytes());
    }
    for v in packet.dir {
        payload.extend_from_slice(&v.to_be_bytes());
    }
    for v in packet.stick {
        payload.extend_from_slice(&v.to_be_bytes());
    }
    for v in packet.aim_quat {
        payload.extend_from_slice(&v.to_be_bytes());
    }
    write_packet(writer, MSG_CONTROLLER_STATE, 0, &payload)
}

/// Read one framed packet from Quest 3 and decode it into [`ClientMessage`].
pub fn read_client_message(reader: &mut impl Read) -> io::Result<Option<ClientMessage>> {
    let mut header = [0u8; 12];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    if header[0..4] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad SCNL magic: {:02x?}", &header[0..4]),
        ));
    }
    let msg_type = header[4];
    let payload_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("payload too large: {payload_len}"),
        ));
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }

    match msg_type {
        MSG_CONTROLLER_STATE => {
            if payload.len() < 52 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "controller packet shorter than 52 bytes",
                ));
            }
            Ok(Some(ClientMessage::Controller(ControllerStatePacket {
                hand: payload[0],
                buttons: payload[1],
                pose_flags: payload[2],
                origin: [
                    f32_at(&payload, 4),
                    f32_at(&payload, 8),
                    f32_at(&payload, 12),
                ],
                dir: [
                    f32_at(&payload, 16),
                    f32_at(&payload, 20),
                    f32_at(&payload, 24),
                ],
                stick: [f32_at(&payload, 28), f32_at(&payload, 32)],
                aim_quat: [
                    f32_at(&payload, 36),
                    f32_at(&payload, 40),
                    f32_at(&payload, 44),
                    f32_at(&payload, 48),
                ],
            })))
        }
        MSG_REQ_KEYFRAME => Ok(Some(ClientMessage::ReqKeyframe)),
        MSG_SHADER_STATUS => {
            if payload.len() < 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "shader status packet shorter than 8 bytes",
                ));
            }
            let shader_id = u32_at(&payload, 0);
            let ok = payload[4] != 0;
            let log = String::from_utf8_lossy(&payload[8..]).into_owned();
            Ok(Some(ClientMessage::ShaderStatus(ShaderStatusPacket {
                shader_id,
                ok,
                log,
            })))
        }
        MSG_CLIENT_TELEMETRY => {
            if payload.len() < 20 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "telemetry packet shorter than 20 bytes",
                ));
            }
            let ext = if payload.len() >= 40 {
                Some(ClientTelemetryExt {
                    recv_fps: f32_at(&payload, 20),
                    atlas_blit_fps: f32_at(&payload, 24),
                    decode_ms: f32_at(&payload, 28),
                    blit_ms: f32_at(&payload, 32),
                    recv_mbps: f32_at(&payload, 36),
                })
            } else {
                None
            };
            Ok(Some(ClientMessage::Telemetry(ClientTelemetryPacket {
                display_fps: f32_at(&payload, 0),
                decode_fps: f32_at(&payload, 4),
                gpu_frame_ms: f32_at(&payload, 8),
                decode_drops: u32_at(&payload, 12),
                active_shader_id: u32_at(&payload, 16),
                ext,
            })))
        }
        MSG_HEAD_POSE => {
            if payload.len() < 28 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "head pose packet shorter than 28 bytes",
                ));
            }
            Ok(Some(ClientMessage::HeadPose(HeadPosePacket {
                pos: [
                    f32_at(&payload, 0),
                    f32_at(&payload, 4),
                    f32_at(&payload, 8),
                ],
                quat: [
                    f32_at(&payload, 12),
                    f32_at(&payload, 16),
                    f32_at(&payload, 20),
                    f32_at(&payload, 24),
                ],
            })))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown client msg_type 0x{other:02x}"),
        )),
    }
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn f32_at(buf: &[u8], off: usize) -> f32 {
    f32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scene_layout_and_shader_framing_exact_lengths() {
        let mut buf = Vec::new();
        let entry = SceneWindowEntry {
            window_id: 7,
            pos: [0.0, 1.4, -1.6],
            quat: [0.0, 0.0, 0.0, 1.0],
            size_m: [1.2, 0.75],
            uv_rect: [0.0, 0.0, 0.5, 1.0],
            flags: WIN_FLAG_FOCUSED | WIN_FLAG_MAPPED,
            pixel_w: 1280,
            pixel_h: 720,
        };
        write_scene_layout(&mut buf, &[entry]).expect("write layout");
        assert_eq!(&buf[0..4], b"SCNL");
        assert_eq!(buf[4], MSG_SCENE_LAYOUT);
        assert_eq!(buf.len(), 12 + 4 + 68);

        let mut sbuf = Vec::new();
        write_shader_source(&mut sbuf, 3, "void main(){}").expect("write shader");
        assert_eq!(&sbuf[0..4], b"SCNL");
        assert_eq!(sbuf[4], MSG_SHADER_SOURCE);
        assert_eq!(sbuf.len(), 12 + 8 + 13);

        let mut cbuf = Vec::new();
        write_host_cursor(
            &mut cbuf,
            2,
            0.25,
            0.75,
            CURSOR_FLAG_ACTIVE | CURSOR_FLAG_PRESSED,
        )
        .expect("write cursor");
        assert_eq!(&cbuf[0..4], b"SCNL");
        assert_eq!(cbuf[4], MSG_HOST_CURSOR);
        assert_eq!(cbuf.len(), 12 + 16);
    }

    #[test]
    fn client_controller_and_telemetry_roundtrip() {
        let mut wire = Vec::new();
        let mut p = Vec::new();
        p.push(1); // right hand
        p.push(BTN_TRIGGER | BTN_GRIP);
        p.extend_from_slice(&0u16.to_be_bytes());
        for v in [
            0.2f32, 1.2, -0.3, 0.0, 0.0, -1.0, 0.5, -0.5, 0.0, 0.0, 0.0, 1.0,
        ] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        write_packet(&mut wire, MSG_CONTROLLER_STATE, 0, &p).expect("encode");

        let mut cursor = Cursor::new(wire);
        let msg = read_client_message(&mut cursor)
            .expect("read")
            .expect("some");
        match msg {
            ClientMessage::Controller(c) => {
                assert_eq!(c.hand, 1);
                assert_eq!(c.buttons, BTN_TRIGGER | BTN_GRIP);
                assert!((c.origin[1] - 1.2).abs() < 1e-6);
                assert!((c.stick[1] + 0.5).abs() < 1e-6);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let mut head_wire = Vec::new();
        let mut hp = Vec::new();
        let half_rt2 = std::f32::consts::FRAC_1_SQRT_2;
        for v in [0.1f32, 1.35, -0.2, 0.0, half_rt2, 0.0, half_rt2] {
            hp.extend_from_slice(&v.to_be_bytes());
        }
        write_packet(&mut head_wire, MSG_HEAD_POSE, 0, &hp).expect("encode head");
        let mut hcursor = Cursor::new(head_wire);
        let hmsg = read_client_message(&mut hcursor)
            .expect("read head")
            .expect("some");
        match hmsg {
            ClientMessage::HeadPose(h) => {
                assert!((h.pos[1] - 1.35).abs() < 1e-6);
                assert!((h.quat[3] - half_rt2).abs() < 1e-4);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn video_frame_vectored_wire_layout_and_extended_telemetry_compat() {
        let annex_b = [0u8, 0, 0, 1, 0x65, 0x88, 0x84];
        let mut wire = Vec::new();
        write_video_frame(&mut wire, 3840, 2160, 42, 123_456, true, &annex_b).expect("video");
        assert_eq!(&wire[0..4], b"SCNL");
        assert_eq!(wire[4], MSG_VIDEO_FRAME);
        assert_eq!(
            u32::from_be_bytes([wire[8], wire[9], wire[10], wire[11]]) as usize,
            20 + annex_b.len()
        );
        assert_eq!(u16::from_be_bytes([wire[12], wire[13]]), 3840);
        assert_eq!(u16::from_be_bytes([wire[14], wire[15]]), 2160);
        assert_eq!(
            u32::from_be_bytes([wire[16], wire[17], wire[18], wire[19]]),
            42
        );
        assert_eq!(
            u64::from_be_bytes([
                wire[20], wire[21], wire[22], wire[23], wire[24], wire[25], wire[26], wire[27]
            ]),
            123_456
        );
        assert_eq!(wire[28], VIDEO_FLAG_KEYFRAME);
        assert_eq!(&wire[32..], &annex_b);

        // Legacy 20-byte telemetry decodes with `ext: None`
        let mut legacy_wire = Vec::new();
        let mut legacy_p = Vec::new();
        for v in [90.0f32, 60.0, 2.1] {
            legacy_p.extend_from_slice(&v.to_be_bytes());
        }
        legacy_p.extend_from_slice(&0u32.to_be_bytes());
        legacy_p.extend_from_slice(&1u32.to_be_bytes());
        write_packet(&mut legacy_wire, MSG_CLIENT_TELEMETRY, 0, &legacy_p).expect("legacy tel");
        match read_client_message(&mut Cursor::new(legacy_wire))
            .unwrap()
            .unwrap()
        {
            ClientMessage::Telemetry(t) => {
                assert!((t.display_fps - 90.0).abs() < 1e-5);
                assert!((t.decode_fps - 60.0).abs() < 1e-5);
                assert!(t.ext.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Extended 40-byte telemetry decodes both legacy and extended fields cleanly
        let mut ext_wire = Vec::new();
        let mut ext_p = legacy_p;
        for v in [72.5f32, 72.0, 3.8, 1.4, 28.6] {
            ext_p.extend_from_slice(&v.to_be_bytes());
        }
        write_packet(&mut ext_wire, MSG_CLIENT_TELEMETRY, 0, &ext_p).expect("ext tel");
        match read_client_message(&mut Cursor::new(ext_wire))
            .unwrap()
            .unwrap()
        {
            ClientMessage::Telemetry(t) => {
                let ext = t.ext.expect("ext telemetry present");
                assert!((ext.recv_fps - 72.5).abs() < 1e-5);
                assert!((ext.atlas_blit_fps - 72.0).abs() < 1e-5);
                assert!((ext.decode_ms - 3.8).abs() < 1e-5);
                assert!((ext.blit_ms - 1.4).abs() < 1e-5);
                assert!((ext.recv_mbps - 28.6).abs() < 1e-5);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn controller_state_preserves_52_byte_base_packet_and_openxr_location_flags() {
        let half_rt2 = std::f32::consts::FRAC_1_SQRT_2;
        let full_flags = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_ORIENTATION_VALID
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_ORIENTATION_TRACKED
            | CTRL_POSE_POSITION_TRACKED;
        let pkt = ControllerStatePacket {
            hand: 1,
            buttons: BTN_GRIP,
            pose_flags: full_flags,
            origin: [0.2, 1.25, -0.3],
            dir: [0.0, 0.0, -1.0],
            stick: [0.25, -0.5],
            aim_quat: [0.0, 0.0, half_rt2, half_rt2],
        };

        let mut wire = Vec::new();
        write_controller_state(&mut wire, &pkt).expect("encode controller");
        assert_eq!(&wire[0..4], b"SCNL");
        assert_eq!(wire[4], MSG_CONTROLLER_STATE);
        // Exact 12-byte header + 52-byte base payload preserved for old-host compatibility.
        assert_eq!(wire.len(), 12 + 52);
        assert_eq!(
            u32::from_be_bytes([wire[8], wire[9], wire[10], wire[11]]),
            52
        );
        assert_eq!(wire[12], 1);
        assert_eq!(wire[13], BTN_GRIP);
        assert_eq!(wire[14], full_flags);
        assert_eq!(wire[15], 0);

        let mut cursor = Cursor::new(wire);
        let decoded = match read_client_message(&mut cursor)
            .expect("decode")
            .expect("some")
        {
            ClientMessage::Controller(c) => c,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(decoded, pkt);
        assert!(decoded.has_explicit_pose_flags());
        assert!(decoded.tracked_ray().is_some());
        let q = decoded.tracked_aim_quat().expect("tracked quat");
        let norm_sq: f32 = q.iter().map(|v| v * v).sum();
        assert!((norm_sq - 1.0).abs() < 1e-5);

        // Legacy packet (`pose_flags == 0`): valid unit quat accepted; invalid quat rejected safely.
        let mut legacy_valid = pkt;
        legacy_valid.pose_flags = 0;
        assert!(!legacy_valid.has_explicit_pose_flags());
        assert!(legacy_valid.tracked_ray().is_some());
        assert!(legacy_valid.tracked_aim_quat().is_some());

        let mut legacy_zero_quat = legacy_valid;
        legacy_zero_quat.aim_quat = [0.0; 4];
        assert!(legacy_zero_quat.tracked_ray().is_some());
        assert!(legacy_zero_quat.tracked_aim_quat().is_none());

        let mut legacy_nan_quat = legacy_valid;
        legacy_nan_quat.aim_quat = [f32::NAN, 0.0, 0.0, 1.0];
        assert!(legacy_nan_quat.tracked_aim_quat().is_none());

        let mut legacy_unnorm_quat = legacy_valid;
        legacy_unnorm_quat.aim_quat = [3.0, 0.0, 0.0, 0.0];
        assert!(legacy_unnorm_quat.tracked_aim_quat().is_none());

        // OpenXR 1.1 tracking loss states: VALID without TRACKED must not drive pose updates.
        let mut ori_untracked = pkt;
        ori_untracked.pose_flags = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_POSITION_TRACKED
            | CTRL_POSE_ORIENTATION_VALID;
        assert!(ori_untracked.tracked_aim_quat().is_none());
        assert!(ori_untracked.tracked_ray().is_none());

        // Position untracked while IMU orientation remains valid+tracked: ray frozen, quat available.
        let mut pos_untracked_imu_ok = pkt;
        pos_untracked_imu_ok.pose_flags = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_ORIENTATION_VALID
            | CTRL_POSE_ORIENTATION_TRACKED;
        assert!(pos_untracked_imu_ok.tracked_ray().is_none());
        assert!(pos_untracked_imu_ok.tracked_aim_quat().is_some());

        // Non-finite payload values are rejected even when all location bits are set.
        let mut nan_origin = pkt;
        nan_origin.origin[0] = f32::INFINITY;
        assert!(nan_origin.tracked_ray().is_none());
    }
}

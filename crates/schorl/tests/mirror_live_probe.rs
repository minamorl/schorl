//! Live Hyprland output mirror & cursor/encode probe (`#[ignore]` by default).
//!
//! Run against the live host compositor with:
//! ```text
//! WAYLAND_DISPLAY=wayland-1 XDG_RUNTIME_DIR=/run/user/1000 \
//! HYPRLAND_INSTANCE_SIGNATURE=... \
//!   cargo test --release -p schorl --test mirror_live_probe -- --ignored --nocapture
//! ```

use std::process::Command;
use std::time::{Duration, Instant};

use schorl::native_encoder::{EncoderBackend, NativeH264Encoder};
use schorl::native_mirror::{MirrorBackend, MirrorOutputCapture};

fn hypr_cursor_pos() -> Option<(i32, i32)> {
    let out = Command::new("hyprctl").arg("cursorpos").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (xs, ys) = text.trim().split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

fn hypr_move_cursor(x: i32, y: i32) {
    let _ = Command::new("hyprctl")
        .args(["dispatch", "movecursor", &x.to_string(), &y.to_string()])
        .output();
}

fn patch_luma_hash(yuv: &[u8], w: u32, h: u32, cx: i32, cy: i32, radius: i32) -> (u64, u64) {
    let mut sum = 0u64;
    let mut hash = 0xcbf29ce484222325u64;
    let x0 = (cx - radius).clamp(0, w as i32 - 1) as usize;
    let x1 = (cx + radius).clamp(0, w as i32 - 1) as usize;
    let y0 = (cy - radius).clamp(0, h as i32 - 1) as usize;
    let y1 = (cy + radius).clamp(0, h as i32 - 1) as usize;
    let stride = w as usize;
    for y in y0..=y1 {
        let row = &yuv[y * stride + x0..=y * stride + x1];
        for &b in row {
            sum += u64::from(b);
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    (sum, hash)
}

#[test]
#[ignore = "requires live Hyprland compositor + ffmpeg"]
fn live_hdmi_mirror_cursor_and_x264_benchmark() {
    let ffmpeg = std::env::var("SCHORL_FFMPEG")
        .unwrap_or_else(|_| "/home/minamorl/.nix-profile/bin/ffmpeg".to_owned());

    let mut cap = MirrorOutputCapture::connect_with_backend(
        "HDMI-A-1",
        None,
        true,
        Some(MirrorBackend::ExtImageCopy),
    )
    .expect("connect ext-image-copy on HDMI-A-1");

    let f0 = cap
        .capture_next(Duration::from_secs(2))
        .expect("capture frame 0")
        .expect("frame 0 must arrive");
    let (w, h) = cap.dimensions();
    eprintln!(
        "[probe] backend={} output={} {}x{} full={} rects={} capture={:.2}ms convert={:.2}ms",
        cap.backend_kind().as_str(),
        cap.output_name(),
        w,
        h,
        f0.full_frame,
        f0.damage_rects,
        f0.capture_ms,
        f0.convert_ms
    );
    assert_eq!((w, h), (3840, 2160));

    // Verify frame is real Hyprland desktop (non-uniform pixels)
    let y_plane = &cap.yuv420p()[..(w * h) as usize];
    let min_y = *y_plane.iter().min().unwrap();
    let max_y = *y_plane.iter().max().unwrap();
    eprintln!("[probe] Y luma range: min={min_y} max={max_y}");
    assert!(max_y > min_y + 10, "captured frame looks flat/blank");

    // Verify libx264 CRF 16 encoding speed at 3840x2160 (0% VCN!)
    let mut enc = NativeH264Encoder::start_with_qp(&ffmpeg, w, h, EncoderBackend::Libx264, 16)
        .expect("start libx264 encoder");
    let t_idr = Instant::now();
    let u0 = enc.encode_yuv420p(cap.yuv420p()).expect("encode IDR");
    eprintln!(
        "[probe] libx264 IDR: {:.2}ms bytes={} keyframe={}",
        t_idr.elapsed().as_secs_f32() * 1000.0,
        u0.annex_b.len(),
        u0.is_keyframe
    );
    assert!(u0.is_keyframe);

    // Measure cursor movement wakeup + real baked cursor pixel change!
    let orig_pos = hypr_cursor_pos().expect("hyprctl cursorpos");
    // Ensure we test inside HDMI-A-1 logical area (0..3072, 0..1728) at scale 1.25
    let test_p1 = (orig_pos.0.clamp(200, 2600), orig_pos.1.clamp(200, 1400));
    let test_p2 = (test_p1.0 + 160, test_p1.1 + 100);
    // Physical pixel coords for scale=1.25
    let px1 = ((test_p1.0 as f32) * 1.25).round() as i32;
    let py1 = ((test_p1.1 as f32) * 1.25).round() as i32;
    let px2 = ((test_p2.0 as f32) * 1.25).round() as i32;
    let py2 = ((test_p2.1 as f32) * 1.25).round() as i32;

    hypr_move_cursor(test_p1.0, test_p1.1);
    std::thread::sleep(Duration::from_millis(30));
    let f1 = cap
        .capture_next(Duration::from_millis(500))
        .expect("capture after move 1");
    eprintln!("[probe] after move to {test_p1:?}: {f1:?}");
    let before_p1 = patch_luma_hash(cap.yuv420p(), w, h, px1, py1, 48);
    let before_p2 = patch_luma_hash(cap.yuv420p(), w, h, px2, py2, 48);

    // Move cursor to p2 and measure wakeup + encode latency
    let t_move = Instant::now();
    hypr_move_cursor(test_p2.0, test_p2.1);
    let f2 = cap
        .capture_next(Duration::from_millis(500))
        .expect("capture after move 2");
    let wakeup_ms = t_move.elapsed().as_secs_f32() * 1000.0;
    let after_p1 = patch_luma_hash(cap.yuv420p(), w, h, px1, py1, 48);
    let after_p2 = patch_luma_hash(cap.yuv420p(), w, h, px2, py2, 48);

    // Restore original cursor position immediately!
    hypr_move_cursor(orig_pos.0, orig_pos.1);

    eprintln!("[probe] cursor move {test_p1:?}->{test_p2:?}: wakeup={wakeup_ms:.2}ms frame={f2:?}");
    eprintln!(
        "[probe] patch@p1({px1},{py1}) before={before_p1:?} after={after_p1:?} changed={}",
        before_p1 != after_p1
    );
    eprintln!(
        "[probe] patch@p2({px2},{py2}) before={before_p2:?} after={after_p2:?} changed={}",
        before_p2 != after_p2
    );

    // Benchmark 10 rapid P-frames with libx264
    let mut enc_ms_total = 0.0f32;
    let mut bytes_total = 0usize;
    for _ in 0..10 {
        let te = Instant::now();
        let u = enc.encode_yuv420p(cap.yuv420p()).expect("encode P");
        enc_ms_total += te.elapsed().as_secs_f32() * 1000.0;
        bytes_total += u.annex_b.len();
    }
    eprintln!(
        "[probe] libx264 10x P-frame avg: {:.2}ms ({:.1} fps), avg_bytes={}",
        enc_ms_total / 10.0,
        10_000.0 / enc_ms_total,
        bytes_total / 10
    );

    assert!(
        f2.is_some(),
        "ext-image-copy did not wake up on cursor motion!"
    );
    assert!(
        before_p1 != after_p1 || before_p2 != after_p2,
        "cursor pixels did not change between p1 and p2!"
    );
}

#[test]
#[ignore = "requires live schorl-quest-native.service in mirror mode + Quest 3 connected"]
fn live_service_cursor_sweep_reaches_quest3() {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent()?.parent().map(|d| d.join("schorl-native")))
        .unwrap_or_else(|| std::path::PathBuf::from("target/release/schorl-native"));

    let ctl = |args: &[&str]| -> String {
        let out = Command::new(&bin)
            .arg("--ctl")
            .args(args)
            .output()
            .expect("run schorl-native --ctl");
        assert!(
            out.status.success(),
            "ctl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    let status_before = ctl(&["status"]);
    eprintln!("[e2e] before: {status_before}");
    let parse_field = |s: &str, key: &str| -> Option<String> {
        let prefix = format!("{key}=");
        s.split_whitespace()
            .find_map(|tok| tok.strip_prefix(&prefix).map(str::to_owned))
    };
    let gen_before: u64 = parse_field(&status_before, "gen")
        .expect("gen field")
        .parse()
        .expect("u64");

    let orig = hypr_cursor_pos().expect("hyprctl cursorpos");
    // Sweep smoothly across HDMI-A-1 for ~1.4s so both 1s rolling host & Quest telemetry capture it
    for i in 0..48 {
        let x = 1000 + i * 22;
        let y = 650 + (i % 8) * 18;
        hypr_move_cursor(x, y);
        std::thread::sleep(Duration::from_millis(8));
    }
    hypr_move_cursor(orig.0, orig.1);

    std::thread::sleep(Duration::from_millis(250));
    let status_after = ctl(&["status"]);
    eprintln!("[e2e] after:  {status_after}");
    let gen_after: u64 = parse_field(&status_after, "gen")
        .expect("gen field")
        .parse()
        .expect("u64");
    let cap_fps: f32 = parse_field(&status_after, "cap_fps")
        .expect("cap_fps")
        .parse()
        .expect("f32");
    let enc_fps: f32 = parse_field(&status_after, "enc_fps")
        .expect("enc_fps")
        .parse()
        .expect("f32");
    let disp_fps: f32 = parse_field(&status_after, "disp_fps")
        .expect("disp_fps")
        .parse()
        .expect("f32");
    let dec_fps: f32 = parse_field(&status_after, "dec_fps")
        .expect("dec_fps")
        .parse()
        .expect("f32");

    let recenter_reply = ctl(&["recenter"]);
    eprintln!("[e2e] recenter: {recenter_reply}");
    assert!(recenter_reply.starts_with("ok recentered"));
    assert!(
        gen_after >= gen_before + 15,
        "expected >=15 captured frames during cursor sweep, got {} -> {}",
        gen_before,
        gen_after
    );
    assert!(
        cap_fps >= 12.0,
        "host capture FPS too low during sweep: {cap_fps}"
    );
    assert!(
        enc_fps >= 12.0,
        "host encode FPS too low during sweep: {enc_fps}"
    );
    assert!(disp_fps >= 80.0, "Quest 3 display FPS too low: {disp_fps}");
    assert!(
        dec_fps >= 10.0,
        "Quest 3 decode FPS too low during sweep: {dec_fps}"
    );
}

/// `--cursor-mode overlay` premise: capturing with `overlay_cursor=false`
/// leaves the OS cursor out of the frame on overlay-capable outputs, and keeps
/// it on video-cursor (headless) outputs, matching the routing rule.
/// Read-only — never moves the cursor; it captures whichever output the
/// cursor is on right now (park it on a side panel for the headless case).
#[test]
#[ignore = "requires live Hyprland compositor with a visible cursor"]
fn live_capture_without_cursor_paint_excludes_cursor() {
    use schorl::native_host_cursor::{
        discover_socket_from_env, hypr_request, locate, parse_cursorpos, parse_monitors,
    };
    let sock = discover_socket_from_env().expect("hyprland socket");
    let monitors = parse_monitors(&hypr_request(&sock, "j/monitors").unwrap()).unwrap();
    let (x, y) = parse_cursorpos(&hypr_request(&sock, "j/cursorpos").unwrap()).unwrap();
    let (i, u, v) = locate(&monitors, x, y).expect("cursor on an output");
    let out = monitors[i].name.to_string();
    let grab = |paint: bool| {
        let mut cap = MirrorOutputCapture::connect(&out, None, paint).expect("connect");
        cap.capture_next(Duration::from_secs(2))
            .expect("capture")
            .expect("frame");
        let (w, h) = cap.dimensions();
        (w, h, cap.yuv420p()[..(w * h) as usize].to_vec())
    };
    let (w, h, with) = grab(true);
    let (_, _, without) = grab(false);
    let s = w as f64 / monitors[i].w;
    let (px, py) = ((u * w as f32) as i32, (v * h as f32) as i32);
    let r = (14.0 * s) as i32;
    // Arrow body sits right/below the hotspot; the control patch is far away.
    let near = |yuv: &[u8]| patch_luma_hash(yuv, w, h, px + r, py + r, r);
    let ctrl_x = if px > w as i32 / 2 {
        px - 20 * r
    } else {
        px + 20 * r
    };
    let far = |yuv: &[u8]| patch_luma_hash(yuv, w, h, ctrl_x, py + r, r);
    eprintln!(
        "[probe] output={out} {w}x{h} cursor_px=({px},{py}) near paint/no-paint={:?}/{:?} far={:?}/{:?}",
        near(&with),
        near(&without),
        far(&with),
        far(&without)
    );
    assert_eq!(
        far(&with),
        far(&without),
        "scene changed between captures; rerun"
    );
    // The overlay routing rule (MonitorRect::video_cursor) must match reality:
    // overlay-capable outputs lose the cursor without paint; video-cursor
    // (headless, software cursor) outputs keep it either way.
    eprintln!(
        "[probe] output={out} classified video_cursor={}",
        monitors[i].video_cursor
    );
    if monitors[i].video_cursor {
        assert_eq!(
            near(&with),
            near(&without),
            "classified video-cursor, but no-paint capture dropped the cursor"
        );
    } else {
        assert_ne!(
            near(&with),
            near(&without),
            "cursor patch identical: cursor hidden/inactive, or no-paint still contains it"
        );
    }
}

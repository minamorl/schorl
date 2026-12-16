//! Damage-driven 2D multi-window pixel atlas (`BT.709 YUV420p / I420`) for the
//! Quest-native shader streaming pipeline.
//!
//! Packs up to 16 Wayland client surfaces into a single 16-aligned 2D video
//! frame (`3840x2160` by default) with:
//! - 16-pixel H.264 macroblock-aligned gutters between cells (zero bleed)
//! - 2-pixel edge clamping + half-texel UV inset (clean mipmaps at window edges)
//! - Aspect-preserving bilinear fit when a window exceeds its grid cell (never
//!   silently clips the right/bottom of a terminal or browser)
//! - Per-cell dirty BT.709 `BGRX -> I420` conversion directly in Rust (cuts
//!   pipe traffic to `ffmpeg` by 2.67x and skips untouched windows completely)

use std::collections::HashMap;

use schorl_compositor::window::WindowId;
use schorl_core::frame::{Frame, PixelFormat};

const GUTTER_PX: u32 = 16;
const BT709_BLACK_Y: u8 = 16;
const BT709_NEUTRAL_UV: u8 = 128;

/// Atlas slot describing where a window lives inside the 2D video frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AtlasSlot {
    /// Destination X pixel in the atlas (16-aligned).
    pub dst_x: u32,
    /// Destination Y pixel in the atlas (16-aligned).
    pub dst_y: u32,
    /// Rendered pixel width inside the atlas (<= cell usable width).
    pub copy_w: u32,
    /// Rendered pixel height inside the atlas (<= cell usable height).
    pub copy_h: u32,
    /// Half-texel inset normalized `(u0, v0, u1, v1)` inside `[0, 1]` (`v0` = top, `v1` = bottom).
    pub uv_rect: [f32; 4],
}

#[derive(Debug)]
struct CachedWindow {
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
    pixels: Vec<u8>,
}

/// CPU-side 2D atlas compositor storing planar BT.709 `yuv420p` (I420).
#[derive(Debug)]
pub struct WindowAtlas {
    width: u32,
    height: u32,
    yuv420p: Vec<u8>,
    cached: HashMap<WindowId, CachedWindow>,
    slots: HashMap<WindowId, AtlasSlot>,
    last_order: Vec<WindowId>,
    dirty: bool,
}

impl WindowAtlas {
    /// Allocate a new 16-aligned `yuv420p` (BT.709 TV range) atlas.
    pub fn new(width: u32, height: u32) -> Self {
        let w = (width / 16).max(1) * 16;
        let h = (height / 16).max(1) * 16;
        let y_len = (w as usize) * (h as usize);
        let uv_len = ((w as usize) / 2) * ((h as usize) / 2);
        let mut yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
        yuv420p[..y_len].fill(BT709_BLACK_Y);
        Self {
            width: w,
            height: h,
            yuv420p,
            cached: HashMap::new(),
            slots: HashMap::new(),
            last_order: Vec::new(),
            dirty: true,
        }
    }

    /// Atlas width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Atlas height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Planar `yuv420p` (I420, BT.709 TV range) byte slice (`width * height * 3 / 2`).
    pub fn yuv420p(&self) -> &[u8] {
        &self.yuv420p
    }

    /// Whether the atlas pixels changed since the last [`Self::clear_dirty`].
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Clear the dirty bit after handing pixels to the H.264 encoder.
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Force the next frame to be treated as dirty (e.g. on keyframe request).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Maximum usable `(width, height)` per cell for `window_count` active windows.
    pub fn cell_usable_dims(&self, window_count: usize) -> (u32, u32) {
        let (cols, rows) = grid_dims(window_count.max(1));
        let pitch_w = (self.width / cols) & !15;
        let pitch_h = (self.height / rows) & !15;
        let max_w = if cols > 1 {
            pitch_w.saturating_sub(GUTTER_PX).max(16)
        } else {
            self.width
        } & !1;
        let max_h = if rows > 1 {
            pitch_h.saturating_sub(GUTTER_PX).max(16)
        } else {
            self.height
        } & !1;
        (max_w, max_h)
    }

    /// Store a newly committed Wayland SHM frame for `window`, updating ONLY
    /// that window's YUV cell if its slot dimensions are unchanged.
    pub fn update_window_frame(&mut self, window: &WindowId, frame: &Frame) {
        self.cached.insert(
            window.clone(),
            CachedWindow {
                width: frame.width_px(),
                height: frame.height_px(),
                stride: frame.stride_bytes(),
                format: frame.format(),
                pixels: frame.pixels().to_vec(),
            },
        );
        if let Some(slot) = self.slots.get(window).copied() {
            let (max_w, max_h) = self.cell_usable_dims(self.last_order.len());
            if let Some(cached) = self.cached.get(window) {
                let (fit_w, fit_h) = fit_dims(cached.width, cached.height, max_w, max_h);
                if fit_w == slot.copy_w && fit_h == slot.copy_h {
                    blit_window_to_yuv420p(
                        &mut self.yuv420p,
                        self.width,
                        self.height,
                        slot.dst_x,
                        slot.dst_y,
                        slot.copy_w,
                        slot.copy_h,
                        max_w,
                        max_h,
                        cached,
                    );
                    self.dirty = true;
                    return;
                }
            }
        }
        // Layout or window dimensions changed; force full repack on next reconcile.
        self.last_order.clear();
        self.dirty = true;
    }

    /// Synchronize active window list, repacking the atlas grid if windows were
    /// added, removed, or resized. Returns `true` if UV slots changed.
    pub fn reconcile(&mut self, active_windows: &[WindowId]) -> bool {
        let clamped: Vec<WindowId> = active_windows.iter().take(16).cloned().collect();
        self.cached.retain(|id, _| clamped.contains(id));

        if clamped == self.last_order && clamped.iter().all(|id| self.slots.contains_key(id)) {
            return false;
        }

        self.clear_yuv();
        self.slots.clear();
        self.last_order = clamped.clone();

        let n = clamped.len();
        if n == 0 {
            self.dirty = true;
            return true;
        }

        let (cols, rows) = grid_dims(n);
        let pitch_w = (self.width / cols) & !15;
        let pitch_h = (self.height / rows) & !15;
        let (max_w, max_h) = self.cell_usable_dims(n);

        for (idx, id) in clamped.iter().enumerate() {
            let col = (idx as u32) % cols;
            let row = (idx as u32) / cols;
            let dst_x = col * pitch_w;
            let dst_y = row * pitch_h;

            let (copy_w, copy_h) = if let Some(cached) = self.cached.get(id) {
                let (cw, ch) = fit_dims(cached.width, cached.height, max_w, max_h);
                blit_window_to_yuv420p(
                    &mut self.yuv420p,
                    self.width,
                    self.height,
                    dst_x,
                    dst_y,
                    cw,
                    ch,
                    max_w,
                    max_h,
                    cached,
                );
                (cw, ch)
            } else {
                (max_w, max_h)
            };

            // Half-texel inset keeps bilinear & mipmap sampling strictly inside the window.
            let u0 = (dst_x as f32 + 0.5) / self.width as f32;
            let v0 = (dst_y as f32 + 0.5) / self.height as f32;
            let u1 =
                (dst_x as f32 + copy_w as f32 - 0.5).max(dst_x as f32 + 0.5) / self.width as f32;
            let v1 =
                (dst_y as f32 + copy_h as f32 - 0.5).max(dst_y as f32 + 0.5) / self.height as f32;
            self.slots.insert(
                id.clone(),
                AtlasSlot {
                    dst_x,
                    dst_y,
                    copy_w,
                    copy_h,
                    uv_rect: [u0, v0, u1, v1],
                },
            );
        }

        self.dirty = true;
        true
    }

    /// Look up the current atlas UV rectangle for `window`.
    pub fn slot(&self, window: &WindowId) -> Option<AtlasSlot> {
        self.slots.get(window).copied()
    }

    /// Return cached native pixel size `(w, h)` if a frame was received.
    pub fn cached_size(&self, window: &WindowId) -> Option<(u32, u32)> {
        self.cached.get(window).map(|c| (c.width, c.height))
    }

    fn clear_yuv(&mut self) {
        let y_len = (self.width as usize) * (self.height as usize);
        self.yuv420p[..y_len].fill(BT709_BLACK_Y);
        self.yuv420p[y_len..].fill(BT709_NEUTRAL_UV);
    }
}

/// Grid packing: 1 -> 1x1, 2 -> 2x1, 3..4 -> 2x2, 5..6 -> 3x2, 7..9 -> 3x3, 10..16 -> 4x4.
const fn grid_dims(count: usize) -> (u32, u32) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3..=4 => (2, 2),
        5..=6 => (3, 2),
        7..=9 => (3, 3),
        _ => (4, 4),
    }
}

/// Fit `(src_w, src_h)` into `(max_w, max_h)` preserving aspect ratio, ensuring even
/// dimensions (`>= 2`) for YUV420p chroma alignment. Returns 1:1 when it already fits.
fn fit_dims(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    if sw <= max_w && sh <= max_h {
        return ((sw & !1).max(2), (sh & !1).max(2));
    }
    let scale_x = max_w as f64 / sw as f64;
    let scale_y = max_h as f64 / sh as f64;
    let scale = scale_x.min(scale_y);
    let out_w = (((sw as f64 * scale).round() as u32).clamp(2, max_w)) & !1;
    let out_h = (((sh as f64 * scale).round() as u32).clamp(2, max_h)) & !1;
    (out_w.max(2), out_h.max(2))
}

#[inline(always)]
fn sample_rgb(src: &CachedWindow, sx: u32, sy: u32, is_bgra: bool) -> (i32, i32, i32) {
    let x = sx.min(src.width.saturating_sub(1)) as usize;
    let y = sy.min(src.height.saturating_sub(1)) as usize;
    let off = y * (src.stride as usize) + x * 4;
    if off + 2 >= src.pixels.len() {
        return (0, 0, 0);
    }
    if is_bgra {
        (
            src.pixels[off + 2] as i32,
            src.pixels[off + 1] as i32,
            src.pixels[off] as i32,
        )
    } else {
        (
            src.pixels[off] as i32,
            src.pixels[off + 1] as i32,
            src.pixels[off + 2] as i32,
        )
    }
}

#[inline(always)]
fn rgb_to_y_bt709(r: i32, g: i32, b: i32) -> u8 {
    // ITU-R BT.709 limited range [16..235], 10-bit fixed point.
    (16 + ((187 * r + 629 * g + 63 * b + 512) >> 10)).clamp(16, 235) as u8
}

#[inline(always)]
fn rgb_to_uv_bt709(r: i32, g: i32, b: i32) -> (u8, u8) {
    // Coefficients sum to 0 so neutral grey (r == g == b) maps to exact 128.
    let u = (128 + ((-103 * r - 347 * g + 450 * b + 512) >> 10)).clamp(16, 240) as u8;
    let v = (128 + ((450 * r - 409 * g - 41 * b + 512) >> 10)).clamp(16, 240) as u8;
    (u, v)
}

/// Convert one window into its atlas cell in planar BT.709 `yuv420p`, with a
/// fast 1:1 path and an aspect-preserving scaled path plus 2px edge padding.
#[allow(clippy::too_many_arguments)]
fn blit_window_to_yuv420p(
    yuv: &mut [u8],
    atlas_w: u32,
    atlas_h: u32,
    dst_x: u32,
    dst_y: u32,
    copy_w: u32,
    copy_h: u32,
    _max_w: u32,
    _max_h: u32,
    src: &CachedWindow,
) {
    let aw = atlas_w as usize;
    let ah = atlas_h as usize;
    let y_len = aw * ah;
    let uv_w = aw / 2;
    let uv_h = ah / 2;
    let uv_len = uv_w * uv_h;

    let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

    let cw = copy_w.min(atlas_w.saturating_sub(dst_x)) & !1;
    let ch = copy_h.min(atlas_h.saturating_sub(dst_y)) & !1;
    if cw < 2 || ch < 2 {
        return;
    }

    let is_bgra = matches!(src.format, PixelFormat::Argb8888 | PixelFormat::Xrgb8888);
    let one_to_one = cw <= src.width
        && ch <= src.height
        && (cw == (src.width & !1))
        && (ch == (src.height & !1));

    if one_to_one {
        let src_stride = src.stride as usize;
        let dx = dst_x as usize;
        let dy = dst_y as usize;
        let cw_u = cw as usize;
        let ch_u = ch as usize;

        for row_pair in (0..ch_u).step_by(2) {
            let s0_row = row_pair * src_stride;
            let s1_row = (row_pair + 1) * src_stride;
            let y0_row = (dy + row_pair) * aw + dx;
            let y1_row = (dy + row_pair + 1) * aw + dx;
            let uv_row = ((dy + row_pair) / 2) * uv_w + (dx / 2);

            if s1_row + cw_u * 4 > src.pixels.len() || y1_row + cw_u > y_plane.len() {
                break;
            }

            let src_r0 = &src.pixels[s0_row..s0_row + cw_u * 4];
            let src_r1 = &src.pixels[s1_row..s1_row + cw_u * 4];

            for col_pair in (0..cw_u).step_by(2) {
                let p0 = col_pair * 4;
                let p1 = p0 + 4;
                let (r00, g00, b00, r01, g01, b01, r10, g10, b10, r11, g11, b11) = if is_bgra {
                    (
                        src_r0[p0 + 2] as i32,
                        src_r0[p0 + 1] as i32,
                        src_r0[p0] as i32,
                        src_r0[p1 + 2] as i32,
                        src_r0[p1 + 1] as i32,
                        src_r0[p1] as i32,
                        src_r1[p0 + 2] as i32,
                        src_r1[p0 + 1] as i32,
                        src_r1[p0] as i32,
                        src_r1[p1 + 2] as i32,
                        src_r1[p1 + 1] as i32,
                        src_r1[p1] as i32,
                    )
                } else {
                    (
                        src_r0[p0] as i32,
                        src_r0[p0 + 1] as i32,
                        src_r0[p0 + 2] as i32,
                        src_r0[p1] as i32,
                        src_r0[p1 + 1] as i32,
                        src_r0[p1 + 2] as i32,
                        src_r1[p0] as i32,
                        src_r1[p0 + 1] as i32,
                        src_r1[p0 + 2] as i32,
                        src_r1[p1] as i32,
                        src_r1[p1 + 1] as i32,
                        src_r1[p1 + 2] as i32,
                    )
                };

                y_plane[y0_row + col_pair] = rgb_to_y_bt709(r00, g00, b00);
                y_plane[y0_row + col_pair + 1] = rgb_to_y_bt709(r01, g01, b01);
                y_plane[y1_row + col_pair] = rgb_to_y_bt709(r10, g10, b10);
                y_plane[y1_row + col_pair + 1] = rgb_to_y_bt709(r11, g11, b11);

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
                u_plane[uv_row + col_pair / 2] = u;
                v_plane[uv_row + col_pair / 2] = v;
            }
        }
    } else {
        // Aspect-preserving scaled path (used only when window exceeds cell dims).
        let dx = dst_x as usize;
        let dy = dst_y as usize;
        let cw_u = cw as usize;
        let ch_u = ch as usize;

        for row_pair in (0..ch_u).step_by(2) {
            let sy0 = ((row_pair as u64) * (src.height as u64) / (ch as u64)) as u32;
            let sy1 = (((row_pair + 1) as u64) * (src.height as u64) / (ch as u64)) as u32;
            let y0_row = (dy + row_pair) * aw + dx;
            let y1_row = (dy + row_pair + 1) * aw + dx;
            let uv_row = ((dy + row_pair) / 2) * uv_w + (dx / 2);

            for col_pair in (0..cw_u).step_by(2) {
                let sx0 = ((col_pair as u64) * (src.width as u64) / (cw as u64)) as u32;
                let sx1 = (((col_pair + 1) as u64) * (src.width as u64) / (cw as u64)) as u32;
                let (r00, g00, b00) = sample_rgb(src, sx0, sy0, is_bgra);
                let (r01, g01, b01) = sample_rgb(src, sx1, sy0, is_bgra);
                let (r10, g10, b10) = sample_rgb(src, sx0, sy1, is_bgra);
                let (r11, g11, b11) = sample_rgb(src, sx1, sy1, is_bgra);

                y_plane[y0_row + col_pair] = rgb_to_y_bt709(r00, g00, b00);
                y_plane[y0_row + col_pair + 1] = rgb_to_y_bt709(r01, g01, b01);
                y_plane[y1_row + col_pair] = rgb_to_y_bt709(r10, g10, b10);
                y_plane[y1_row + col_pair + 1] = rgb_to_y_bt709(r11, g11, b11);

                let (u, v) = rgb_to_uv_bt709(
                    (r00 + r01 + r10 + r11 + 2) >> 2,
                    (g00 + g01 + g10 + g11 + 2) >> 2,
                    (b00 + b01 + b10 + b11 + 2) >> 2,
                );
                u_plane[uv_row + col_pair / 2] = u;
                v_plane[uv_row + col_pair / 2] = v;
            }
        }
    }

    // Clamp 2-pixel edge border into available right/bottom gutter to prevent
    // dark mipmap haloing at window borders.
    let dx = dst_x as usize;
    let dy = dst_y as usize;
    let cw_u = cw as usize;
    let ch_u = ch as usize;
    if dx + cw_u + 2 <= aw {
        for y in 0..ch_u {
            let row = (dy + y) * aw;
            let edge = y_plane[row + dx + cw_u - 1];
            y_plane[row + dx + cw_u] = edge;
            y_plane[row + dx + cw_u + 1] = edge;
        }
        for y in 0..(ch_u / 2) {
            let row = (dy / 2 + y) * uv_w;
            u_plane[row + (dx + cw_u) / 2] = u_plane[row + (dx + cw_u) / 2 - 1];
            v_plane[row + (dx + cw_u) / 2] = v_plane[row + (dx + cw_u) / 2 - 1];
        }
    }
    if dy + ch_u + 2 <= ah {
        let src_y_row = (dy + ch_u - 1) * aw + dx;
        let pad_w = cw_u.min(aw - dx);
        for extra in 0..2 {
            let dst_y_row = (dy + ch_u + extra) * aw + dx;
            y_plane.copy_within(src_y_row..src_y_row + pad_w, dst_y_row);
        }
        let src_uv_row = (dy / 2 + ch_u / 2 - 1) * uv_w + (dx / 2);
        let dst_uv_row = (dy / 2 + ch_u / 2) * uv_w + (dx / 2);
        let pad_uv_w = (cw_u / 2).min(uv_w - dx / 2);
        u_plane.copy_within(src_uv_row..src_uv_row + pad_uv_w, dst_uv_row);
        v_plane.copy_within(src_uv_row..src_uv_row + pad_uv_w, dst_uv_row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schorl_core::frame::FrameOrigin;
    use schorl_core::id::{Id, IdScheme};
    use schorl_core::time::{Clock, SystemClock};

    fn wid(s: &str) -> WindowId {
        WindowId::new(Id::new(IdScheme::Uuidv7, s).expect("id"))
    }

    #[test]
    fn two_windows_pack_with_16px_gutter_and_bt709_yuv() {
        let mut atlas = WindowAtlas::new(128, 64);
        let w1 = wid("w1");
        let w2 = wid("w2");
        let now = SystemClock.now_utc();
        // Pure white XRGB8888 -> BT.709 Y=235, U=128, V=128
        let f1 = Frame::new(
            FrameOrigin::RealCapture,
            PixelFormat::Xrgb8888,
            32,
            32,
            128,
            now,
            vec![0xFF; 32 * 32 * 4],
        )
        .expect("f1");
        // Mid grey (0x80) -> BT.709 neutral U=128, V=128
        let f2 = Frame::new(
            FrameOrigin::RealCapture,
            PixelFormat::Xrgb8888,
            32,
            32,
            128,
            now,
            vec![0x80; 32 * 32 * 4],
        )
        .expect("f2");

        atlas.update_window_frame(&w1, &f1);
        atlas.update_window_frame(&w2, &f2);
        assert!(atlas.reconcile(&[w1.clone(), w2.clone()]));

        let s1 = atlas.slot(&w1).expect("s1");
        let s2 = atlas.slot(&w2).expect("s2");
        assert_eq!((s1.dst_x, s1.dst_y, s1.copy_w, s1.copy_h), (0, 0, 32, 32));
        assert_eq!((s2.dst_x, s2.dst_y, s2.copy_w, s2.copy_h), (64, 0, 32, 32));
        // Gutter exists between slot 1 and slot 2
        assert!(s2.dst_x >= s1.dst_x + s1.copy_w + GUTTER_PX);
        // White maps to Y=235 and neutral chroma 128
        assert_eq!(atlas.yuv420p()[0], 235);
        let y_len = 128 * 64;
        assert_eq!(atlas.yuv420p()[y_len], 128);
        assert_eq!(atlas.yuv420p()[y_len + 64 * 32], 128);
        // Oversized window scales to fit instead of cropping
        let big = Frame::new(
            FrameOrigin::RealCapture,
            PixelFormat::Xrgb8888,
            160,
            80,
            640,
            now,
            vec![0xFF; 160 * 80 * 4],
        )
        .expect("big");
        atlas.update_window_frame(&w1, &big);
        assert!(atlas.reconcile(&[w1.clone(), w2.clone()]));
        let s1_scaled = atlas.slot(&w1).expect("s1_scaled");
        assert!(s1_scaled.copy_w <= 48 && s1_scaled.copy_h <= 64);
        assert_eq!(s1_scaled.copy_w / s1_scaled.copy_h, 2);
    }
}

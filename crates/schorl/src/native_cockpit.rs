//! Multi-panel VR cockpit geometry, 4K asymmetric BT.709 YUV420p atlas packing,
//! CLI specification parsing, and live control command parsing for
//! `schorl-native` mirror mode.
//!
//! Designed for zero-crop, 16px H.264 macroblock-aligned multi-output streaming
//! over a single 3840x2160 `libx264` stream while preserving 100% backwards
//! compatibility with single-output `--mirror-output` mode.

use crate::native_protocol::{BTN_GRIP, BTN_SECONDARY, ControllerStatePacket};
use schorl_panel::math::{Quat, Vec3};

/// Quaternion dot product.
pub fn quat_dot(a: Quat, b: Quat) -> f32 {
    a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w
}

/// Normalize a quaternion when finite and non-degenerate.
pub fn normalize_quat(q: Quat) -> Option<Quat> {
    if !(q.x.is_finite() && q.y.is_finite() && q.z.is_finite() && q.w.is_finite()) {
        return None;
    }
    let len_sq = quat_dot(q, q);
    if !len_sq.is_finite() || len_sq <= 1e-12 {
        return None;
    }
    let inv_len = len_sq.sqrt().recip();
    Some(Quat::new(
        q.x * inv_len,
        q.y * inv_len,
        q.z * inv_len,
        q.w * inv_len,
    ))
}

/// Flip the sign of `q` if needed so `quat_dot(reference, q) >= 0`, keeping
/// quaternion trajectories continuous across the `q == -q` double cover.
pub fn align_quat_hemisphere(q: Quat, reference: Quat) -> Quat {
    if quat_dot(reference, q) < 0.0 {
        Quat::new(-q.x, -q.y, -q.z, -q.w)
    } else {
        q
    }
}

/// H.264 macroblock-aligned separation between atlas cells (zero bleed).
pub const ATLAS_GUTTER_PX: u32 = 16;
/// BT.709 TV-range black luma level.
pub const BT709_BLACK_Y: u8 = 16;
/// BT.709 neutral chroma level.
pub const BT709_NEUTRAL_UV: u8 = 128;

/// Default eye height used before the Quest 3 delivers its first `HeadPose`.
pub const DEFAULT_EYE_HEIGHT_M: f32 = 1.32;
/// Default primary (center) mirror panel width in meters.
pub const DEFAULT_MAIN_WIDTH_M: f32 = 2.35;
/// Default primary mirror panel distance in meters.
pub const DEFAULT_MAIN_DISTANCE_M: f32 = 1.45;
/// Default side (YouTube / browser) panel width in meters.
pub const DEFAULT_SIDE_WIDTH_M: f32 = 1.35;
/// Default inward curve yaw angle (degrees) for left/right side panels.
pub const DEFAULT_SIDE_INWARD_YAW_DEG: f32 = 32.0;
/// Default bottom (terminal / chat) panel width in meters.
pub const DEFAULT_BOTTOM_WIDTH_M: f32 = 1.65;
/// Default upward tilt pitch angle (degrees) for the bottom panel.
pub const DEFAULT_BOTTOM_PITCH_DEG: f32 = 25.0;
/// Default top panel width in meters.
pub const DEFAULT_TOP_WIDTH_M: f32 = 1.65;
/// Default downward tilt pitch angle (degrees) for a top panel.
pub const DEFAULT_TOP_PITCH_DEG: f32 = -20.0;
/// Horizontal gap (meters) between main panel edge and side panel inner edge.
pub const DEFAULT_HORIZ_GAP_M: f32 = 0.08;
/// Vertical gap (meters) between main panel edge and bottom/top panel edge.
pub const DEFAULT_VERT_GAP_M: f32 = 0.06;

/// HMD anchor in STAGE/LOCAL space (`pos` in meters, `forward_yaw` in radians
/// where 0 points along `-Z` and positive turns toward `+X`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadAnchor {
    /// Head center position in meters.
    pub pos: Vec3,
    /// Horizontal forward yaw in radians (`0` along `-Z`, positive toward `+X`).
    pub forward_yaw: f32,
}

impl Default for HeadAnchor {
    fn default() -> Self {
        Self {
            pos: Vec3::new(0.0, DEFAULT_EYE_HEIGHT_M, 0.0),
            forward_yaw: 0.0,
        }
    }
}

/// Spatial role of a virtual monitor panel inside the VR cockpit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelRole {
    /// Primary front panel (S Pen / coding / main Hyprland output).
    Center,
    /// Right-hand angled side panel (e.g. YouTube / browser).
    Right,
    /// Left-hand angled side panel (e.g. YouTube / docs).
    Left,
    /// Lower upward-tilted panel (e.g. terminal / chat).
    Bottom,
    /// Upper downward-tilted panel.
    Top,
}

impl PanelRole {
    /// Parse a role string (`center`, `right`, `left`, `bottom`, `top`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "center" | "main" | "front" => Ok(Self::Center),
            "right" => Ok(Self::Right),
            "left" => Ok(Self::Left),
            "bottom" | "down" | "below" => Ok(Self::Bottom),
            "top" | "up" | "above" => Ok(Self::Top),
            other => Err(format!(
                "unknown panel role '{other}' (use center|right|left|bottom|top)"
            )),
        }
    }

    /// Canonical lowercase role label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Right => "right",
            Self::Left => "left",
            Self::Bottom => "bottom",
            Self::Top => "top",
        }
    }

    /// Default spatial role assigned when omitted on the CLI.
    pub const fn default_for_index(idx: usize) -> Self {
        match idx {
            0 => Self::Center,
            1 => Self::Right,
            2 => Self::Bottom,
            3 => Self::Left,
            4 => Self::Top,
            _ => Self::Right,
        }
    }

    /// Default physical width (meters) for this role.
    pub const fn default_width_m(self, main_width_m: f32) -> f32 {
        match self {
            Self::Center => main_width_m,
            Self::Right | Self::Left => DEFAULT_SIDE_WIDTH_M,
            Self::Bottom => DEFAULT_BOTTOM_WIDTH_M,
            Self::Top => DEFAULT_TOP_WIDTH_M,
        }
    }

    /// Default right-handed Y-axis yaw (degrees) in cockpit local space.
    /// Negative yaw turns `+Z` normal toward `-X` (right panel faces user);
    /// positive yaw turns `+Z` normal toward `+X` (left panel faces user).
    pub const fn default_yaw_deg(self) -> f32 {
        match self {
            Self::Center | Self::Bottom | Self::Top => 0.0,
            Self::Right => -DEFAULT_SIDE_INWARD_YAW_DEG,
            Self::Left => DEFAULT_SIDE_INWARD_YAW_DEG,
        }
    }

    /// Default upward tilt pitch (degrees): positive tilts panel normal toward `+Y`.
    pub const fn default_pitch_deg(self) -> f32 {
        match self {
            Self::Bottom => DEFAULT_BOTTOM_PITCH_DEG,
            Self::Top => DEFAULT_TOP_PITCH_DEG,
            Self::Center | Self::Right | Self::Left => 0.0,
        }
    }
}

/// Named cockpit spatial arrangement presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CockpitPreset {
    /// Center + right-angled side + bottom tilted terminal.
    CockpitRight,
    /// Center + left-angled side + bottom tilted terminal.
    CockpitLeft,
    /// Center + right-angled side + left-angled side (+ optional bottom if 4+ panels).
    DualSide,
    /// Single center panel only (expands center to full 4K atlas budget).
    Single,
}

impl CockpitPreset {
    /// Parse a preset name (`cockpit-right`, `cockpit-left`, `dual-side`, `single`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "cockpit-right" | "right" => Ok(Self::CockpitRight),
            "cockpit-left" | "left" => Ok(Self::CockpitLeft),
            "dual-side" | "dual" => Ok(Self::DualSide),
            "single" | "focus" => Ok(Self::Single),
            other => Err(format!(
                "unknown preset '{other}' (use cockpit-right|cockpit-left|dual-side|single)"
            )),
        }
    }

    /// Canonical CLI/ctl name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CockpitRight => "cockpit-right",
            Self::CockpitLeft => "cockpit-left",
            Self::DualSide => "dual-side",
            Self::Single => "single",
        }
    }
}

/// Atlas resolution allocation profile across primary and auxiliary panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionMode {
    /// Balanced 2K-native main split: in 3840x2160 gives center an exact 1:1
    /// `2560x1440` QHD cell (zero resampling for 2K `SCHORL-MAIN`!), side at
    /// `(2576, 0)` up to `1264x1440`, and bottom at `(0, 1456)` up to `3840x704`
    /// with strict 16px H.264 macroblock gutters between all cells.
    #[default]
    Balanced,
    /// Main-panel priority 3/4 split: in 3840x2160 gives center up to `2864x1600`,
    /// side up to `960x1600`, bottom up to `3840x544`.
    MainPriority,
    /// Experimental compact `3840x1440` right-column-stacked 3-panel packing:
    /// places `Center` at `(0, 0)` up to `2544x1440` (`2544x1430` for 16:9),
    /// `Right`/`Left` at `(2560, 0)` up to `1280x720` (fits `1262x710` / `1280x720`),
    /// and `Bottom`/`Top` at `(2560, 736)` up to `1280x704` with strict 16px
    /// H.264 macroblock gutters while preserving 3D cockpit roles and SCNL v1.
    Packed3840x1440,
}

impl ResolutionMode {
    /// Parse resolution profile name (`balanced`, `main-priority`, `packed-3840x1440`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "balanced" | "balance" | "default" => Ok(Self::Balanced),
            "main-priority" | "main-4k" | "main" | "priority" => Ok(Self::MainPriority),
            "packed-3840x1440" | "packed" | "compact-3840x1440" => Ok(Self::Packed3840x1440),
            other => Err(format!(
                "unknown resolution mode '{other}' (use balanced|main-priority|packed-3840x1440)"
            )),
        }
    }

    /// Canonical label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::MainPriority => "main-priority",
            Self::Packed3840x1440 => "packed-3840x1440",
        }
    }

    /// Default atlas `(width, height)` when `--atlas` is not explicitly specified.
    pub const fn default_atlas_dims(self) -> (u32, u32) {
        match self {
            Self::Balanced | Self::MainPriority => (3840, 2160),
            Self::Packed3840x1440 => (3840, 1440),
        }
    }
}

/// Parse `WxH` pixel dimensions (minimum `16x16`).
pub fn parse_wxh_dims(val: &str, flag: &str) -> Result<(u32, u32), String> {
    let (w, h) = val
        .split_once('x')
        .or_else(|| val.split_once('X'))
        .ok_or_else(|| format!("{flag} must be WxH, e.g. 1920x720"))?;
    let ww: u32 = w.parse().map_err(|_| format!("invalid width for {flag}"))?;
    let hh: u32 = h
        .parse()
        .map_err(|_| format!("invalid height for {flag}"))?;
    if ww < 16 || hh < 16 {
        return Err(format!("{flag} dimensions too small (min 16x16)"));
    }
    Ok((ww, hh))
}

/// CLI/ctl specification of one mirrored Hyprland output panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorPanelSpec {
    /// Wayland output name (`HDMI-A-1`, `SCHORL-SIDE`, `auto`, etc.).
    pub output: String,
    /// Optional explicit spatial role; if `None`, derived from panel index / preset.
    pub role: Option<PanelRole>,
    /// Optional per-panel resolution ceiling override.
    pub max_size: Option<(u32, u32)>,
}

impl MirrorPanelSpec {
    /// Parse `OUTPUT[:ROLE][:WxH]` or `OUTPUT[:WxH]`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("mirror panel spec cannot be empty".to_owned());
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() > 3 {
            return Err(format!(
                "invalid --mirror-panel '{raw}' (expected OUTPUT[:ROLE][:WxH])"
            ));
        }
        let output = parts[0].trim();
        if output.is_empty() {
            return Err(format!("missing output name in '{raw}'"));
        }
        match parts.len() {
            1 => Ok(Self {
                output: output.to_owned(),
                role: None,
                max_size: None,
            }),
            2 => {
                let p1 = parts[1].trim();
                if p1.eq_ignore_ascii_case("native") || p1.eq_ignore_ascii_case("auto") {
                    Ok(Self {
                        output: output.to_owned(),
                        role: None,
                        max_size: None,
                    })
                } else if p1.contains('x') || p1.contains('X') {
                    let dims = parse_wxh_dims(p1, "--mirror-panel")?;
                    Ok(Self {
                        output: output.to_owned(),
                        role: None,
                        max_size: Some(dims),
                    })
                } else {
                    let role = PanelRole::parse(p1)?;
                    Ok(Self {
                        output: output.to_owned(),
                        role: Some(role),
                        max_size: None,
                    })
                }
            }
            3 => {
                let role = PanelRole::parse(parts[1].trim())?;
                let p2 = parts[2].trim();
                let max_size =
                    if p2.eq_ignore_ascii_case("native") || p2.eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        Some(parse_wxh_dims(p2, "--mirror-panel")?)
                    };
                Ok(Self {
                    output: output.to_owned(),
                    role: Some(role),
                    max_size,
                })
            }
            _ => unreachable!(),
        }
    }
}

/// Configuration & live runtime state of one panel in the 3D cockpit.
#[derive(Debug, Clone, PartialEq)]
pub struct CockpitPanelConfig {
    /// Stable wire protocol `window_id` (`1..=16`).
    pub window_id: u32,
    /// Requested Wayland output name.
    pub output: String,
    /// Spatial role in the cockpit.
    pub role: PanelRole,
    /// Whether this panel is currently visible (toggled off in `CockpitPreset::Single`).
    pub enabled: bool,
    /// Physical width in meters.
    pub width_m: f32,
    /// User-adjusted cockpit-local offset in meters (preserved across recenter).
    pub offset_m: Vec3,
    /// Panel local horizontal yaw (degrees, right-handed Y-axis).
    pub yaw_deg: f32,
    /// Panel local upward tilt pitch (degrees, positive tilts normal upward).
    pub pitch_deg: f32,
    /// Panel center-local custom orientation offset applied after `(yaw_deg, pitch_deg)`.
    /// Defaults to [`Quat::IDENTITY`] and is cleared on B/Y recenter, preset switch, or
    /// explicit `--ctl panel-angle`.
    pub orientation_offset: Quat,
    /// Optional per-panel capture ceiling override (`None` = auto from atlas cell budget).
    pub max_size_override: Option<(u32, u32)>,
    /// Current pixel width (used for aspect ratio).
    pub pixel_w: u32,
    /// Current pixel height (used for aspect ratio).
    pub pixel_h: u32,
}

impl CockpitPanelConfig {
    /// Compute physical `[width_m, height_m]` preserving current pixel aspect ratio.
    pub fn size_m(&self) -> [f32; 2] {
        let aspect = (self.pixel_w as f32 / self.pixel_h.max(1) as f32).clamp(0.4, 4.5);
        [self.width_m, self.width_m / aspect]
    }

    /// Base cockpit-local orientation from `(yaw_deg, pitch_deg)` without custom wrist offset.
    pub fn base_local_quat(&self) -> Quat {
        let q_yaw = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), self.yaw_deg.to_radians());
        // Positive pitch_deg tilts panel normal (+Z) upward (+Y): right-handed X-axis angle is -pitch.
        let q_pitch =
            Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), (-self.pitch_deg).to_radians());
        normalize_quat(q_yaw.mul(q_pitch)).unwrap_or(Quat::IDENTITY)
    }

    /// Whether this panel currently has a non-identity custom wrist orientation offset.
    pub fn has_custom_orientation(&self) -> bool {
        let q = normalize_quat(self.orientation_offset).unwrap_or(Quat::IDENTITY);
        quat_dot(q, Quat::IDENTITY).abs() < 1.0 - 1e-5
    }

    /// Construct default panel config for `(window_id, output, role)`.
    pub fn for_role(
        window_id: u32,
        output: String,
        role: PanelRole,
        main_width_m: f32,
        max_size_override: Option<(u32, u32)>,
    ) -> Self {
        let (default_pw, default_ph) = match role {
            PanelRole::Center => (3840, 2160),
            PanelRole::Right | PanelRole::Left => (1920, 1080),
            PanelRole::Bottom | PanelRole::Top => (1920, 720),
        };
        Self {
            window_id,
            output,
            role,
            enabled: true,
            width_m: role.default_width_m(main_width_m),
            offset_m: Vec3::ZERO,
            yaw_deg: role.default_yaw_deg(),
            pitch_deg: role.default_pitch_deg(),
            orientation_offset: Quat::IDENTITY,
            max_size_override,
            pixel_w: default_pw,
            pixel_h: default_ph,
        }
    }
}

/// Computed 3D world pose for one cockpit panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelWorldPose {
    /// Stable protocol `window_id`.
    pub window_id: u32,
    /// World-space center position in meters.
    pub pos: Vec3,
    /// World-space unit quaternion (local `+Z` faces the viewer).
    pub quat: Quat,
    /// Physical `[width_m, height_m]`.
    pub size_m: [f32; 2],
}

/// Complete multi-panel cockpit geometry controller.
#[derive(Debug, Clone)]
pub struct CockpitLayout {
    /// Primary distance from eye anchor to center panel (meters).
    pub distance_m: f32,
    /// Horizontal gap between main panel and side panel hinges (meters).
    pub horiz_gap_m: f32,
    /// Vertical gap between main panel and bottom/top panel hinges (meters).
    pub vert_gap_m: f32,
    /// Current active preset.
    pub preset: CockpitPreset,
    /// Resolution allocation profile.
    pub resolution_mode: ResolutionMode,
    /// Ordered panels (panel 0 is the primary panel).
    pub panels: Vec<CockpitPanelConfig>,
    next_window_id: u32,
}

impl CockpitLayout {
    /// Build a cockpit layout from parsed CLI specs.
    pub fn from_specs(
        specs: &[MirrorPanelSpec],
        main_width_m: f32,
        distance_m: f32,
        preset: Option<CockpitPreset>,
        resolution_mode: ResolutionMode,
    ) -> Self {
        let mut panels = Vec::with_capacity(specs.len().min(16));
        let mut next_id = 1u32;
        for (idx, spec) in specs.iter().take(16).enumerate() {
            let role = spec
                .role
                .unwrap_or_else(|| PanelRole::default_for_index(idx));
            let panel = CockpitPanelConfig::for_role(
                next_id,
                spec.output.clone(),
                role,
                main_width_m,
                spec.max_size,
            );
            panels.push(panel);
            next_id += 1;
        }
        let inferred_preset = preset.unwrap_or_else(|| infer_preset(&panels));
        let mut layout = Self {
            distance_m: distance_m.clamp(0.55, 5.00),
            horiz_gap_m: DEFAULT_HORIZ_GAP_M,
            vert_gap_m: DEFAULT_VERT_GAP_M,
            preset: inferred_preset,
            resolution_mode,
            panels,
            next_window_id: next_id,
        };
        if let Some(p) = preset {
            layout.apply_preset(p);
        }
        layout
    }

    /// Number of currently enabled panels.
    pub fn enabled_count(&self) -> usize {
        self.panels.iter().filter(|p| p.enabled).count()
    }

    /// Indices of currently enabled panels.
    pub fn enabled_indices(&self) -> Vec<usize> {
        self.panels
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.enabled.then_some(i))
            .collect()
    }

    /// Apply a named cockpit preset, resetting panel offsets and angles to the
    /// preset's canonical stereo geometry.
    pub fn apply_preset(&mut self, preset: CockpitPreset) {
        self.preset = preset;
        let main_w = self
            .panels
            .first()
            .map_or(DEFAULT_MAIN_WIDTH_M, |p| p.width_m);

        match preset {
            CockpitPreset::Single => {
                for (i, p) in self.panels.iter_mut().enumerate() {
                    p.enabled = i == 0;
                    if i == 0 {
                        p.role = PanelRole::Center;
                        p.yaw_deg = 0.0;
                        p.pitch_deg = 0.0;
                        p.offset_m = Vec3::ZERO;
                        p.orientation_offset = Quat::IDENTITY;
                    }
                }
            }
            CockpitPreset::CockpitRight => {
                let roles = [
                    PanelRole::Center,
                    PanelRole::Right,
                    PanelRole::Bottom,
                    PanelRole::Left,
                    PanelRole::Top,
                ];
                for (i, p) in self.panels.iter_mut().enumerate() {
                    let role = roles.get(i).copied().unwrap_or(PanelRole::Right);
                    p.enabled = true;
                    p.role = role;
                    p.width_m = if i == 0 {
                        main_w
                    } else {
                        role.default_width_m(main_w)
                    };
                    p.yaw_deg = role.default_yaw_deg();
                    p.pitch_deg = role.default_pitch_deg();
                    p.offset_m = Vec3::ZERO;
                    p.orientation_offset = Quat::IDENTITY;
                }
            }
            CockpitPreset::CockpitLeft => {
                let roles = [
                    PanelRole::Center,
                    PanelRole::Left,
                    PanelRole::Bottom,
                    PanelRole::Right,
                    PanelRole::Top,
                ];
                for (i, p) in self.panels.iter_mut().enumerate() {
                    let role = roles.get(i).copied().unwrap_or(PanelRole::Left);
                    p.enabled = true;
                    p.role = role;
                    p.width_m = if i == 0 {
                        main_w
                    } else {
                        role.default_width_m(main_w)
                    };
                    p.yaw_deg = role.default_yaw_deg();
                    p.pitch_deg = role.default_pitch_deg();
                    p.offset_m = Vec3::ZERO;
                    p.orientation_offset = Quat::IDENTITY;
                }
            }
            CockpitPreset::DualSide => {
                let roles = [
                    PanelRole::Center,
                    PanelRole::Right,
                    PanelRole::Left,
                    PanelRole::Bottom,
                    PanelRole::Top,
                ];
                for (i, p) in self.panels.iter_mut().enumerate() {
                    let role = roles.get(i).copied().unwrap_or(PanelRole::Right);
                    p.enabled = true;
                    p.role = role;
                    p.width_m = if i == 0 {
                        main_w
                    } else {
                        role.default_width_m(main_w)
                    };
                    p.yaw_deg = role.default_yaw_deg();
                    p.pitch_deg = role.default_pitch_deg();
                    p.offset_m = Vec3::ZERO;
                    p.orientation_offset = Quat::IDENTITY;
                }
            }
        }
    }

    /// Resolve a panel target selector (output name, role name, `"side"` alias,
    /// or 1-based index) to its index inside `self.panels`.
    pub fn find_panel(&self, target: &str) -> Option<usize> {
        let t = target.trim();
        if t.is_empty() {
            return None;
        }
        // 1. Exact output name match (case-sensitive, then case-insensitive)
        if let Some(i) = self.panels.iter().position(|p| p.output == t) {
            return Some(i);
        }
        if let Some(i) = self
            .panels
            .iter()
            .position(|p| p.output.eq_ignore_ascii_case(t))
        {
            return Some(i);
        }
        // 2. Role name or "side" alias
        if t.eq_ignore_ascii_case("side") {
            return self
                .panels
                .iter()
                .position(|p| matches!(p.role, PanelRole::Right | PanelRole::Left));
        }
        if let Ok(role) = PanelRole::parse(t)
            && let Some(i) = self.panels.iter().position(|p| p.role == role)
        {
            return Some(i);
        }
        // 3. 1-based numeric index or window_id
        if let Ok(n) = t.parse::<usize>()
            && n >= 1
            && n <= self.panels.len()
        {
            return Some(n - 1);
        }
        None
    }

    /// Add a new panel dynamically (up to 16 total). Returns the new panel's index.
    pub fn add_panel(&mut self, spec: MirrorPanelSpec) -> Result<usize, String> {
        if self.panels.len() >= 16 {
            return Err("maximum of 16 panels reached".to_owned());
        }
        if self
            .panels
            .iter()
            .any(|p| p.output.eq_ignore_ascii_case(&spec.output))
        {
            return Err(format!("panel for output '{}' already exists", spec.output));
        }
        let idx = self.panels.len();
        let role = spec
            .role
            .unwrap_or_else(|| PanelRole::default_for_index(idx));
        let main_w = self
            .panels
            .first()
            .map_or(DEFAULT_MAIN_WIDTH_M, |p| p.width_m);
        let id = self.next_window_id;
        self.next_window_id += 1;
        let panel = CockpitPanelConfig::for_role(id, spec.output, role, main_w, spec.max_size);
        self.panels.push(panel);
        if self.preset == CockpitPreset::Single && self.panels.len() > 1 {
            self.preset = infer_preset(&self.panels);
        }
        Ok(idx)
    }

    /// Remove a panel by selector (refuses to remove the last remaining panel).
    pub fn remove_panel(&mut self, target: &str) -> Result<CockpitPanelConfig, String> {
        if self.panels.len() <= 1 {
            return Err("cannot remove the last remaining mirror panel".to_owned());
        }
        let idx = self
            .find_panel(target)
            .ok_or_else(|| format!("panel '{target}' not found"))?;
        let removed = self.panels.remove(idx);
        if self.enabled_count() == 0
            && let Some(first) = self.panels.first_mut()
        {
            first.enabled = true;
        }
        Ok(removed)
    }

    /// Compute cockpit-local `(base_pos, local_pos, local_quat, size_m)` for `panel_idx`.
    pub fn panel_local_pose(&self, panel_idx: usize) -> (Vec3, Vec3, Quat, [f32; 2]) {
        let panel = &self.panels[panel_idx];
        let size_m = panel.size_m();
        let main_size = self
            .panels
            .iter()
            .find(|p| p.enabled && p.role == PanelRole::Center)
            .or_else(|| self.panels.first())
            .map_or(
                [DEFAULT_MAIN_WIDTH_M, DEFAULT_MAIN_WIDTH_M * 9.0 / 16.0],
                |p| p.size_m(),
            );

        let same_role_rank = self.panels[..panel_idx]
            .iter()
            .filter(|p| p.enabled && p.role == panel.role)
            .count();

        let base_pos = match panel.role {
            PanelRole::Center => {
                let extra_x = (same_role_rank as f32) * (size_m[0] + self.horiz_gap_m);
                Vec3::new(extra_x, 0.0, -self.distance_m)
            }
            PanelRole::Right => {
                let inward = (-panel.yaw_deg).clamp(0.0, 80.0).to_radians();
                let half_w = size_m[0] * 0.5;
                let hinge_x = main_size[0] * 0.5 + self.horiz_gap_m;
                let hinge_z = -self.distance_m;
                let extra = same_role_rank as f32;
                let step_x = (size_m[0] + self.horiz_gap_m) * inward.cos();
                let step_z = (size_m[0] + self.horiz_gap_m) * inward.sin();
                Vec3::new(
                    hinge_x + half_w * inward.cos() + extra * step_x,
                    0.0,
                    hinge_z + half_w * inward.sin() + extra * step_z,
                )
            }
            PanelRole::Left => {
                let inward = panel.yaw_deg.clamp(0.0, 80.0).to_radians();
                let half_w = size_m[0] * 0.5;
                let hinge_x = -(main_size[0] * 0.5 + self.horiz_gap_m);
                let hinge_z = -self.distance_m;
                let extra = same_role_rank as f32;
                let step_x = (size_m[0] + self.horiz_gap_m) * inward.cos();
                let step_z = (size_m[0] + self.horiz_gap_m) * inward.sin();
                Vec3::new(
                    hinge_x - half_w * inward.cos() - extra * step_x,
                    0.0,
                    hinge_z + half_w * inward.sin() + extra * step_z,
                )
            }
            PanelRole::Bottom => {
                let tilt = panel.pitch_deg.clamp(0.0, 75.0).to_radians();
                let half_h = size_m[1] * 0.5;
                let hinge_y = -(main_size[1] * 0.5 + self.vert_gap_m);
                let hinge_z = -self.distance_m;
                let extra = same_role_rank as f32;
                let step_y = (size_m[1] + self.vert_gap_m) * tilt.cos();
                let step_z = (size_m[1] + self.vert_gap_m) * tilt.sin();
                Vec3::new(
                    0.0,
                    hinge_y - half_h * tilt.cos() - extra * step_y,
                    hinge_z + half_h * tilt.sin() + extra * step_z,
                )
            }
            PanelRole::Top => {
                let tilt = (-panel.pitch_deg).clamp(0.0, 75.0).to_radians();
                let half_h = size_m[1] * 0.5;
                let hinge_y = main_size[1] * 0.5 + self.vert_gap_m;
                let hinge_z = -self.distance_m;
                let extra = same_role_rank as f32;
                let step_y = (size_m[1] + self.vert_gap_m) * tilt.cos();
                let step_z = (size_m[1] + self.vert_gap_m) * tilt.sin();
                Vec3::new(
                    0.0,
                    hinge_y + half_h * tilt.cos() + extra * step_y,
                    hinge_z + half_h * tilt.sin() + extra * step_z,
                )
            }
        };

        let local_pos = base_pos.add(panel.offset_m);
        let base_quat = panel.base_local_quat();
        let offset_quat = normalize_quat(panel.orientation_offset).unwrap_or(Quat::IDENTITY);
        let local_quat = normalize_quat(base_quat.mul(offset_quat)).unwrap_or(base_quat);
        (base_pos, local_pos, local_quat, size_m)
    }

    /// Compute the world-space pose for one panel relative to `anchor`.
    pub fn panel_world_pose(&self, panel_idx: usize, anchor: HeadAnchor) -> Option<PanelWorldPose> {
        let panel = self.panels.get(panel_idx)?;
        let origin = Vec3::new(anchor.pos.x, anchor.pos.y.clamp(0.40, 2.40), anchor.pos.z);
        let q_head = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -anchor.forward_yaw);
        let (_, local_pos, local_quat, size_m) = self.panel_local_pose(panel_idx);
        let world_pos = origin.add(q_head.rotate(local_pos));
        let world_quat = normalize_quat(q_head.mul(local_quat)).unwrap_or(Quat::IDENTITY);
        Some(PanelWorldPose {
            window_id: panel.window_id,
            pos: world_pos,
            quat: world_quat,
            size_m,
        })
    }

    /// Compute world-space poses for all enabled panels relative to `anchor`,
    /// preserving the exact relative stereo arrangement on recenter/mount/resume.
    pub fn compute_world_poses(&self, anchor: HeadAnchor) -> Vec<(usize, PanelWorldPose)> {
        let mut out = Vec::with_capacity(self.panels.len());
        for (idx, panel) in self.panels.iter().enumerate() {
            if !panel.enabled {
                continue;
            }
            if let Some(pose) = self.panel_world_pose(idx, anchor) {
                out.push((idx, pose));
            }
        }
        out
    }

    /// Clear custom wrist orientation offsets on all panels, restoring each panel
    /// to its cockpit `(yaw_deg, pitch_deg)` orientation.
    pub fn clear_custom_orientations(&mut self) {
        for p in &mut self.panels {
            p.orientation_offset = Quat::IDENTITY;
        }
    }

    /// Clear the custom wrist orientation offset on a single panel.
    pub fn clear_panel_custom_orientation(&mut self, panel_idx: usize) {
        if let Some(p) = self.panels.get_mut(panel_idx) {
            p.orientation_offset = Quat::IDENTITY;
        }
    }

    /// Update a panel's local offset and facing yaw from a world-space grab target
    /// so user controller drags persist cleanly across subsequent recenters.
    pub fn update_panel_from_world_grab(
        &mut self,
        panel_idx: usize,
        anchor: HeadAnchor,
        world_target: Vec3,
    ) {
        if panel_idx >= self.panels.len() {
            return;
        }
        let origin = Vec3::new(anchor.pos.x, anchor.pos.y.clamp(0.40, 2.40), anchor.pos.z);
        let q_head = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -anchor.forward_yaw);
        let inv_head = q_head.conjugate();
        let local_target = inv_head.rotate(world_target.sub(origin));
        let (base_pos, _, _, _) = self.panel_local_pose(panel_idx);
        let offset = local_target.sub(base_pos);
        // Face toward user origin horizontally in cockpit local space.
        let local_yaw = (-local_target.x).atan2(-local_target.z).to_degrees();
        let p = &mut self.panels[panel_idx];
        p.offset_m = Vec3::new(
            offset.x.clamp(-3.0, 3.0),
            offset.y.clamp(-2.0, 2.0),
            offset.z.clamp(-2.5, 2.5),
        );
        p.yaw_deg = local_yaw.clamp(-85.0, 85.0);
        p.orientation_offset = Quat::IDENTITY;
    }

    /// Update a grabbed panel's cockpit-local position offset and/or center-local
    /// orientation offset from world-space targets without overwriting base
    /// `(yaw_deg, pitch_deg)` hinge angles.
    ///
    /// Passing `None` for either component leaves that component frozen in place
    /// (used during tracking loss).
    pub fn update_panel_from_world_grab_pose(
        &mut self,
        panel_idx: usize,
        anchor: HeadAnchor,
        world_target: Option<Vec3>,
        world_orientation: Option<Quat>,
    ) {
        if panel_idx >= self.panels.len() {
            return;
        }
        let origin = Vec3::new(anchor.pos.x, anchor.pos.y.clamp(0.40, 2.40), anchor.pos.z);
        let q_head = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -anchor.forward_yaw);
        let inv_head = q_head.conjugate();
        let (base_pos, _, _, _) = self.panel_local_pose(panel_idx);

        if let Some(target) = world_target
            && target.x.is_finite()
            && target.y.is_finite()
            && target.z.is_finite()
        {
            let local_target = inv_head.rotate(target.sub(origin));
            let offset = local_target.sub(base_pos);
            self.panels[panel_idx].offset_m = Vec3::new(
                offset.x.clamp(-3.0, 3.0),
                offset.y.clamp(-2.0, 2.0),
                offset.z.clamp(-2.5, 2.5),
            );
        }

        if let Some(world_quat) = world_orientation.and_then(normalize_quat) {
            let p = &mut self.panels[panel_idx];
            let base_quat = p.base_local_quat();
            let desired_local = inv_head.mul(world_quat);
            if let Some(raw_offset) = normalize_quat(base_quat.conjugate().mul(desired_local)) {
                p.orientation_offset = align_quat_hemisphere(raw_offset, p.orientation_offset);
            }
        }
    }

    /// Compute the 4 world-space corner points of a panel pose (useful for
    /// geometric non-overlap verification).
    pub fn panel_world_corners(pose: &PanelWorldPose) -> [Vec3; 4] {
        let hw = pose.size_m[0] * 0.5;
        let hh = pose.size_m[1] * 0.5;
        let local = [
            Vec3::new(-hw, hh, 0.0),
            Vec3::new(hw, hh, 0.0),
            Vec3::new(hw, -hh, 0.0),
            Vec3::new(-hw, -hh, 0.0),
        ];
        [
            pose.pos.add(pose.quat.rotate(local[0])),
            pose.pos.add(pose.quat.rotate(local[1])),
            pose.pos.add(pose.quat.rotate(local[2])),
            pose.pos.add(pose.quat.rotate(local[3])),
        ]
    }
}

// =============================================================================
// Shared Ray-Plane Hit Testing & Per-Panel Wrist Grab State Machine
// =============================================================================

/// Ray-plane intersection in panel local space using the exact normalized pose
/// inverse shared with Quest 3's `mat4_inv_pose` + `traceWindows`.
///
/// Returns `Some((hit_t, local_u, local_v))` with `local_u, local_v in [0, 1]`
/// (`v = 0` top, `v = 1` bottom).
pub fn ray_intersect_panel(
    origin: Vec3,
    dir: Vec3,
    win_pos: Vec3,
    win_quat: Quat,
    size_m: [f32; 2],
) -> Option<(f32, f32, f32)> {
    if !(origin.x.is_finite()
        && origin.y.is_finite()
        && origin.z.is_finite()
        && dir.x.is_finite()
        && dir.y.is_finite()
        && dir.z.is_finite()
        && size_m[0].is_finite()
        && size_m[1].is_finite()
        && size_m[0] > 1e-4
        && size_m[1] > 1e-4)
    {
        return None;
    }
    let unit_q = normalize_quat(win_quat)?;
    let inv_q = unit_q.conjugate();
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

/// Anchored controller and panel world orientations captured when a grab starts
/// (or re-anchored without jump after tracking recovery).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrabOrientationAnchor {
    /// Controller aim orientation quaternion in world space at anchor time.
    pub start_ctrl_quat: Quat,
    /// Panel world orientation quaternion at anchor time.
    pub start_panel_quat: Quat,
}

/// Compute the panel's target world orientation from the controller's relative
/// wrist rotation `q_curr * q_start^-1` applied to `start_panel_quat`.
///
/// Guarantees zero grab jump when `current_ctrl_quat == start_ctrl_quat` (even
/// under quaternion sign negation `q <-> -q`) and maintains hemisphere continuity
/// against `prev_panel_quat`.
pub fn compute_relative_grab_orientation(
    anchor: GrabOrientationAnchor,
    current_ctrl_quat: Quat,
    prev_panel_quat: Quat,
) -> Option<Quat> {
    let start_ctrl = normalize_quat(anchor.start_ctrl_quat)?;
    let start_panel = normalize_quat(anchor.start_panel_quat)?;
    let curr_ctrl = normalize_quat(current_ctrl_quat)?;
    let delta_world = curr_ctrl.mul(start_ctrl.conjugate());
    let raw = normalize_quat(delta_world.mul(start_panel))?;
    Some(align_quat_hemisphere(raw, prev_panel_quat))
}

/// Active grip state for one panel in mirror cockpit mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MirrorGrab {
    /// Grabbed panel `window_id`.
    pub window_id: u32,
    /// Owning controller hand (`0` = left, `1` = right).
    pub hand: u8,
    /// Current ray distance along controller aim ray (meters).
    pub distance: f32,
    /// World-space offset from ray hit point to panel center (`None` while ray tracking is lost).
    pub pos_offset: Option<Vec3>,
    /// Relative wrist orientation anchor (`None` while orientation tracking is lost).
    pub ori_anchor: Option<GrabOrientationAnchor>,
}

/// Deterministic controller interaction state machine for multi-panel mirror mode.
#[derive(Debug, Clone, Default)]
pub struct MirrorControllerState {
    grab: Option<MirrorGrab>,
    prev_buttons: [u8; 2],
}

impl MirrorControllerState {
    /// Create idle controller state.
    pub const fn new() -> Self {
        Self {
            grab: None,
            prev_buttons: [0; 2],
        }
    }

    /// Currently grabbed `window_id`, if any.
    pub fn active_grab_window_id(&self) -> Option<u32> {
        self.grab.map(|g| g.window_id)
    }

    /// Cancel any active grab.
    pub fn cancel_grab(&mut self) {
        self.grab = None;
    }

    /// Cancel the active grab if it targets `window_id`.
    pub fn cancel_grab_if_window(&mut self, window_id: u32) {
        if self.grab.is_some_and(|g| g.window_id == window_id) {
            self.grab = None;
        }
    }

    /// Reset grab and button edge memory (e.g., on client connect/disconnect).
    pub fn reset(&mut self) {
        self.grab = None;
        self.prev_buttons = [0; 2];
    }

    /// Process one [`ControllerStatePacket`] against `layout` and `last_centered_anchor`.
    ///
    /// Returns `true` when `SCENE_LAYOUT` should be pushed to Quest 3.
    pub fn process_controller(
        &mut self,
        layout: &mut CockpitLayout,
        last_centered_anchor: &mut Option<HeadAnchor>,
        head_anchor: HeadAnchor,
        has_head_pose: bool,
        ctrl: ControllerStatePacket,
    ) -> bool {
        if ctrl.hand > 1 {
            return false;
        }
        let hand_idx = usize::from(ctrl.hand);
        let prev = self.prev_buttons[hand_idx];
        self.prev_buttons[hand_idx] = ctrl.buttons;

        let tracked_ray = ctrl
            .tracked_ray()
            .map(|(o, d)| (Vec3::new(o[0], o[1], o[2]), Vec3::new(d[0], d[1], d[2])));
        let tracked_quat = ctrl
            .tracked_aim_quat()
            .map(|q| Quat::new(q[0], q[1], q[2], q[3]));

        // B/Y (BTN_SECONDARY) rising edge: clear every panel's custom orientation
        // and perform normal recenter (works even during controller tracking loss).
        if (ctrl.buttons & BTN_SECONDARY) != 0 && (prev & BTN_SECONDARY) == 0 {
            let anchor = if has_head_pose {
                head_anchor
            } else if let Some((origin, dir)) = tracked_ray {
                HeadAnchor {
                    pos: Vec3::new(origin.x, (origin.y + 0.14).clamp(0.85, 2.0), origin.z),
                    forward_yaw: dir.x.atan2(-dir.z),
                }
            } else {
                last_centered_anchor.unwrap_or(head_anchor)
            };
            self.grab = None;
            layout.clear_custom_orientations();
            *last_centered_anchor = Some(anchor);
            return true;
        }

        let active_anchor = last_centered_anchor.unwrap_or(head_anchor);
        let grip_now = (ctrl.buttons & BTN_GRIP) != 0;
        let grip_prev = (prev & BTN_GRIP) != 0;

        if let Some(active_grab) = self.grab.as_mut()
            && active_grab.hand == ctrl.hand
        {
            if !grip_now {
                self.grab = None;
                return true;
            }
            let Some(pidx) = layout
                .panels
                .iter()
                .position(|p| p.window_id == active_grab.window_id && p.enabled)
            else {
                self.grab = None;
                return true;
            };
            let Some(cur_pose) = layout.panel_world_pose(pidx, active_anchor) else {
                self.grab = None;
                return true;
            };

            let mut changed = false;

            // Position follow & stick resize/distance require active ray tracking;
            // freeze on tracking loss and re-anchor cleanly with zero jump on recovery.
            let world_target = if let Some((origin, dir)) = tracked_ray {
                if ctrl.stick[0].is_finite() && ctrl.stick[0].abs() > 0.2 {
                    let sx = ctrl.stick[0].clamp(-1.0, 1.0);
                    layout.panels[pidx].width_m =
                        (layout.panels[pidx].width_m * (1.0 + sx * 0.02)).clamp(0.45, 4.50);
                    changed = true;
                }
                let offset = match active_grab.pos_offset {
                    Some(off) => {
                        if ctrl.stick[1].is_finite() && ctrl.stick[1].abs() > 0.15 {
                            let sy = ctrl.stick[1].clamp(-1.0, 1.0);
                            active_grab.distance =
                                (active_grab.distance + sy * 0.03).clamp(0.55, 5.0);
                        }
                        off
                    }
                    None => {
                        let proj = cur_pose.pos.sub(origin).dot(dir).clamp(0.55, 5.0);
                        active_grab.distance = proj;
                        let reanchored = cur_pose.pos.sub(origin.add(dir.scale(proj)));
                        active_grab.pos_offset = Some(reanchored);
                        reanchored
                    }
                };
                Some(Vec3::new(
                    origin.x + dir.x * active_grab.distance + offset.x,
                    origin.y + dir.y * active_grab.distance + offset.y,
                    origin.z + dir.z * active_grab.distance + offset.z,
                ))
            } else {
                active_grab.pos_offset = None;
                None
            };

            // Wrist orientation follow: requires active orientation tracking; freezes on
            // tracking loss and re-anchors cleanly with zero jump when tracking returns.
            let world_orientation = if let Some(curr_q) = tracked_quat {
                match active_grab.ori_anchor {
                    Some(anchor) => {
                        compute_relative_grab_orientation(anchor, curr_q, cur_pose.quat)
                    }
                    None => {
                        active_grab.ori_anchor = Some(GrabOrientationAnchor {
                            start_ctrl_quat: curr_q,
                            start_panel_quat: cur_pose.quat,
                        });
                        Some(cur_pose.quat)
                    }
                }
            } else {
                active_grab.ori_anchor = None;
                None
            };

            if world_target.is_some() || world_orientation.is_some() {
                layout.update_panel_from_world_grab_pose(
                    pidx,
                    active_anchor,
                    world_target,
                    world_orientation,
                );
                changed = true;
            }
            return changed;
        }

        if grip_now
            && !grip_prev
            && self.grab.is_none()
            && let Some((origin, dir)) = tracked_ray
        {
            let current_poses = layout.compute_world_poses(active_anchor);
            let mut best_hit: Option<(u32, f32, PanelWorldPose)> = None;
            for &(_, pose) in &current_poses {
                if let Some((hit_t, _, _)) =
                    ray_intersect_panel(origin, dir, pose.pos, pose.quat, pose.size_m)
                    && best_hit.is_none_or(|b| hit_t < b.1)
                {
                    best_hit = Some((pose.window_id, hit_t, pose));
                }
            }
            if let Some((win_id, hit_t, pose)) = best_hit {
                let hit_pt = origin.add(dir.scale(hit_t));
                self.grab = Some(MirrorGrab {
                    window_id: win_id,
                    hand: ctrl.hand,
                    distance: hit_t,
                    pos_offset: Some(pose.pos.sub(hit_pt)),
                    ori_anchor: tracked_quat.map(|q| GrabOrientationAnchor {
                        start_ctrl_quat: q,
                        start_panel_quat: pose.quat,
                    }),
                });
                return true;
            }
        }

        false
    }
}

fn infer_preset(panels: &[CockpitPanelConfig]) -> CockpitPreset {
    if panels.len() <= 1 {
        return CockpitPreset::Single;
    }
    let has_right = panels.iter().any(|p| p.role == PanelRole::Right);
    let has_left = panels.iter().any(|p| p.role == PanelRole::Left);
    let has_bottom = panels.iter().any(|p| p.role == PanelRole::Bottom);
    if has_right && has_left && !has_bottom {
        CockpitPreset::DualSide
    } else if has_left && !has_right {
        CockpitPreset::CockpitLeft
    } else {
        CockpitPreset::CockpitRight
    }
}

// =============================================================================
// 4K Asymmetric BT.709 YUV420p Atlas Packing & Fast Planar Blit
// =============================================================================

/// Allocated 16px-aligned region inside the shared 2D video atlas for one panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasCellBudget {
    /// Destination X pixel in the atlas (strictly 16-aligned).
    pub dst_x: u32,
    /// Destination Y pixel in the atlas (strictly 16-aligned).
    pub dst_y: u32,
    /// Maximum usable pixel width (even, leaves >= 16px gutter before neighbors).
    pub max_w: u32,
    /// Maximum usable pixel height (even, leaves >= 16px gutter before neighbors).
    pub max_h: u32,
}

/// Active packed UV slot for one panel inside [`MirrorAtlas`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MirrorAtlasSlot {
    /// Destination X pixel (16-aligned).
    pub dst_x: u32,
    /// Destination Y pixel (16-aligned).
    pub dst_y: u32,
    /// Actual blitted pixel width (even, `<= budget.max_w`).
    pub copy_w: u32,
    /// Actual blitted pixel height (even, `<= budget.max_h`).
    pub copy_h: u32,
    /// Cell budget ceiling width.
    pub budget_w: u32,
    /// Cell budget ceiling height.
    pub budget_h: u32,
    /// Half-texel inset normalized `(u0, v0, u1, v1)` inside `[0, 1]`.
    pub uv_rect: [f32; 4],
}

fn split_16(total: u32, mode: ResolutionMode) -> u32 {
    let raw = match mode {
        ResolutionMode::Balanced | ResolutionMode::Packed3840x1440 => (total * 2) / 3,
        ResolutionMode::MainPriority => (total * 3) / 4,
    };
    let min_split = (ATLAS_GUTTER_PX * 2).min(total / 2);
    let max_split = total.saturating_sub(ATLAS_GUTTER_PX * 2).max(min_split);
    ((raw / 16) * 16).clamp(min_split, max_split) & !15
}

const fn fallback_grid_dims(count: usize) -> (u32, u32) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3..=4 => (2, 2),
        5..=6 => (3, 2),
        7..=9 => (3, 3),
        _ => (4, 4),
    }
}

fn uniform_grid_budgets(atlas_w: u32, atlas_h: u32, count: usize) -> Vec<AtlasCellBudget> {
    let (cols, rows) = fallback_grid_dims(count);
    let pitch_w = (atlas_w / cols) & !15;
    let pitch_h = (atlas_h / rows) & !15;
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let dst_x = col * pitch_w;
        let dst_y = row * pitch_h;
        let max_w = if col + 1 < cols {
            pitch_w.saturating_sub(ATLAS_GUTTER_PX).max(16)
        } else {
            atlas_w.saturating_sub(dst_x).max(16)
        } & !1;
        let max_h = if row + 1 < rows {
            pitch_h.saturating_sub(ATLAS_GUTTER_PX).max(16)
        } else {
            atlas_h.saturating_sub(dst_y).max(16)
        } & !1;
        out.push(AtlasCellBudget {
            dst_x,
            dst_y,
            max_w,
            max_h,
        });
    }
    out
}

/// Compute optimal 16px-aligned non-overlapping atlas cell budgets for `roles`
/// inside an `atlas_w x atlas_h` frame, prioritizing the `Center` main panel's
/// clarity while fitting side and bottom panels with zero crop and >=16px
/// macroblock-aligned gutters.
///
/// For `3840x2160` in [`ResolutionMode::Balanced`] with `[Center, Right, Bottom]`:
/// - `Center`: `(0, 0)` exact `2560x1440` (native 2K 1:1 pixel-perfect!)
/// - `Right`:  `(2576, 0)` up to `1264x1440` (16:9 -> `1264x710`)
/// - `Bottom`: `(0, 1456)` up to `3840x704` (`1920x704` exact 1:1!)
pub fn compute_panel_budgets(
    atlas_w: u32,
    atlas_h: u32,
    roles: &[PanelRole],
    mode: ResolutionMode,
) -> Vec<AtlasCellBudget> {
    let aw = (atlas_w / 16).max(4) * 16;
    let ah = (atlas_h / 16).max(4) * 16;
    let n = roles.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![AtlasCellBudget {
            dst_x: 0,
            dst_y: 0,
            max_w: aw,
            max_h: ah,
        }];
    }

    let center_idx = roles.iter().position(|&r| r == PanelRole::Center);
    let Some(c_idx) = center_idx else {
        return uniform_grid_budgets(aw, ah, n);
    };

    // Place the 16px gutter AFTER the center cell so `Center` gets the exact
    // 2/3 dimension (`2560x1440` in `3840x2160`) at 1:1 pixel-perfect scale.
    let raw_cx = split_16(aw, mode);
    let raw_cy = split_16(ah, mode);
    let center_w = raw_cx.min(aw.saturating_sub(ATLAS_GUTTER_PX * 2)).max(16) & !15;
    let center_h = raw_cy.min(ah.saturating_sub(ATLAS_GUTTER_PX * 2)).max(16) & !15;
    let side_x = center_w + ATLAS_GUTTER_PX;
    let bottom_y = center_h + ATLAS_GUTTER_PX;

    let mut out = vec![
        AtlasCellBudget {
            dst_x: 0,
            dst_y: 0,
            max_w: 16,
            max_h: 16,
        };
        n
    ];

    if mode == ResolutionMode::Packed3840x1440 {
        // Explicit compact packing (e.g. 3840x1440): place the 16px gutter BEFORE
        // the 2/3 column boundary so Center gets 2544x1440 (~2544x1430 for 16:9)
        // and the right column gets exact 1280px width stacked vertically with
        // Side at (2560, 0) up to 1280x720 and Bottom at (2560, 736) up to 1280x704.
        let packed_side_x = split_16(aw, ResolutionMode::Balanced)
            .clamp(ATLAS_GUTTER_PX * 2, aw.saturating_sub(16))
            & !15;
        let packed_center_w = packed_side_x.saturating_sub(ATLAS_GUTTER_PX).max(16) & !15;
        let packed_side_w = aw.saturating_sub(packed_side_x).max(16) & !1;
        let packed_top_h =
            ((ah / 2) & !15).clamp(16, ah.saturating_sub(ATLAS_GUTTER_PX + 16).max(16)) & !15;
        let packed_lower_y = packed_top_h + ATLAS_GUTTER_PX;
        let packed_bot_h = ah.saturating_sub(packed_lower_y).max(16) & !1;

        match n {
            2 => {
                let other_idx = if c_idx == 0 { 1 } else { 0 };
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: packed_center_w,
                    max_h: ah,
                };
                out[other_idx] = AtlasCellBudget {
                    dst_x: packed_side_x,
                    dst_y: 0,
                    max_w: packed_side_w,
                    max_h: ah,
                };
                return out;
            }
            3 => {
                let others: Vec<usize> = (0..n).filter(|&i| i != c_idx).collect();
                let vert_idx = others
                    .iter()
                    .copied()
                    .find(|&i| matches!(roles[i], PanelRole::Bottom | PanelRole::Top));
                let (upper_idx, lower_idx) = if let Some(b_idx) = vert_idx {
                    let s_idx = others.into_iter().find(|&i| i != b_idx).expect("3 panels");
                    (s_idx, b_idx)
                } else {
                    (others[0], others[1])
                };
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: packed_center_w,
                    max_h: ah,
                };
                out[upper_idx] = AtlasCellBudget {
                    dst_x: packed_side_x,
                    dst_y: 0,
                    max_w: packed_side_w,
                    max_h: packed_top_h,
                };
                out[lower_idx] = AtlasCellBudget {
                    dst_x: packed_side_x,
                    dst_y: packed_lower_y,
                    max_w: packed_side_w,
                    max_h: packed_bot_h,
                };
                return out;
            }
            _ => {}
        }
    }

    match n {
        2 => {
            let other_idx = if c_idx == 0 { 1 } else { 0 };
            let other_role = roles[other_idx];
            if matches!(other_role, PanelRole::Bottom | PanelRole::Top) {
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: aw,
                    max_h: center_h,
                };
                out[other_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: bottom_y,
                    max_w: aw,
                    max_h: ah.saturating_sub(bottom_y).max(16),
                };
            } else {
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: center_w,
                    max_h: ah,
                };
                out[other_idx] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: 0,
                    max_w: aw.saturating_sub(side_x).max(16),
                    max_h: ah,
                };
            }
            out
        }
        3 => {
            let others: Vec<usize> = (0..n).filter(|&i| i != c_idx).collect();
            let vert_idx = others
                .iter()
                .copied()
                .find(|&i| matches!(roles[i], PanelRole::Bottom | PanelRole::Top));
            if let Some(b_idx) = vert_idx {
                let s_idx = others.into_iter().find(|&i| i != b_idx).expect("3 panels");
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: center_w,
                    max_h: center_h,
                };
                out[s_idx] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: 0,
                    max_w: aw.saturating_sub(side_x).max(16),
                    max_h: center_h,
                };
                out[b_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: bottom_y,
                    max_w: aw,
                    max_h: ah.saturating_sub(bottom_y).max(16),
                };
                out
            } else {
                // Dual-side (Center + Right + Left): full height center on left,
                // two stacked side panels on the right column.
                let mid_y = ((ah / 2) & !15).max(32);
                let s0 = others[0];
                let s1 = others[1];
                let side_w = aw.saturating_sub(side_x).max(16);
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: center_w,
                    max_h: ah,
                };
                out[s0] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: 0,
                    max_w: side_w,
                    max_h: mid_y.saturating_sub(ATLAS_GUTTER_PX).max(16),
                };
                out[s1] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: mid_y,
                    max_w: side_w,
                    max_h: ah.saturating_sub(mid_y).max(16),
                };
                out
            }
        }
        4 => {
            let others: Vec<usize> = (0..n).filter(|&i| i != c_idx).collect();
            let vert_idx = others
                .iter()
                .copied()
                .find(|&i| matches!(roles[i], PanelRole::Bottom | PanelRole::Top));
            if let Some(b_idx) = vert_idx {
                let sides: Vec<usize> = others.into_iter().filter(|&i| i != b_idx).collect();
                let mid_y = ((center_h / 2) & !15).max(32);
                let side_w = aw.saturating_sub(side_x).max(16);
                let s0_h = mid_y.saturating_sub(ATLAS_GUTTER_PX).max(16);
                let s1_h = center_h.saturating_sub(mid_y).max(16);
                out[c_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: 0,
                    max_w: center_w,
                    max_h: center_h,
                };
                out[sides[0]] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: 0,
                    max_w: side_w,
                    max_h: s0_h,
                };
                out[sides[1]] = AtlasCellBudget {
                    dst_x: side_x,
                    dst_y: mid_y,
                    max_w: side_w,
                    max_h: s1_h,
                };
                out[b_idx] = AtlasCellBudget {
                    dst_x: 0,
                    dst_y: bottom_y,
                    max_w: aw,
                    max_h: ah.saturating_sub(bottom_y).max(16),
                };
                out
            } else {
                uniform_grid_budgets(aw, ah, n)
            }
        }
        _ => uniform_grid_budgets(aw, ah, n),
    }
}

/// Compute effective capture ceiling `(max_w, max_h)` for a panel, combining its
/// atlas cell budget and any optional user override (and default crisp limits
/// for auxiliary panels in multi-panel mode).
pub fn effective_capture_max_size(
    budget: AtlasCellBudget,
    role: PanelRole,
    enabled_count: usize,
    user_override: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if enabled_count <= 1 {
        return user_override;
    }
    let role_cap = match role {
        PanelRole::Center => (budget.max_w, budget.max_h),
        PanelRole::Right | PanelRole::Left => (budget.max_w.min(1280), budget.max_h.min(1080)),
        PanelRole::Bottom | PanelRole::Top => (budget.max_w.min(2560), budget.max_h.min(720)),
    };
    let (cw, ch) = match user_override {
        Some((uw, uh)) => (uw.min(budget.max_w), uh.min(budget.max_h)),
        None => role_cap,
    };
    Some(((cw & !1).max(16), (ch & !1).max(16)))
}

/// Fit `(src_w, src_h)` into `(max_w, max_h)` preserving aspect ratio with even
/// YUV420p dimensions (1:1 when already within bounds).
pub fn fit_even_dims(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    let mw = (max_w & !1).max(2);
    let mh = (max_h & !1).max(2);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }
    let scale = (mw as f64 / sw as f64).min(mh as f64 / sh as f64);
    let out_w = (((sw as f64 * scale).round() as u32).clamp(2, mw)) & !1;
    let out_h = (((sh as f64 * scale).round() as u32).clamp(2, mh)) & !1;
    (out_w.max(2), out_h.max(2))
}

/// Half-texel inset UV rectangle inside `(atlas_w, atlas_h)`.
pub fn slot_uv_rect(
    atlas_w: u32,
    atlas_h: u32,
    dst_x: u32,
    dst_y: u32,
    copy_w: u32,
    copy_h: u32,
) -> [f32; 4] {
    let aw = atlas_w.max(1) as f32;
    let ah = atlas_h.max(1) as f32;
    let u0 = (dst_x as f32 + 0.5) / aw;
    let v0 = (dst_y as f32 + 0.5) / ah;
    let u1 = (dst_x as f32 + copy_w as f32 - 0.5).max(dst_x as f32 + 0.5) / aw;
    let v1 = (dst_y as f32 + copy_h as f32 - 0.5).max(dst_y as f32 + 0.5) / ah;
    [u0, v0, u1, v1]
}

/// Planar BT.709 `yuv420p` compositor packing multiple live mirrored outputs
/// into one 16-aligned H.264 frame with zero RGB roundtrip overhead.
#[derive(Debug)]
pub struct MirrorAtlas {
    width: u32,
    height: u32,
    yuv420p: Vec<u8>,
    budgets: Vec<AtlasCellBudget>,
    slots: Vec<MirrorAtlasSlot>,
    dirty: bool,
}

impl MirrorAtlas {
    /// Allocate a 16-aligned BT.709 `yuv420p` atlas initialized to black (`Y=16, UV=128`).
    pub fn new(width: u32, height: u32) -> Self {
        let w = (width / 16).max(4) * 16;
        let h = (height / 16).max(4) * 16;
        let y_len = (w as usize) * (h as usize);
        let uv_len = ((w as usize) / 2) * ((h as usize) / 2);
        let mut yuv420p = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
        yuv420p[..y_len].fill(BT709_BLACK_Y);
        Self {
            width: w,
            height: h,
            yuv420p,
            budgets: Vec::new(),
            slots: Vec::new(),
            dirty: true,
        }
    }

    /// Atlas width in pixels (16-aligned).
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Atlas height in pixels (16-aligned).
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Planar BT.709 `yuv420p` buffer (`width * height * 3 / 2`).
    pub fn yuv420p(&self) -> &[u8] {
        &self.yuv420p
    }

    /// Expected byte length of one planar `yuv420p` atlas buffer.
    pub const fn yuv420p_len(&self) -> usize {
        (self.width as usize) * (self.height as usize) * 3 / 2
    }

    /// Allocate a fresh BT.709 black planar `yuv420p` buffer matching this atlas's dimensions.
    pub fn allocate_blank_buffer(&self) -> Vec<u8> {
        let y_len = (self.width as usize) * (self.height as usize);
        let uv_len = ((self.width as usize) / 2) * ((self.height as usize) / 2);
        let mut buf = vec![BT709_NEUTRAL_UV; y_len + 2 * uv_len];
        buf[..y_len].fill(BT709_BLACK_Y);
        buf
    }

    /// Zero-copy swap of the active backing `yuv420p` buffer with a caller-owned
    /// ring buffer of the exact same byte length. Returns `false` if lengths differ.
    pub fn swap_yuv420p(&mut self, other: &mut Vec<u8>) -> bool {
        if other.len() != self.yuv420p.len() {
            return false;
        }
        std::mem::swap(&mut self.yuv420p, other);
        true
    }

    /// Whether any slot changed since the last [`Self::clear_dirty`].
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Mark atlas dirty to force an encode pass.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Clear dirty flag after encoding.
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Reconfigure cell budgets for `roles` and `mode`. Clears the atlas and
    /// returns `true` if the budget layout changed.
    pub fn configure(&mut self, roles: &[PanelRole], mode: ResolutionMode) -> bool {
        let next = compute_panel_budgets(self.width, self.height, roles, mode);
        if next == self.budgets {
            return false;
        }
        self.clear_all();
        self.slots = next
            .iter()
            .map(|b| MirrorAtlasSlot {
                dst_x: b.dst_x,
                dst_y: b.dst_y,
                copy_w: b.max_w,
                copy_h: b.max_h,
                budget_w: b.max_w,
                budget_h: b.max_h,
                uv_rect: slot_uv_rect(self.width, self.height, b.dst_x, b.dst_y, b.max_w, b.max_h),
            })
            .collect();
        self.budgets = next;
        self.dirty = true;
        true
    }

    /// Active cell budgets.
    pub fn budgets(&self) -> &[AtlasCellBudget] {
        &self.budgets
    }

    /// Active UV slots.
    pub fn slots(&self) -> &[MirrorAtlasSlot] {
        &self.slots
    }

    /// Look up one slot by index.
    pub fn slot(&self, idx: usize) -> Option<MirrorAtlasSlot> {
        self.slots.get(idx).copied()
    }

    /// Clear the entire atlas back to BT.709 black.
    pub fn clear_all(&mut self) {
        let y_len = (self.width as usize) * (self.height as usize);
        self.yuv420p[..y_len].fill(BT709_BLACK_Y);
        self.yuv420p[y_len..].fill(BT709_NEUTRAL_UV);
        self.dirty = true;
    }

    /// Clear a single panel's cell region (e.g. when its output disconnects).
    pub fn clear_slot(&mut self, idx: usize) {
        let Some(budget) = self.budgets.get(idx).copied() else {
            return;
        };
        let pad_w = (budget.max_w + 2).min(self.width.saturating_sub(budget.dst_x)) & !1;
        let pad_h = (budget.max_h + 2).min(self.height.saturating_sub(budget.dst_y)) & !1;
        fill_yuv420p_rect(
            &mut self.yuv420p,
            self.width,
            self.height,
            budget.dst_x,
            budget.dst_y,
            pad_w,
            pad_h,
        );
        self.dirty = true;
    }

    /// Blit a planar BT.709 `yuv420p` frame into slot `idx`, scaling down only
    /// if the source exceeds the slot's cell budget (zero crop), applying 2px
    /// edge clamping into the right/bottom gutter, and returning `true` if the
    /// slot's UV rectangle changed.
    pub fn blit_yuv420p_slot(
        &mut self,
        idx: usize,
        src_yuv: &[u8],
        src_w: u32,
        src_h: u32,
    ) -> bool {
        let Some(budget) = self.budgets.get(idx).copied() else {
            return false;
        };
        let sw = src_w & !1;
        let sh = src_h & !1;
        if sw < 2 || sh < 2 {
            return false;
        }
        let expected_src = (sw as usize) * (sh as usize) * 3 / 2;
        if src_yuv.len() < expected_src {
            return false;
        }

        let (copy_w, copy_h) = fit_even_dims(sw, sh, budget.max_w, budget.max_h);
        let prev = self.slots[idx];
        let uv_changed = prev.copy_w != copy_w || prev.copy_h != copy_h;
        if uv_changed {
            // Clear stale pixels inside this cell so shrink leaves pure black.
            let clear_w = (budget.max_w + 2).min(self.width.saturating_sub(budget.dst_x)) & !1;
            let clear_h = (budget.max_h + 2).min(self.height.saturating_sub(budget.dst_y)) & !1;
            fill_yuv420p_rect(
                &mut self.yuv420p,
                self.width,
                self.height,
                budget.dst_x,
                budget.dst_y,
                clear_w,
                clear_h,
            );
        }

        blit_planar_yuv420p(
            src_yuv,
            sw,
            sh,
            &mut self.yuv420p,
            self.width,
            self.height,
            budget.dst_x,
            budget.dst_y,
            copy_w,
            copy_h,
        );

        // Clamp 2px right/bottom border strictly inside the cell/gutter margin.
        let right_margin = self.width.saturating_sub(budget.dst_x + copy_w);
        let bottom_margin = self.height.saturating_sub(budget.dst_y + copy_h);
        // Never write into another cell: right edge has either >=16px gutter or atlas edge.
        let pad_right = right_margin >= 2
            && (copy_w < budget.max_w
                || budget.dst_x + budget.max_w + ATLAS_GUTTER_PX <= self.width);
        let pad_bottom = bottom_margin >= 2
            && (copy_h < budget.max_h
                || budget.dst_y + budget.max_h + ATLAS_GUTTER_PX <= self.height);
        clamp_yuv420p_edges(
            &mut self.yuv420p,
            self.width,
            self.height,
            budget.dst_x,
            budget.dst_y,
            copy_w,
            copy_h,
            pad_right,
            pad_bottom,
        );

        self.slots[idx] = MirrorAtlasSlot {
            dst_x: budget.dst_x,
            dst_y: budget.dst_y,
            copy_w,
            copy_h,
            budget_w: budget.max_w,
            budget_h: budget.max_h,
            uv_rect: slot_uv_rect(
                self.width,
                self.height,
                budget.dst_x,
                budget.dst_y,
                copy_w,
                copy_h,
            ),
        };
        self.dirty = true;
        uv_changed
    }
}

fn fill_yuv420p_rect(
    yuv: &mut [u8],
    atlas_w: u32,
    atlas_h: u32,
    dst_x: u32,
    dst_y: u32,
    w: u32,
    h: u32,
) {
    let aw = atlas_w as usize;
    let ah = atlas_h as usize;
    let y_len = aw * ah;
    let uv_w = aw / 2;
    let uv_len = uv_w * (ah / 2);
    let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

    let dx = dst_x as usize;
    let dy = dst_y as usize;
    let rw = (w as usize).min(aw.saturating_sub(dx)) & !1;
    let rh = (h as usize).min(ah.saturating_sub(dy)) & !1;
    for row in 0..rh {
        let off = (dy + row) * aw + dx;
        y_plane[off..off + rw].fill(BT709_BLACK_Y);
    }
    let uv_dx = dx / 2;
    let uv_dy = dy / 2;
    let uv_rw = rw / 2;
    let uv_rh = rh / 2;
    for row in 0..uv_rh {
        let off = (uv_dy + row) * uv_w + uv_dx;
        u_plane[off..off + uv_rw].fill(BT709_NEUTRAL_UV);
        v_plane[off..off + uv_rw].fill(BT709_NEUTRAL_UV);
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_planar_yuv420p(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_x: u32,
    dst_y: u32,
    copy_w: u32,
    copy_h: u32,
) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let s_y_len = sw * sh;
    let s_uv_w = sw / 2;
    let s_uv_h = sh / 2;
    let s_uv_len = s_uv_w * s_uv_h;
    let src_y = &src[..s_y_len];
    let src_u = &src[s_y_len..s_y_len + s_uv_len];
    let src_v = &src[s_y_len + s_uv_len..s_y_len + 2 * s_uv_len];

    let aw = dst_w as usize;
    let ah = dst_h as usize;
    let d_y_len = aw * ah;
    let d_uv_w = aw / 2;
    let d_uv_len = d_uv_w * (ah / 2);
    let (dst_y_plane, dst_uv_planes) = dst.split_at_mut(d_y_len);
    let (dst_u_plane, dst_v_plane) = dst_uv_planes.split_at_mut(d_uv_len);

    let dx = dst_x as usize;
    let dy = dst_y as usize;
    let cw = (copy_w as usize).min(aw.saturating_sub(dx)) & !1;
    let ch = (copy_h as usize).min(ah.saturating_sub(dy)) & !1;
    if cw < 2 || ch < 2 {
        return;
    }

    if sw == cw && sh == ch {
        // Fast 1:1 planar memcpy path (sub-millisecond for 4K YUV420p).
        for row in 0..ch {
            let s_off = row * sw;
            let d_off = (dy + row) * aw + dx;
            dst_y_plane[d_off..d_off + cw].copy_from_slice(&src_y[s_off..s_off + cw]);
        }
        let uv_dx = dx / 2;
        let uv_dy = dy / 2;
        let uv_cw = cw / 2;
        let uv_ch = ch / 2;
        for row in 0..uv_ch {
            let s_off = row * s_uv_w;
            let d_off = (uv_dy + row) * d_uv_w + uv_dx;
            dst_u_plane[d_off..d_off + uv_cw].copy_from_slice(&src_u[s_off..s_off + uv_cw]);
            dst_v_plane[d_off..d_off + uv_cw].copy_from_slice(&src_v[s_off..s_off + uv_cw]);
        }
        return;
    }

    // Aspect-preserving scaled YUV420p blit (used only when source momentarily
    // exceeds slot budget before capture worker resizes).
    for row in 0..ch {
        let sy = ((row as u64) * (sh as u64) / (ch as u64)) as usize;
        let s_row = sy * sw;
        let d_row = (dy + row) * aw + dx;
        for col in 0..cw {
            let sx = ((col as u64) * (sw as u64) / (cw as u64)) as usize;
            dst_y_plane[d_row + col] = src_y[s_row + sx];
        }
    }
    let uv_dx = dx / 2;
    let uv_dy = dy / 2;
    let uv_cw = cw / 2;
    let uv_ch = ch / 2;
    for row in 0..uv_ch {
        let sy = ((row as u64) * (s_uv_h as u64) / (uv_ch as u64)) as usize;
        let s_row = sy * s_uv_w;
        let d_row = (uv_dy + row) * d_uv_w + uv_dx;
        for col in 0..uv_cw {
            let sx = ((col as u64) * (s_uv_w as u64) / (uv_cw as u64)) as usize;
            dst_u_plane[d_row + col] = src_u[s_row + sx];
            dst_v_plane[d_row + col] = src_v[s_row + sx];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn clamp_yuv420p_edges(
    yuv: &mut [u8],
    atlas_w: u32,
    atlas_h: u32,
    dst_x: u32,
    dst_y: u32,
    copy_w: u32,
    copy_h: u32,
    pad_right: bool,
    pad_bottom: bool,
) {
    let aw = atlas_w as usize;
    let ah = atlas_h as usize;
    let y_len = aw * ah;
    let uv_w = aw / 2;
    let uv_len = uv_w * (ah / 2);
    let (y_plane, uv_planes) = yuv.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

    let dx = dst_x as usize;
    let dy = dst_y as usize;
    let cw = copy_w as usize;
    let ch = copy_h as usize;
    if cw < 2 || ch < 2 {
        return;
    }

    if pad_right && dx + cw + 2 <= aw {
        for y in 0..ch {
            let row = (dy + y) * aw;
            let edge = y_plane[row + dx + cw - 1];
            y_plane[row + dx + cw] = edge;
            y_plane[row + dx + cw + 1] = edge;
        }
        for y in 0..(ch / 2) {
            let row = (dy / 2 + y) * uv_w;
            u_plane[row + (dx + cw) / 2] = u_plane[row + (dx + cw) / 2 - 1];
            v_plane[row + (dx + cw) / 2] = v_plane[row + (dx + cw) / 2 - 1];
        }
    }
    if pad_bottom && dy + ch + 2 <= ah {
        let src_y_row = (dy + ch - 1) * aw + dx;
        let pad_w = cw.min(aw - dx);
        for extra in 0..2 {
            let dst_y_row = (dy + ch + extra) * aw + dx;
            y_plane.copy_within(src_y_row..src_y_row + pad_w, dst_y_row);
        }
        let src_uv_row = (dy / 2 + ch / 2 - 1) * uv_w + (dx / 2);
        let dst_uv_row = (dy / 2 + ch / 2) * uv_w + (dx / 2);
        let pad_uv_w = (cw / 2).min(uv_w - dx / 2);
        u_plane.copy_within(src_uv_row..src_uv_row + pad_uv_w, dst_uv_row);
        v_plane.copy_within(src_uv_row..src_uv_row + pad_uv_w, dst_uv_row);
    }
}

// =============================================================================
// Live `--ctl` Control Socket Command Parser
// =============================================================================

/// Parsed live control command sent over `schorl-native --ctl ...`.
#[derive(Debug, Clone, PartialEq)]
pub enum CtlCommand {
    /// Recenter all panels around current HMD anchor preserving relative layout.
    Recenter,
    /// Switch primary panel Wayland output (backwards-compatible single command).
    SwitchOutput(String),
    /// Resize primary panel width (and optionally base distance).
    Size {
        /// Width in meters (`0.60..=4.50`).
        width_m: f32,
        /// Optional distance in meters (`0.55..=5.00`).
        distance_m: Option<f32>,
    },
    /// Set primary panel max resolution ceiling (`None` = native/auto).
    MaxSize(Option<(u32, u32)>),
    /// Return current status summary (all panels, atlas regions, FPS).
    Status,
    /// Switch cockpit spatial preset.
    Preset(CockpitPreset),
    /// Set individual panel physical width in meters.
    PanelSize {
        /// Selector (output name, role, `"side"`, or 1-based index).
        target: String,
        /// Physical width in meters (`0.40..=4.50`).
        width_m: f32,
    },
    /// Set individual panel cockpit-local offset `(dx, dy, dz)` in meters.
    PanelOffset {
        /// Selector.
        target: String,
        /// Offset in meters.
        offset: Vec3,
    },
    /// Set individual panel horizontal yaw and upward pitch tilt in degrees.
    PanelAngle {
        /// Selector.
        target: String,
        /// Yaw in degrees (`-85..=85`).
        yaw_deg: f32,
        /// Upward pitch tilt in degrees (`-75..=75`).
        pitch_deg: f32,
    },
    /// Override individual panel capture resolution ceiling.
    PanelMaxSize {
        /// Selector.
        target: String,
        /// `None` = auto/native.
        max_size: Option<(u32, u32)>,
    },
    /// Switch atlas resolution split profile (`balanced` / `main-priority`).
    ResolutionMode(ResolutionMode),
    /// Dynamically attach an additional mirrored Hyprland output.
    AddPanel(MirrorPanelSpec),
    /// Dynamically remove an existing mirrored output panel.
    RemovePanel(String),
}

/// Help string listing all supported `--ctl` commands.
pub const CTL_HELP: &str = "recenter | output <NAME|auto> | size <W> [DIST] | max-size <WxH|native> | status | preset <cockpit-right|cockpit-left|dual-side|single> | panel-size <PANEL> <W> | panel-offset <PANEL> <DX> <DY> <DZ>|reset | panel-angle <PANEL> <YAW_DEG> <PITCH_DEG> | panel-max-size <PANEL> <WxH|auto> | resolution-mode <balanced|main-priority|packed-3840x1440> | add-panel <OUTPUT[:ROLE][:WxH]> | remove-panel <PANEL>";

/// Parse a single control socket line into [`CtlCommand`].
pub fn parse_ctl_command(line: &str) -> Result<CtlCommand, String> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    match parts.as_slice() {
        ["recenter"] => Ok(CtlCommand::Recenter),
        ["output", name] => Ok(CtlCommand::SwitchOutput((*name).to_owned())),
        ["size", w_str] => {
            let w = w_str
                .parse::<f32>()
                .map_err(|_| "invalid width".to_owned())?;
            if !w.is_finite() {
                return Err("invalid width".to_owned());
            }
            Ok(CtlCommand::Size {
                width_m: w.clamp(0.60, 4.50),
                distance_m: None,
            })
        }
        ["size", w_str, d_str] => {
            let w = w_str
                .parse::<f32>()
                .map_err(|_| "invalid width/distance".to_owned())?;
            let d = d_str
                .parse::<f32>()
                .map_err(|_| "invalid width/distance".to_owned())?;
            if !w.is_finite() || !d.is_finite() {
                return Err("invalid width/distance".to_owned());
            }
            Ok(CtlCommand::Size {
                width_m: w.clamp(0.60, 4.50),
                distance_m: Some(d.clamp(0.55, 5.00)),
            })
        }
        ["max-size", val] => {
            if val.eq_ignore_ascii_case("native") || val.eq_ignore_ascii_case("auto") {
                Ok(CtlCommand::MaxSize(None))
            } else {
                Ok(CtlCommand::MaxSize(Some(parse_wxh_dims(val, "max-size")?)))
            }
        }
        ["status"] => Ok(CtlCommand::Status),
        ["preset", name] => Ok(CtlCommand::Preset(CockpitPreset::parse(name)?)),
        ["panel-size", target, w_str] => {
            let w = w_str
                .parse::<f32>()
                .map_err(|_| "invalid panel-size width".to_owned())?;
            if !w.is_finite() {
                return Err("invalid panel-size width".to_owned());
            }
            Ok(CtlCommand::PanelSize {
                target: (*target).to_owned(),
                width_m: w.clamp(0.40, 4.50),
            })
        }
        ["panel-offset", target, "reset"] => Ok(CtlCommand::PanelOffset {
            target: (*target).to_owned(),
            offset: Vec3::ZERO,
        }),
        ["panel-offset", target, dx_s, dy_s, dz_s] => {
            let dx = dx_s
                .parse::<f32>()
                .map_err(|_| "invalid panel-offset dx".to_owned())?;
            let dy = dy_s
                .parse::<f32>()
                .map_err(|_| "invalid panel-offset dy".to_owned())?;
            let dz = dz_s
                .parse::<f32>()
                .map_err(|_| "invalid panel-offset dz".to_owned())?;
            if !dx.is_finite() || !dy.is_finite() || !dz.is_finite() {
                return Err("invalid panel-offset coordinates".to_owned());
            }
            Ok(CtlCommand::PanelOffset {
                target: (*target).to_owned(),
                offset: Vec3::new(
                    dx.clamp(-3.0, 3.0),
                    dy.clamp(-2.0, 2.0),
                    dz.clamp(-2.5, 2.5),
                ),
            })
        }
        ["panel-angle", target, yaw_s, pitch_s] => {
            let yaw = yaw_s
                .parse::<f32>()
                .map_err(|_| "invalid panel-angle yaw".to_owned())?;
            let pitch = pitch_s
                .parse::<f32>()
                .map_err(|_| "invalid panel-angle pitch".to_owned())?;
            if !yaw.is_finite() || !pitch.is_finite() {
                return Err("invalid panel-angle degrees".to_owned());
            }
            Ok(CtlCommand::PanelAngle {
                target: (*target).to_owned(),
                yaw_deg: yaw.clamp(-85.0, 85.0),
                pitch_deg: pitch.clamp(-75.0, 75.0),
            })
        }
        ["panel-max-size", target, val] => {
            let ms = if val.eq_ignore_ascii_case("native") || val.eq_ignore_ascii_case("auto") {
                None
            } else {
                Some(parse_wxh_dims(val, "panel-max-size")?)
            };
            Ok(CtlCommand::PanelMaxSize {
                target: (*target).to_owned(),
                max_size: ms,
            })
        }
        ["resolution-mode", mode] => Ok(CtlCommand::ResolutionMode(ResolutionMode::parse(mode)?)),
        ["add-panel", spec_str] => Ok(CtlCommand::AddPanel(MirrorPanelSpec::parse(spec_str)?)),
        ["remove-panel", target] => Ok(CtlCommand::RemovePanel((*target).to_owned())),
        _ => Err(format!("unknown command (use: {CTL_HELP})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_budgets_valid_and_disjoint(atlas_w: u32, atlas_h: u32, budgets: &[AtlasCellBudget]) {
        for (i, b) in budgets.iter().enumerate() {
            assert_eq!(b.dst_x % 16, 0, "slot {i} dst_x {} not 16-aligned", b.dst_x);
            assert_eq!(b.dst_y % 16, 0, "slot {i} dst_y {} not 16-aligned", b.dst_y);
            assert_eq!(b.max_w % 2, 0, "slot {i} max_w {} not even", b.max_w);
            assert_eq!(b.max_h % 2, 0, "slot {i} max_h {} not even", b.max_h);
            assert!(
                b.dst_x + b.max_w <= atlas_w,
                "slot {i} overflows width: {} + {} > {atlas_w}",
                b.dst_x,
                b.max_w
            );
            assert!(
                b.dst_y + b.max_h <= atlas_h,
                "slot {i} overflows height: {} + {} > {atlas_h}",
                b.dst_y,
                b.max_h
            );
        }
        for i in 0..budgets.len() {
            for j in (i + 1)..budgets.len() {
                let a = budgets[i];
                let b = budgets[j];
                let sep_x = a.dst_x + a.max_w + ATLAS_GUTTER_PX <= b.dst_x
                    || b.dst_x + b.max_w + ATLAS_GUTTER_PX <= a.dst_x;
                let sep_y = a.dst_y + a.max_h + ATLAS_GUTTER_PX <= b.dst_y
                    || b.dst_y + b.max_h + ATLAS_GUTTER_PX <= a.dst_y;
                assert!(
                    sep_x || sep_y,
                    "slots {i} ({a:?}) and {j} ({b:?}) overlap or violate {ATLAS_GUTTER_PX}px gutter"
                );
            }
        }
    }

    fn make_solid_yuv420p(w: u32, h: u32, y: u8, u: u8, v: u8) -> Vec<u8> {
        let y_len = (w as usize) * (h as usize);
        let uv_len = ((w as usize) / 2) * ((h as usize) / 2);
        let mut buf = vec![0u8; y_len + 2 * uv_len];
        buf[..y_len].fill(y);
        buf[y_len..y_len + uv_len].fill(u);
        buf[y_len + uv_len..].fill(v);
        buf
    }

    #[test]
    fn three_panel_4k_balanced_budgets_keep_main_qhd_and_exact_16px_gutters() {
        let roles = [PanelRole::Center, PanelRole::Right, PanelRole::Bottom];
        let budgets = compute_panel_budgets(3840, 2160, &roles, ResolutionMode::Balanced);
        assert_eq!(budgets.len(), 3);
        assert_budgets_valid_and_disjoint(3840, 2160, &budgets);

        // Center: (0,0) exact 2560x1440 -> native 2K fits 1:1 pixel-perfect (zero resample!)
        assert_eq!(
            budgets[0],
            AtlasCellBudget {
                dst_x: 0,
                dst_y: 0,
                max_w: 2560,
                max_h: 1440
            }
        );
        assert_eq!(
            fit_even_dims(2560, 1440, budgets[0].max_w, budgets[0].max_h),
            (2560, 1440)
        );
        assert_eq!(
            fit_even_dims(3840, 2160, budgets[0].max_w, budgets[0].max_h),
            (2560, 1440)
        );

        // Side: (2576,0) up to 1264x1440 -> 16px gutter after center (2560..2576)
        assert_eq!(
            budgets[1],
            AtlasCellBudget {
                dst_x: 2576,
                dst_y: 0,
                max_w: 1264,
                max_h: 1440
            }
        );
        assert_eq!(
            fit_even_dims(1920, 1080, budgets[1].max_w, budgets[1].max_h),
            (1264, 710)
        );

        // Bottom: (0,1456) up to 3840x704 -> 16px gutter below center (1440..1456), 1920x704 fits 1:1
        assert_eq!(
            budgets[2],
            AtlasCellBudget {
                dst_x: 0,
                dst_y: 1456,
                max_w: 3840,
                max_h: 704
            }
        );
        assert_eq!(
            fit_even_dims(1920, 704, budgets[2].max_w, budgets[2].max_h),
            (1920, 704)
        );
        assert_eq!(
            fit_even_dims(1920, 720, budgets[2].max_w, budgets[2].max_h),
            (1876, 704)
        );
    }

    #[test]
    fn all_panel_counts_and_modes_have_disjoint_16px_aligned_budgets() {
        let cases: &[&[PanelRole]] = &[
            &[PanelRole::Center],
            &[PanelRole::Center, PanelRole::Right],
            &[PanelRole::Center, PanelRole::Bottom],
            &[PanelRole::Center, PanelRole::Right, PanelRole::Bottom],
            &[PanelRole::Center, PanelRole::Left, PanelRole::Bottom],
            &[PanelRole::Center, PanelRole::Right, PanelRole::Left],
            &[
                PanelRole::Center,
                PanelRole::Right,
                PanelRole::Left,
                PanelRole::Bottom,
            ],
            &[
                PanelRole::Center,
                PanelRole::Right,
                PanelRole::Left,
                PanelRole::Bottom,
                PanelRole::Top,
            ],
            &[PanelRole::Right, PanelRole::Left, PanelRole::Bottom],
        ];
        for mode in [
            ResolutionMode::Balanced,
            ResolutionMode::MainPriority,
            ResolutionMode::Packed3840x1440,
        ] {
            let (aw, ah) = mode.default_atlas_dims();
            for roles in cases {
                let budgets = compute_panel_budgets(aw, ah, roles, mode);
                assert_eq!(budgets.len(), roles.len());
                assert_budgets_valid_and_disjoint(aw, ah, &budgets);
            }
        }
        for roles in cases {
            let budgets = compute_panel_budgets(3840, 2160, roles, ResolutionMode::Packed3840x1440);
            assert_eq!(budgets.len(), roles.len());
            assert_budgets_valid_and_disjoint(3840, 2160, &budgets);
        }
        // MainPriority gives Center strictly larger pixel area than Balanced in 3-panel mode.
        let r3 = [PanelRole::Center, PanelRole::Right, PanelRole::Bottom];
        let bal = compute_panel_budgets(3840, 2160, &r3, ResolutionMode::Balanced);
        let pri = compute_panel_budgets(3840, 2160, &r3, ResolutionMode::MainPriority);
        assert!(pri[0].max_w > bal[0].max_w && pri[0].max_h > bal[0].max_h);
    }

    #[test]
    fn three_panel_packed_3840x1440_stacks_side_and_bottom_in_right_column_with_16px_gutters() {
        let roles = [PanelRole::Center, PanelRole::Right, PanelRole::Bottom];
        let budgets = compute_panel_budgets(3840, 1440, &roles, ResolutionMode::Packed3840x1440);
        assert_eq!(budgets.len(), 3);
        assert_budgets_valid_and_disjoint(3840, 1440, &budgets);

        // Center: (0,0) 2544x1440 -> 16:9 2560x1440 / 3840x2160 fits as 2544x1430.
        assert_eq!(
            budgets[0],
            AtlasCellBudget {
                dst_x: 0,
                dst_y: 0,
                max_w: 2544,
                max_h: 1440,
            }
        );
        assert_eq!(
            effective_capture_max_size(budgets[0], PanelRole::Center, 3, Some((2560, 1440))),
            Some((2544, 1440))
        );
        assert_eq!(
            fit_even_dims(2560, 1440, budgets[0].max_w, budgets[0].max_h),
            (2544, 1430)
        );
        assert_eq!(
            fit_even_dims(3840, 2160, budgets[0].max_w, budgets[0].max_h),
            (2544, 1430)
        );

        // Right: (2560,0) 1280x720 -> 16px gutter after center (2544..2560);
        // holds 1262x710 (from 1264x710 cap on 1920x1080) and 1280x720 natively.
        assert_eq!(
            budgets[1],
            AtlasCellBudget {
                dst_x: 2560,
                dst_y: 0,
                max_w: 1280,
                max_h: 720,
            }
        );
        assert_eq!(
            effective_capture_max_size(budgets[1], PanelRole::Right, 3, Some((1264, 710))),
            Some((1264, 710))
        );
        assert_eq!(fit_even_dims(1920, 1080, 1264, 710), (1262, 710));
        assert_eq!(
            fit_even_dims(1262, 710, budgets[1].max_w, budgets[1].max_h),
            (1262, 710)
        );

        // Bottom: (2560,736) 1280x704 -> 16px gutter below right (720..736).
        assert_eq!(
            budgets[2],
            AtlasCellBudget {
                dst_x: 2560,
                dst_y: 736,
                max_w: 1280,
                max_h: 704,
            }
        );
        assert_eq!(
            effective_capture_max_size(budgets[2], PanelRole::Bottom, 3, None),
            Some((1280, 704))
        );
        assert_eq!(
            effective_capture_max_size(budgets[2], PanelRole::Bottom, 3, Some((1920, 704))),
            Some((1280, 704))
        );
        assert_eq!(
            fit_even_dims(1280, 704, budgets[2].max_w, budgets[2].max_h),
            (1280, 704)
        );

        // MirrorAtlas blit keeps strict 16px black gutters and pairwise-disjoint SCNL UVs.
        let mut atlas = MirrorAtlas::new(3840, 1440);
        assert_eq!((atlas.width(), atlas.height()), (3840, 1440));
        assert!(atlas.configure(&roles, ResolutionMode::Packed3840x1440));
        let yuv0 = make_solid_yuv420p(2544, 1430, 210, 90, 170);
        let yuv1 = make_solid_yuv420p(1262, 710, 140, 200, 60);
        let yuv2 = make_solid_yuv420p(1280, 704, 75, 110, 220);
        atlas.blit_yuv420p_slot(0, &yuv0, 2544, 1430);
        atlas.blit_yuv420p_slot(1, &yuv1, 1262, 710);
        atlas.blit_yuv420p_slot(2, &yuv2, 1280, 704);

        let s0 = atlas.slot(0).expect("s0");
        let s1 = atlas.slot(1).expect("s1");
        let s2 = atlas.slot(2).expect("s2");
        assert_eq!(
            (s0.dst_x, s0.dst_y, s0.copy_w, s0.copy_h),
            (0, 0, 2544, 1430)
        );
        assert_eq!(
            (s1.dst_x, s1.dst_y, s1.copy_w, s1.copy_h),
            (2560, 0, 1262, 710)
        );
        assert_eq!(
            (s2.dst_x, s2.dst_y, s2.copy_w, s2.copy_h),
            (2560, 736, 1280, 704)
        );

        // Verify horizontal gutter (2544..2560) and vertical gutter (720..736) midpoints stay black.
        let y_plane = &atlas.yuv420p()[..(3840 * 1440)];
        assert_eq!(y_plane[100 * 3840 + 2552], BT709_BLACK_Y);
        assert_eq!(y_plane[728 * 3840 + 3000], BT709_BLACK_Y);
        assert!(s0.uv_rect[2] < s1.uv_rect[0]);
        assert!(s0.uv_rect[2] < s2.uv_rect[0]);
        assert!(s1.uv_rect[3] < s2.uv_rect[1]);

        // World-space 3D cockpit poses and roles remain identical to Balanced mode.
        let specs = vec![
            MirrorPanelSpec::parse("HDMI-A-1:center").expect("center"),
            MirrorPanelSpec::parse("SCHORL-SIDE:right").expect("right"),
            MirrorPanelSpec::parse("SCHORL-BOTTOM:bottom").expect("bottom"),
        ];
        let bal_layout = CockpitLayout::from_specs(
            &specs,
            DEFAULT_MAIN_WIDTH_M,
            DEFAULT_MAIN_DISTANCE_M,
            None,
            ResolutionMode::Balanced,
        );
        let packed_layout = CockpitLayout::from_specs(
            &specs,
            DEFAULT_MAIN_WIDTH_M,
            DEFAULT_MAIN_DISTANCE_M,
            None,
            ResolutionMode::Packed3840x1440,
        );
        let anchor = HeadAnchor::default();
        assert_eq!(
            bal_layout.compute_world_poses(anchor),
            packed_layout.compute_world_poses(anchor)
        );
    }

    #[test]
    fn mirror_atlas_blits_three_distinct_panels_with_exact_uvs_and_zero_bleed() {
        let mut atlas = MirrorAtlas::new(384, 216); // 1/10 scale of 3840x2160 -> 384x208 (16-aligned)
        assert_eq!((atlas.width(), atlas.height()), (384, 208));
        let roles = [PanelRole::Center, PanelRole::Right, PanelRole::Bottom];
        assert!(atlas.configure(&roles, ResolutionMode::Balanced));

        let b0 = atlas.budgets()[0];
        let b1 = atlas.budgets()[1];
        let b2 = atlas.budgets()[2];
        assert_budgets_valid_and_disjoint(atlas.width(), atlas.height(), atlas.budgets());

        // Distinct Y/U/V payloads for each panel
        let yuv0 = make_solid_yuv420p(b0.max_w, b0.max_h, 210, 90, 170);
        let yuv1 = make_solid_yuv420p(b1.max_w, b1.max_h.min(72), 140, 200, 60);
        let yuv2 = make_solid_yuv420p(192.min(b2.max_w), b2.max_h, 75, 110, 220);

        atlas.blit_yuv420p_slot(0, &yuv0, b0.max_w, b0.max_h);
        atlas.blit_yuv420p_slot(1, &yuv1, b1.max_w, b1.max_h.min(72));
        atlas.blit_yuv420p_slot(2, &yuv2, 192.min(b2.max_w), b2.max_h);

        let aw = atlas.width() as usize;
        let ah = atlas.height() as usize;
        let y_len = aw * ah;
        let uv_w = aw / 2;
        let uv_len = uv_w * (ah / 2);
        let y_plane = &atlas.yuv420p()[..y_len];
        let u_plane = &atlas.yuv420p()[y_len..y_len + uv_len];
        let v_plane = &atlas.yuv420p()[y_len + uv_len..];

        let s0 = atlas.slot(0).expect("s0");
        let s1 = atlas.slot(1).expect("s1");
        let s2 = atlas.slot(2).expect("s2");

        // Verify each panel's pixels landed accurately inside its own slot
        assert_eq!(
            y_plane[(s0.dst_y as usize + 4) * aw + (s0.dst_x as usize + 4)],
            210
        );
        assert_eq!(
            u_plane[((s0.dst_y as usize + 4) / 2) * uv_w + ((s0.dst_x as usize + 4) / 2)],
            90
        );
        assert_eq!(
            v_plane[((s0.dst_y as usize + 4) / 2) * uv_w + ((s0.dst_x as usize + 4) / 2)],
            170
        );

        assert_eq!(
            y_plane[(s1.dst_y as usize + 4) * aw + (s1.dst_x as usize + 4)],
            140
        );
        assert_eq!(
            u_plane[((s1.dst_y as usize + 4) / 2) * uv_w + ((s1.dst_x as usize + 4) / 2)],
            200
        );

        assert_eq!(
            y_plane[(s2.dst_y as usize + 4) * aw + (s2.dst_x as usize + 4)],
            75
        );
        assert_eq!(
            v_plane[((s2.dst_y as usize + 4) / 2) * uv_w + ((s2.dst_x as usize + 4) / 2)],
            220
        );

        // Verify the gutter midpoint between slot 0 and slot 1 remains pure BT.709 black
        let gutter_x = (s0.dst_x + s0.copy_w + 8) as usize;
        assert_eq!(y_plane[4 * aw + gutter_x], BT709_BLACK_Y);

        // Verify half-texel inset UV rectangles are strictly inside (0,1) and pairwise disjoint
        for s in [s0, s1, s2] {
            assert!(s.uv_rect[0] > 0.0 && s.uv_rect[0] < s.uv_rect[2] && s.uv_rect[2] < 1.0);
            assert!(s.uv_rect[1] > 0.0 && s.uv_rect[1] < s.uv_rect[3] && s.uv_rect[3] < 1.0);
        }
        assert!(
            s0.uv_rect[2] < s1.uv_rect[0],
            "center and side UV rectangles must not touch"
        );
        assert!(
            s0.uv_rect[3] < s2.uv_rect[1],
            "center and bottom UV rectangles must not touch"
        );
    }

    #[test]
    fn cockpit_geometry_orientations_and_recenter_are_rigid_and_non_overlapping() {
        let specs = vec![
            MirrorPanelSpec::parse("HDMI-A-1:center").expect("center"),
            MirrorPanelSpec::parse("SCHORL-SIDE:right").expect("right"),
            MirrorPanelSpec::parse("SCHORL-BOTTOM:bottom").expect("bottom"),
        ];
        let layout = CockpitLayout::from_specs(
            &specs,
            DEFAULT_MAIN_WIDTH_M,
            DEFAULT_MAIN_DISTANCE_M,
            None,
            ResolutionMode::Balanced,
        );

        let anchor_a = HeadAnchor {
            pos: Vec3::new(0.0, 1.32, 0.0),
            forward_yaw: 0.0,
        };
        let poses_a = layout.compute_world_poses(anchor_a);
        assert_eq!(poses_a.len(), 3);

        let center = poses_a[0].1;
        let right = poses_a[1].1;
        let bottom = poses_a[2].1;

        // 1. Center faces straight back toward user (+Z)
        let n_center = center.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
        assert!(
            n_center.x.abs() < 1e-4 && n_center.y.abs() < 1e-4 && (n_center.z - 1.0).abs() < 1e-4
        );

        // 2. Right panel is to the right (+X), angled inward (normal points toward -X and +Z)
        assert!(right.pos.x > center.pos.x + center.size_m[0] * 0.5);
        let n_right = right.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
        assert!(
            n_right.x < -0.45,
            "right panel normal must face inward (-X), got {n_right:?}"
        );
        assert!(
            n_right.z > 0.75,
            "right panel normal must face user (+Z), got {n_right:?}"
        );
        // Inner left edge of right panel does not overlap center right edge
        let right_corners = CockpitLayout::panel_world_corners(&right);
        let right_min_x = right_corners
            .iter()
            .map(|c| c.x)
            .fold(f32::INFINITY, f32::min);
        let center_max_x = center.pos.x + center.size_m[0] * 0.5;
        assert!(
            right_min_x >= center_max_x + 0.07,
            "right panel inner edge {right_min_x} collided with center max x {center_max_x}"
        );

        // 3. Bottom panel is below center (-Y), tilted upward (normal points toward +Y and +Z)
        assert!(bottom.pos.y < center.pos.y - center.size_m[1] * 0.5);
        let n_bottom = bottom.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
        assert!(
            n_bottom.y > 0.35,
            "bottom panel normal must tilt upward (+Y), got {n_bottom:?}"
        );
        assert!(
            n_bottom.z > 0.85,
            "bottom panel normal must face user (+Z), got {n_bottom:?}"
        );
        let bottom_corners = CockpitLayout::panel_world_corners(&bottom);
        let bottom_max_y = bottom_corners
            .iter()
            .map(|c| c.y)
            .fold(f32::NEG_INFINITY, f32::max);
        let center_min_y = center.pos.y - center.size_m[1] * 0.5;
        assert!(
            bottom_max_y <= center_min_y - 0.05,
            "bottom panel top edge {bottom_max_y} collided with center bottom {center_min_y}"
        );

        // 4. Recenter around an arbitrarily rotated & translated HMD anchor preserves
        //    every pairwise distance and relative normal dot-product rigidly!
        let anchor_b = HeadAnchor {
            pos: Vec3::new(1.25, 1.60, -0.85),
            forward_yaw: 112.0f32.to_radians(),
        };
        let poses_b = layout.compute_world_poses(anchor_b);
        for i in 0..3 {
            for j in (i + 1)..3 {
                let da = poses_a[i].1.pos.sub(poses_a[j].1.pos).length();
                let db = poses_b[i].1.pos.sub(poses_b[j].1.pos).length();
                assert!(
                    (da - db).abs() < 1e-4,
                    "pairwise distance ({i},{j}) drifted across recenter: {da} vs {db}"
                );
                let na_i = poses_a[i].1.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
                let na_j = poses_a[j].1.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
                let nb_i = poses_b[i].1.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
                let nb_j = poses_b[j].1.quat.rotate(Vec3::new(0.0, 0.0, 1.0));
                assert!(
                    (na_i.dot(na_j) - nb_i.dot(nb_j)).abs() < 1e-4,
                    "relative panel angle ({i},{j}) drifted across recenter"
                );
            }
        }
    }

    #[test]
    fn mirror_panel_spec_and_ctl_parser_cover_valid_and_invalid_inputs() {
        assert_eq!(
            MirrorPanelSpec::parse("HDMI-A-1").expect("bare"),
            MirrorPanelSpec {
                output: "HDMI-A-1".to_owned(),
                role: None,
                max_size: None
            }
        );
        assert_eq!(
            MirrorPanelSpec::parse("SCHORL-SIDE:right:1280x720").expect("full"),
            MirrorPanelSpec {
                output: "SCHORL-SIDE".to_owned(),
                role: Some(PanelRole::Right),
                max_size: Some((1280, 720)),
            }
        );
        assert_eq!(
            MirrorPanelSpec::parse("SCHORL-BOTTOM:1920x720").expect("size only"),
            MirrorPanelSpec {
                output: "SCHORL-BOTTOM".to_owned(),
                role: None,
                max_size: Some((1920, 720)),
            }
        );
        assert!(MirrorPanelSpec::parse("").is_err());
        assert!(MirrorPanelSpec::parse(":right").is_err());
        assert!(MirrorPanelSpec::parse("DP-1:bogus").is_err());
        assert!(MirrorPanelSpec::parse("DP-1:right:8x8").is_err());
        assert!(MirrorPanelSpec::parse("DP-1:right:1280x720:extra").is_err());

        // Backwards-compatible ctl commands
        assert_eq!(parse_ctl_command("recenter").unwrap(), CtlCommand::Recenter);
        assert_eq!(parse_ctl_command("status").unwrap(), CtlCommand::Status);
        assert_eq!(
            parse_ctl_command("output HDMI-A-1").unwrap(),
            CtlCommand::SwitchOutput("HDMI-A-1".to_owned())
        );
        assert_eq!(
            parse_ctl_command("size 2.5 1.4").unwrap(),
            CtlCommand::Size {
                width_m: 2.5,
                distance_m: Some(1.4)
            }
        );
        assert_eq!(
            parse_ctl_command("max-size native").unwrap(),
            CtlCommand::MaxSize(None)
        );
        assert_eq!(
            parse_ctl_command("max-size 2560x1440").unwrap(),
            CtlCommand::MaxSize(Some((2560, 1440)))
        );

        // New multi-panel ctl commands
        assert_eq!(
            parse_ctl_command("preset cockpit-left").unwrap(),
            CtlCommand::Preset(CockpitPreset::CockpitLeft)
        );
        assert_eq!(
            parse_ctl_command("panel-size right 1.5").unwrap(),
            CtlCommand::PanelSize {
                target: "right".to_owned(),
                width_m: 1.5
            }
        );
        assert_eq!(
            parse_ctl_command("panel-offset bottom 0.1 -0.2 0.3").unwrap(),
            CtlCommand::PanelOffset {
                target: "bottom".to_owned(),
                offset: Vec3::new(0.1, -0.2, 0.3),
            }
        );
        assert_eq!(
            parse_ctl_command("panel-offset bottom reset").unwrap(),
            CtlCommand::PanelOffset {
                target: "bottom".to_owned(),
                offset: Vec3::ZERO
            }
        );
        assert_eq!(
            parse_ctl_command("panel-angle right -35 5").unwrap(),
            CtlCommand::PanelAngle {
                target: "right".to_owned(),
                yaw_deg: -35.0,
                pitch_deg: 5.0
            }
        );
        assert_eq!(
            parse_ctl_command("panel-max-size center 2560x1440").unwrap(),
            CtlCommand::PanelMaxSize {
                target: "center".to_owned(),
                max_size: Some((2560, 1440))
            }
        );
        assert_eq!(
            parse_ctl_command("resolution-mode main-priority").unwrap(),
            CtlCommand::ResolutionMode(ResolutionMode::MainPriority)
        );
        assert_eq!(
            parse_ctl_command("resolution-mode packed-3840x1440").unwrap(),
            CtlCommand::ResolutionMode(ResolutionMode::Packed3840x1440)
        );
        assert_eq!(
            parse_ctl_command("resolution-mode packed").unwrap(),
            CtlCommand::ResolutionMode(ResolutionMode::Packed3840x1440)
        );
        assert!(matches!(
            parse_ctl_command("add-panel SCHORL-EXTRA:left:1280x720").unwrap(),
            CtlCommand::AddPanel(_)
        ));
        assert_eq!(
            parse_ctl_command("remove-panel SCHORL-EXTRA").unwrap(),
            CtlCommand::RemovePanel("SCHORL-EXTRA".to_owned())
        );

        // Able-to-fail / invalid ctl inputs must cleanly return Err
        assert!(parse_ctl_command("").is_err());
        assert!(parse_ctl_command("preset invalid").is_err());
        assert!(parse_ctl_command("panel-size right NaN").is_err());
        assert!(parse_ctl_command("panel-offset bottom 0.1 0.2").is_err());
        assert!(parse_ctl_command("panel-angle right inf 0").is_err());
        assert!(parse_ctl_command("resolution-mode ultra").is_err());
        assert!(parse_ctl_command("add-panel ").is_err());
    }

    #[test]
    fn dynamic_add_remove_and_presets_preserve_invariants() {
        let specs = vec![
            MirrorPanelSpec::parse("HDMI-A-1:center").unwrap(),
            MirrorPanelSpec::parse("SCHORL-SIDE:right").unwrap(),
            MirrorPanelSpec::parse("SCHORL-BOTTOM:bottom").unwrap(),
        ];
        let mut layout = CockpitLayout::from_specs(
            &specs,
            DEFAULT_MAIN_WIDTH_M,
            DEFAULT_MAIN_DISTANCE_M,
            None,
            ResolutionMode::Balanced,
        );

        assert_eq!(layout.find_panel("HDMI-A-1"), Some(0));
        assert_eq!(layout.find_panel("side"), Some(1));
        assert_eq!(layout.find_panel("bottom"), Some(2));
        assert_eq!(layout.find_panel("2"), Some(1));
        assert_eq!(layout.find_panel("nonexistent"), None);

        // Switch to single -> only panel 0 enabled
        layout.apply_preset(CockpitPreset::Single);
        assert_eq!(layout.enabled_count(), 1);
        assert!(layout.panels[0].enabled && !layout.panels[1].enabled && !layout.panels[2].enabled);

        // Switch to cockpit-left -> panel 1 becomes Left (+32 deg inward)
        layout.apply_preset(CockpitPreset::CockpitLeft);
        assert_eq!(layout.enabled_count(), 3);
        assert_eq!(layout.panels[1].role, PanelRole::Left);
        assert!(layout.panels[1].yaw_deg > 0.0);

        // Duplicate output add must fail
        assert!(
            layout
                .add_panel(MirrorPanelSpec::parse("HDMI-A-1").unwrap())
                .is_err()
        );
        // Adding a 4th panel succeeds
        let idx = layout
            .add_panel(MirrorPanelSpec::parse("SCHORL-LEFT:left").unwrap())
            .unwrap();
        assert_eq!(idx, 3);
        assert_eq!(layout.panels.len(), 4);

        // Remove down to 1, then removing the last must fail
        layout.remove_panel("SCHORL-LEFT").unwrap();
        layout.remove_panel("SCHORL-BOTTOM").unwrap();
        layout.remove_panel("SCHORL-SIDE").unwrap();
        assert_eq!(layout.panels.len(), 1);
        assert!(layout.remove_panel("HDMI-A-1").is_err());
    }

    fn make_three_pane_layout() -> CockpitLayout {
        let specs = vec![
            MirrorPanelSpec::parse("SCHORL-MAIN:center").unwrap(),
            MirrorPanelSpec::parse("SCHORL-SIDE:right").unwrap(),
            MirrorPanelSpec::parse("SCHORL-BOTTOM:bottom").unwrap(),
        ];
        CockpitLayout::from_specs(
            &specs,
            DEFAULT_MAIN_WIDTH_M,
            DEFAULT_MAIN_DISTANCE_M,
            None,
            ResolutionMode::Balanced,
        )
    }

    fn tracked_flags() -> u8 {
        use crate::native_protocol::{
            CTRL_POSE_FLAGS_PRESENT, CTRL_POSE_ORIENTATION_TRACKED, CTRL_POSE_ORIENTATION_VALID,
            CTRL_POSE_POSITION_TRACKED, CTRL_POSE_POSITION_VALID,
        };
        CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_ORIENTATION_VALID
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_ORIENTATION_TRACKED
            | CTRL_POSE_POSITION_TRACKED
    }

    fn dir_from_quat(q: Quat) -> [f32; 3] {
        let d = normalize_quat(q)
            .unwrap_or(Quat::IDENTITY)
            .rotate(Vec3::new(0.0, 0.0, -1.0));
        [d.x, d.y, d.z]
    }

    fn aim_quat_towards(origin: Vec3, target: Vec3, roll_rad: f32) -> Quat {
        let v = target.sub(origin);
        let len = v.length().max(1e-6);
        let d = v.scale(1.0 / len);
        let yaw = (-d.x).atan2(-d.z);
        let horiz = (d.x * d.x + d.z * d.z).sqrt().max(1e-6);
        let pitch = d.y.atan2(horiz);
        let q_yaw = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), yaw);
        let q_pitch = Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), pitch);
        let q_roll = Quat::from_axis_angle(Vec3::new(0.0, 0.0, -1.0), roll_rad);
        normalize_quat(q_yaw.mul(q_pitch).mul(q_roll)).unwrap()
    }

    fn ctrl_packet(
        hand: u8,
        buttons: u8,
        pose_flags: u8,
        origin: Vec3,
        aim_quat: Quat,
        stick: [f32; 2],
    ) -> ControllerStatePacket {
        ControllerStatePacket {
            hand,
            buttons,
            pose_flags,
            origin: [origin.x, origin.y, origin.z],
            dir: dir_from_quat(aim_quat),
            stick,
            aim_quat: [aim_quat.x, aim_quat.y, aim_quat.z, aim_quat.w],
        }
    }

    fn angular_diff_deg(a: Quat, b: Quat) -> f32 {
        let dot = quat_dot(normalize_quat(a).unwrap(), normalize_quat(b).unwrap())
            .abs()
            .clamp(0.0, 1.0);
        (2.0 * dot.acos()).to_degrees()
    }

    fn assert_vec_close(a: Vec3, b: Vec3, tol: f32, label: &str) {
        assert!(
            a.sub(b).length() <= tol,
            "{label}: expected {b:?}, got {a:?} (dist={})",
            a.sub(b).length()
        );
    }

    #[test]
    fn three_pane_independent_wrist_rotation_roll_and_non_roll_persists_after_release() {
        let mut layout = make_three_pane_layout();
        let head = HeadAnchor::default();
        let mut centered = Some(head);
        let mut ctrl = MirrorControllerState::new();
        let origin = Vec3::new(0.15, 1.20, -0.25);

        let initial = layout.compute_world_poses(head);
        let init_center = initial[0].1;
        let init_right = initial[1].1;
        let init_bottom = initial[2].1;

        // 1. Center panel: grab from a pre-rolled wrist (22 deg) -> zero jump, then pure roll +35 deg.
        let q_c0 = aim_quat_towards(origin, init_center.pos, 22.0f32.to_radians());
        assert!(ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_c0, [0.0, 0.0]),
        ));
        assert_eq!(ctrl.active_grab_window_id(), Some(init_center.window_id));
        // Exact zero jump on grab start and on first held packet at the same wrist orientation.
        let after_press = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(after_press.pos, init_center.pos, 1e-5, "center press pos");
        assert!(angular_diff_deg(after_press.quat, init_center.quat) < 1e-4);

        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_c0, [0.0, 0.0]),
        );
        let after_hold0 = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(after_hold0.pos, init_center.pos, 1e-5, "center hold0 pos");
        assert!(angular_diff_deg(after_hold0.quat, init_center.quat) < 1e-4);

        // Pure roll +35 deg around the aim ray (dir stays identical, so center position stays fixed!).
        let q_c1 = aim_quat_towards(origin, init_center.pos, (22.0 + 35.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_c1, [0.0, 0.0]),
        );
        let expected_c_quat =
            normalize_quat(q_c1.mul(q_c0.conjugate()).mul(init_center.quat)).unwrap();
        let rolled_center = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(
            rolled_center.pos,
            init_center.pos,
            1e-5,
            "center pure roll pos",
        );
        assert!(angular_diff_deg(rolled_center.quat, expected_c_quat) < 1e-3);
        assert!(layout.panels[0].has_custom_orientation());

        // Release persists orientation; subsequent non-grip wrist motion does not change it.
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, q_c1, [0.0, 0.0]),
        );
        assert_eq!(ctrl.active_grab_window_id(), None);
        let q_away = aim_quat_towards(origin, Vec3::new(-1.0, 1.8, -1.0), -60.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, q_away, [0.0, 0.0]),
        );
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(0, head).unwrap().quat,
                expected_c_quat
            ) < 1e-3
        );
        // Right and Bottom untouched!
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(1, head).unwrap().quat,
                init_right.quat
            ) < 1e-4
        );
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(2, head).unwrap().quat,
                init_bottom.quat
            ) < 1e-4
        );

        // 2. Right panel: non-roll pitch (+20 deg) + yaw (-15 deg) relative wrist rotation.
        let q_r0 = aim_quat_towards(origin, init_right.pos, 0.0);
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_r0, [0.0, 0.0]),
        );
        assert_eq!(ctrl.active_grab_window_id(), Some(init_right.window_id));
        let delta_r = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), (-15.0f32).to_radians()).mul(
            Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), 20.0f32.to_radians()),
        );
        let q_r1 = normalize_quat(delta_r.mul(q_r0)).unwrap();
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_r1, [0.0, 0.0]),
        );
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, q_r1, [0.0, 0.0]),
        );
        let expected_r_quat = normalize_quat(delta_r.mul(init_right.quat)).unwrap();
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(1, head).unwrap().quat,
                expected_r_quat
            ) < 1e-3
        );
        // Center kept its +35 deg roll; Bottom still untouched.
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(0, head).unwrap().quat,
                expected_c_quat
            ) < 1e-3
        );
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(2, head).unwrap().quat,
                init_bottom.quat
            ) < 1e-4
        );

        // 3. Bottom panel: compound 3-axis roll+pitch+yaw rotation.
        let q_b0 = aim_quat_towards(origin, init_bottom.pos, -10.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_b0, [0.0, 0.0]),
        );
        assert_eq!(ctrl.active_grab_window_id(), Some(init_bottom.window_id));
        let delta_b = Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), (-28.0f32).to_radians())
            .mul(Quat::from_axis_angle(
                Vec3::new(1.0, 0.0, 0.0),
                (-18.0f32).to_radians(),
            ))
            .mul(Quat::from_axis_angle(
                Vec3::new(0.0, 1.0, 0.0),
                12.0f32.to_radians(),
            ));
        let q_b1 = normalize_quat(delta_b.mul(q_b0)).unwrap();
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_b1, [0.0, 0.0]),
        );
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, q_b1, [0.0, 0.0]),
        );
        let expected_b_quat = normalize_quat(delta_b.mul(init_bottom.quat)).unwrap();
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(2, head).unwrap().quat,
                expected_b_quat
            ) < 1e-3
        );
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(0, head).unwrap().quat,
                expected_c_quat
            ) < 1e-3
        );
        assert!(
            angular_diff_deg(
                layout.panel_world_pose(1, head).unwrap().quat,
                expected_r_quat
            ) < 1e-3
        );
    }

    #[test]
    fn continuous_full_turn_sign_flip_and_regrab_produce_no_quaternion_jump() {
        let mut layout = make_three_pane_layout();
        let head = HeadAnchor::default();
        let mut centered = Some(head);
        let mut ctrl = MirrorControllerState::new();
        let origin = Vec3::new(0.0, 1.32, 0.0);
        let center_pos = layout.panel_world_pose(0, head).unwrap().pos;

        let q0 = aim_quat_towards(origin, center_pos, 17.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q0, [0.0, 0.0]),
        );

        let mut prev_quat = layout.panel_world_pose(0, head).unwrap().quat;
        for step in 1..=72 {
            let deg = 17.0 + (step as f32) * 5.0;
            let mut q = aim_quat_towards(origin, center_pos, deg.to_radians());
            // Deliberately flip wire quaternion double-cover sign every odd step.
            if step % 2 == 1 {
                q = Quat::new(-q.x, -q.y, -q.z, -q.w);
            }
            ctrl.process_controller(
                &mut layout,
                &mut centered,
                head,
                true,
                ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q, [0.0, 0.0]),
            );
            let next_quat = layout.panel_world_pose(0, head).unwrap().quat;
            let norm_sq = quat_dot(next_quat, next_quat);
            assert!(
                (norm_sq - 1.0).abs() < 1e-4,
                "step {step} non-unit quat {next_quat:?}"
            );
            let step_dot = quat_dot(prev_quat, next_quat);
            assert!(
                step_dot > 0.99,
                "step {step} quaternion jumped or flipped sign: dot={step_dot} prev={prev_quat:?} next={next_quat:?}"
            );
            assert!(
                (angular_diff_deg(prev_quat, next_quat) - 5.0).abs() < 0.05,
                "step {step} angular step expected ~5 deg, got {}",
                angular_diff_deg(prev_quat, next_quat)
            );
            prev_quat = next_quat;
        }

        // Rotate to 120 deg, release, move wrist to -45 deg, re-grab -> zero jump, then add +30 deg.
        let q120 = aim_quat_towards(origin, center_pos, (17.0 + 120.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q120, [0.0, 0.0]),
        );
        let persisted_120 = layout.panel_world_pose(0, head).unwrap().quat;
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, q120, [0.0, 0.0]),
        );

        let q_regrab = aim_quat_towards(origin, center_pos, (-45.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_regrab, [0.0, 0.0]),
        );
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_regrab, [0.0, 0.0]),
        );
        let after_regrab = layout.panel_world_pose(0, head).unwrap().quat;
        assert!(
            angular_diff_deg(after_regrab, persisted_120) < 1e-3,
            "re-grab jumped!"
        );

        let q_plus30 = aim_quat_towards(origin, center_pos, (-15.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q_plus30, [0.0, 0.0]),
        );
        let expected_150 = Quat::from_axis_angle(Vec3::new(0.0, 0.0, -1.0), 150.0f32.to_radians());
        assert!(
            angular_diff_deg(layout.panel_world_pose(0, head).unwrap().quat, expected_150) < 0.05
        );
    }

    #[test]
    fn by_clears_each_custom_orientation_and_still_recenters_without_head_lock() {
        let mut layout = make_three_pane_layout();
        let head_a = HeadAnchor::default();
        let mut centered = Some(head_a);
        let mut ctrl = MirrorControllerState::new();
        let origin = Vec3::new(0.0, 1.32, 0.0);

        // Give every panel (center, right, bottom) a distinct custom orientation.
        for pidx in 0..3 {
            let pos = layout.panel_world_pose(pidx, head_a).unwrap().pos;
            let q0 = aim_quat_towards(origin, pos, 0.0);
            let q1 = aim_quat_towards(origin, pos, ((pidx as f32 + 1.0) * 25.0).to_radians());
            ctrl.process_controller(
                &mut layout,
                &mut centered,
                head_a,
                true,
                ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q0, [0.0, 0.0]),
            );
            ctrl.process_controller(
                &mut layout,
                &mut centered,
                head_a,
                true,
                ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q1, [0.0, 0.0]),
            );
            ctrl.process_controller(
                &mut layout,
                &mut centered,
                head_a,
                true,
                ctrl_packet(1, 0, tracked_flags(), origin, q1, [0.0, 0.0]),
            );
            assert!(layout.panels[pidx].has_custom_orientation());
        }

        // Moving the head alone does NOT move or rotate panels (world-fixed, no head-lock).
        let head_b = HeadAnchor {
            pos: Vec3::new(0.75, 1.55, -0.40),
            forward_yaw: 52.0f32.to_radians(),
        };
        let before_by = layout.compute_world_poses(centered.unwrap());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head_b,
            true,
            ctrl_packet(1, 0, tracked_flags(), origin, Quat::IDENTITY, [0.0, 0.0]),
        );
        assert_eq!(centered, Some(head_a));
        assert_eq!(layout.compute_world_poses(centered.unwrap()), before_by);

        // Press B/Y -> clears each custom orientation AND performs normal recenter to head_b.
        assert!(ctrl.process_controller(
            &mut layout,
            &mut centered,
            head_b,
            true,
            ctrl_packet(
                1,
                BTN_SECONDARY,
                tracked_flags(),
                origin,
                Quat::IDENTITY,
                [0.0, 0.0]
            ),
        ));
        assert_eq!(centered, Some(head_b));
        assert_eq!(ctrl.active_grab_window_id(), None);
        for p in &layout.panels {
            assert!(!p.has_custom_orientation());
            assert_eq!(p.orientation_offset, Quat::IDENTITY);
        }

        // Poses match a fresh default cockpit recentered at head_b!
        let fresh = make_three_pane_layout();
        let expected = fresh.compute_world_poses(head_b);
        let actual = layout.compute_world_poses(head_b);
        for i in 0..3 {
            assert_vec_close(actual[i].1.pos, expected[i].1.pos, 1e-4, "recentered pos");
            assert!(angular_diff_deg(actual[i].1.quat, expected[i].1.quat) < 1e-3);
        }
    }

    #[test]
    fn tracking_loss_freezes_without_drift_and_recovers_with_zero_jump() {
        use crate::native_protocol::{
            CTRL_POSE_FLAGS_PRESENT, CTRL_POSE_ORIENTATION_TRACKED, CTRL_POSE_ORIENTATION_VALID,
            CTRL_POSE_POSITION_TRACKED, CTRL_POSE_POSITION_VALID,
        };

        let mut layout = make_three_pane_layout();
        let head = HeadAnchor::default();
        let mut centered = Some(head);
        let mut ctrl = MirrorControllerState::new();
        let origin = Vec3::new(0.0, 1.32, 0.0);
        let center_pos = layout.panel_world_pose(0, head).unwrap().pos;

        let q0 = aim_quat_towards(origin, center_pos, 0.0);
        let q1 = aim_quat_towards(origin, center_pos, 25.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q0, [0.0, 0.0]),
        );
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q1, [0.0, 0.0]),
        );
        let frozen_pose = layout.panel_world_pose(0, head).unwrap();
        let frozen_width = layout.panels[0].width_m;

        // Full tracking loss with wild garbage pose & NaN/Inf sticks -> panel stays bit-for-bit frozen!
        let wild_q = Quat::from_axis_angle(Vec3::new(1.0, 1.0, 0.0).scale(0.70710677), 1.4);
        let changed = ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ControllerStatePacket {
                hand: 1,
                buttons: BTN_GRIP,
                pose_flags: CTRL_POSE_FLAGS_PRESENT,
                origin: [5.0, -3.0, 9.0],
                dir: [1.0, 0.0, 0.0],
                stick: [f32::INFINITY, f32::NAN],
                aim_quat: [wild_q.x, wild_q.y, wild_q.z, wild_q.w],
            },
        );
        assert!(!changed);
        assert_eq!(layout.panel_world_pose(0, head).unwrap(), frozen_pose);
        assert_eq!(layout.panels[0].width_m, frozen_width);

        // Orientation valid-but-untracked (OpenXR 1.1 inferred pose) -> still frozen!
        let ori_inferred_flags = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_POSITION_TRACKED
            | CTRL_POSE_ORIENTATION_VALID;
        assert!(!ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                1,
                BTN_GRIP,
                ori_inferred_flags,
                Vec3::new(0.8, 1.8, -0.1),
                wild_q,
                [0.9, 0.9],
            ),
        ));
        assert_eq!(layout.panel_world_pose(0, head).unwrap(), frozen_pose);

        // Position untracked while IMU orientation remains tracked -> position stays frozen,
        // orientation re-anchors with zero jump on first tracked frame, then rolls +10 deg smoothly!
        let pos_lost_imu_ok = CTRL_POSE_FLAGS_PRESENT
            | CTRL_POSE_POSITION_VALID
            | CTRL_POSE_ORIENTATION_VALID
            | CTRL_POSE_ORIENTATION_TRACKED;
        let q_imu0 = aim_quat_towards(origin, center_pos, (-30.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                1,
                BTN_GRIP,
                pos_lost_imu_ok,
                Vec3::new(3.0, 3.0, 3.0),
                q_imu0,
                [0.0, 0.0],
            ),
        );
        let after_imu_reanchor = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(
            after_imu_reanchor.pos,
            frozen_pose.pos,
            1e-5,
            "pos stays frozen",
        );
        assert!(angular_diff_deg(after_imu_reanchor.quat, frozen_pose.quat) < 1e-4);

        let q_imu1 = aim_quat_towards(origin, center_pos, (-20.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                1,
                BTN_GRIP,
                pos_lost_imu_ok,
                Vec3::new(4.0, -2.0, 1.0),
                q_imu1,
                [0.0, 0.0],
            ),
        );
        let after_imu_roll = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(
            after_imu_roll.pos,
            frozen_pose.pos,
            1e-5,
            "pos still frozen",
        );
        let expected_35 = Quat::from_axis_angle(Vec3::new(0.0, 0.0, -1.0), 35.0f32.to_radians());
        assert!(angular_diff_deg(after_imu_roll.quat, expected_35) < 0.05);

        // Full tracking returns at a completely different hand position -> zero jump on recovery!
        let new_origin = Vec3::new(-0.3, 1.1, 0.2);
        let q_rec = aim_quat_towards(new_origin, after_imu_roll.pos, 50.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), new_origin, q_rec, [0.0, 0.0]),
        );
        let recovered = layout.panel_world_pose(0, head).unwrap();
        assert_vec_close(
            recovered.pos,
            after_imu_roll.pos,
            1e-4,
            "zero jump on recovery",
        );

        // Releasing grip while tracking is lost still releases cleanly and preserves pose!
        assert!(ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                1,
                0,
                CTRL_POSE_FLAGS_PRESENT,
                Vec3::ZERO,
                Quat::IDENTITY,
                [0.0, 0.0]
            ),
        ));
        assert_eq!(ctrl.active_grab_window_id(), None);
        assert_eq!(layout.panel_world_pose(0, head).unwrap(), recovered);

        // B/Y while untracked still clears custom orientation and recenters cleanly.
        assert!(ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                1,
                BTN_SECONDARY,
                CTRL_POSE_FLAGS_PRESENT,
                Vec3::ZERO,
                Quat::IDENTITY,
                [0.0, 0.0],
            ),
        ));
        assert!(!layout.panels[0].has_custom_orientation());
    }

    #[test]
    fn preserves_grip_movement_distance_scale_other_hand_and_backward_compat() {
        let mut layout = make_three_pane_layout();
        let head = HeadAnchor::default();
        let mut centered = Some(head);
        let mut ctrl = MirrorControllerState::new();
        let origin = Vec3::new(0.0, 1.32, 0.0);
        let init_center = layout.panel_world_pose(0, head).unwrap();
        let init_width = layout.panels[0].width_m;

        // Right hand grabs Center, pushes stick Y (farther) & stick X (wider) & moves right +0.25m.
        let q0 = aim_quat_towards(origin, init_center.pos, 0.0);
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), origin, q0, [0.0, 0.0]),
        );
        let moved_origin = Vec3::new(0.25, 1.32, 0.0);
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, BTN_GRIP, tracked_flags(), moved_origin, q0, [0.8, 0.8]),
        );
        let moved_center = layout.panel_world_pose(0, head).unwrap();
        assert!((moved_center.pos.x - (init_center.pos.x + 0.25)).abs() < 1e-4);
        assert!(
            moved_center.pos.z < init_center.pos.z - 0.01,
            "stick Y pushed farther"
        );
        assert!(
            layout.panels[0].width_m > init_width,
            "stick X scaled wider"
        );

        // Other hand (left = 0) pressing grip and moving must NOT steal or disturb right hand's grab.
        let before_left = layout.panel_world_pose(0, head).unwrap();
        let right_pos = layout.panel_world_pose(1, head).unwrap().pos;
        let q_left = aim_quat_towards(origin, right_pos, 40.0f32.to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(0, BTN_GRIP, tracked_flags(), origin, q_left, [0.0, 0.0]),
        );
        assert_eq!(ctrl.active_grab_window_id(), Some(init_center.window_id));
        assert_eq!(layout.panel_world_pose(0, head).unwrap(), before_left);
        // Invalid hand index (> 1) ignored safely.
        assert!(!ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(
                9,
                BTN_SECONDARY,
                tracked_flags(),
                origin,
                q_left,
                [0.0, 0.0]
            ),
        ));
        assert_eq!(ctrl.active_grab_window_id(), Some(init_center.window_id));

        // Release both hands, then left hand grabs & rotates Right panel independently.
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(1, 0, tracked_flags(), moved_origin, q0, [0.0, 0.0]),
        );
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(0, 0, tracked_flags(), origin, q_left, [0.0, 0.0]),
        );
        let init_right = layout.panel_world_pose(1, head).unwrap();
        let q_l0 = aim_quat_towards(origin, init_right.pos, 0.0);
        let q_l1 = aim_quat_towards(origin, init_right.pos, (-20.0f32).to_radians());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(0, BTN_GRIP, tracked_flags(), origin, q_l0, [0.0, 0.0]),
        );
        assert_eq!(ctrl.active_grab_window_id(), Some(init_right.window_id));
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(0, BTN_GRIP, tracked_flags(), origin, q_l1, [0.0, 0.0]),
        );
        assert!(layout.panels[1].has_custom_orientation());
        ctrl.process_controller(
            &mut layout,
            &mut centered,
            head,
            true,
            ctrl_packet(0, 0, tracked_flags(), origin, q_l1, [0.0, 0.0]),
        );

        // Legacy client (`pose_flags == 0`) with invalid zero aim_quat: moves cleanly, freezes orientation!
        let before_legacy = layout.panel_world_pose(2, head).unwrap();
        let b_dir = before_legacy.pos.sub(origin);
        let b_dir = b_dir.scale(1.0 / b_dir.length());
        let legacy_start = ControllerStatePacket {
            hand: 1,
            buttons: BTN_GRIP,
            pose_flags: 0,
            origin: [origin.x, origin.y, origin.z],
            dir: [b_dir.x, b_dir.y, b_dir.z],
            stick: [0.0, 0.0],
            aim_quat: [0.0, 0.0, 0.0, 0.0],
        };
        assert!(ctrl.process_controller(&mut layout, &mut centered, head, true, legacy_start));
        assert_eq!(ctrl.active_grab_window_id(), Some(before_legacy.window_id));
        let mut legacy_move = legacy_start;
        legacy_move.origin = [origin.x - 0.15, origin.y, origin.z];
        assert!(ctrl.process_controller(&mut layout, &mut centered, head, true, legacy_move));
        let after_legacy = layout.panel_world_pose(2, head).unwrap();
        assert!((after_legacy.pos.x - (before_legacy.pos.x - 0.15)).abs() < 1e-4);
        assert!(angular_diff_deg(after_legacy.quat, before_legacy.quat) < 1e-4);

        // Explicit panel-angle clear & preset clear reset custom orientation offsets.
        layout.clear_panel_custom_orientation(1);
        assert!(!layout.panels[1].has_custom_orientation());
        layout.apply_preset(CockpitPreset::CockpitRight);
        assert!(layout.panels.iter().all(|p| !p.has_custom_orientation()));
    }

    #[test]
    fn host_ray_projection_matches_quest_renderer_inv_model_on_rotated_panels() {
        // Exact replica of `openxr_app.cpp::mat4_inv_pose` + `traceWindows` GLSL projection.
        fn quest_renderer_ray_intersect(
            ro: Vec3,
            rd: Vec3,
            pose: &PanelWorldPose,
        ) -> Option<(f32, f32, f32)> {
            let (mut qx, mut qy, mut qz, mut qw) =
                (pose.quat.x, pose.quat.y, pose.quat.z, pose.quat.w);
            let len = (qx * qx + qy * qy + qz * qz + qw * qw).sqrt();
            if len > 1e-6 {
                qx /= len;
                qy /= len;
                qz /= len;
                qw /= len;
            } else {
                qx = 0.0;
                qy = 0.0;
                qz = 0.0;
                qw = 1.0;
            }
            let (xx, yy, zz) = (qx * qx, qy * qy, qz * qz);
            let (xy, xz, yz) = (qx * qy, qx * qz, qy * qz);
            let (wx, wy, wz) = (qw * qx, qw * qy, qw * qz);
            let r00 = 1.0 - 2.0 * (yy + zz);
            let r10 = 2.0 * (xy + wz);
            let r20 = 2.0 * (xz - wy);
            let r01 = 2.0 * (xy - wz);
            let r11 = 1.0 - 2.0 * (xx + zz);
            let r21 = 2.0 * (yz + wx);
            let r02 = 2.0 * (xz + wy);
            let r12 = 2.0 * (yz - wx);
            let r22 = 1.0 - 2.0 * (xx + yy);

            let dx = ro.x - pose.pos.x;
            let dy = ro.y - pose.pos.y;
            let dz = ro.z - pose.pos.z;
            let lro = Vec3::new(
                r00 * dx + r10 * dy + r20 * dz,
                r01 * dx + r11 * dy + r21 * dz,
                r02 * dx + r12 * dy + r22 * dz,
            );
            let lrd = Vec3::new(
                r00 * rd.x + r10 * rd.y + r20 * rd.z,
                r01 * rd.x + r11 * rd.y + r21 * rd.z,
                r02 * rd.x + r12 * rd.y + r22 * rd.z,
            );
            if lrd.z.abs() < 1e-5 {
                return None;
            }
            let t = -lro.z / lrd.z;
            if t <= 0.02 {
                return None;
            }
            let lx = lro.x + lrd.x * t;
            let ly = lro.y + lrd.y * t;
            if lx.abs() <= pose.size_m[0] * 0.5 && ly.abs() <= pose.size_m[1] * 0.5 {
                let u = (lx / pose.size_m[0] + 0.5).clamp(0.0, 1.0);
                let v = (0.5 - ly / pose.size_m[1]).clamp(0.0, 1.0);
                Some((t, u, v))
            } else {
                None
            }
        }

        let mut layout = make_three_pane_layout();
        let head = HeadAnchor {
            pos: Vec3::new(0.2, 1.4, -0.1),
            forward_yaw: 28.0f32.to_radians(),
        };
        // Apply arbitrary compound 3D rotations (including 90 deg roll, pitch, yaw) to each pane.
        layout.panels[0].orientation_offset = normalize_quat(
            Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), std::f32::consts::FRAC_PI_2)
                .mul(Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), 0.35)),
        )
        .unwrap();
        layout.panels[1].orientation_offset = normalize_quat(
            Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -0.4)
                .mul(Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), -0.65)),
        )
        .unwrap();
        layout.panels[2].orientation_offset = normalize_quat(
            Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), 0.45)
                .mul(Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), 0.5)),
        )
        .unwrap();

        let poses = layout.compute_world_poses(head);
        let ro = head.pos;
        for (_, pose) in &poses {
            for iu in [-0.4f32, -0.15, 0.0, 0.25, 0.45, 0.7] {
                for iv in [-0.4f32, 0.0, 0.3, 0.65] {
                    let local_pt = Vec3::new(iu * pose.size_m[0], iv * pose.size_m[1], 0.0);
                    let world_pt = pose.pos.add(pose.quat.rotate(local_pt));
                    let v = world_pt.sub(ro);
                    let rd = v.scale(1.0 / v.length());
                    let host = ray_intersect_panel(ro, rd, pose.pos, pose.quat, pose.size_m);
                    let quest = quest_renderer_ray_intersect(ro, rd, pose);
                    match (host, quest) {
                        (Some((ht, hu, hv)), Some((qt, qu, qv))) => {
                            assert!((ht - qt).abs() < 1e-4, "t mismatch: {ht} vs {qt}");
                            assert!((hu - qu).abs() < 1e-5, "u mismatch: {hu} vs {qu}");
                            assert!((hv - qv).abs() < 1e-5, "v mismatch: {hv} vs {qv}");
                        }
                        (None, None) => {}
                        other => panic!("host/renderer hit mismatch: {other:?}"),
                    }
                }
            }
        }
    }
}

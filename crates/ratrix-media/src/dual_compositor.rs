#![forbid(unsafe_code)]

//! Streamer-side Dual-App Simultaneous Screenshare Layout Engine & Zero-Allocation Compositor.
//!
//! Composites two independent capture streams (`SlotA` and `SlotB`) into a single outgoing
//! [`RawVideoFrame`] stream (`BGRA` or `I420`) fed directly into the existing
//! `ratrix-screen-encode` -> LiveKit `NativeVideoSource` pipeline with:
//! - Crisp monochrome Neo-Brutalist dividers (`2 px` split dividers, `1 px` PiP border).
//! - Live zero-restart layout, swap (`A <-> B`), solo (`SoloA` / `SoloB`), and slot-replacement
//!   controls via atomic/lock-free state updates.
//! - Pre-allocated reusable output buffer pool (`FrameBufferRecycler`) and scanline LUTs so
//!   steady-state 60 Hz compositing performs zero per-frame heap allocations.
//! - Damage-driven static windows stay `Active` at 100% full brightness regardless of how long
//!   they stop emitting frames. Only a genuinely disconnected/closed capture slot transitions to
//!   `PausedMinimized` and renders a dimmed monochrome paused indicator without stalling the
//!   healthy slot's 60 fps output cadence.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    channel::{frame_channel, FrameReceiver, FrameSender, TryRecvError},
    frame::{FrameBufferRecycler, PixelFormat, RawVideoFrame},
    screenshare_audio::{
        canonicalize_audio_app_id, is_always_excluded_audio_label, AudioAppEntry,
        ScreenshareAudioFilter, ScreenshareAudioFilterMode,
    },
};

/// Crisp 2 px monochrome divider width/height for split layouts (`SideBySide`, `TopBottom`, `FocusSide`).
pub const DUAL_SPLIT_DIVIDER_PX: u32 = 2;

/// Crisp 1 px monochrome border thickness for Picture-in-Picture insets.
pub const DUAL_PIP_BORDER_PX: u32 = 1;

/// Inset margin in pixels from the outer canvas edge for Picture-in-Picture overlays.
pub const DUAL_PIP_MARGIN_PX: u32 = 16;

/// Maximum encoder-safe output width for tight-packed Dual-App canvases.
pub const DUAL_CANVAS_MAX_WIDTH: u32 = 2560;

/// Maximum encoder-safe output height for tight-packed Dual-App canvases.
pub const DUAL_CANVAS_MAX_HEIGHT: u32 = 2160;

/// Hardware encoder macroblock alignment for Dual-App output canvases (16 px).
pub const DUAL_CANVAS_ALIGN: u32 = 16;

/// Maximum number of reusable output frame buffers retained by [`DualFrameCompositor`].
const COMPOSITOR_OUTPUT_POOL_CAP: usize = 3;

/// Maximum time to wait when joining the dedicated `ratrix-dual-comp` pacing thread.
const COMPOSITOR_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Monochrome canvas background (`#0A0A0A`, BGRA bytes `[B, G, R, A]`).
const BG_VOID_BGRA: [u8; 4] = [0x0A, 0x0A, 0x0A, 0xFF];

/// Monochrome divider / border color (`#383838` crisp neutral line).
const DIVIDER_BGRA: [u8; 4] = [0x50, 0x50, 0x50, 0xFF];

/// Monochrome PiP border color (`#D4D4D4` sharp highlight).
const PIP_BORDER_BGRA: [u8; 4] = [0xD4, 0xD4, 0xD4, 0xFF];

/// Monochrome paused banner text color (`#FFFFFF`).
const BANNER_FG_BGRA: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Monochrome paused banner background (`#121212`).
const BANNER_BG_BGRA: [u8; 4] = [0x12, 0x12, 0x12, 0xFF];

/// Monochrome diagonal hatch accent (`#242424`).
const HATCH_BGRA: [u8; 4] = [0x24, 0x24, 0x24, 0xFF];

/// Identifies one of the two capture slots in Dual-App screenshare mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DualShareSlot {
    SlotA,
    SlotB,
}

impl DualShareSlot {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SlotA => "APP A",
            Self::SlotB => "APP B",
        }
    }
}

/// Corner placement for Picture-in-Picture secondary window inset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PipCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

impl PipCorner {
    pub const ALL: [Self; 4] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::TopLeft => "TL",
            Self::TopRight => "TR",
            Self::BottomLeft => "BL",
            Self::BottomRight => "BR",
        }
    }

    #[inline]
    pub const fn next(self) -> Self {
        match self {
            Self::TopLeft => Self::TopRight,
            Self::TopRight => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
            Self::BottomLeft => Self::TopLeft,
        }
    }

    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            Self::TopLeft => 0,
            Self::TopRight => 1,
            Self::BottomLeft => 2,
            Self::BottomRight => 3,
        }
    }

    #[inline]
    const fn from_u8(v: u8) -> Self {
        match v & 0b11 {
            0 => Self::TopLeft,
            1 => Self::TopRight,
            2 => Self::BottomLeft,
            _ => Self::BottomRight,
        }
    }
}

/// Size ratio of the Picture-in-Picture inset relative to the output canvas dimensions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PipScale {
    /// 22% of canvas width/height.
    Small,
    /// 28% of canvas width/height.
    #[default]
    Medium,
    /// 36% of canvas width/height.
    Large,
}

impl PipScale {
    #[inline]
    pub const fn percentage(self) -> u32 {
        match self {
            Self::Small => 22,
            Self::Medium => 28,
            Self::Large => 36,
        }
    }

    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            Self::Small => 0,
            Self::Medium => 1,
            Self::Large => 2,
        }
    }

    #[inline]
    const fn from_u8(v: u8) -> Self {
        match v & 0b11 {
            0 => Self::Small,
            2 => Self::Large,
            _ => Self::Medium,
        }
    }
}

/// Streamer-side composition layout for Dual-App screenshare.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DualShareLayout {
    /// 50/50 left primary | right secondary with crisp 2 px monochrome divider.
    #[default]
    SideBySide,
    /// 50/50 top primary | bottom secondary with crisp 2 px monochrome divider.
    TopBottom,
    /// 70/30 large primary | compact secondary sidebar with crisp 2 px monochrome divider.
    FocusSide,
    /// Full-canvas primary with selectable-corner secondary inset and crisp 1 px border.
    PictureInPicture { corner: PipCorner, scale: PipScale },
}

impl DualShareLayout {
    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::SideBySide => "50/50",
            Self::TopBottom => "STACK",
            Self::FocusSide => "70/30",
            Self::PictureInPicture { .. } => "PiP",
        }
    }

    #[inline]
    const fn pack_u32(self) -> u32 {
        match self {
            Self::SideBySide => 0,
            Self::TopBottom => 1,
            Self::FocusSide => 2,
            Self::PictureInPicture { corner, scale } => {
                3 | ((corner.to_u8() as u32) << 8) | ((scale.to_u8() as u32) << 16)
            }
        }
    }

    #[inline]
    const fn unpack_u32(v: u32) -> Self {
        match v & 0xFF {
            1 => Self::TopBottom,
            2 => Self::FocusSide,
            3 => Self::PictureInPicture {
                corner: PipCorner::from_u8(((v >> 8) & 0xFF) as u8),
                scale: PipScale::from_u8(((v >> 16) & 0xFF) as u8),
            },
            _ => Self::SideBySide,
        }
    }
}

/// Live focus override allowing instant `[SOLO A]` / `[SOLO B]` switching without capture teardown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DualShareFocusMode {
    /// Both Slot A and Slot B composed according to [`DualShareLayout`].
    #[default]
    Composite,
    /// Slot A fills the entire output canvas (Slot B continues capturing in the background).
    SoloA,
    /// Slot B fills the entire output canvas (Slot A continues capturing in the background).
    SoloB,
}

impl DualShareFocusMode {
    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            Self::Composite => 0,
            Self::SoloA => 1,
            Self::SoloB => 2,
        }
    }

    #[inline]
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::SoloA,
            2 => Self::SoloB,
            _ => Self::Composite,
        }
    }
}

/// Live capture health status of an individual dual-share slot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DualShareSlotStatus {
    /// Waiting for the first frame after capture started or slot was replaced.
    #[default]
    Waiting,
    /// Capture channel is open and has delivered at least one frame. Static (unchanged) windows
    /// remain `Active` indefinitely at full brightness.
    Active,
    /// Capture channel disconnected/closed (or backend explicitly ended the stream).
    /// Never triggered by frame inactivity.
    PausedMinimized,
}

impl DualShareSlotStatus {
    #[inline]
    pub const fn is_paused(self) -> bool {
        matches!(self, Self::PausedMinimized)
    }

    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::Active => 1,
            Self::PausedMinimized => 2,
        }
    }

    #[inline]
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Active,
            2 => Self::PausedMinimized,
            _ => Self::Waiting,
        }
    }
}

/// Quick M4 per-app audio pairing choice for Dual-App screenshare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DualShareAudioPairing {
    AppA,
    AppB,
    Both,
    AllDesktop,
}

/// Dual-App simultaneous screenshare configuration embedded in `ScreenshareConfig`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DualShareConfig {
    pub enabled: bool,
    pub layout: DualShareLayout,
    pub focus_mode: DualShareFocusMode,
    pub swapped: bool,
    pub slot_a_target_id: Option<String>,
    pub slot_b_target_id: Option<String>,
    pub slot_a_label: Option<String>,
    pub slot_b_label: Option<String>,
    #[serde(default)]
    pub slot_a_status: DualShareSlotStatus,
    #[serde(default)]
    pub slot_b_status: DualShareSlotStatus,
}

impl DualShareConfig {
    /// Returns `true` if either slot is currently paused/minimized while dual-share is enabled.
    #[inline]
    pub const fn has_paused_slot(&self) -> bool {
        self.enabled && (self.slot_a_status.is_paused() || self.slot_b_status.is_paused())
    }
}

/// Resolves a dual-share slot's target ID / window label to a canonical audio app ID matched
/// against active enumerated `AudioAppEntry` streams (never returning Ratrix or EasyEffects).
pub fn resolve_slot_audio_app_id(
    target_id: Option<&str>,
    slot_label: Option<&str>,
    audio_apps: &[AudioAppEntry],
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::with_capacity(4);
    for raw in [slot_label, target_id].into_iter().flatten() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            candidates.push(trimmed.to_ascii_lowercase());
            // Extract window title after `"window:<pid>:"` or `"x11:window:<wid>:"` prefixes.
            if let Some(rest) = trimmed.strip_prefix("window:") {
                if let Some((_, title)) = rest.split_once(':') {
                    if !title.trim().is_empty() {
                        candidates.push(title.trim().to_ascii_lowercase());
                    }
                }
            }
        }
    }

    // 1. Exact or substring match against currently enumerated audio apps.
    for cand in &candidates {
        for app in audio_apps {
            let app_id_low = app.app_id.to_ascii_lowercase();
            let disp_low = app.display_name.to_ascii_lowercase();
            let bin_low = app
                .binary_name
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if is_always_excluded_audio_label(Some(&app_id_low)) {
                continue;
            }
            if cand == &app_id_low
                || cand == &disp_low
                || (!bin_low.is_empty() && cand == &bin_low)
                || (!app_id_low.is_empty() && cand.contains(&app_id_low))
                || (!disp_low.is_empty() && cand.contains(&disp_low))
                || (!bin_low.is_empty() && cand.contains(&bin_low))
                || (!cand.is_empty() && disp_low.contains(cand))
            {
                return Some(app.app_id.clone());
            }
        }
    }

    // 2. Fall back to canonicalized slot label token (ignoring generic monitor/portal IDs).
    for raw in [slot_label, target_id].into_iter().flatten() {
        let trimmed = raw.trim();
        let low = trimmed.to_ascii_lowercase();
        if trimmed.is_empty()
            || low.starts_with("monitor:")
            || low.starts_with("x11:monitor:")
            || low == "xdg-portal-picker"
            || low.contains("portal picker")
        {
            continue;
        }
        // Take last segment after " - " or " — " (common window title format: "File - AppName").
        let tail = trimmed
            .rsplit(" — ")
            .next()
            .and_then(|s| s.rsplit(" - ").next())
            .unwrap_or(trimmed);
        let canon = canonicalize_audio_app_id(tail);
        if !canon.is_empty() && !is_always_excluded_audio_label(Some(&canon)) {
            return Some(canon);
        }
    }

    None
}

/// Builds a sanitized M4 [`ScreenshareAudioFilter`] for Dual-App quick audio pairing.
///
/// - `AppA` / `AppB` / `Both` -> `ScreenshareAudioFilterMode::IncludeApps` containing the matched
///   canonical app IDs (always sanitized so Ratrix and EasyEffects are strictly excluded).
/// - `AllDesktop` -> `ScreenshareAudioFilterMode::ExcludeApps` with an empty exclusion list.
pub fn build_dual_share_audio_filter(
    pairing: DualShareAudioPairing,
    slot_a_app_id: Option<&str>,
    slot_b_app_id: Option<&str>,
) -> ScreenshareAudioFilter {
    match pairing {
        DualShareAudioPairing::AllDesktop => ScreenshareAudioFilter {
            mode: ScreenshareAudioFilterMode::ExcludeApps,
            app_ids: Vec::new(),
        }
        .sanitized(),
        DualShareAudioPairing::AppA => ScreenshareAudioFilter {
            mode: ScreenshareAudioFilterMode::IncludeApps,
            app_ids: slot_a_app_id.into_iter().map(str::to_owned).collect(),
        }
        .sanitized(),
        DualShareAudioPairing::AppB => ScreenshareAudioFilter {
            mode: ScreenshareAudioFilterMode::IncludeApps,
            app_ids: slot_b_app_id.into_iter().map(str::to_owned).collect(),
        }
        .sanitized(),
        DualShareAudioPairing::Both => ScreenshareAudioFilter {
            mode: ScreenshareAudioFilterMode::IncludeApps,
            app_ids: [slot_a_app_id, slot_b_app_id]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect(),
        }
        .sanitized(),
    }
}

/// Axis-aligned rectangle inside the output compositor canvas (pixels).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CanvasRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CanvasRect {
    #[inline]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    #[inline]
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[inline]
    pub const fn is_contained_in(self, canvas_w: u32, canvas_h: u32) -> bool {
        self.x <= canvas_w
            && self.y <= canvas_h
            && self.right() <= canvas_w
            && self.bottom() <= canvas_h
    }

    #[inline]
    pub const fn overlaps(self, other: Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

/// Computed placement for one capture slot within the output canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRenderPlan {
    pub slot: DualShareSlot,
    /// Full pane assigned to this slot (used for paused banner & clear bounds).
    pub pane: CanvasRect,
    /// Aspect-fit destination rectangle inside `pane` where the source video is blitted.
    pub content: CanvasRect,
}

/// Complete deterministic layout geometry for a single output frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualLayoutGeometry {
    pub canvas_width: u32,
    pub canvas_height: u32,
    /// Back-to-front draw order: `primary` is drawn first, then optional `divider`, then
    /// optional `secondary` (which sits on top in `PictureInPicture`), then optional `pip_border`.
    pub primary: SlotRenderPlan,
    pub secondary: Option<SlotRenderPlan>,
    pub divider: Option<CanvasRect>,
    /// Outer border rectangle drawn around the PiP inset (1 px thick hollow frame).
    pub pip_border: Option<CanvasRect>,
}

/// Computes an aspect-preserving destination rect centered inside `pane`, strictly contained
/// within `pane` and handling arbitrary/odd source dimensions without overflow.
pub fn aspect_fit_rect(pane: CanvasRect, src_w: u32, src_h: u32) -> CanvasRect {
    if pane.is_empty() || src_w == 0 || src_h == 0 {
        return pane;
    }
    let lhs = u64::from(src_w) * u64::from(pane.height);
    let rhs = u64::from(pane.width) * u64::from(src_h);

    let (fit_w, fit_h) = if lhs >= rhs {
        // Width-constrained
        let h = ((u64::from(src_h) * u64::from(pane.width)) / u64::from(src_w)) as u32;
        (pane.width, h.clamp(1, pane.height))
    } else {
        // Height-constrained
        let w = ((u64::from(src_w) * u64::from(pane.height)) / u64::from(src_h)) as u32;
        (w.clamp(1, pane.width), pane.height)
    };

    let offset_x = (pane.width - fit_w) / 2;
    let offset_y = (pane.height - fit_h) / 2;
    CanvasRect::new(pane.x + offset_x, pane.y + offset_y, fit_w, fit_h)
}

/// Rounds `v` down to the nearest multiple of [`DUAL_CANVAS_ALIGN`] (minimum `16`).
#[inline]
const fn round_down_16(v: u32) -> u32 {
    let aligned = v & !(DUAL_CANVAS_ALIGN - 1);
    if aligned < DUAL_CANVAS_ALIGN {
        DUAL_CANVAS_ALIGN
    } else {
        aligned
    }
}

/// Rounds `v` up to the nearest multiple of [`DUAL_CANVAS_ALIGN`] (minimum `16`).
#[inline]
const fn round_up_16(v: u32) -> u32 {
    let aligned = v.saturating_add(DUAL_CANVAS_ALIGN - 1) & !(DUAL_CANVAS_ALIGN - 1);
    if aligned < DUAL_CANVAS_ALIGN {
        DUAL_CANVAS_ALIGN
    } else {
        aligned
    }
}

/// Computes tight-packed, 16-pixel-aligned Dual-App output canvas dimensions `(out_w, out_h)`
/// clamped to encoder-safe bounds (`<= 2560x2160`) and strictly within `target_base_w * target_base_h`.
///
/// Eliminates the 42–50% dead letterbox margins caused by forcing split layouts into a rigid 16:9 box:
/// - `SideBySide` (two 16:9 sources on 1080p preset): `2560x720` (`1279x720` per app).
/// - `TopBottom` (two 16:9 sources on 1080p preset): `1344x1520` / `1360x1520` (`>= 1344x756` per app).
/// - `FocusSide` (70/30 on 1080p preset): `2304x896` (tight-packed around Slot A's height).
/// - `PictureInPicture` / `SoloA` / `SoloB`: standard full target canvas rounded to multiples of 16.
pub fn compute_tight_dual_canvas_size(
    target_base_w: u32,
    target_base_h: u32,
    layout: DualShareLayout,
    focus_mode: DualShareFocusMode,
    swapped: bool,
    src_a_dims: Option<(u32, u32)>,
    src_b_dims: Option<(u32, u32)>,
) -> (u32, u32) {
    let base_w = target_base_w.max(DUAL_CANVAS_ALIGN);
    let base_h = target_base_h.max(DUAL_CANVAS_ALIGN);
    let pixel_budget = u64::from(base_w).saturating_mul(u64::from(base_h));

    if !matches!(focus_mode, DualShareFocusMode::Composite)
        || matches!(layout, DualShareLayout::PictureInPicture { .. })
    {
        return (
            round_down_16(base_w.min(DUAL_CANVAS_MAX_WIDTH)),
            round_down_16(base_h.min(DUAL_CANVAS_MAX_HEIGHT)),
        );
    }

    let default_dims = (16u32, 9u32);
    let (dims_p, dims_s) = if swapped {
        (
            src_b_dims.unwrap_or(default_dims),
            src_a_dims.unwrap_or(default_dims),
        )
    } else {
        (
            src_a_dims.unwrap_or(default_dims),
            src_b_dims.unwrap_or(default_dims),
        )
    };
    let ar_p = (f64::from(dims_p.0.max(1)) / f64::from(dims_p.1.max(1))).clamp(0.25, 4.0);
    let ar_s = (f64::from(dims_s.0.max(1)) / f64::from(dims_s.1.max(1))).clamp(0.25, 4.0);

    let target_ar = match layout {
        DualShareLayout::SideBySide => 2.0 * ar_p.max(ar_s).clamp(0.5, 2.5),
        DualShareLayout::TopBottom => ar_p.min(ar_s).clamp(0.4, 3.0) / 2.0,
        DualShareLayout::FocusSide => ar_p.clamp(0.4, 3.0) / 0.70,
        DualShareLayout::PictureInPicture { .. } => unreachable!(),
    };

    let ideal_w = (pixel_budget as f64 * target_ar).sqrt();
    let ideal_h = (pixel_budget as f64 / target_ar).sqrt();

    let (clamped_w, clamped_h) = if ideal_w > f64::from(DUAL_CANVAS_MAX_WIDTH) {
        let w = f64::from(DUAL_CANVAS_MAX_WIDTH);
        (w, (w / target_ar).min(f64::from(DUAL_CANVAS_MAX_HEIGHT)))
    } else if ideal_h > f64::from(DUAL_CANVAS_MAX_HEIGHT) {
        let h = f64::from(DUAL_CANVAS_MAX_HEIGHT);
        ((h * target_ar).min(f64::from(DUAL_CANVAS_MAX_WIDTH)), h)
    } else {
        (ideal_w, ideal_h)
    };

    let w_floor = round_down_16((clamped_w.floor() as u32).min(DUAL_CANVAS_MAX_WIDTH));
    let w_ceil = round_up_16((clamped_w.ceil() as u32).min(DUAL_CANVAS_MAX_WIDTH))
        .min(DUAL_CANVAS_MAX_WIDTH);
    let h_floor = round_down_16((clamped_h.floor() as u32).min(DUAL_CANVAS_MAX_HEIGHT));
    let h_ceil = round_up_16((clamped_h.ceil() as u32).min(DUAL_CANVAS_MAX_HEIGHT))
        .min(DUAL_CANVAS_MAX_HEIGHT);

    let candidates = [
        (w_floor, h_floor),
        (w_ceil, h_floor),
        (w_floor, h_ceil),
        (w_ceil, h_ceil),
    ];

    let mut best: Option<(u32, u32, u64, f64)> = None;
    for (cw, ch) in candidates {
        let area = u64::from(cw).saturating_mul(u64::from(ch));
        if area > pixel_budget {
            continue;
        }
        let ar_err = ((f64::from(cw) / f64::from(ch)) - target_ar).abs();
        let replace = match best {
            None => true,
            Some((_, _, best_area, best_err)) => {
                area > best_area || (area == best_area && ar_err < best_err)
            }
        };
        if replace {
            best = Some((cw, ch, area, ar_err));
        }
    }

    if let Some((cw, ch, _, _)) = best {
        return (cw, ch);
    }

    // Fallback for tiny test budgets where even floor*floor slightly exceeded budget.
    let mut cw = w_floor;
    let mut ch = h_floor;
    while u64::from(cw).saturating_mul(u64::from(ch)) > pixel_budget
        && (cw > DUAL_CANVAS_ALIGN || ch > DUAL_CANVAS_ALIGN)
    {
        if cw >= ch && cw > DUAL_CANVAS_ALIGN {
            cw -= DUAL_CANVAS_ALIGN;
        } else if ch > DUAL_CANVAS_ALIGN {
            ch -= DUAL_CANVAS_ALIGN;
        }
    }
    (cw, ch)
}

/// Computes exact, deterministic slot panes, aspect-fit destination rects, divider, and PiP border.
pub fn compute_dual_layout_plan(
    canvas_w: u32,
    canvas_h: u32,
    layout: DualShareLayout,
    focus_mode: DualShareFocusMode,
    swapped: bool,
    src_a_dims: Option<(u32, u32)>,
    src_b_dims: Option<(u32, u32)>,
) -> DualLayoutGeometry {
    let cw = canvas_w.max(2);
    let ch = canvas_h.max(2);
    let full_canvas = CanvasRect::new(0, 0, cw, ch);

    let dims_for = |slot: DualShareSlot| -> (u32, u32) {
        match slot {
            DualShareSlot::SlotA => src_a_dims.unwrap_or((cw, ch)),
            DualShareSlot::SlotB => src_b_dims.unwrap_or((cw, ch)),
        }
    };

    match focus_mode {
        DualShareFocusMode::SoloA => {
            let (sw, sh) = dims_for(DualShareSlot::SlotA);
            return DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: DualShareSlot::SlotA,
                    pane: full_canvas,
                    content: aspect_fit_rect(full_canvas, sw, sh),
                },
                secondary: None,
                divider: None,
                pip_border: None,
            };
        }
        DualShareFocusMode::SoloB => {
            let (sw, sh) = dims_for(DualShareSlot::SlotB);
            return DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: DualShareSlot::SlotB,
                    pane: full_canvas,
                    content: aspect_fit_rect(full_canvas, sw, sh),
                },
                secondary: None,
                divider: None,
                pip_border: None,
            };
        }
        DualShareFocusMode::Composite => {}
    }

    let (primary_slot, secondary_slot) = if swapped {
        (DualShareSlot::SlotB, DualShareSlot::SlotA)
    } else {
        (DualShareSlot::SlotA, DualShareSlot::SlotB)
    };
    let (pw, ph) = dims_for(primary_slot);
    let (sw, sh) = dims_for(secondary_slot);

    match layout {
        DualShareLayout::SideBySide => {
            let div_w = DUAL_SPLIT_DIVIDER_PX.min(cw.saturating_sub(2));
            let avail_w = cw.saturating_sub(div_w);
            let left_w = (avail_w / 2).max(1);
            let right_w = avail_w.saturating_sub(left_w).max(1);
            let left_pane = CanvasRect::new(0, 0, left_w, ch);
            let divider = CanvasRect::new(left_w, 0, div_w, ch);
            let right_pane = CanvasRect::new(left_w + div_w, 0, right_w, ch);
            DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: primary_slot,
                    pane: left_pane,
                    content: aspect_fit_rect(left_pane, pw, ph),
                },
                secondary: Some(SlotRenderPlan {
                    slot: secondary_slot,
                    pane: right_pane,
                    content: aspect_fit_rect(right_pane, sw, sh),
                }),
                divider: (div_w > 0).then_some(divider),
                pip_border: None,
            }
        }
        DualShareLayout::TopBottom => {
            let div_h = DUAL_SPLIT_DIVIDER_PX.min(ch.saturating_sub(2));
            let avail_h = ch.saturating_sub(div_h);
            let top_h = (avail_h / 2).max(1);
            let bot_h = avail_h.saturating_sub(top_h).max(1);
            let top_pane = CanvasRect::new(0, 0, cw, top_h);
            let divider = CanvasRect::new(0, top_h, cw, div_h);
            let bot_pane = CanvasRect::new(0, top_h + div_h, cw, bot_h);
            DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: primary_slot,
                    pane: top_pane,
                    content: aspect_fit_rect(top_pane, pw, ph),
                },
                secondary: Some(SlotRenderPlan {
                    slot: secondary_slot,
                    pane: bot_pane,
                    content: aspect_fit_rect(bot_pane, sw, sh),
                }),
                divider: (div_h > 0).then_some(divider),
                pip_border: None,
            }
        }
        DualShareLayout::FocusSide => {
            let div_w = DUAL_SPLIT_DIVIDER_PX.min(cw.saturating_sub(2));
            let avail_w = cw.saturating_sub(div_w);
            let primary_w = ((u64::from(avail_w) * 70) / 100).max(1) as u32;
            let primary_w = primary_w.min(avail_w.saturating_sub(1).max(1));
            let secondary_w = avail_w.saturating_sub(primary_w).max(1);
            let primary_pane = CanvasRect::new(0, 0, primary_w, ch);
            let divider = CanvasRect::new(primary_w, 0, div_w, ch);
            let secondary_pane = CanvasRect::new(primary_w + div_w, 0, secondary_w, ch);
            DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: primary_slot,
                    pane: primary_pane,
                    content: aspect_fit_rect(primary_pane, pw, ph),
                },
                secondary: Some(SlotRenderPlan {
                    slot: secondary_slot,
                    pane: secondary_pane,
                    content: aspect_fit_rect(secondary_pane, sw, sh),
                }),
                divider: (div_w > 0).then_some(divider),
                pip_border: None,
            }
        }
        DualShareLayout::PictureInPicture { corner, scale } => {
            let pct = scale.percentage();
            let border = DUAL_PIP_BORDER_PX;
            let margin = DUAL_PIP_MARGIN_PX.min(cw / 16).min(ch / 16);
            let max_pip_w = cw.saturating_sub(margin * 2 + border * 2).max(2);
            let max_pip_h = ch.saturating_sub(margin * 2 + border * 2).max(2);
            let box_w =
                ((u64::from(cw) * u64::from(pct)) / 100).clamp(2, u64::from(max_pip_w)) as u32;
            let box_h =
                ((u64::from(ch) * u64::from(pct)) / 100).clamp(2, u64::from(max_pip_h)) as u32;

            // Fit the PiP inset tightly to the secondary source's aspect ratio within (box_w, box_h)
            // so the 1 px monochrome border hugs the actual inset content cleanly without thick black bars.
            let fitted_size = aspect_fit_rect(CanvasRect::new(0, 0, box_w, box_h), sw, sh);
            let pip_w = fitted_size.width.max(2);
            let pip_h = fitted_size.height.max(2);
            let outer_w = pip_w.saturating_add(border * 2).min(cw);
            let outer_h = pip_h.saturating_add(border * 2).min(ch);

            let outer_x = match corner {
                PipCorner::TopLeft | PipCorner::BottomLeft => {
                    margin.min(cw.saturating_sub(outer_w))
                }
                PipCorner::TopRight | PipCorner::BottomRight => {
                    cw.saturating_sub(outer_w.saturating_add(margin))
                }
            };
            let outer_y = match corner {
                PipCorner::TopLeft | PipCorner::TopRight => margin.min(ch.saturating_sub(outer_h)),
                PipCorner::BottomLeft | PipCorner::BottomRight => {
                    ch.saturating_sub(outer_h.saturating_add(margin))
                }
            };

            let pip_border = CanvasRect::new(outer_x, outer_y, outer_w, outer_h);
            let pip_inner = CanvasRect::new(
                outer_x.saturating_add(border),
                outer_y.saturating_add(border),
                outer_w.saturating_sub(border * 2).max(1),
                outer_h.saturating_sub(border * 2).max(1),
            );

            DualLayoutGeometry {
                canvas_width: cw,
                canvas_height: ch,
                primary: SlotRenderPlan {
                    slot: primary_slot,
                    pane: full_canvas,
                    content: aspect_fit_rect(full_canvas, pw, ph),
                },
                secondary: Some(SlotRenderPlan {
                    slot: secondary_slot,
                    pane: pip_inner,
                    content: pip_inner,
                }),
                divider: None,
                pip_border: Some(pip_border),
            }
        }
    }
}

/// Reusable bounded output buffer pool for [`DualFrameCompositor`].
struct CompositorOutputPool {
    buffers: Arc<Mutex<Vec<Vec<u8>>>>,
    recycler: FrameBufferRecycler,
}

impl CompositorOutputPool {
    fn new() -> Self {
        let buffers = Arc::new(Mutex::new(Vec::with_capacity(COMPOSITOR_OUTPUT_POOL_CAP)));
        let pool_ref = Arc::clone(&buffers);
        let recycler = FrameBufferRecycler::new(move |mut buf: Vec<u8>| {
            if buf.capacity() == 0 {
                return;
            }
            buf.clear();
            let mut guard = pool_ref.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < COMPOSITOR_OUTPUT_POOL_CAP {
                guard.push(buf);
            }
        });
        Self { buffers, recycler }
    }

    /// Takes a buffer from the pool or allocates one if empty, resizing to `required_len`.
    /// Returns `(buffer, recycler, allocated_new)` where `allocated_new` is `true` only when a
    /// heap allocation/reallocation occurred.
    fn take_sized(&self, required_len: usize) -> (Vec<u8>, FrameBufferRecycler, bool) {
        let mut allocated = false;
        let mut buf = self
            .buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_else(|| {
                allocated = true;
                Vec::with_capacity(required_len)
            });
        if buf.capacity() < required_len {
            allocated = true;
            buf.reserve_exact(required_len - buf.capacity());
        }
        buf.resize(required_len, 0);
        (buf, self.recycler.clone(), allocated)
    }

    fn prewarm(&self, count: usize, byte_len: usize) {
        let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let cap = count.min(COMPOSITOR_OUTPUT_POOL_CAP);
        while guard.len() < cap {
            guard.push(Vec::with_capacity(byte_len));
        }
    }

    #[cfg(test)]
    fn pooled_len(&self) -> usize {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

struct SlotFrameState {
    latest: Option<RawVideoFrame>,
    disconnected: bool,
}

impl SlotFrameState {
    fn new(_now: Instant) -> Self {
        Self {
            latest: None,
            disconnected: false,
        }
    }

    fn update_frame(&mut self, frame: RawVideoFrame, _now: Instant) {
        self.latest = Some(frame);
        self.disconnected = false;
    }

    fn reset_for_replacement(&mut self, _now: Instant) {
        self.latest = None;
        self.disconnected = false;
    }

    fn status(&self, _now: Instant) -> DualShareSlotStatus {
        if self.disconnected {
            DualShareSlotStatus::PausedMinimized
        } else if self.latest.is_some() {
            DualShareSlotStatus::Active
        } else {
            DualShareSlotStatus::Waiting
        }
    }

    #[inline]
    fn dims(&self) -> Option<(u32, u32)> {
        self.latest.as_ref().map(|f| (f.width(), f.height()))
    }
}

/// Fixed-point 1D bilinear interpolation tap (`w1` in `0..=256`, `w0 = 256 - w1`).
#[derive(Debug, Default, Clone, Copy)]
struct BilinearTap {
    i0: u32,
    i1: u32,
    w1: u16,
}

/// Source pixel span `[start, end)` averaged for `> 2x` area-box downscaling.
#[derive(Debug, Default, Clone, Copy)]
struct BoxSpan {
    start: u32,
    end: u32,
}

/// Pre-allocated reusable scaling scratch buffers (zero per-frame heap allocations at 60 Hz).
struct ScalerScratch {
    x_taps: Vec<BilinearTap>,
    uv_x_taps: Vec<BilinearTap>,
    x_spans: Vec<BoxSpan>,
    row_accum: Vec<[u32; 3]>,
}

impl ScalerScratch {
    fn new(max_width: usize) -> Self {
        let cap = max_width.max(2);
        Self {
            x_taps: vec![BilinearTap::default(); cap],
            uv_x_taps: vec![BilinearTap::default(); cap],
            x_spans: vec![BoxSpan::default(); cap],
            row_accum: vec![[0u32; 3]; cap],
        }
    }

    fn ensure_len(&mut self, len: usize) {
        if self.x_taps.len() < len {
            self.x_taps.resize(len, BilinearTap::default());
        }
        if self.uv_x_taps.len() < len {
            self.uv_x_taps.resize(len, BilinearTap::default());
        }
        if self.x_spans.len() < len {
            self.x_spans.resize(len, BoxSpan::default());
        }
        if self.row_accum.len() < len {
            self.row_accum.resize(len, [0u32; 3]);
        }
    }
}

/// Pre-allocated, zero-allocation steady-state Dual-App video frame compositor.
///
/// Accepts mixed `BGRA`, `NV12`, and `I420` source frames in Slot A and Slot B and emits
/// tightly packed `BGRA` or `I420` [`RawVideoFrame`]s backed by recycled pool buffers.
pub struct DualFrameCompositor {
    canvas_width: u32,
    canvas_height: u32,
    output_format: PixelFormat,
    slot_a: SlotFrameState,
    slot_b: SlotFrameState,
    /// Pre-allocated output buffer pool (recycled via `FrameBufferRecycler`).
    output_pool: CompositorOutputPool,
    /// Pre-allocated scratch BGRA canvas used only when `output_format == PixelFormat::I420`.
    scratch_bgra: Vec<u8>,
    /// Pre-allocated bilinear / area-box LUTs & row accumulator reused across every blit.
    scaler: ScalerScratch,
    /// Cumulative number of heap allocations performed during `compose_frame` (for diagnostics/tests).
    steady_state_allocations: u64,
}

impl DualFrameCompositor {
    /// Creates a new compositor pre-allocated for `canvas_width x canvas_height` in `output_format`
    /// (`PixelFormat::Bgra` or `PixelFormat::I420`).
    pub fn new(canvas_width: u32, canvas_height: u32, output_format: PixelFormat) -> Self {
        let now = Instant::now();
        Self::new_at(canvas_width, canvas_height, output_format, now)
    }

    /// Creates a new compositor with an explicit starting clock (for deterministic unit tests).
    pub fn new_at(
        canvas_width: u32,
        canvas_height: u32,
        output_format: PixelFormat,
        now: Instant,
    ) -> Self {
        let fmt = match output_format {
            PixelFormat::I420 => PixelFormat::I420,
            // Default to tightly packed BGRA (NV12 callers use BGRA -> libyuv SIMD in encoder).
            PixelFormat::Bgra | PixelFormat::Nv12 => PixelFormat::Bgra,
        };
        let cw = round_even_min2(canvas_width);
        let ch = round_even_min2(canvas_height);
        let output_bytes = required_output_bytes(fmt, cw, ch);
        let output_pool = CompositorOutputPool::new();
        output_pool.prewarm(COMPOSITOR_OUTPUT_POOL_CAP, output_bytes);
        let scratch_bgra = if fmt == PixelFormat::I420 {
            vec![0u8; (cw as usize) * (ch as usize) * 4]
        } else {
            Vec::new()
        };
        let scaler = ScalerScratch::new(cw as usize);
        Self {
            canvas_width: cw,
            canvas_height: ch,
            output_format: fmt,
            slot_a: SlotFrameState::new(now),
            slot_b: SlotFrameState::new(now),
            output_pool,
            scratch_bgra,
            scaler,
            steady_state_allocations: 0,
        }
    }

    #[inline]
    pub const fn canvas_size(&self) -> (u32, u32) {
        (self.canvas_width, self.canvas_height)
    }

    #[inline]
    pub const fn output_format(&self) -> PixelFormat {
        self.output_format
    }

    #[inline]
    pub const fn steady_state_allocations(&self) -> u64 {
        self.steady_state_allocations
    }

    /// Resizes the compositor canvas only when `(width, height)` actually changed.
    pub fn resize(&mut self, width: u32, height: u32) {
        let cw = round_even_min2(width);
        let ch = round_even_min2(height);
        if cw == self.canvas_width && ch == self.canvas_height {
            return;
        }
        self.canvas_width = cw;
        self.canvas_height = ch;
        let output_bytes = required_output_bytes(self.output_format, cw, ch);
        // Drop undersized cached buffers and prewarm exact target capacity.
        if let Ok(mut guard) = self.output_pool.buffers.lock() {
            guard.clear();
        }
        self.output_pool
            .prewarm(COMPOSITOR_OUTPUT_POOL_CAP, output_bytes);
        if self.output_format == PixelFormat::I420 {
            let needed = (cw as usize) * (ch as usize) * 4;
            if self.scratch_bgra.capacity() < needed {
                self.scratch_bgra
                    .reserve_exact(needed - self.scratch_bgra.capacity());
            }
            self.scratch_bgra.resize(needed, 0);
        }
        self.scaler.ensure_len(cw as usize);
    }

    /// Ingests the latest captured frame for `slot` at timestamp `now`.
    pub fn update_slot_frame(&mut self, slot: DualShareSlot, frame: RawVideoFrame, now: Instant) {
        match slot {
            DualShareSlot::SlotA => self.slot_a.update_frame(frame, now),
            DualShareSlot::SlotB => self.slot_b.update_frame(frame, now),
        }
    }

    /// Marks `slot` as disconnected (e.g. window closed or portal `Session.Closed`) without
    /// affecting the other slot.
    pub fn mark_slot_disconnected(&mut self, slot: DualShareSlot) {
        match slot {
            DualShareSlot::SlotA => self.slot_a.disconnected = true,
            DualShareSlot::SlotB => self.slot_b.disconnected = true,
        }
    }

    /// Resets `slot` state when the user replaces that slot live mid-stream.
    pub fn reset_slot(&mut self, slot: DualShareSlot, now: Instant) {
        match slot {
            DualShareSlot::SlotA => self.slot_a.reset_for_replacement(now),
            DualShareSlot::SlotB => self.slot_b.reset_for_replacement(now),
        }
    }

    /// Evaluates current per-slot health (`Active`, `Waiting`, `PausedMinimized`) at `now`.
    pub fn slot_statuses(&self, now: Instant) -> (DualShareSlotStatus, DualShareSlotStatus) {
        (self.slot_a.status(now), self.slot_b.status(now))
    }

    /// Composites the latest Slot A and Slot B frames onto a recycled output [`RawVideoFrame`].
    ///
    /// Returns `(frame, (status_a, status_b))`. Performs zero heap allocations once buffers are
    /// warmed and returned via `FrameBufferRecycler`.
    pub fn compose_frame(
        &mut self,
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
        now: Instant,
        timestamp_us: u64,
    ) -> (RawVideoFrame, (DualShareSlotStatus, DualShareSlotStatus)) {
        let statuses = self.slot_statuses(now);
        let geom = compute_dual_layout_plan(
            self.canvas_width,
            self.canvas_height,
            layout,
            focus_mode,
            swapped,
            self.slot_a.dims(),
            self.slot_b.dims(),
        );

        let cw = self.canvas_width;
        let ch = self.canvas_height;
        let output_bytes = required_output_bytes(self.output_format, cw, ch);
        let (mut out_buf, recycler, allocated) = self.output_pool.take_sized(output_bytes);
        if allocated {
            self.steady_state_allocations = self.steady_state_allocations.saturating_add(1);
        }

        match self.output_format {
            PixelFormat::Bgra | PixelFormat::Nv12 => {
                self.render_into_bgra_canvas(&mut out_buf, cw, ch, &geom, statuses);
                let frame = RawVideoFrame::new_with_recycler(
                    PixelFormat::Bgra,
                    cw,
                    ch,
                    [cw * 4, 0, 0],
                    out_buf,
                    timestamp_us,
                    Some(recycler),
                )
                .expect("compositor BGRA canvas dimensions and buffer size are pre-validated");
                (frame, statuses)
            }
            PixelFormat::I420 => {
                let needed = (cw as usize) * (ch as usize) * 4;
                if self.scratch_bgra.len() != needed {
                    self.scratch_bgra.resize(needed, 0);
                }
                // Temporarily swap scratch_bgra out to avoid aliasing `&mut self` with `&mut self.scratch_bgra`.
                let mut scratch = std::mem::take(&mut self.scratch_bgra);
                self.render_into_bgra_canvas(&mut scratch, cw, ch, &geom, statuses);
                bgra_to_i420_into(&scratch, cw, ch, &mut out_buf);
                self.scratch_bgra = scratch;

                let frame = RawVideoFrame::new_with_recycler(
                    PixelFormat::I420,
                    cw,
                    ch,
                    [cw, cw / 2, cw / 2],
                    out_buf,
                    timestamp_us,
                    Some(recycler),
                )
                .expect("compositor I420 canvas dimensions and buffer size are pre-validated");
                (frame, statuses)
            }
        }
    }

    fn render_into_bgra_canvas(
        &mut self,
        canvas: &mut [u8],
        cw: u32,
        ch: u32,
        geom: &DualLayoutGeometry,
        statuses: (DualShareSlotStatus, DualShareSlotStatus),
    ) {
        fill_rect_bgra(canvas, cw, ch, CanvasRect::new(0, 0, cw, ch), BG_VOID_BGRA);

        self.render_slot_into_canvas(canvas, cw, ch, geom.primary, statuses);

        if let Some(divider) = geom.divider {
            fill_rect_bgra(canvas, cw, ch, divider, DIVIDER_BGRA);
        }

        if let Some(secondary) = geom.secondary {
            if let Some(border) = geom.pip_border {
                // Fill PiP backdrop cleanly before blitting inset + crisp 1 px monochrome frame.
                fill_rect_bgra(canvas, cw, ch, border, BG_VOID_BGRA);
            }
            self.render_slot_into_canvas(canvas, cw, ch, secondary, statuses);
            if let Some(border) = geom.pip_border {
                stroke_rect_1px_bgra(canvas, cw, ch, border, PIP_BORDER_BGRA);
            }
        }
    }

    fn render_slot_into_canvas(
        &mut self,
        canvas: &mut [u8],
        cw: u32,
        ch: u32,
        plan: SlotRenderPlan,
        statuses: (DualShareSlotStatus, DualShareSlotStatus),
    ) {
        let (frame_opt, status, slot_tag) = match plan.slot {
            DualShareSlot::SlotA => (self.slot_a.latest.as_ref(), statuses.0, "APP A"),
            DualShareSlot::SlotB => (self.slot_b.latest.as_ref(), statuses.1, "APP B"),
        };

        let dim_monochrome = status == DualShareSlotStatus::PausedMinimized;
        if let Some(src) = frame_opt {
            blit_scaled_frame_to_bgra(
                src,
                canvas,
                cw,
                ch,
                plan.content,
                dim_monochrome,
                &mut self.scaler,
            );
        }

        match status {
            DualShareSlotStatus::Active => {}
            DualShareSlotStatus::PausedMinimized => {
                draw_diagonal_hatch(canvas, cw, ch, plan.pane, HATCH_BGRA);
                let label = if plan.slot == DualShareSlot::SlotA {
                    "APP A - STREAM ENDED - PAUSED"
                } else {
                    "APP B - STREAM ENDED - PAUSED"
                };
                draw_centered_banner(canvas, cw, ch, plan.pane, label);
            }
            DualShareSlotStatus::Waiting => {
                let label = if slot_tag == "APP A" {
                    "APP A - WAITING FOR FRAMES"
                } else {
                    "APP B - WAITING FOR FRAMES"
                };
                draw_centered_banner(canvas, cw, ch, plan.pane, label);
            }
        }
    }
}

/// Lock-free / non-blocking control plane shared between `RtcActor` / `capture_host` and the
/// dedicated `ratrix-dual-comp` compositor thread.
pub struct DualCompositorControl {
    stop_flag: AtomicBool,
    layout_packed: AtomicU32,
    focus_mode: AtomicU8,
    swapped: AtomicBool,
    target_width: AtomicU32,
    target_height: AtomicU32,
    target_fps: AtomicU32,
    slot_a_status: AtomicU8,
    slot_b_status: AtomicU8,
    pending_slot_a: Mutex<Option<FrameReceiver<RawVideoFrame>>>,
    pending_slot_b: Mutex<Option<FrameReceiver<RawVideoFrame>>>,
    /// Monotonic counter bumped whenever any control parameter changes.
    revision: AtomicU64,
}

impl DualCompositorControl {
    pub fn new(
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
        target_width: u32,
        target_height: u32,
        target_fps: u32,
    ) -> Self {
        Self {
            stop_flag: AtomicBool::new(false),
            layout_packed: AtomicU32::new(layout.pack_u32()),
            focus_mode: AtomicU8::new(focus_mode.to_u8()),
            swapped: AtomicBool::new(swapped),
            target_width: AtomicU32::new(round_even_min2(target_width)),
            target_height: AtomicU32::new(round_even_min2(target_height)),
            target_fps: AtomicU32::new(target_fps.clamp(1, 240)),
            slot_a_status: AtomicU8::new(DualShareSlotStatus::Waiting.to_u8()),
            slot_b_status: AtomicU8::new(DualShareSlotStatus::Waiting.to_u8()),
            pending_slot_a: Mutex::new(None),
            pending_slot_b: Mutex::new(None),
            revision: AtomicU64::new(0),
        }
    }

    pub fn update_layout_state(
        &self,
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
    ) {
        self.layout_packed
            .store(layout.pack_u32(), Ordering::Release);
        self.focus_mode.store(focus_mode.to_u8(), Ordering::Release);
        self.swapped.store(swapped, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    pub fn update_output_params(&self, width: u32, height: u32, fps: u32) {
        self.target_width
            .store(round_even_min2(width), Ordering::Release);
        self.target_height
            .store(round_even_min2(height), Ordering::Release);
        self.target_fps.store(fps.clamp(1, 240), Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    /// Hot-swaps the video receiver for `slot` without stopping the compositor or the other slot.
    pub fn replace_slot_receiver(&self, slot: DualShareSlot, rx: FrameReceiver<RawVideoFrame>) {
        let target = match slot {
            DualShareSlot::SlotA => &self.pending_slot_a,
            DualShareSlot::SlotB => &self.pending_slot_b,
        };
        *target.lock().unwrap_or_else(|e| e.into_inner()) = Some(rx);
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    pub fn layout(&self) -> DualShareLayout {
        DualShareLayout::unpack_u32(self.layout_packed.load(Ordering::Acquire))
    }

    #[inline]
    pub fn focus_mode(&self) -> DualShareFocusMode {
        DualShareFocusMode::from_u8(self.focus_mode.load(Ordering::Acquire))
    }

    #[inline]
    pub fn swapped(&self) -> bool {
        self.swapped.load(Ordering::Acquire)
    }

    #[inline]
    pub fn target_size(&self) -> (u32, u32) {
        (
            self.target_width.load(Ordering::Acquire),
            self.target_height.load(Ordering::Acquire),
        )
    }

    #[inline]
    pub fn target_fps(&self) -> u32 {
        self.target_fps.load(Ordering::Acquire).clamp(1, 240)
    }

    #[inline]
    pub fn slot_statuses(&self) -> (DualShareSlotStatus, DualShareSlotStatus) {
        (
            DualShareSlotStatus::from_u8(self.slot_a_status.load(Ordering::Acquire)),
            DualShareSlotStatus::from_u8(self.slot_b_status.load(Ordering::Acquire)),
        )
    }

    #[inline]
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

/// Active dedicated-thread compositor session (`ratrix-dual-comp`) started ONLY when Dual-App
/// mode is enabled.
pub struct DualCompositorSession {
    control: Arc<DualCompositorControl>,
    join_handle: Option<JoinHandle<()>>,
}

/// Returned streams + handles from [`DualCompositorSession::start`].
pub struct StartedDualCompositor {
    pub session: DualCompositorSession,
    pub control: Arc<DualCompositorControl>,
    pub output_frames: FrameReceiver<RawVideoFrame>,
    pub slot_status_rx: flume::Receiver<(DualShareSlotStatus, DualShareSlotStatus)>,
}

impl DualCompositorSession {
    /// Spawns the single `ratrix-dual-comp` pacing/compositing thread.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        slot_a_rx: FrameReceiver<RawVideoFrame>,
        slot_b_rx: FrameReceiver<RawVideoFrame>,
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
        target_width: u32,
        target_height: u32,
        target_fps: u32,
        output_queue_capacity: usize,
    ) -> Result<StartedDualCompositor, std::io::Error> {
        let control = Arc::new(DualCompositorControl::new(
            layout,
            focus_mode,
            swapped,
            target_width,
            target_height,
            target_fps,
        ));
        let (out_tx, out_rx) = frame_channel::<RawVideoFrame>(output_queue_capacity.max(1));
        let (status_tx, status_rx) = flume::bounded(16);

        let ctrl_thread = Arc::clone(&control);
        let join_handle = thread::Builder::new()
            .name("ratrix-dual-comp".to_owned())
            .spawn(move || {
                run_compositor_loop(slot_a_rx, slot_b_rx, out_tx, status_tx, ctrl_thread);
            })?;

        Ok(StartedDualCompositor {
            session: Self {
                control: Arc::clone(&control),
                join_handle: Some(join_handle),
            },
            control,
            output_frames: out_rx,
            slot_status_rx: status_rx,
        })
    }

    #[inline]
    pub fn control(&self) -> &Arc<DualCompositorControl> {
        &self.control
    }

    /// Signals stop and awaits thread teardown off the Tokio executor via `spawn_blocking`.
    pub async fn stop_async(&mut self) {
        self.control.signal_stop();
        if let Some(handle) = self.join_handle.take() {
            let _ = tokio::time::timeout(
                COMPOSITOR_JOIN_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                }),
            )
            .await;
        }
    }
}

impl Drop for DualCompositorSession {
    fn drop(&mut self) {
        self.control.signal_stop();
        if let Some(handle) = self.join_handle.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

fn run_compositor_loop(
    mut slot_a_rx: FrameReceiver<RawVideoFrame>,
    mut slot_b_rx: FrameReceiver<RawVideoFrame>,
    out_tx: FrameSender<RawVideoFrame>,
    status_tx: flume::Sender<(DualShareSlotStatus, DualShareSlotStatus)>,
    control: Arc<DualCompositorControl>,
) {
    let (init_base_w, init_base_h) = control.target_size();
    let (init_w, init_h) = compute_tight_dual_canvas_size(
        init_base_w,
        init_base_h,
        control.layout(),
        control.focus_mode(),
        control.swapped(),
        None,
        None,
    );
    let mut compositor = DualFrameCompositor::new(init_w, init_h, PixelFormat::Bgra);
    let mut last_emitted_statuses = (DualShareSlotStatus::Waiting, DualShareSlotStatus::Waiting);
    let mut slot_a_open = true;
    let mut slot_b_open = true;
    let mut next_deadline = Instant::now();

    while !control.stop_flag.load(Ordering::Acquire) && !out_tx.is_closed() {
        let now = Instant::now();

        // 1. Apply any live slot receiver hot-swaps (`ReplaceDualShareSlot`).
        if let Some(new_a) = control
            .pending_slot_a
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            slot_a_rx = new_a;
            slot_a_open = true;
            compositor.reset_slot(DualShareSlot::SlotA, now);
        }
        if let Some(new_b) = control
            .pending_slot_b
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            slot_b_rx = new_b;
            slot_b_open = true;
            compositor.reset_slot(DualShareSlot::SlotB, now);
        }

        // 2. Drain both capture receivers non-blockingly so neither slot can ever stall the other.
        if slot_a_open {
            match drain_latest(&slot_a_rx) {
                DrainResult::Frame(f) => compositor.update_slot_frame(DualShareSlot::SlotA, f, now),
                DrainResult::Empty => {}
                DrainResult::Disconnected => {
                    slot_a_open = false;
                    compositor.mark_slot_disconnected(DualShareSlot::SlotA);
                }
            }
        }
        if slot_b_open {
            match drain_latest(&slot_b_rx) {
                DrainResult::Frame(f) => compositor.update_slot_frame(DualShareSlot::SlotB, f, now),
                DrainResult::Empty => {}
                DrainResult::Disconnected => {
                    slot_b_open = false;
                    compositor.mark_slot_disconnected(DualShareSlot::SlotB);
                }
            }
        }

        // If BOTH underlying OS capture sessions closed externally, terminate cleanly so
        // RtcActor detects channel closure and runs StopScreenshare teardown.
        if !slot_a_open && !slot_b_open {
            tracing::info!("Both dual-app capture slots closed; exiting ratrix-dual-comp thread");
            break;
        }

        // 3. Apply live tight-packed canvas size / layout / focus / swap updates.
        let (base_w, base_h) = control.target_size();
        let layout = control.layout();
        let focus_mode = control.focus_mode();
        let swapped = control.swapped();
        let (tw, th) = compute_tight_dual_canvas_size(
            base_w,
            base_h,
            layout,
            focus_mode,
            swapped,
            compositor.slot_a.dims(),
            compositor.slot_b.dims(),
        );
        compositor.resize(tw, th);

        // 4. Composite frame & push into outgoing encode pipeline.
        let (frame, statuses) =
            compositor.compose_frame(layout, focus_mode, swapped, now, now_us());
        if statuses != last_emitted_statuses {
            last_emitted_statuses = statuses;
            control
                .slot_a_status
                .store(statuses.0.to_u8(), Ordering::Release);
            control
                .slot_b_status
                .store(statuses.1.to_u8(), Ordering::Release);
            let _ = status_tx.try_send(statuses);
        }

        if out_tx.send_drop_oldest(frame).is_err() {
            break;
        }

        // 5. Fixed-interval deadline pacing at target FPS (zero busy-wait).
        let fps = control.target_fps();
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
        next_deadline += interval;
        let after = Instant::now();
        if next_deadline < after {
            // Fell behind (e.g. OS sleep/resize); resync deadline without burst catch-up.
            next_deadline = after + interval;
        }
        let sleep_dur = next_deadline.saturating_duration_since(after);
        if !sleep_dur.is_zero() {
            // Sleep in small slices only if long, so StopScreenshare wakes rapidly (<= 16 ms at 60 fps).
            let capped = sleep_dur.min(Duration::from_millis(25));
            thread::sleep(capped);
        }
    }
}

enum DrainResult {
    Frame(RawVideoFrame),
    Empty,
    Disconnected,
}

fn drain_latest(rx: &FrameReceiver<RawVideoFrame>) -> DrainResult {
    let mut latest = None;
    loop {
        match rx.try_recv() {
            Ok(f) => latest = Some(f),
            Err(TryRecvError::Empty) => {
                return match latest {
                    Some(f) => DrainResult::Frame(f),
                    None => DrainResult::Empty,
                };
            }
            Err(TryRecvError::Disconnected) => {
                return match latest {
                    Some(f) => DrainResult::Frame(f),
                    None => DrainResult::Disconnected,
                };
            }
        }
    }
}

#[inline]
const fn round_even_min2(v: u32) -> u32 {
    let even = v & !1;
    if even < 2 {
        2
    } else {
        even
    }
}

#[inline]
fn required_output_bytes(format: PixelFormat, width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    match format {
        PixelFormat::Bgra => w * h * 4,
        PixelFormat::I420 | PixelFormat::Nv12 => w * h + (w / 2) * (h / 2) * 2,
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn fill_rect_bgra(canvas: &mut [u8], cw: u32, ch: u32, rect: CanvasRect, color: [u8; 4]) {
    let x0 = rect.x.min(cw) as usize;
    let y0 = rect.y.min(ch) as usize;
    let x1 = rect.right().min(cw) as usize;
    let y1 = rect.bottom().min(ch) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = (cw as usize) * 4;
    for y in y0..y1 {
        let row = &mut canvas[y * stride + x0 * 4..y * stride + x1 * 4];
        for px in row.as_chunks_mut::<4>().0 {
            *px = color;
        }
    }
}

fn stroke_rect_1px_bgra(canvas: &mut [u8], cw: u32, ch: u32, rect: CanvasRect, color: [u8; 4]) {
    if rect.is_empty() {
        return;
    }
    // Top & bottom edges
    fill_rect_bgra(
        canvas,
        cw,
        ch,
        CanvasRect::new(rect.x, rect.y, rect.width, 1),
        color,
    );
    if rect.height > 1 {
        fill_rect_bgra(
            canvas,
            cw,
            ch,
            CanvasRect::new(rect.x, rect.bottom() - 1, rect.width, 1),
            color,
        );
    }
    // Left & right edges
    fill_rect_bgra(
        canvas,
        cw,
        ch,
        CanvasRect::new(rect.x, rect.y, 1, rect.height),
        color,
    );
    if rect.width > 1 {
        fill_rect_bgra(
            canvas,
            cw,
            ch,
            CanvasRect::new(rect.right() - 1, rect.y, 1, rect.height),
            color,
        );
    }
}

fn draw_diagonal_hatch(canvas: &mut [u8], cw: u32, ch: u32, rect: CanvasRect, color: [u8; 4]) {
    let x0 = rect.x.min(cw) as usize;
    let y0 = rect.y.min(ch) as usize;
    let x1 = rect.right().min(cw) as usize;
    let y1 = rect.bottom().min(ch) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = (cw as usize) * 4;
    for y in y0..y1 {
        let row_start = y * stride;
        let rem = y & 15;
        let mut x = x0 + ((16 - ((x0 + rem) & 15)) & 15);
        while x < x1 {
            let off = row_start + x * 4;
            canvas[off..off + 4].copy_from_slice(&color);
            x += 16;
        }
    }
}

/// Computes one fixed-point centered bilinear tap (`w1` in `0..=256`) mapping destination
/// index `dst_idx` in `0..dst_len` to source range `0..src_len`.
///
/// At an exact `2x` downscale, produces exact 50/50 weights (`w1 == 128`) on adjacent pixel pairs,
/// yielding exact 2x2 area-box averaging in 2D.
#[inline]
fn compute_bilinear_tap(dst_idx: usize, src_len: usize, dst_len: usize) -> BilinearTap {
    if src_len <= 1 || dst_len == 0 {
        return BilinearTap {
            i0: 0,
            i1: 0,
            w1: 0,
        };
    }
    let src_i = src_len as i64;
    let dst_i = dst_len as i64;
    // Pixel-center mapping: pos = ((dst_idx + 0.5) * src_len / dst_len) - 0.5
    let num = (2 * (dst_idx as i64) + 1) * src_i - dst_i;
    if num <= 0 {
        return BilinearTap {
            i0: 0,
            i1: 0,
            w1: 0,
        };
    }
    let max_fixed = ((src_len - 1) as i64) << 8;
    let fixed_q8 = (num * 128 + dst_i / 2) / dst_i;
    if fixed_q8 >= max_fixed {
        let last = (src_len - 1) as u32;
        return BilinearTap {
            i0: last,
            i1: last,
            w1: 0,
        };
    }
    let i0 = (fixed_q8 >> 8) as u32;
    let i1 = (i0 + 1).min((src_len - 1) as u32);
    let w1 = (fixed_q8 & 0xFF) as u16;
    BilinearTap { i0, i1, w1 }
}

fn fill_bilinear_taps(taps: &mut [BilinearTap], src_len: usize, dst_len: usize) {
    for (dx, slot) in taps.iter_mut().enumerate().take(dst_len) {
        *slot = compute_bilinear_tap(dx, src_len, dst_len);
    }
}

fn fill_box_spans(spans: &mut [BoxSpan], src_len: usize, dst_len: usize) {
    if src_len == 0 || dst_len == 0 {
        return;
    }
    for (dx, slot) in spans.iter_mut().enumerate().take(dst_len) {
        let start = ((dx * src_len) / dst_len).min(src_len - 1);
        let end = (((dx + 1) * src_len) / dst_len).max(start + 1).min(src_len);
        *slot = BoxSpan {
            start: start as u32,
            end: end as u32,
        };
    }
}

#[inline]
fn bilinear_u8(p00: u8, p01: u8, p10: u8, p11: u8, wx1: u32, wy1: u32) -> u8 {
    let wx0 = 256 - wx1;
    let wy0 = 256 - wy1;
    let top = u32::from(p00) * wx0 + u32::from(p01) * wx1;
    let bot = u32::from(p10) * wx0 + u32::from(p11) * wx1;
    ((top * wy0 + bot * wy1 + 32_768) >> 16) as u8
}

/// Blits `src` (`BGRA`, `NV12`, or `I420`) scaled into `dst_rect` on the tightly packed BGRA canvas
/// using pre-allocated fixed-point bilinear (`<= 2x` scale) and area-box (`> 2x` downscale)
/// filters with zero per-frame heap allocations.
fn blit_scaled_frame_to_bgra(
    src: &RawVideoFrame,
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    dst_rect: CanvasRect,
    dim_monochrome: bool,
    scaler: &mut ScalerScratch,
) {
    let x0 = dst_rect.x.min(cw) as usize;
    let y0 = dst_rect.y.min(ch) as usize;
    let x1 = dst_rect.right().min(cw) as usize;
    let y1 = dst_rect.bottom().min(ch) as usize;
    let dst_w = x1.saturating_sub(x0);
    let dst_h = y1.saturating_sub(y0);
    if dst_w == 0 || dst_h == 0 || src.width() == 0 || src.height() == 0 {
        return;
    }
    let lut_len = dst_w.min(scaler.x_taps.len());
    let src_w = src.width() as usize;
    let src_h = src.height() as usize;
    let use_area_box = src_w > dst_w.saturating_mul(2) || src_h > dst_h.saturating_mul(2);

    if use_area_box {
        fill_box_spans(&mut scaler.x_spans[..lut_len], src_w, dst_w);
    } else {
        fill_bilinear_taps(&mut scaler.x_taps[..lut_len], src_w, dst_w);
    }

    let dst_stride = (cw as usize) * 4;

    match src.format() {
        PixelFormat::Bgra => {
            let Some(plane) = src.plane(0) else { return };
            let src_stride = src.stride(0) as usize;
            if src_w == lut_len && src_h == dst_h && !dim_monochrome {
                for dy in 0..dst_h {
                    let src_row = &plane[dy * src_stride..dy * src_stride + lut_len * 4];
                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    dst_row.copy_from_slice(src_row);
                }
                return;
            }

            if use_area_box {
                let x_spans = &scaler.x_spans[..lut_len];
                let row_accum = &mut scaler.row_accum[..lut_len];
                for dy in 0..dst_h {
                    let sy_start = ((dy * src_h) / dst_h).min(src_h - 1);
                    let sy_end = (((dy + 1) * src_h) / dst_h).max(sy_start + 1).min(src_h);
                    let row_count = (sy_end - sy_start) as u32;
                    for acc in row_accum.iter_mut() {
                        *acc = [0, 0, 0];
                    }
                    for sy in sy_start..sy_end {
                        let src_row = &plane[sy * src_stride..sy * src_stride + src_w * 4];
                        for (dx, span) in x_spans.iter().enumerate() {
                            let mut sb = 0u32;
                            let mut sg = 0u32;
                            let mut sr = 0u32;
                            for sx in (span.start as usize)..(span.end as usize) {
                                let off = sx * 4;
                                sb += u32::from(src_row[off]);
                                sg += u32::from(src_row[off + 1]);
                                sr += u32::from(src_row[off + 2]);
                            }
                            row_accum[dx][0] += sb;
                            row_accum[dx][1] += sg;
                            row_accum[dx][2] += sr;
                        }
                    }
                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    for (dx, span) in x_spans.iter().enumerate() {
                        let count = (span.end - span.start) * row_count;
                        let half = count >> 1;
                        let b = ((row_accum[dx][0] + half) / count) as u8;
                        let g = ((row_accum[dx][1] + half) / count) as u8;
                        let r = ((row_accum[dx][2] + half) / count) as u8;
                        let d = dx * 4;
                        if dim_monochrome {
                            let luma = dim_mono_luma(r, g, b);
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        } else {
                            dst_row[d] = b;
                            dst_row[d + 1] = g;
                            dst_row[d + 2] = r;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            } else {
                let x_taps = &scaler.x_taps[..lut_len];
                for dy in 0..dst_h {
                    let y_tap = compute_bilinear_tap(dy, src_h, dst_h);
                    let wy1 = u32::from(y_tap.w1);
                    let row0 = &plane[(y_tap.i0 as usize) * src_stride
                        ..(y_tap.i0 as usize) * src_stride + src_w * 4];
                    let row1 = &plane[(y_tap.i1 as usize) * src_stride
                        ..(y_tap.i1 as usize) * src_stride + src_w * 4];
                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    if !dim_monochrome {
                        for (dx, tap) in x_taps.iter().enumerate() {
                            let wx1 = u32::from(tap.w1);
                            let s0 = (tap.i0 as usize) * 4;
                            let s1 = (tap.i1 as usize) * 4;
                            let d = dx * 4;
                            dst_row[d] =
                                bilinear_u8(row0[s0], row0[s1], row1[s0], row1[s1], wx1, wy1);
                            dst_row[d + 1] = bilinear_u8(
                                row0[s0 + 1],
                                row0[s1 + 1],
                                row1[s0 + 1],
                                row1[s1 + 1],
                                wx1,
                                wy1,
                            );
                            dst_row[d + 2] = bilinear_u8(
                                row0[s0 + 2],
                                row0[s1 + 2],
                                row1[s0 + 2],
                                row1[s1 + 2],
                                wx1,
                                wy1,
                            );
                            dst_row[d + 3] = 0xFF;
                        }
                    } else {
                        for (dx, tap) in x_taps.iter().enumerate() {
                            let wx1 = u32::from(tap.w1);
                            let s0 = (tap.i0 as usize) * 4;
                            let s1 = (tap.i1 as usize) * 4;
                            let b = bilinear_u8(row0[s0], row0[s1], row1[s0], row1[s1], wx1, wy1);
                            let g = bilinear_u8(
                                row0[s0 + 1],
                                row0[s1 + 1],
                                row1[s0 + 1],
                                row1[s1 + 1],
                                wx1,
                                wy1,
                            );
                            let r = bilinear_u8(
                                row0[s0 + 2],
                                row0[s1 + 2],
                                row1[s0 + 2],
                                row1[s1 + 2],
                                wx1,
                                wy1,
                            );
                            let luma = dim_mono_luma(r, g, b);
                            let d = dx * 4;
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            }
        }
        PixelFormat::Nv12 => {
            let (Some(y_plane), Some(uv_plane)) = (src.plane(0), src.plane(1)) else {
                return;
            };
            let sy_stride = src.stride(0) as usize;
            let suv_stride = src.stride(1) as usize;
            let uv_w = (src_w / 2).max(1);
            let uv_h = (src_h / 2).max(1);
            if use_area_box {
                let x_spans = &scaler.x_spans[..lut_len];
                for dy in 0..dst_h {
                    let sy_start = ((dy * src_h) / dst_h).min(src_h - 1);
                    let sy_end = (((dy + 1) * src_h) / dst_h).max(sy_start + 1).min(src_h);
                    let cy_start = (sy_start / 2).min(uv_h - 1);
                    let cy_end = sy_end.div_ceil(2).max(cy_start + 1).min(uv_h);
                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    for (dx, span) in x_spans.iter().enumerate() {
                        let sx_start = span.start as usize;
                        let sx_end = span.end as usize;
                        let mut sum_y = 0u32;
                        for sy in sy_start..sy_end {
                            let y_row = &y_plane[sy * sy_stride..];
                            for &yv in &y_row[sx_start..sx_end] {
                                sum_y += u32::from(yv);
                            }
                        }
                        let y_cnt = ((sy_end - sy_start) * (sx_end - sx_start)) as u32;
                        let y_avg = ((sum_y + (y_cnt >> 1)) / y_cnt) as u8;

                        let cx_start = (sx_start / 2).min(uv_w - 1);
                        let cx_end = sx_end.div_ceil(2).max(cx_start + 1).min(uv_w);
                        let mut sum_u = 0u32;
                        let mut sum_v = 0u32;
                        for cy in cy_start..cy_end {
                            let uv_row = &uv_plane[cy * suv_stride..];
                            for cx in cx_start..cx_end {
                                let off = (cx * 2).min(suv_stride.saturating_sub(2));
                                sum_u += u32::from(uv_row[off]);
                                sum_v += u32::from(uv_row[off + 1]);
                            }
                        }
                        let uv_cnt = ((cy_end - cy_start) * (cx_end - cx_start)) as u32;
                        let u_avg = ((sum_u + (uv_cnt >> 1)) / uv_cnt) as u8;
                        let v_avg = ((sum_v + (uv_cnt >> 1)) / uv_cnt) as u8;

                        let (b, g, r) = yuv_to_bgr_bt601(y_avg, u_avg, v_avg);
                        let d = dx * 4;
                        if dim_monochrome {
                            let luma = dim_mono_luma(r, g, b);
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        } else {
                            dst_row[d] = b;
                            dst_row[d + 1] = g;
                            dst_row[d + 2] = r;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            } else {
                fill_bilinear_taps(&mut scaler.uv_x_taps[..lut_len], uv_w, dst_w);
                let x_taps = &scaler.x_taps[..lut_len];
                let uv_x_taps = &scaler.uv_x_taps[..lut_len];
                let max_uv_off = suv_stride.saturating_sub(2);
                for dy in 0..dst_h {
                    let y_tap = compute_bilinear_tap(dy, src_h, dst_h);
                    let wy1 = u32::from(y_tap.w1);
                    let y_row0 = &y_plane[(y_tap.i0 as usize) * sy_stride..];
                    let y_row1 = &y_plane[(y_tap.i1 as usize) * sy_stride..];

                    let cy_tap = compute_bilinear_tap(dy, uv_h, dst_h);
                    let cwy1 = u32::from(cy_tap.w1);
                    let uv_row0 = &uv_plane[(cy_tap.i0 as usize) * suv_stride..];
                    let uv_row1 = &uv_plane[(cy_tap.i1 as usize) * suv_stride..];

                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    for dx in 0..lut_len {
                        let yt = x_taps[dx];
                        let wx1 = u32::from(yt.w1);
                        let yi0 = yt.i0 as usize;
                        let yi1 = yt.i1 as usize;
                        let yv = bilinear_u8(
                            y_row0[yi0],
                            y_row0[yi1],
                            y_row1[yi0],
                            y_row1[yi1],
                            wx1,
                            wy1,
                        );

                        let uvt = uv_x_taps[dx];
                        let cwx1 = u32::from(uvt.w1);
                        let c0 = ((uvt.i0 as usize) * 2).min(max_uv_off);
                        let c1 = ((uvt.i1 as usize) * 2).min(max_uv_off);
                        let uv_u = bilinear_u8(
                            uv_row0[c0],
                            uv_row0[c1],
                            uv_row1[c0],
                            uv_row1[c1],
                            cwx1,
                            cwy1,
                        );
                        let uv_v = bilinear_u8(
                            uv_row0[c0 + 1],
                            uv_row0[c1 + 1],
                            uv_row1[c0 + 1],
                            uv_row1[c1 + 1],
                            cwx1,
                            cwy1,
                        );

                        let (b, g, r) = yuv_to_bgr_bt601(yv, uv_u, uv_v);
                        let d = dx * 4;
                        if dim_monochrome {
                            let luma = dim_mono_luma(r, g, b);
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        } else {
                            dst_row[d] = b;
                            dst_row[d + 1] = g;
                            dst_row[d + 2] = r;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            }
        }
        PixelFormat::I420 => {
            let (Some(y_plane), Some(u_plane), Some(v_plane)) =
                (src.plane(0), src.plane(1), src.plane(2))
            else {
                return;
            };
            let sy_stride = src.stride(0) as usize;
            let su_stride = src.stride(1) as usize;
            let sv_stride = src.stride(2) as usize;
            let uv_w = (src_w / 2).max(1);
            let uv_h = (src_h / 2).max(1);
            if use_area_box {
                let x_spans = &scaler.x_spans[..lut_len];
                for dy in 0..dst_h {
                    let sy_start = ((dy * src_h) / dst_h).min(src_h - 1);
                    let sy_end = (((dy + 1) * src_h) / dst_h).max(sy_start + 1).min(src_h);
                    let cy_start = (sy_start / 2).min(uv_h - 1);
                    let cy_end = sy_end.div_ceil(2).max(cy_start + 1).min(uv_h);
                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    for (dx, span) in x_spans.iter().enumerate() {
                        let sx_start = span.start as usize;
                        let sx_end = span.end as usize;
                        let mut sum_y = 0u32;
                        for sy in sy_start..sy_end {
                            let y_row = &y_plane[sy * sy_stride..];
                            for &yv in &y_row[sx_start..sx_end] {
                                sum_y += u32::from(yv);
                            }
                        }
                        let y_cnt = ((sy_end - sy_start) * (sx_end - sx_start)) as u32;
                        let y_avg = ((sum_y + (y_cnt >> 1)) / y_cnt) as u8;

                        let cx_start = (sx_start / 2).min(uv_w - 1);
                        let cx_end = sx_end.div_ceil(2).max(cx_start + 1).min(uv_w);
                        let mut sum_u = 0u32;
                        let mut sum_v = 0u32;
                        for cy in cy_start..cy_end {
                            let u_row = &u_plane[cy * su_stride..];
                            let v_row = &v_plane[cy * sv_stride..];
                            for cx in cx_start..cx_end {
                                sum_u += u32::from(u_row[cx]);
                                sum_v += u32::from(v_row[cx]);
                            }
                        }
                        let uv_cnt = ((cy_end - cy_start) * (cx_end - cx_start)) as u32;
                        let u_avg = ((sum_u + (uv_cnt >> 1)) / uv_cnt) as u8;
                        let v_avg = ((sum_v + (uv_cnt >> 1)) / uv_cnt) as u8;

                        let (b, g, r) = yuv_to_bgr_bt601(y_avg, u_avg, v_avg);
                        let d = dx * 4;
                        if dim_monochrome {
                            let luma = dim_mono_luma(r, g, b);
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        } else {
                            dst_row[d] = b;
                            dst_row[d + 1] = g;
                            dst_row[d + 2] = r;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            } else {
                fill_bilinear_taps(&mut scaler.uv_x_taps[..lut_len], uv_w, dst_w);
                let x_taps = &scaler.x_taps[..lut_len];
                let uv_x_taps = &scaler.uv_x_taps[..lut_len];
                for dy in 0..dst_h {
                    let y_tap = compute_bilinear_tap(dy, src_h, dst_h);
                    let wy1 = u32::from(y_tap.w1);
                    let y_row0 = &y_plane[(y_tap.i0 as usize) * sy_stride..];
                    let y_row1 = &y_plane[(y_tap.i1 as usize) * sy_stride..];

                    let cy_tap = compute_bilinear_tap(dy, uv_h, dst_h);
                    let cwy1 = u32::from(cy_tap.w1);
                    let u_row0 = &u_plane[(cy_tap.i0 as usize) * su_stride..];
                    let u_row1 = &u_plane[(cy_tap.i1 as usize) * su_stride..];
                    let v_row0 = &v_plane[(cy_tap.i0 as usize) * sv_stride..];
                    let v_row1 = &v_plane[(cy_tap.i1 as usize) * sv_stride..];

                    let dst_row = &mut canvas[(y0 + dy) * dst_stride + x0 * 4
                        ..(y0 + dy) * dst_stride + (x0 + lut_len) * 4];
                    for dx in 0..lut_len {
                        let yt = x_taps[dx];
                        let wx1 = u32::from(yt.w1);
                        let yi0 = yt.i0 as usize;
                        let yi1 = yt.i1 as usize;
                        let yv = bilinear_u8(
                            y_row0[yi0],
                            y_row0[yi1],
                            y_row1[yi0],
                            y_row1[yi1],
                            wx1,
                            wy1,
                        );

                        let uvt = uv_x_taps[dx];
                        let cwx1 = u32::from(uvt.w1);
                        let c0 = uvt.i0 as usize;
                        let c1 = uvt.i1 as usize;
                        let uv_u =
                            bilinear_u8(u_row0[c0], u_row0[c1], u_row1[c0], u_row1[c1], cwx1, cwy1);
                        let uv_v =
                            bilinear_u8(v_row0[c0], v_row0[c1], v_row1[c0], v_row1[c1], cwx1, cwy1);

                        let (b, g, r) = yuv_to_bgr_bt601(yv, uv_u, uv_v);
                        let d = dx * 4;
                        if dim_monochrome {
                            let luma = dim_mono_luma(r, g, b);
                            dst_row[d] = luma;
                            dst_row[d + 1] = luma;
                            dst_row[d + 2] = luma;
                            dst_row[d + 3] = 0xFF;
                        } else {
                            dst_row[d] = b;
                            dst_row[d + 1] = g;
                            dst_row[d + 2] = r;
                            dst_row[d + 3] = 0xFF;
                        }
                    }
                }
            }
        }
    }
}

#[inline]
fn dim_mono_luma(r: u8, g: u8, b: u8) -> u8 {
    // 25% brightness monochrome grayscale (`(0.299*R + 0.587*G + 0.114*B) * 0.25`)
    let y = (77u32 * u32::from(r) + 150u32 * u32::from(g) + 29u32 * u32::from(b)) >> 10;
    y.min(255) as u8
}

#[inline]
fn yuv_to_bgr_bt601(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
    let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
    let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
    (b, g, r)
}

/// Converts a tightly packed BGRA canvas (`cw x ch`, even dimensions) into tightly packed I420.
fn bgra_to_i420_into(bgra: &[u8], cw: u32, ch: u32, dst: &mut [u8]) {
    let w = cw as usize;
    let h = ch as usize;
    let y_size = w * h;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let u_size = uv_w * uv_h;
    let (y_plane, uv_rest) = dst.split_at_mut(y_size);
    let (u_plane, v_plane) = uv_rest.split_at_mut(u_size);

    for row in 0..h {
        let src_row = &bgra[row * w * 4..(row + 1) * w * 4];
        let y_row = &mut y_plane[row * w..(row + 1) * w];
        for (y_out, px) in y_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
            let b = i32::from(px[0]);
            let g = i32::from(px[1]);
            let r = i32::from(px[2]);
            *y_out = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
        }
    }

    for cy in 0..uv_h {
        let r0 = &bgra[(cy * 2) * w * 4..(cy * 2 + 1) * w * 4];
        let r1 = &bgra[(cy * 2 + 1) * w * 4..(cy * 2 + 2) * w * 4];
        let u_row = &mut u_plane[cy * uv_w..(cy + 1) * uv_w];
        let v_row = &mut v_plane[cy * uv_w..(cy + 1) * uv_w];
        for cx in 0..uv_w {
            let o0 = (cx * 2) * 4;
            let o1 = o0 + 4;
            let b = (i32::from(r0[o0]) + i32::from(r0[o1]) + i32::from(r1[o0]) + i32::from(r1[o1]))
                >> 2;
            let g = (i32::from(r0[o0 + 1])
                + i32::from(r0[o1 + 1])
                + i32::from(r1[o0 + 1])
                + i32::from(r1[o1 + 1]))
                >> 2;
            let r = (i32::from(r0[o0 + 2])
                + i32::from(r0[o1 + 2])
                + i32::from(r1[o0 + 2])
                + i32::from(r1[o1 + 2]))
                >> 2;
            u_row[cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            v_row[cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
        }
    }
}

/// Draws a sharp 0 px monochrome centered text badge inside `pane` using a tiny allocation-free
/// 5x7 ASCII bitmap font.
fn draw_centered_banner(canvas: &mut [u8], cw: u32, ch: u32, pane: CanvasRect, text: &str) {
    if pane.width < 24 || pane.height < 18 {
        return;
    }
    let scale = if pane.width >= 520 { 2u32 } else { 1u32 };
    let glyph_h = 7 * scale;
    let advance = 6 * scale;
    let pad_x = 10 * scale;
    let pad_y = 6 * scale;

    let max_chars = pane.width.saturating_sub(pad_x * 2) / advance.max(1);
    if max_chars == 0 {
        return;
    }
    let char_count = (text.len() as u32).min(max_chars);
    let text_w = char_count * advance - scale;
    let box_w = (text_w + pad_x * 2).min(pane.width);
    let box_h = (glyph_h + pad_y * 2).min(pane.height);
    let box_x = pane.x + (pane.width - box_w) / 2;
    let box_y = pane.y + (pane.height - box_h) / 2;
    let banner_rect = CanvasRect::new(box_x, box_y, box_w, box_h);

    fill_rect_bgra(canvas, cw, ch, banner_rect, BANNER_BG_BGRA);
    stroke_rect_1px_bgra(canvas, cw, ch, banner_rect, PIP_BORDER_BGRA);

    let start_x = box_x + (box_w.saturating_sub(text_w)) / 2;
    let start_y = box_y + (box_h.saturating_sub(glyph_h)) / 2;

    for (idx, ch_byte) in text.bytes().take(char_count as usize).enumerate() {
        let glyph = bitmap_glyph_5x7(ch_byte.to_ascii_uppercase());
        let gx = start_x + (idx as u32) * advance;
        for (row_idx, &row_bits) in glyph.iter().enumerate() {
            for col_idx in 0..5u32 {
                if (row_bits & (1 << (4 - col_idx))) != 0 {
                    fill_rect_bgra(
                        canvas,
                        cw,
                        ch,
                        CanvasRect::new(
                            gx + col_idx * scale,
                            start_y + (row_idx as u32) * scale,
                            scale,
                            scale,
                        ),
                        BANNER_FG_BGRA,
                    );
                }
            }
        }
    }
}

/// Compact 5x7 uppercase bitmap glyphs for paused/waiting monochrome slot banners.
const fn bitmap_glyph_5x7(b: u8) -> [u8; 7] {
    match b {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_bgra(w: u32, h: u32, bgra: [u8; 4], ts: u64) -> RawVideoFrame {
        let mut data = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in data.as_chunks_mut::<4>().0 {
            *px = bgra;
        }
        RawVideoFrame::new(PixelFormat::Bgra, w, h, [w * 4, 0, 0], data, ts).unwrap()
    }

    fn make_solid_i420(w: u32, h: u32, y: u8, u: u8, v: u8, ts: u64) -> RawVideoFrame {
        let y_plane = vec![y; (w * h) as usize];
        let u_plane = vec![u; ((w / 2) * (h / 2)) as usize];
        let v_plane = vec![v; ((w / 2) * (h / 2)) as usize];
        RawVideoFrame::from_planes(
            PixelFormat::I420,
            w,
            h,
            &[(&y_plane, w), (&u_plane, w / 2), (&v_plane, w / 2)],
            ts,
        )
        .unwrap()
    }

    fn make_solid_nv12(w: u32, h: u32, y: u8, u: u8, v: u8, ts: u64) -> RawVideoFrame {
        let y_plane = vec![y; (w * h) as usize];
        let mut uv_plane = vec![0u8; (w * (h / 2)) as usize];
        for pair in uv_plane.as_chunks_mut::<2>().0 {
            pair[0] = u;
            pair[1] = v;
        }
        RawVideoFrame::from_planes(
            PixelFormat::Nv12,
            w,
            h,
            &[(&y_plane, w), (&uv_plane, w)],
            ts,
        )
        .unwrap()
    }

    #[test]
    fn layout_geometry_preserves_aspect_bounds_and_non_overlap_across_all_modes() {
        let canvases = [(1920u32, 1080u32), (1280u32, 720u32)];
        let sources = [
            ((1920u32, 1080u32), (1920u32, 1080u32)),
            ((1367u32, 769u32), (771u32, 1025u32)), // Odd source sizes + mixed portrait/landscape
            ((2560u32, 1080u32), (801u32, 603u32)), // Ultrawide + odd 4:3
        ];

        for (cw, ch) in canvases {
            for (src_a, src_b) in sources {
                // 1. SideBySide (50/50)
                for swapped in [false, true] {
                    let g = compute_dual_layout_plan(
                        cw,
                        ch,
                        DualShareLayout::SideBySide,
                        DualShareFocusMode::Composite,
                        swapped,
                        Some(src_a),
                        Some(src_b),
                    );
                    let sec = g.secondary.expect("secondary slot");
                    let div = g.divider.expect("2px divider");
                    assert_eq!(div.width, DUAL_SPLIT_DIVIDER_PX);
                    assert_eq!(div.height, ch);
                    assert!(g.primary.pane.is_contained_in(cw, ch));
                    assert!(g.primary.content.is_contained_in(cw, ch));
                    assert!(sec.pane.is_contained_in(cw, ch));
                    assert!(sec.content.is_contained_in(cw, ch));
                    assert!(div.is_contained_in(cw, ch));
                    assert!(!g.primary.pane.overlaps(sec.pane));
                    assert!(!g.primary.pane.overlaps(div));
                    assert!(!sec.pane.overlaps(div));
                    assert_eq!(
                        g.primary.pane.width + div.width + sec.pane.width,
                        cw,
                        "SideBySide must tile full width"
                    );
                    assert_eq!(
                        g.primary.slot,
                        if swapped {
                            DualShareSlot::SlotB
                        } else {
                            DualShareSlot::SlotA
                        }
                    );
                    assert_aspect_preserved(g.primary.content, if swapped { src_b } else { src_a });
                    assert_aspect_preserved(sec.content, if swapped { src_a } else { src_b });
                }

                // 2. TopBottom (50/50)
                let tb = compute_dual_layout_plan(
                    cw,
                    ch,
                    DualShareLayout::TopBottom,
                    DualShareFocusMode::Composite,
                    false,
                    Some(src_a),
                    Some(src_b),
                );
                let tb_sec = tb.secondary.expect("secondary slot");
                let tb_div = tb.divider.expect("2px horizontal divider");
                assert_eq!(tb_div.height, DUAL_SPLIT_DIVIDER_PX);
                assert_eq!(tb_div.width, cw);
                assert!(!tb.primary.pane.overlaps(tb_sec.pane));
                assert!(!tb.primary.pane.overlaps(tb_div));
                assert!(!tb_sec.pane.overlaps(tb_div));
                assert_eq!(
                    tb.primary.pane.height + tb_div.height + tb_sec.pane.height,
                    ch
                );
                assert!(tb.primary.content.is_contained_in(cw, ch));
                assert!(tb_sec.content.is_contained_in(cw, ch));
                assert_aspect_preserved(tb.primary.content, src_a);
                assert_aspect_preserved(tb_sec.content, src_b);

                // 3. FocusSide (70/30)
                let fs = compute_dual_layout_plan(
                    cw,
                    ch,
                    DualShareLayout::FocusSide,
                    DualShareFocusMode::Composite,
                    false,
                    Some(src_a),
                    Some(src_b),
                );
                let fs_sec = fs.secondary.expect("secondary slot");
                let fs_div = fs.divider.expect("2px divider");
                assert!(!fs.primary.pane.overlaps(fs_sec.pane));
                assert_eq!(fs.primary.pane.width + fs_div.width + fs_sec.pane.width, cw);
                let ratio = fs.primary.pane.width as f64 / (cw - fs_div.width) as f64;
                assert!(
                    (ratio - 0.70).abs() < 0.01,
                    "expected ~70/30 split, got {ratio}"
                );
                assert!(fs.primary.content.is_contained_in(cw, ch));
                assert!(fs_sec.content.is_contained_in(cw, ch));
                assert_aspect_preserved(fs.primary.content, src_a);
                assert_aspect_preserved(fs_sec.content, src_b);

                // 4. PictureInPicture across all 4 corners
                for corner in PipCorner::ALL {
                    let pip = compute_dual_layout_plan(
                        cw,
                        ch,
                        DualShareLayout::PictureInPicture {
                            corner,
                            scale: PipScale::Medium,
                        },
                        DualShareFocusMode::Composite,
                        false,
                        Some(src_a),
                        Some(src_b),
                    );
                    let pip_sec = pip.secondary.expect("pip inset");
                    let border = pip.pip_border.expect("1px pip border");
                    assert!(pip.divider.is_none());
                    assert!(pip.primary.content.is_contained_in(cw, ch));
                    assert!(border.is_contained_in(cw, ch));
                    assert!(pip_sec.content.is_contained_in(cw, ch));
                    assert_eq!(pip_sec.content.x, border.x + DUAL_PIP_BORDER_PX);
                    assert_eq!(pip_sec.content.y, border.y + DUAL_PIP_BORDER_PX);
                    match corner {
                        PipCorner::TopLeft => {
                            assert!(border.x < cw / 4 && border.y < ch / 4);
                        }
                        PipCorner::TopRight => {
                            assert!(border.right() > (cw * 3) / 4 && border.y < ch / 4);
                        }
                        PipCorner::BottomLeft => {
                            assert!(border.x < cw / 4 && border.bottom() > (ch * 3) / 4);
                        }
                        PipCorner::BottomRight => {
                            assert!(
                                border.right() > (cw * 3) / 4 && border.bottom() > (ch * 3) / 4
                            );
                        }
                    }
                    assert_aspect_preserved(pip_sec.content, src_b);
                }

                // 5. SoloA and SoloB ignore swap and fill canvas with respective slot
                let solo_a = compute_dual_layout_plan(
                    cw,
                    ch,
                    DualShareLayout::SideBySide,
                    DualShareFocusMode::SoloA,
                    true,
                    Some(src_a),
                    Some(src_b),
                );
                assert_eq!(solo_a.primary.slot, DualShareSlot::SlotA);
                assert!(solo_a.secondary.is_none());
                assert!(solo_a.divider.is_none());
                assert_eq!(solo_a.primary.pane, CanvasRect::new(0, 0, cw, ch));
                assert_aspect_preserved(solo_a.primary.content, src_a);

                let solo_b = compute_dual_layout_plan(
                    cw,
                    ch,
                    DualShareLayout::SideBySide,
                    DualShareFocusMode::SoloB,
                    false,
                    Some(src_a),
                    Some(src_b),
                );
                assert_eq!(solo_b.primary.slot, DualShareSlot::SlotB);
                assert!(solo_b.secondary.is_none());
                assert!(solo_b.divider.is_none());
                assert_eq!(solo_b.primary.pane, CanvasRect::new(0, 0, cw, ch));
                assert_aspect_preserved(solo_b.primary.content, src_b);
            }
        }
    }

    fn assert_aspect_preserved(content: CanvasRect, src: (u32, u32)) {
        let src_ar = src.0 as f64 / src.1 as f64;
        let dst_ar = content.width as f64 / content.height as f64;
        // Integer rounding error is at most 1 pixel on the constrained axis.
        let tol = (1.0 / content.height.min(content.width).max(1) as f64) * 3.0 + 0.02;
        assert!(
            (src_ar - dst_ar).abs() <= tol,
            "aspect ratio drifted: src={src:?} ({src_ar:.4}) vs dst={content:?} ({dst_ar:.4})"
        );
    }

    #[test]
    fn zero_allocation_steady_state_reuse_with_mixed_bgra_i420_nv12_inputs() {
        let t0 = Instant::now();
        for out_fmt in [PixelFormat::Bgra, PixelFormat::I420] {
            let mut comp = DualFrameCompositor::new_at(640, 360, out_fmt, t0);
            let frame_a = make_solid_bgra(321, 181, [0x20, 0xA0, 0xE0, 0xFF], 1);
            let frame_b = make_solid_i420(320, 180, 180, 90, 200, 2);
            let frame_b_nv12 = make_solid_nv12(320, 180, 200, 110, 140, 3);

            comp.update_slot_frame(DualShareSlot::SlotA, frame_a, t0);
            comp.update_slot_frame(DualShareSlot::SlotB, frame_b, t0);

            assert_eq!(comp.output_pool.pooled_len(), COMPOSITOR_OUTPUT_POOL_CAP);

            let mut seen_ptrs = std::collections::HashSet::new();
            for tick in 0..120u64 {
                let now = t0 + Duration::from_millis(tick * 16);
                if tick == 60 {
                    comp.update_slot_frame(DualShareSlot::SlotB, frame_b_nv12.clone(), now);
                }
                let (out, statuses) = comp.compose_frame(
                    if tick % 2 == 0 {
                        DualShareLayout::SideBySide
                    } else {
                        DualShareLayout::PictureInPicture {
                            corner: PipCorner::BottomRight,
                            scale: PipScale::Medium,
                        }
                    },
                    DualShareFocusMode::Composite,
                    tick % 4 == 0,
                    now,
                    tick * 16_666,
                );
                assert_eq!(out.format(), out_fmt);
                assert_eq!(out.width(), 640);
                assert_eq!(out.height(), 360);
                seen_ptrs.insert(out.as_bytes().as_ptr() as usize);
                if tick < 90 {
                    assert_eq!(
                        statuses,
                        (DualShareSlotStatus::Active, DualShareSlotStatus::Active)
                    );
                }
                // Drop returns buffer immediately to recycler pool.
                drop(out);
            }

            assert_eq!(
                comp.steady_state_allocations(),
                0,
                "steady-state compositing in {out_fmt:?} must perform ZERO heap allocations"
            );
            assert!(
                seen_ptrs.len() <= COMPOSITOR_OUTPUT_POOL_CAP,
                "must reuse pre-allocated buffer pointers, saw {} distinct pointers",
                seen_ptrs.len()
            );
            assert_eq!(comp.output_pool.pooled_len(), COMPOSITOR_OUTPUT_POOL_CAP);
        }
    }

    #[test]
    fn static_slot_stays_active_at_full_brightness_past_5s_while_other_slot_updates_at_60hz() {
        let t0 = Instant::now();
        let mut comp = DualFrameCompositor::new_at(640, 360, PixelFormat::Bgra, t0);

        let blue = make_solid_bgra(320, 360, [0xF0, 0x20, 0x10, 0xFF], 1);
        let green = make_solid_bgra(320, 360, [0x10, 0xF0, 0x20, 0xFF], 2);
        comp.update_slot_frame(DualShareSlot::SlotA, blue, t0);
        comp.update_slot_frame(DualShareSlot::SlotB, green, t0);

        let stride = 640 * 4;
        let sample_a_off = 180 * stride + 80 * 4;
        let sample_b_off = 20 * stride + 480 * 4;

        // Simulate Slot A updating at ~60 Hz for 6 seconds while Slot B is completely static.
        let total_ticks = 375u64; // 375 * 16 ms = 6_000 ms (> 5 s)
        for tick in 1..=total_ticks {
            let now = t0 + Duration::from_millis(tick * 16);
            let r_val = (tick % 250) as u8;
            let fresh_a = make_solid_bgra(320, 360, [0x10, 0x20, r_val, 0xFF], tick + 10);
            comp.update_slot_frame(DualShareSlot::SlotA, fresh_a, now);

            let (frame, statuses) = comp.compose_frame(
                DualShareLayout::SideBySide,
                DualShareFocusMode::Composite,
                false,
                now,
                tick * 16_000,
            );
            assert_eq!(
                statuses,
                (DualShareSlotStatus::Active, DualShareSlotStatus::Active),
                "static Slot B must stay Active at tick {tick} ({} ms)",
                tick * 16
            );

            if tick == total_ticks {
                // Slot A reflects its latest 60 Hz frame at full brightness.
                assert_eq!(frame.as_bytes()[sample_a_off], 0x10);
                assert_eq!(frame.as_bytes()[sample_a_off + 1], 0x20);
                assert_eq!(frame.as_bytes()[sample_a_off + 2], r_val);

                // Slot B remains at exact 100% full brightness green (no dimming, no grayscale, no hatch).
                assert_eq!(
                    &frame.as_bytes()[sample_b_off..sample_b_off + 4],
                    &[0x10, 0xF0, 0x20, 0xFF]
                );
                // Check every pixel in a top-right region (outside divider, no hatch lines).
                for y in 4..32usize {
                    for x in 330..630usize {
                        let off = y * stride + x * 4;
                        assert_eq!(
                            &frame.as_bytes()[off..off + 4],
                            &[0x10, 0xF0, 0x20, 0xFF],
                            "unexpected dimming/hatch pixel in static Slot B at ({x}, {y})"
                        );
                    }
                }
            }
            drop(frame);
        }
    }

    #[test]
    fn disconnected_slot_transitions_to_paused_without_stopping_healthy_slot() {
        let t0 = Instant::now();
        let mut comp = DualFrameCompositor::new_at(640, 360, PixelFormat::Bgra, t0);

        let blue = make_solid_bgra(320, 360, [0xF0, 0x20, 0x10, 0xFF], 1);
        let green = make_solid_bgra(320, 360, [0x10, 0xF0, 0x20, 0xFF], 2);
        comp.update_slot_frame(DualShareSlot::SlotA, blue, t0);
        comp.update_slot_frame(DualShareSlot::SlotB, green, t0);

        let stride = 640 * 4;
        let sample_a_off = 180 * stride + 80 * 4;
        let sample_b_off = 20 * stride + 480 * 4;

        // Disconnect Slot B (e.g., user closed window B) while Slot A keeps updating.
        let t_disc = t0 + Duration::from_millis(500);
        comp.mark_slot_disconnected(DualShareSlot::SlotB);
        let red_fresh = make_solid_bgra(320, 360, [0x10, 0x20, 0xF0, 0xFF], 3);
        comp.update_slot_frame(DualShareSlot::SlotA, red_fresh, t_disc);

        let (frame_disc, statuses_disc) = comp.compose_frame(
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            t_disc,
            500_000,
        );
        assert_eq!(
            statuses_disc,
            (
                DualShareSlotStatus::Active,
                DualShareSlotStatus::PausedMinimized
            )
        );
        // Slot A keeps advancing with fresh red pixel at full brightness.
        assert_eq!(
            &frame_disc.as_bytes()[sample_a_off..sample_a_off + 4],
            &[0x10, 0x20, 0xF0, 0xFF]
        );
        // Slot B (right pane) is dimmed monochrome (B == G == R).
        let b = frame_disc.as_bytes()[sample_b_off];
        let g = frame_disc.as_bytes()[sample_b_off + 1];
        let r = frame_disc.as_bytes()[sample_b_off + 2];
        assert_eq!(b, g);
        assert_eq!(g, r);
        drop(frame_disc);

        // Replacing Slot B resets it cleanly back to Waiting, then Active on first new frame.
        let t_reset = t0 + Duration::from_millis(600);
        comp.reset_slot(DualShareSlot::SlotB, t_reset);
        assert_eq!(
            comp.slot_statuses(t_reset),
            (DualShareSlotStatus::Active, DualShareSlotStatus::Waiting)
        );
        let fresh_b = make_solid_bgra(320, 360, [0x10, 0xF0, 0x20, 0xFF], 4);
        comp.update_slot_frame(DualShareSlot::SlotB, fresh_b, t_reset);
        let (_, statuses_resume) = comp.compose_frame(
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            t_reset,
            600_000,
        );
        assert_eq!(
            statuses_resume,
            (DualShareSlotStatus::Active, DualShareSlotStatus::Active)
        );
    }

    #[tokio::test]
    async fn compositor_session_marks_only_disconnected_sender_paused_while_other_keeps_streaming()
    {
        let (tx_a, rx_a) = frame_channel::<RawVideoFrame>(2);
        let (tx_b, rx_b) = frame_channel::<RawVideoFrame>(2);
        let _ = tx_a.send_drop_oldest(make_solid_bgra(160, 90, [0xE0, 0x20, 0x20, 0xFF], 1));
        let _ = tx_b.send_drop_oldest(make_solid_bgra(160, 90, [0x20, 0xE0, 0x20, 0xFF], 2));

        let mut started = DualCompositorSession::start(
            rx_a,
            rx_b,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            320,
            180,
            60,
            2,
        )
        .expect("start dual compositor");

        // Wait for both slots to become Active.
        let mut saw_both_active = false;
        for _ in 0..10 {
            let st =
                tokio::time::timeout(Duration::from_secs(2), started.slot_status_rx.recv_async())
                    .await
                    .expect("status update")
                    .expect("status channel open");
            if st == (DualShareSlotStatus::Active, DualShareSlotStatus::Active) {
                saw_both_active = true;
                break;
            }
        }
        assert!(saw_both_active, "both slots should become Active");

        // Drop Slot B sender to simulate closing window B; Slot A stays open.
        drop(tx_b);
        let st_after =
            tokio::time::timeout(Duration::from_secs(2), started.slot_status_rx.recv_async())
                .await
                .expect("status update after Slot B disconnect")
                .expect("status channel open");
        assert_eq!(
            st_after,
            (
                DualShareSlotStatus::Active,
                DualShareSlotStatus::PausedMinimized
            )
        );

        // Compositor keeps emitting frames for the healthy remaining Slot A with tight-packed dims.
        let f_after = tokio::time::timeout(Duration::from_secs(2), started.output_frames.recv())
            .await
            .expect("frame after Slot B disconnect")
            .expect("output channel still open");
        let expected_dims = compute_tight_dual_canvas_size(
            320,
            180,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            Some((160, 90)),
            Some((160, 90)),
        );
        assert_eq!((f_after.width(), f_after.height()), expected_dims);

        started.session.stop_async().await;
        drop(tx_a);
    }

    #[test]
    fn dual_share_audio_pairing_builds_valid_m4_filters_and_never_includes_ratrix() {
        let apps = vec![
            AudioAppEntry {
                app_id: "firefox".to_owned(),
                display_name: "Firefox".to_owned(),
                stream_count: 1,
                binary_name: Some("firefox".to_owned()),
                node_names: Vec::new(),
                process_ids: Vec::new(),
            },
            AudioAppEntry {
                app_id: "spotify".to_owned(),
                display_name: "Spotify".to_owned(),
                stream_count: 1,
                binary_name: Some("spotify".to_owned()),
                node_names: Vec::new(),
                process_ids: Vec::new(),
            },
        ];

        let id_a = resolve_slot_audio_app_id(
            Some("window:1234:YouTube - Mozilla Firefox"),
            Some("YouTube - Mozilla Firefox"),
            &apps,
        );
        let id_b = resolve_slot_audio_app_id(
            Some("window:5678:Spotify Premium"),
            Some("Spotify Premium"),
            &apps,
        );
        assert_eq!(id_a.as_deref(), Some("firefox"));
        assert_eq!(id_b.as_deref(), Some("spotify"));

        let f_a = build_dual_share_audio_filter(
            DualShareAudioPairing::AppA,
            id_a.as_deref(),
            id_b.as_deref(),
        );
        assert_eq!(f_a.mode, ScreenshareAudioFilterMode::IncludeApps);
        assert_eq!(f_a.app_ids, vec!["firefox".to_owned()]);

        let f_b = build_dual_share_audio_filter(
            DualShareAudioPairing::AppB,
            id_a.as_deref(),
            id_b.as_deref(),
        );
        assert_eq!(f_b.mode, ScreenshareAudioFilterMode::IncludeApps);
        assert_eq!(f_b.app_ids, vec!["spotify".to_owned()]);

        let f_both = build_dual_share_audio_filter(
            DualShareAudioPairing::Both,
            id_a.as_deref(),
            id_b.as_deref(),
        );
        assert_eq!(f_both.mode, ScreenshareAudioFilterMode::IncludeApps);
        assert_eq!(
            f_both.app_ids,
            vec!["firefox".to_owned(), "spotify".to_owned()]
        );

        let f_all = build_dual_share_audio_filter(
            DualShareAudioPairing::AllDesktop,
            id_a.as_deref(),
            id_b.as_deref(),
        );
        assert_eq!(f_all.mode, ScreenshareAudioFilterMode::ExcludeApps);
        assert!(f_all.app_ids.is_empty());

        // Ratrix and EasyEffects are always stripped even if passed directly.
        let f_ratrix = build_dual_share_audio_filter(
            DualShareAudioPairing::Both,
            Some("ratrix"),
            Some("easyeffects"),
        );
        assert_eq!(f_ratrix.mode, ScreenshareAudioFilterMode::IncludeApps);
        assert!(f_ratrix.app_ids.is_empty());
    }

    #[tokio::test]
    async fn dual_compositor_session_paces_live_layout_swap_slot_replace_and_clean_teardown() {
        let (tx_a, rx_a) = frame_channel::<RawVideoFrame>(2);
        let (tx_b, rx_b) = frame_channel::<RawVideoFrame>(2);
        let _ = tx_a.send_drop_oldest(make_solid_bgra(160, 90, [0xE0, 0x20, 0x20, 0xFF], 1));
        let _ = tx_b.send_drop_oldest(make_solid_bgra(160, 90, [0x20, 0xE0, 0x20, 0xFF], 2));

        let mut started = DualCompositorSession::start(
            rx_a,
            rx_b,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            320,
            180,
            60,
            2,
        )
        .expect("start dual compositor");

        let f0 = tokio::time::timeout(Duration::from_secs(2), started.output_frames.recv())
            .await
            .expect("first composited frame")
            .expect("open channel");
        assert_eq!(f0.format(), PixelFormat::Bgra);
        let expected_sbs = compute_tight_dual_canvas_size(
            320,
            180,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            Some((160, 90)),
            Some((160, 90)),
        );
        assert_eq!((f0.width(), f0.height()), expected_sbs);

        // Live layout switch + swap + solo update without restarting the compositor thread.
        started.control.update_layout_state(
            DualShareLayout::PictureInPicture {
                corner: PipCorner::TopLeft,
                scale: PipScale::Small,
            },
            DualShareFocusMode::Composite,
            true,
        );
        assert!(started.control.swapped());
        assert_eq!(
            started.control.layout(),
            DualShareLayout::PictureInPicture {
                corner: PipCorner::TopLeft,
                scale: PipScale::Small,
            }
        );

        // Live hot-swap of Slot B receiver without touching Slot A.
        let (tx_b2, rx_b2) = frame_channel::<RawVideoFrame>(2);
        let _ = tx_b2.send_drop_oldest(make_solid_bgra(160, 90, [0x20, 0x20, 0xF0, 0xFF], 3));
        started
            .control
            .replace_slot_receiver(DualShareSlot::SlotB, rx_b2);
        drop(tx_b);

        let expected_pip = compute_tight_dual_canvas_size(
            320,
            180,
            DualShareLayout::PictureInPicture {
                corner: PipCorner::TopLeft,
                scale: PipScale::Small,
            },
            DualShareFocusMode::Composite,
            true,
            Some((160, 90)),
            Some((160, 90)),
        );
        let mut saw_pip_dims = false;
        for _ in 0..8 {
            let f1 = tokio::time::timeout(Duration::from_secs(2), started.output_frames.recv())
                .await
                .expect("frame after slot B replace")
                .expect("still open");
            if (f1.width(), f1.height()) == expected_pip {
                saw_pip_dims = true;
                break;
            }
        }
        assert!(
            saw_pip_dims,
            "live layout switch to PiP must resize output canvas to {expected_pip:?} with zero restart"
        );

        // Deterministic stop joins the thread cleanly.
        started.session.stop_async().await;
        drop(tx_a);
        drop(tx_b2);
    }

    #[test]
    fn bilinear_and_area_box_downscaler_averages_checkerboard_with_zero_steady_state_allocs() {
        let t0 = Instant::now();

        // Build a 1px black/white checkerboard (0 / 255) in BGRA, NV12, and I420.
        // Nearest-neighbor downscaling at 2x or 3x aliases to pure 0 or 255; bilinear/area-box
        // produces smooth averaged grays (~128).
        let make_checker_bgra = |w: u32, h: u32| -> RawVideoFrame {
            let mut data = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let v = if ((x + y) & 1) == 0 { 0u8 } else { 255u8 };
                    let off = (y * w as usize + x) * 4;
                    data[off] = v;
                    data[off + 1] = v;
                    data[off + 2] = v;
                    data[off + 3] = 0xFF;
                }
            }
            RawVideoFrame::new(PixelFormat::Bgra, w, h, [w * 4, 0, 0], data, 1).unwrap()
        };
        let make_checker_i420 = |w: u32, h: u32| -> RawVideoFrame {
            let mut y_plane = vec![0u8; (w * h) as usize];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    y_plane[y * w as usize + x] = if ((x + y) & 1) == 0 { 16u8 } else { 235u8 };
                }
            }
            let u_plane = vec![128u8; ((w / 2) * (h / 2)) as usize];
            let v_plane = vec![128u8; ((w / 2) * (h / 2)) as usize];
            RawVideoFrame::from_planes(
                PixelFormat::I420,
                w,
                h,
                &[(&y_plane, w), (&u_plane, w / 2), (&v_plane, w / 2)],
                2,
            )
            .unwrap()
        };
        let make_checker_nv12 = |w: u32, h: u32| -> RawVideoFrame {
            let mut y_plane = vec![0u8; (w * h) as usize];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    y_plane[y * w as usize + x] = if ((x + y) & 1) == 0 { 16u8 } else { 235u8 };
                }
            }
            let uv_plane = vec![128u8; (w * (h / 2)) as usize];
            RawVideoFrame::from_planes(PixelFormat::Nv12, w, h, &[(&y_plane, w), (&uv_plane, w)], 3)
                .unwrap()
        };

        // 1. 2x bilinear path (320x180 -> ~159x90 per slot on 320x90 canvas):
        let mut comp_2x = DualFrameCompositor::new_at(320, 90, PixelFormat::Bgra, t0);
        comp_2x.update_slot_frame(DualShareSlot::SlotA, make_checker_bgra(320, 180), t0);
        comp_2x.update_slot_frame(DualShareSlot::SlotB, make_checker_nv12(320, 180), t0);
        let (out_2x, _) = comp_2x.compose_frame(
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            t0,
            16_666,
        );
        let stride_2x = out_2x.width() as usize * 4;
        // Sample center of Slot A (BGRA) and Slot B (NV12) — must be averaged gray (~128), not 0 or 255.
        let pa = &out_2x.as_bytes()[45 * stride_2x + 80 * 4..45 * stride_2x + 80 * 4 + 3];
        let pb = &out_2x.as_bytes()[45 * stride_2x + 240 * 4..45 * stride_2x + 240 * 4 + 3];
        assert!(
            (110..=146).contains(&pa[0])
                && (110..=146).contains(&pa[1])
                && (110..=146).contains(&pa[2]),
            "2x bilinear BGRA checkerboard must average near 128, got {pa:?}"
        );
        assert!(
            (110..=146).contains(&pb[0])
                && (110..=146).contains(&pb[1])
                && (110..=146).contains(&pb[2]),
            "2x bilinear NV12 checkerboard must average near 128, got {pb:?}"
        );
        drop(out_2x);

        // 2. 3x area-box path (480x270 -> ~159x90 per slot on 320x90 canvas) with I420 + BGRA:
        comp_2x.update_slot_frame(DualShareSlot::SlotA, make_checker_bgra(480, 270), t0);
        comp_2x.update_slot_frame(DualShareSlot::SlotB, make_checker_i420(480, 270), t0);
        for tick in 1..=120u64 {
            let now = t0 + Duration::from_millis(tick * 16);
            let (out_3x, _) = comp_2x.compose_frame(
                DualShareLayout::SideBySide,
                DualShareFocusMode::Composite,
                false,
                now,
                tick * 16_666,
            );
            if tick == 1 {
                let pa3 = &out_3x.as_bytes()[45 * stride_2x + 80 * 4..45 * stride_2x + 80 * 4 + 3];
                let pb3 =
                    &out_3x.as_bytes()[45 * stride_2x + 240 * 4..45 * stride_2x + 240 * 4 + 3];
                assert!(
                    (100..=156).contains(&pa3[0]),
                    "3x area-box BGRA checkerboard must average smoothly, got {pa3:?}"
                );
                assert!(
                    (100..=156).contains(&pb3[0]),
                    "3x area-box I420 checkerboard must average smoothly, got {pb3:?}"
                );
            }
            drop(out_3x);
        }
        assert_eq!(
            comp_2x.steady_state_allocations(),
            0,
            "60 Hz bilinear/area-box compositing must perform ZERO steady-state heap allocations"
        );
    }

    #[test]
    fn tight_packed_dual_canvas_math_respects_budgets_alignment_and_eliminates_letterbox() {
        let presets = [
            ("720p", 1280u32, 720u32),
            ("1080p", 1920u32, 1080u32),
            ("1440p", 2560u32, 1440u32),
        ];
        let src_16_9 = (1920u32, 1080u32);

        for (label, base_w, base_h) in presets {
            let budget = u64::from(base_w) * u64::from(base_h);
            for (layout, focus) in [
                (DualShareLayout::SideBySide, DualShareFocusMode::Composite),
                (DualShareLayout::TopBottom, DualShareFocusMode::Composite),
                (DualShareLayout::FocusSide, DualShareFocusMode::Composite),
                (
                    DualShareLayout::PictureInPicture {
                        corner: PipCorner::BottomRight,
                        scale: PipScale::Medium,
                    },
                    DualShareFocusMode::Composite,
                ),
                (DualShareLayout::SideBySide, DualShareFocusMode::SoloA),
                (DualShareLayout::SideBySide, DualShareFocusMode::SoloB),
            ] {
                let (cw, ch) = compute_tight_dual_canvas_size(
                    base_w,
                    base_h,
                    layout,
                    focus,
                    false,
                    Some(src_16_9),
                    Some(src_16_9),
                );
                assert_eq!(
                    cw % DUAL_CANVAS_ALIGN,
                    0,
                    "{label} {layout:?}/{focus:?} width {cw} must be multiple of 16"
                );
                assert_eq!(
                    ch % DUAL_CANVAS_ALIGN,
                    0,
                    "{label} {layout:?}/{focus:?} height {ch} must be multiple of 16"
                );
                assert!(
                    cw <= DUAL_CANVAS_MAX_WIDTH && ch <= DUAL_CANVAS_MAX_HEIGHT,
                    "{label} {layout:?}/{focus:?} dims {cw}x{ch} exceed encoder-safe limits"
                );
                assert!(
                    u64::from(cw) * u64::from(ch) <= budget,
                    "{label} {layout:?}/{focus:?} pixels {}x{} exceed preset budget {budget}",
                    cw,
                    ch
                );
            }
        }

        // 1080p SideBySide with two 16:9 sources -> 2560x720 with >= 1260x700 per slot and ~0 dead bars.
        let (sbs_w, sbs_h) = compute_tight_dual_canvas_size(
            1920,
            1080,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        assert_eq!((sbs_w, sbs_h), (2560, 720));
        let sbs_plan = compute_dual_layout_plan(
            sbs_w,
            sbs_h,
            DualShareLayout::SideBySide,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        let sbs_sec = sbs_plan.secondary.expect("secondary slot");
        assert!(
            sbs_plan.primary.content.width >= 1260 && sbs_plan.primary.content.height >= 700,
            "1080p SideBySide Slot A must be >= 1260x700, got {:?}",
            sbs_plan.primary.content
        );
        assert!(
            sbs_sec.content.width >= 1260 && sbs_sec.content.height >= 700,
            "1080p SideBySide Slot B must be >= 1260x700, got {:?}",
            sbs_sec.content
        );
        assert!(
            sbs_plan.primary.pane.height - sbs_plan.primary.content.height <= 4,
            "SideBySide must eliminate top/bottom black bars"
        );

        // 1080p TopBottom with two 16:9 sources -> zero large left/right black bars.
        let (tb_w, tb_h) = compute_tight_dual_canvas_size(
            1920,
            1080,
            DualShareLayout::TopBottom,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        let tb_plan = compute_dual_layout_plan(
            tb_w,
            tb_h,
            DualShareLayout::TopBottom,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        assert!(
            tb_plan.primary.content.width >= 1260 && tb_plan.primary.content.height >= 700,
            "1080p TopBottom slots must exceed 1260x700, got {:?}",
            tb_plan.primary.content
        );
        assert!(
            tb_plan.primary.pane.width - tb_plan.primary.content.width <= 16,
            "TopBottom must eliminate dead left/right letterbox bars, pane={:?} content={:?}",
            tb_plan.primary.pane,
            tb_plan.primary.content
        );

        // 1080p FocusSide (70/30) with two 16:9 sources -> 2304x896 with zero top/bottom bars on primary.
        let (fs_w, fs_h) = compute_tight_dual_canvas_size(
            1920,
            1080,
            DualShareLayout::FocusSide,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        assert_eq!((fs_w, fs_h), (2304, 896));
        let fs_plan = compute_dual_layout_plan(
            fs_w,
            fs_h,
            DualShareLayout::FocusSide,
            DualShareFocusMode::Composite,
            false,
            Some(src_16_9),
            Some(src_16_9),
        );
        assert_eq!(
            fs_plan.primary.content.height, fs_h,
            "FocusSide primary pane must fill full vertical height with zero top/bottom black bars"
        );
        assert!(
            fs_plan.primary.content.width >= 1580,
            "FocusSide primary pane must get substantial pixel upgrade, got {:?}",
            fs_plan.primary.content
        );
    }
}

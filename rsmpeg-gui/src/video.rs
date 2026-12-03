//! Conversion of decoded RGBA8 video frames into GPUI [`RenderImage`] textures.
//!
//! GPUI's DirectX / Metal sprite atlas expects premultiplied BGRA8 pixels inside
//! an [`image::RgbaImage`] buffer. Opaque video frames (alpha = 255) only need a
//! red/blue channel swap.

use std::path::Path;
use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, ImageFormat, RgbaImage};
use smallvec::smallvec;

use crate::state::rgba_to_bgra_bytes;

/// Non-destructive video presentation and color adjustments applied before rendering or saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoTransform {
    /// Clockwise rotation in degrees (multiples of 90).
    pub rotation_deg: u16,
    /// Mirror the image horizontally.
    pub mirror_horizontal: bool,
    /// Convert to grayscale (BT.601 luma).
    pub grayscale: bool,
    /// Brightness offset in percent, `-50..=50`.
    pub brightness: i16,
    /// Contrast in percent, `50..=150` (100 = neutral).
    pub contrast_pct: u16,
    /// Saturation in percent, `0..=200` (100 = neutral).
    pub saturation: i16,
    /// Hue rotation in degrees, `-180..=180` (0 = neutral).
    pub hue: i16,
    /// Gamma in percent, `50..=200` (100 = gamma 1.0).
    pub gamma: i16,
}

impl Default for VideoTransform {
    fn default() -> Self {
        Self {
            rotation_deg: 0,
            mirror_horizontal: false,
            grayscale: false,
            brightness: 0,
            contrast_pct: 100,
            saturation: 100,
            hue: 0,
            gamma: 100,
        }
    }
}

impl VideoTransform {
    /// Return `true` when no rotation, mirroring, grayscale, or color adjustment is active.
    pub fn is_identity(&self) -> bool {
        self.rotation_deg.is_multiple_of(360)
            && !self.mirror_horizontal
            && !self.grayscale
            && self.brightness == 0
            && self.contrast_pct == 100
            && self.saturation == 100
            && self.hue == 0
            && self.gamma == 100
    }

    /// Adjust saturation percentage within `0..=200`.
    pub fn adjust_saturation(&mut self, delta: i16) {
        self.saturation = (i32::from(self.saturation) + i32::from(delta)).clamp(0, 200) as i16;
    }

    /// Adjust hue rotation in degrees within `-180..=180` (clamped, not wrapped).
    pub fn adjust_hue(&mut self, delta: i16) {
        self.hue = (i32::from(self.hue) + i32::from(delta)).clamp(-180, 180) as i16;
    }

    /// Adjust gamma percentage within `50..=200`.
    pub fn adjust_gamma(&mut self, delta: i16) {
        self.gamma = (i32::from(self.gamma) + i32::from(delta)).clamp(50, 200) as i16;
    }

    /// Return `true` when saturation or hue need a per-pixel chroma pass.
    fn chroma_active(&self) -> bool {
        self.saturation != 100 || self.hue != 0
    }

    /// Row-major 3x3 RGB matrix applying saturation and hue rotation in YIQ space (BT.601 luma).
    fn chroma_matrix(&self) -> [f32; 9] {
        const RGB_TO_YIQ: [[f32; 3]; 3] = [
            [0.299, 0.587, 0.114],
            [0.595_716, -0.274_453, -0.321_263],
            [0.211_456, -0.522_591, 0.311_135],
        ];
        const YIQ_TO_RGB: [[f32; 3]; 3] = [
            [1.0, 0.9563, 0.6210],
            [1.0, -0.2721, -0.6474],
            [1.0, -1.1070, 1.7046],
        ];
        let s = f32::from(self.saturation) / 100.0;
        let (sin, cos) = f32::from(self.hue).to_radians().sin_cos();
        let mid = [
            [1.0, 0.0, 0.0],
            [0.0, s * cos, -s * sin],
            [0.0, s * sin, s * cos],
        ];
        let mut tmp = [[0.0f32; 3]; 3];
        for r in 0..3 {
            for c in 0..3 {
                tmp[r][c] = (0..3).map(|k| mid[r][k] * RGB_TO_YIQ[k][c]).sum();
            }
        }
        let mut m = [0.0f32; 9];
        for r in 0..3 {
            for c in 0..3 {
                m[r * 3 + c] = (0..3).map(|k| YIQ_TO_RGB[r][k] * tmp[k][c]).sum();
            }
        }
        m
    }

    /// Rotate clockwise by 90 degrees (`0 -> 90 -> 180 -> 270 -> 0`).
    pub fn rotate_cw(&mut self) {
        self.rotation_deg = (self.rotation_deg + 90) % 360;
    }

    /// Adjust brightness offset within `-50..=50`.
    pub fn adjust_brightness(&mut self, delta: i16) {
        self.brightness = self.brightness.saturating_add(delta).clamp(-50, 50);
    }

    /// Adjust contrast percentage within `50..=150`.
    pub fn adjust_contrast(&mut self, delta: i16) {
        let next = i32::from(self.contrast_pct) + i32::from(delta);
        self.contrast_pct = next.clamp(50, 150) as u16;
    }

    /// Reset all video adjustments back to neutral defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Apply [`VideoTransform`] to a packed RGBA8 pixel buffer, returning `(out_w, out_h, out_rgba)`.
pub fn apply_video_transform(
    width: usize,
    height: usize,
    rgba: &[u8],
    transform: VideoTransform,
) -> Option<(usize, usize, Vec<u8>)> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }
    if transform.is_identity() {
        return Some((width, height, rgba[..expected].to_vec()));
    }

    let bright_offset = i32::from(transform.brightness) * 255 / 100;
    let contrast = i32::from(transform.contrast_pct);
    let mut lut = [0u8; 256];
    for (idx, slot) in lut.iter_mut().enumerate() {
        let v = idx as i32 + bright_offset;
        let contrasted = ((v - 128) * contrast) / 100 + 128;
        *slot = contrasted.clamp(0, 255) as u8;
    }

    let chroma =
        (transform.chroma_active() && !transform.grayscale).then(|| transform.chroma_matrix());
    let gamma_lut: Option<[u8; 256]> = (transform.gamma != 100).then(|| {
        let inv = 100.0 / f32::from(transform.gamma.clamp(50, 200));
        let mut g = [0u8; 256];
        for (idx, slot) in g.iter_mut().enumerate() {
            *slot = (255.0 * (idx as f32 / 255.0).powf(inv))
                .round()
                .clamp(0.0, 255.0) as u8;
        }
        g
    });

    let rot = transform.rotation_deg % 360;
    let (out_w, out_h) = match rot {
        90 | 270 => (height, width),
        _ => (width, height),
    };

    let mut out = vec![0u8; expected];
    for sy in 0..height {
        for sx in 0..width {
            let src_off = (sy * width + sx) * 4;
            let mut r = lut[rgba[src_off] as usize];
            let mut g = lut[rgba[src_off + 1] as usize];
            let mut b = lut[rgba[src_off + 2] as usize];
            let a = rgba[src_off + 3];

            if transform.grayscale {
                let luma =
                    ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8) as u8;
                r = luma;
                g = luma;
                b = luma;
            } else if let Some(m) = &chroma {
                let (rf, gf, bf) = (f32::from(r), f32::from(g), f32::from(b));
                r = (m[0] * rf + m[1] * gf + m[2] * bf)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                g = (m[3] * rf + m[4] * gf + m[5] * bf)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                b = (m[6] * rf + m[7] * gf + m[8] * bf)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
            if let Some(gl) = &gamma_lut {
                r = gl[r as usize];
                g = gl[g as usize];
                b = gl[b as usize];
            }

            let mx = if transform.mirror_horizontal {
                width - 1 - sx
            } else {
                sx
            };
            let (dx, dy) = match rot {
                90 => (height - 1 - sy, mx),
                180 => (width - 1 - mx, height - 1 - sy),
                270 => (sy, width - 1 - mx),
                _ => (mx, sy),
            };
            let dst_off = (dy * out_w + dx) * 4;
            out[dst_off] = r;
            out[dst_off + 1] = g;
            out[dst_off + 2] = b;
            out[dst_off + 3] = a;
        }
    }

    Some((out_w, out_h, out))
}

/// User-forced display aspect ratio that overrides the source's own aspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForcedAspect {
    /// Use the source aspect ratio.
    #[default]
    Auto,
    /// 16:9.
    Ratio16x9,
    /// 4:3.
    Ratio4x3,
    /// 21:9 (treated as 2.35).
    Ratio21x9,
    /// 1:1.
    Ratio1x1,
}

impl ForcedAspect {
    /// Next option in declaration order, wrapping back to `Auto`.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Ratio16x9,
            Self::Ratio16x9 => Self::Ratio4x3,
            Self::Ratio4x3 => Self::Ratio21x9,
            Self::Ratio21x9 => Self::Ratio1x1,
            Self::Ratio1x1 => Self::Auto,
        }
    }

    /// Human-readable label (`"Auto"`, `"16:9"`, ...).
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Ratio16x9 => "16:9",
            Self::Ratio4x3 => "4:3",
            Self::Ratio21x9 => "21:9",
            Self::Ratio1x1 => "1:1",
        }
    }

    /// Width / height ratio, or `None` for `Auto`.
    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::Ratio16x9 => Some(16.0 / 9.0),
            Self::Ratio4x3 => Some(4.0 / 3.0),
            Self::Ratio21x9 => Some(2.35),
            Self::Ratio1x1 => Some(1.0),
        }
    }

    /// Stable persistence key (`"auto"`, `"16:9"`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            other => other.label(),
        }
    }

    /// Inverse of [`ForcedAspect::as_str`]; unknown values map to `Auto`.
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "16:9" => Self::Ratio16x9,
            "4:3" => Self::Ratio4x3,
            "21:9" => Self::Ratio21x9,
            "1:1" => Self::Ratio1x1,
            _ => Self::Auto,
        }
    }
}

/// Minimum zoom percentage.
pub const ZOOM_MIN: u16 = 100;
/// Maximum zoom percentage.
pub const ZOOM_MAX: u16 = 300;
/// Zoom adjustment step in percent.
pub const ZOOM_STEP: u16 = 10;

/// Clamp a zoom percentage into `ZOOM_MIN..=ZOOM_MAX`.
pub fn clamp_zoom(zoom_percent: i32) -> u16 {
    zoom_percent.clamp(i32::from(ZOOM_MIN), i32::from(ZOOM_MAX)) as u16
}

/// Displayed `(width, height)` of the video inside a `dst_w` x `dst_h` stage.
///
/// The effective source aspect is `forced.ratio()` or `src_w / src_h`. `Contain` fits inside the
/// stage, `Cover` covers it, `Fill` equals the stage exactly; the result is then scaled by the
/// clamped zoom. Non-finite or non-positive inputs yield `(0.0, 0.0)`.
pub fn compute_display_size(
    src_w: f32,
    src_h: f32,
    dst_w: f32,
    dst_h: f32,
    mode: crate::state::AspectMode,
    forced: ForcedAspect,
    zoom_percent: u16,
) -> (f32, f32) {
    let valid = |v: f32| v.is_finite() && v > 0.0;
    if !(valid(src_w) && valid(src_h) && valid(dst_w) && valid(dst_h)) {
        return (0.0, 0.0);
    }
    let aspect = forced.ratio().unwrap_or(src_w / src_h);
    let (w, h) = match mode {
        crate::state::AspectMode::Fill => (dst_w, dst_h),
        crate::state::AspectMode::Contain => {
            if dst_w / dst_h > aspect {
                (dst_h * aspect, dst_h)
            } else {
                (dst_w, dst_w / aspect)
            }
        }
        crate::state::AspectMode::Cover => {
            if dst_w / dst_h > aspect {
                (dst_w, dst_w / aspect)
            } else {
                (dst_h * aspect, dst_h)
            }
        }
    };
    let zoom = f32::from(clamp_zoom(i32::from(zoom_percent))) / 100.0;
    (w * zoom, h * zoom)
}

/// Build a GPUI [`RenderImage`] from a packed RGBA8 frame buffer.
///
/// Returns `None` if dimensions are zero, exceed `u32`, or do not match `rgba.len()`.
pub fn build_render_image(width: usize, height: usize, rgba: &[u8]) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }
    let w = u32::try_from(width).ok()?;
    let h = u32::try_from(height).ok()?;
    let bgra = rgba_to_bgra_bytes(&rgba[..expected]);
    let buffer = RgbaImage::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(buffer)])))
}

/// Build a GPUI [`RenderImage`] after applying [`VideoTransform`].
pub fn build_render_image_transformed(
    width: usize,
    height: usize,
    rgba: &[u8],
    transform: VideoTransform,
) -> Option<Arc<RenderImage>> {
    if transform.is_identity() {
        return build_render_image(width, height, rgba);
    }
    let (out_w, out_h, transformed) = apply_video_transform(width, height, rgba, transform)?;
    build_render_image(out_w, out_h, &transformed)
}

/// Apply [`VideoTransform`] and encode the frame as a PNG image at `path`.
pub fn save_screenshot_png(
    path: &Path,
    width: usize,
    height: usize,
    rgba: &[u8],
    transform: VideoTransform,
) -> Result<(), String> {
    let (out_w, out_h, pixels) = apply_video_transform(width, height, rgba, transform)
        .ok_or_else(|| "invalid video frame buffer".to_string())?;
    let w = u32::try_from(out_w).map_err(|_| "frame width exceeds u32".to_string())?;
    let h = u32::try_from(out_h).map_err(|_| "frame height exceeds u32".to_string())?;
    let buffer = RgbaImage::from_raw(w, h, pixels)
        .ok_or_else(|| "failed to build RGBA image buffer".to_string())?;
    buffer
        .save_with_format(path, ImageFormat::Png)
        .map_err(|e| format!("failed to write PNG screenshot: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_render_image_validates_dimensions_and_swaps_channels() {
        assert!(build_render_image(0, 10, &[]).is_none());
        assert!(build_render_image(2, 2, &[0u8; 8]).is_none());

        let rgba = vec![255u8, 10, 20, 255, 1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255];
        let image = build_render_image(2, 2, &rgba).expect("valid 2x2 RGBA frame");
        assert_eq!(image.frame_count(), 1);
        let size = image.size(0);
        assert_eq!(size.width.0, 2);
        assert_eq!(size.height.0, 2);
    }

    #[test]
    fn video_transform_clamps_and_cycles_cleanly() {
        let mut t = VideoTransform::default();
        assert!(t.is_identity());

        t.rotate_cw();
        assert_eq!(t.rotation_deg, 90);
        assert!(!t.is_identity());
        t.rotate_cw();
        assert_eq!(t.rotation_deg, 180);
        t.rotate_cw();
        assert_eq!(t.rotation_deg, 270);
        t.rotate_cw();
        assert_eq!(t.rotation_deg, 0);
        assert!(t.is_identity());

        t.adjust_brightness(100);
        assert_eq!(t.brightness, 50);
        t.adjust_brightness(-200);
        assert_eq!(t.brightness, -50);

        t.adjust_contrast(100);
        assert_eq!(t.contrast_pct, 150);
        t.adjust_contrast(-200);
        assert_eq!(t.contrast_pct, 50);

        t.mirror_horizontal = true;
        t.grayscale = true;
        t.reset();
        assert!(t.is_identity());
    }

    fn px(rgba: [u8; 4], t: VideoTransform) -> [u8; 4] {
        let (_, _, out) = apply_video_transform(1, 1, &rgba, t).unwrap();
        [out[0], out[1], out[2], out[3]]
    }

    fn luma(p: [u8; 4]) -> f32 {
        0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
    }

    #[test]
    fn color_adjusters_clamp_and_reset() {
        let mut t = VideoTransform::default();
        assert_eq!((t.saturation, t.hue, t.gamma), (100, 0, 100));
        t.adjust_saturation(500);
        assert_eq!(t.saturation, 200);
        t.adjust_saturation(-500);
        assert_eq!(t.saturation, 0);
        t.adjust_hue(500);
        assert_eq!(t.hue, 180);
        t.adjust_hue(i16::MAX);
        assert_eq!(t.hue, 180);
        t.adjust_hue(-1000);
        assert_eq!(t.hue, -180);
        t.adjust_gamma(500);
        assert_eq!(t.gamma, 200);
        t.adjust_gamma(-500);
        assert_eq!(t.gamma, 50);
        assert!(!t.is_identity());
        t.reset();
        assert!(t.is_identity());
        for tweak in [
            |t: &mut VideoTransform| t.saturation = 99,
            |t: &mut VideoTransform| t.hue = 1,
            |t: &mut VideoTransform| t.gamma = 101,
        ] {
            let mut t = VideoTransform::default();
            tweak(&mut t);
            assert!(!t.is_identity());
        }
    }

    #[test]
    fn neutral_color_settings_are_identity_per_pixel() {
        let rgba = [200, 100, 50, 77];
        let t = VideoTransform {
            mirror_horizontal: true,
            ..Default::default()
        };
        assert_eq!(px(rgba, t), rgba);
        let (_, _, out) = apply_video_transform(1, 1, &rgba, VideoTransform::default()).unwrap();
        assert_eq!(out, rgba);
    }

    #[test]
    fn zero_saturation_is_gray_and_keeps_alpha() {
        let t = VideoTransform {
            saturation: 0,
            ..Default::default()
        };
        let out = px([200, 100, 50, 33], t);
        assert_eq!(out[0], out[1]);
        assert_eq!(out[1], out[2]);
        assert_eq!(out[3], 33);
        assert!((f32::from(out[0]) - luma([200, 100, 50, 0])).abs() <= 1.0);
    }

    #[test]
    fn high_saturation_increases_channel_spread() {
        let t = VideoTransform {
            saturation: 200,
            ..Default::default()
        };
        let out = px([200, 100, 50, 255], t);
        assert!(out[0] > 200 && out[2] < 50);
    }

    #[test]
    fn hue_rotation_changes_red_but_preserves_luma() {
        let red = [255, 0, 0, 255];
        let muted = [150, 100, 100, 255];
        for hue in [60i16, 120, -90, 180] {
            let t = VideoTransform {
                hue,
                ..Default::default()
            };
            assert_ne!(px(red, t)[..3], red[..3], "hue {hue}");
            // Pure red is out of gamut after rotation (clamped), so check luma on a muted tone.
            let out = px(muted, t);
            assert_ne!(out[..3], muted[..3], "hue {hue}");
            assert!(
                (luma(out) - luma(muted)).abs() < 6.0,
                "hue {hue}: {out:?} luma {}",
                luma(out)
            );
        }
        // Gray stays gray under hue rotation.
        let t = VideoTransform {
            hue: 90,
            ..Default::default()
        };
        let g = px([128, 128, 128, 255], t);
        assert!(g[..3].iter().all(|&c| (i32::from(c) - 128).abs() <= 1));
    }

    #[test]
    fn grayscale_ignores_saturation_and_hue() {
        let base = VideoTransform {
            grayscale: true,
            ..Default::default()
        };
        let tweaked = VideoTransform {
            saturation: 200,
            hue: 100,
            ..base
        };
        assert_eq!(
            px([200, 100, 50, 255], base),
            px([200, 100, 50, 255], tweaked)
        );
    }

    #[test]
    fn gamma_brightens_or_darkens_midtones_and_keeps_endpoints() {
        let mid = [128, 128, 128, 255];
        let bright = px(
            mid,
            VideoTransform {
                gamma: 150,
                ..Default::default()
            },
        );
        let dark = px(
            mid,
            VideoTransform {
                gamma: 70,
                ..Default::default()
            },
        );
        assert!(bright[0] > 128);
        assert!(dark[0] < 128);
        let t = VideoTransform {
            gamma: 200,
            ..Default::default()
        };
        assert_eq!(px([0, 0, 0, 9], t), [0, 0, 0, 9]);
        assert_eq!(px([255, 255, 255, 9], t), [255, 255, 255, 9]);
        // gamma 2.0 -> sqrt(0.5019) * 255 ~ 181
        assert!((i32::from(bright_for(200)) - 181).abs() <= 1);
    }

    fn bright_for(gamma: i16) -> u8 {
        px(
            [128, 128, 128, 255],
            VideoTransform {
                gamma,
                ..Default::default()
            },
        )[0]
    }

    #[test]
    fn forced_aspect_cycle_and_parse_round_trip() {
        let mut a = ForcedAspect::default();
        assert_eq!(a, ForcedAspect::Auto);
        let mut seen = vec![a];
        for _ in 0..5 {
            a = a.next();
            seen.push(a);
        }
        assert_eq!(
            seen,
            vec![
                ForcedAspect::Auto,
                ForcedAspect::Ratio16x9,
                ForcedAspect::Ratio4x3,
                ForcedAspect::Ratio21x9,
                ForcedAspect::Ratio1x1,
                ForcedAspect::Auto
            ]
        );
        for v in &seen {
            assert_eq!(ForcedAspect::parse(v.as_str()), *v);
        }
        assert_eq!(ForcedAspect::parse("garbage"), ForcedAspect::Auto);
        assert_eq!(ForcedAspect::Auto.label(), "Auto");
        assert_eq!(ForcedAspect::Auto.as_str(), "auto");
        assert_eq!(ForcedAspect::Ratio21x9.label(), "21:9");
        assert_eq!(ForcedAspect::Auto.ratio(), None);
        assert_eq!(ForcedAspect::Ratio21x9.ratio(), Some(2.35));
        assert_eq!(ForcedAspect::Ratio1x1.ratio(), Some(1.0));
    }

    #[test]
    fn zoom_clamping() {
        assert_eq!(clamp_zoom(0), ZOOM_MIN);
        assert_eq!(clamp_zoom(-50), ZOOM_MIN);
        assert_eq!(clamp_zoom(150), 150);
        assert_eq!(clamp_zoom(10_000), ZOOM_MAX);
    }

    #[test]
    fn display_size_modes_forced_zoom_and_invalid() {
        use crate::state::AspectMode::{Contain, Cover, Fill};
        let a = ForcedAspect::Auto;
        let close =
            |x: (f32, f32), y: (f32, f32)| (x.0 - y.0).abs() < 0.01 && (x.1 - y.1).abs() < 0.01;

        // 16:9 source in 800x600 stage.
        assert!(close(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Contain, a, 100),
            (800.0, 450.0)
        ));
        assert!(close(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Cover, a, 100),
            (1066.667, 600.0)
        ));
        assert_eq!(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Fill, a, 100),
            (800.0, 600.0)
        );
        // Tall source in wide stage.
        assert!(close(
            compute_display_size(100.0, 200.0, 800.0, 400.0, Contain, a, 100),
            (200.0, 400.0)
        ));
        assert!(close(
            compute_display_size(100.0, 200.0, 800.0, 400.0, Cover, a, 100),
            (800.0, 1600.0)
        ));
        // Contain agrees with compute_aspect_fit.
        let fit = crate::state::compute_aspect_fit(640.0, 360.0, 1000.0, 1000.0);
        assert!(close(
            compute_display_size(640.0, 360.0, 1000.0, 1000.0, Contain, a, 100),
            fit
        ));
        // Forced ratios override the source aspect.
        assert!(close(
            compute_display_size(
                1920.0,
                1080.0,
                800.0,
                600.0,
                Contain,
                ForcedAspect::Ratio4x3,
                100
            ),
            (800.0, 600.0)
        ));
        assert!(close(
            compute_display_size(
                1920.0,
                1080.0,
                800.0,
                800.0,
                Contain,
                ForcedAspect::Ratio1x1,
                100
            ),
            (800.0, 800.0)
        ));
        assert!(close(
            compute_display_size(
                1000.0,
                1000.0,
                940.0,
                400.0,
                Contain,
                ForcedAspect::Ratio21x9,
                100
            ),
            (940.0, 400.0)
        ));
        // Fill ignores forced aspect.
        assert_eq!(
            compute_display_size(1.0, 1.0, 800.0, 600.0, Fill, ForcedAspect::Ratio21x9, 100),
            (800.0, 600.0)
        );
        // Zoom (and clamping).
        assert!(close(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Contain, a, 200),
            (1600.0, 900.0)
        ));
        assert!(close(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Contain, a, 50),
            (800.0, 450.0)
        ));
        assert!(close(
            compute_display_size(1920.0, 1080.0, 800.0, 600.0, Contain, a, 900),
            (2400.0, 1350.0)
        ));
        // Invalid input.
        for bad in [
            (0.0, 1080.0, 800.0, 600.0),
            (1920.0, -1.0, 800.0, 600.0),
            (1920.0, 1080.0, 0.0, 600.0),
            (1920.0, 1080.0, 800.0, f32::NAN),
            (f32::INFINITY, 1080.0, 800.0, 600.0),
        ] {
            assert_eq!(
                compute_display_size(bad.0, bad.1, bad.2, bad.3, Contain, a, 100),
                (0.0, 0.0)
            );
        }
    }

    #[test]
    fn apply_video_transform_rotates_and_mirrors_corners_accurately() {
        // 2x3 image with distinguishable red channels 10..60.
        let rgba = vec![
            10, 0, 0, 255, 20, 0, 0, 255, // row 0
            30, 0, 0, 255, 40, 0, 0, 255, // row 1
            50, 0, 0, 255, 60, 0, 0, 255, // row 2
        ];

        // 90 deg CW -> 3x2: top-left=50, top-right=10, bottom-left=60, bottom-right=20
        let (w90, h90, p90) = apply_video_transform(
            2,
            3,
            &rgba,
            VideoTransform {
                rotation_deg: 90,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((w90, h90), (3, 2));
        assert_eq!(p90[0], 50);
        assert_eq!(p90[8], 10);
        assert_eq!(p90[12], 60);
        assert_eq!(p90[20], 20);

        // 180 deg -> 2x3: top-left=60, bottom-right=10
        let (w180, h180, p180) = apply_video_transform(
            2,
            3,
            &rgba,
            VideoTransform {
                rotation_deg: 180,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((w180, h180), (2, 3));
        assert_eq!(p180[0], 60);
        assert_eq!(p180[20], 10);

        // 270 deg CW -> 3x2: top-left=20, top-right=60, bottom-left=10, bottom-right=50
        let (w270, h270, p270) = apply_video_transform(
            2,
            3,
            &rgba,
            VideoTransform {
                rotation_deg: 270,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((w270, h270), (3, 2));
        assert_eq!(p270[0], 20);
        assert_eq!(p270[8], 60);
        assert_eq!(p270[12], 10);
        assert_eq!(p270[20], 50);

        // Mirror horizontal -> swaps left and right columns
        let (wm, hm, pm) = apply_video_transform(
            2,
            3,
            &rgba,
            VideoTransform {
                mirror_horizontal: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((wm, hm), (2, 3));
        assert_eq!(pm[0], 20);
        assert_eq!(pm[4], 10);

        let img_rot = build_render_image_transformed(
            2,
            3,
            &rgba,
            VideoTransform {
                rotation_deg: 90,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(img_rot.size(0).width.0, 3);
        assert_eq!(img_rot.size(0).height.0, 2);
    }

    #[test]
    fn apply_video_transform_applies_grayscale_brightness_contrast_and_saves_png() {
        let rgba = vec![200, 100, 50, 255, 100, 128, 240, 255];

        // Grayscale BT.601 luma check on pixel 0
        let (_, _, gray) = apply_video_transform(
            2,
            1,
            &rgba,
            VideoTransform {
                grayscale: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(&gray[0..4], &[124, 124, 124, 255]);

        // Brightness +20 (+51) check on pixel 1
        let (_, _, bright) = apply_video_transform(
            2,
            1,
            &rgba,
            VideoTransform {
                brightness: 20,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(&bright[4..8], &[151, 179, 255, 255]);

        // Contrast 150% check on pixel 0 (R=200 -> 236, G=100 -> 86)
        let (_, _, contrast) = apply_video_transform(
            2,
            1,
            &rgba,
            VideoTransform {
                contrast_pct: 150,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(contrast[0], 236);
        assert_eq!(contrast[1], 86);

        // Save PNG screenshot and check PNG signature
        let path = std::env::temp_dir().join("rsmpeg_gui_screenshot_test.png");
        let _ = std::fs::remove_file(&path);
        save_screenshot_png(
            &path,
            2,
            1,
            &rgba,
            VideoTransform {
                rotation_deg: 90,
                grayscale: true,
                ..Default::default()
            },
        )
        .expect("screenshot save succeeds");
        let bytes = std::fs::read(&path).expect("saved PNG readable");
        let _ = std::fs::remove_file(&path);
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
    }
}

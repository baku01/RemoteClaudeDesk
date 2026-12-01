//! Screenshots, sized for what they cost.
//!
//! Claude reads an image as `⌈w/28⌉ × ⌈h/28⌉` tokens, and the model or Claude Code shrink
//! anything larger than their limits on their own, which would move every point Claude names
//! away from where we click. So screenshots are shrunk here to at most 1280×800 (about 1,300
//! tokens), the range Anthropic's computer-use demo recommends (`tools/computer.py`, MIT), and
//! points in them are mapped back to the screen exactly. Small text is read with a zoom into a
//! region of the full-resolution capture instead of a bigger screenshot.

use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use image::{imageops, RgbaImage};

use crate::protocol::Image;

pub const MAX_WIDTH: u32 = 1280;
pub const MAX_HEIGHT: u32 = 800;

/// How the last screenshot lies on the screen, to turn its points into mouse positions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// `xcap` monitor id, so a zoom captures the same screen.
    pub monitor: u32,
    /// The monitor's top-left corner, in screen units.
    pub origin: (i32, i32),
    /// The monitor's size in screen units (physical pixels on Windows, points on macOS).
    pub screen_size: (u32, u32),
    /// The size of the picture Claude saw.
    pub shown: (u32, u32),
}

impl Mapping {
    /// A point of the screenshot as a mouse position.
    pub fn to_screen(self, x: i32, y: i32) -> (i32, i32) {
        let (sx, sy) = self.scale();
        let x = (x.clamp(0, self.shown.0 as i32 - 1) as f64 + 0.5) * sx;
        let y = (y.clamp(0, self.shown.1 as i32 - 1) as f64 + 0.5) * sy;
        (self.origin.0 + x as i32, self.origin.1 + y as i32)
    }

    fn scale(self) -> (f64, f64) {
        (
            self.screen_size.0 as f64 / self.shown.0 as f64,
            self.screen_size.1 as f64 / self.shown.1 as f64,
        )
    }
}

/// The largest size with `w`×`h`'s proportions that fits in `max_w`×`max_h`, never larger.
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w <= max_w && h <= max_h {
        return (w.max(1), h.max(1));
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
    (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    )
}

/// Image tokens Claude is charged, per Anthropic's vision documentation.
#[cfg(test)]
fn tokens(w: u32, h: u32) -> u32 {
    w.div_ceil(28) * h.div_ceil(28)
}

fn shrink(image: &RgbaImage, max_w: u32, max_h: u32) -> RgbaImage {
    let (w, h) = fit(image.width(), image.height(), max_w, max_h);
    if (w, h) == image.dimensions() {
        image.clone()
    } else {
        // Catmull-Rom keeps small UI text legible at a fraction of Lanczos' cost.
        imageops::resize(image, w, h, imageops::FilterType::CatmullRom)
    }
}

/// PNG keeps text crisp; tokens depend on the size, not the bytes.
fn encode(image: &RgbaImage) -> Result<Image> {
    let mut png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    );
    image::ImageEncoder::write_image(
        encoder,
        image.as_raw(),
        image.width(),
        image.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(Image {
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(png),
    })
}

/// The monitor that shows `point` (a window's center), or the main one.
fn monitor_at(point: Option<(i32, i32)>) -> Result<xcap::Monitor> {
    if let Some((x, y)) = point {
        if let Ok(m) = xcap::Monitor::from_point(x, y) {
            return Ok(m);
        }
    }
    let monitors = xcap::Monitor::all().context("listing the screens")?;
    let primary = monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
    monitors.into_iter().nth(primary).ok_or_else(|| anyhow!("no screen found"))
}

fn capture(monitor: &xcap::Monitor) -> Result<RgbaImage> {
    monitor.capture_image().map_err(|e| {
        anyhow!(
            "could not capture the screen ({e}). On macOS the app needs Screen Recording permission \
             (System Settings → Privacy & Security), and the remote user must restart it after granting it."
        )
    })
}

pub struct Shot {
    pub image: Image,
    pub mapping: Mapping,
    pub text: String,
}

/// The whole monitor showing `point`, shrunk to fit 1280×800.
pub fn screenshot(point: Option<(i32, i32)>) -> Result<Shot> {
    let monitor = monitor_at(point)?;
    let full = capture(&monitor)?;
    let shown = shrink(&full, MAX_WIDTH, MAX_HEIGHT);
    let mapping = Mapping {
        monitor: monitor.id()?,
        origin: (monitor.x()?, monitor.y()?),
        screen_size: (monitor.width()?, monitor.height()?),
        shown: shown.dimensions(),
    };
    let screens = xcap::Monitor::all().map(|m| m.len()).unwrap_or(1);
    let which = if screens > 1 {
        format!(
            " (screen {} of {screens}, the one with the focused window)",
            monitor.name().unwrap_or_default()
        )
    } else {
        String::new()
    };
    let text = format!(
        "Screenshot{which}, {}x{} pixels. x/y in screen_act refer to this image until the next screenshot. \
         For small text, zoom with region [x1, y1, x2, y2] instead of guessing.",
        shown.width(),
        shown.height()
    );
    Ok(Shot {
        image: encode(&shown)?,
        mapping,
        text,
    })
}

/// `region` (`[x1, y1, x2, y2]` in the last screenshot) at the screen's full resolution.
pub fn zoom(last: &Mapping, region: [i32; 4]) -> Result<(Image, String)> {
    let [x1, y1, x2, y2] = region;
    let (x1, x2) = (x1.min(x2).max(0), x1.max(x2).min(last.shown.0 as i32));
    let (y1, y2) = (y1.min(y2).max(0), y1.max(y2).min(last.shown.1 as i32));
    if x2 - x1 < 4 || y2 - y1 < 4 {
        bail!(
            "region must be [x1, y1, x2, y2] inside the last screenshot ({}x{})",
            last.shown.0,
            last.shown.1
        );
    }
    let monitor = xcap::Monitor::all()?
        .into_iter()
        .find(|m| m.id().ok() == Some(last.monitor))
        .ok_or_else(|| anyhow!("that screen is gone; take a new screenshot"))?;
    let full = capture(&monitor)?;
    // Pixels of the full capture per pixel of the picture Claude saw.
    let rx = full.width() as f64 / last.shown.0 as f64;
    let ry = full.height() as f64 / last.shown.1 as f64;
    let (px, py) = ((x1 as f64 * rx) as u32, (y1 as f64 * ry) as u32);
    let pw = (((x2 - x1) as f64 * rx) as u32).min(full.width() - px).max(1);
    let ph = (((y2 - y1) as f64 * ry) as u32).min(full.height() - py).max(1);
    let crop = imageops::crop_imm(&full, px, py, pw, ph).to_image();
    let shown = shrink(&crop, MAX_WIDTH, MAX_HEIGHT);
    let factor = shown.width() as f64 / (x2 - x1) as f64;
    let text = format!(
        "Region [{x1}, {y1}, {x2}, {y2}] of the last screenshot, magnified {factor:.1}x ({}x{} pixels). \
         x/y in screen_act still refer to the last full screenshot.",
        shown.width(),
        shown.height()
    );
    Ok((encode(&shown)?, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshots_fit_the_token_budget() {
        assert_eq!(fit(1920, 1080, MAX_WIDTH, MAX_HEIGHT), (1280, 720));
        assert_eq!(fit(2560, 1600, MAX_WIDTH, MAX_HEIGHT), (1280, 800));
        assert_eq!(fit(3024, 1964, MAX_WIDTH, MAX_HEIGHT), (1232, 800));
        assert_eq!(fit(1024, 768, MAX_WIDTH, MAX_HEIGHT), (1024, 768));
        assert_eq!(tokens(1280, 720), 46 * 26);
        assert!(tokens(1280, 800) <= 1_350);
        assert_eq!(tokens(400, 300), 165);
    }

    #[test]
    fn points_map_back_to_the_screen() {
        // A 2560x1440 monitor at x = -2560 (left of the main one), shown at 1280x720.
        let m = Mapping {
            monitor: 2,
            origin: (-2560, 0),
            screen_size: (2560, 1440),
            shown: (1280, 720),
        };
        assert_eq!(m.to_screen(0, 0), (-2559, 1));
        assert_eq!(m.to_screen(640, 360), (-1279, 721));
        // Out-of-range points stay on that screen.
        assert_eq!(m.to_screen(5000, -10), (-1, 1));
        // macOS: a Retina screen of 1512x982 points, captured at 3024x1964 and shown at 1232x800.
        let mac = Mapping {
            monitor: 1,
            origin: (0, 0),
            screen_size: (1512, 982),
            shown: (1232, 800),
        };
        assert_eq!(mac.to_screen(616, 400), (756, 491));
    }
}

//! Images for Claude: what `read` returns for an image file, and what the person attaches to a
//! prompt. Decoded and re-encoded here, in Rust, with no other program.
//!
//! The policy is Claude Code's (its `maxWidth`/`maxHeight` 2000 and `targetRawSize` 3.75 MB,
//! which is 5 MB once in base64, the most any Claude endpoint takes):
//! - PNG, JPEG, GIF and WebP within those limits go as they are, byte for byte.
//! - Anything larger is scaled down to fit 2000×2000 and re-encoded: JPEG stays JPEG, the rest
//!   becomes PNG. Still too heavy, it becomes JPEG at falling quality, and at last 1000 px wide.
//! - BMP and TIFF, which the API does not take, are converted the same way.
//! - Whatever is still over 512 KB then gets the best JPEG quality that fits 512 KB, found in
//!   five halvings (Claude Code's second target): an upload a tenth the size, and the same
//!   image tokens, which depend on the pixels only. If no quality fits, it stays as it was.
//! - When the size changed, a note tells Claude how to map coordinates back to the original,
//!   as Claude Code's `[Image: original WxH, displayed at wxh. …]` does.

use std::io::Cursor;

use anyhow::{bail, Context as _, Result};
use base64::Engine as _;
use image::{DynamicImage, GenericImageView as _, ImageDecoder as _, ImageFormat, ImageReader, Limits, RgbImage};

use crate::protocol::Image;

/// What Claude is sent at most: the longest side, and the encoded bytes before base64; and
/// the size worth getting under with a lower JPEG quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_side: u32,
    pub max_bytes: usize,
    pub soft_bytes: usize,
}

impl Budget {
    pub const CLAUDE: Budget = Budget {
        max_side: 2000,
        max_bytes: 3_932_160,
        soft_bytes: 512_000,
    };
}

/// Files larger than this are not read at all.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Larger images are refused before decoding (a few bytes of PNG can claim gigapixels).
const MAX_DECODED_SIDE: u32 = 20_000;
const MAX_DECODED_BYTES: u64 = 1024 * 1024 * 1024;
/// The last resort's width (Claude Code's).
const LAST_RESORT_WIDTH: u32 = 1000;
const JPEG_QUALITIES: [u8; 4] = [80, 60, 40, 20];

/// An image ready for the Messages API, and what became of it on the way.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub image: Image,
    /// The file's format: `PNG`, `JPEG`, …
    pub source_format: &'static str,
    /// The file's size in bytes.
    pub source_bytes: usize,
    /// Width and height of the original, upright.
    pub original: (u32, u32),
    /// Width and height of what Claude sees.
    pub sent: (u32, u32),
}

impl Prepared {
    /// Claude Code's note for a scaled image, so coordinates can be mapped back; `None` when
    /// Claude sees the original size.
    pub fn scale_note(&self) -> Option<String> {
        let ((ow, oh), (sw, sh)) = (self.original, self.sent);
        if (ow, oh) == (sw, sh) || sw == 0 || sh == 0 {
            return None;
        }
        let factor = f64::from(ow) / f64::from(sw);
        Some(format!(
            "[Image: original {ow}x{oh}, displayed at {sw}x{sh}. Multiply coordinates by {factor:.2} to map to original image.]"
        ))
    }

    /// One line about the image for the tool result, e.g.
    /// `Image photo.jpg: JPEG, 4032x3024, 3.1 MB. Sent as image/jpeg at 2000x1500.`
    pub fn describe(&self, label: &str) -> String {
        let (ow, oh) = self.original;
        let mut out = format!(
            "Image {label}: {}, {ow}x{oh}, {}.",
            self.source_format,
            size_label(self.source_bytes)
        );
        if self.sent != self.original || !self.image.media_type.ends_with(&self.source_format.to_ascii_lowercase()) {
            let (sw, sh) = self.sent;
            out.push_str(&format!(" Sent as {} at {sw}x{sh}.", self.image.media_type));
        }
        if let Some(note) = self.scale_note() {
            out.push('\n');
            out.push_str(&note);
        }
        out
    }
}

/// The image format of a file from its first bytes, among those this module reads; `None` for
/// anything else (text, PDF, SVG, …). A dozen bytes are enough.
pub fn sniff(header: &[u8]) -> Option<ImageFormat> {
    let format = image::guess_format(header).ok()?;
    matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP | ImageFormat::Bmp | ImageFormat::Tiff
    )
    .then_some(format)
}

/// `bytes` (a whole image file) as Claude should get it, within `Budget::CLAUDE`.
pub fn prepare(bytes: &[u8]) -> Result<Prepared> {
    prepare_within(bytes, Budget::CLAUDE)
}

pub fn prepare_within(bytes: &[u8], budget: Budget) -> Result<Prepared> {
    let prepared = within_hard_limits(bytes, budget)?;
    Ok(under_soft_target(prepared, budget))
}

/// The best JPEG quality from 1 to 90 that fits `soft_bytes`, in five halvings; the image as
/// it was when it is small enough already or fits at no quality. (An animated GIF keeps its
/// first frame, the only one the API reads anyway.)
fn under_soft_target(prepared: Prepared, budget: Budget) -> Prepared {
    let Some(data) = prepared.image.bytes() else { return prepared };
    if data.len() <= budget.soft_bytes {
        return prepared;
    }
    let Ok(picture) = image::load_from_memory(&data) else {
        return prepared;
    };
    let (mut low, mut high) = (1u8, 90u8);
    let mut best: Option<Vec<u8>> = None;
    for _ in 0..5 {
        if low > high {
            break;
        }
        let quality = low + (high - low) / 2;
        match jpeg(&picture, quality) {
            Ok(encoded) if encoded.len() <= budget.soft_bytes => {
                best = Some(encoded);
                low = quality + 1;
            }
            Ok(_) => high = quality.saturating_sub(1),
            Err(_) => return prepared,
        }
    }
    match best {
        Some(encoded) if encoded.len() < data.len() => Prepared {
            image: encode_base64(JPEG, &encoded),
            ..prepared
        },
        _ => prepared,
    }
}

fn within_hard_limits(bytes: &[u8], budget: Budget) -> Result<Prepared> {
    let format = sniff(bytes).context("not an image this app reads (PNG, JPEG, GIF, WebP, BMP or TIFF)")?;
    let source_format = format_name(format);
    let (width, height) = reader(bytes, format)
        .into_dimensions()
        .with_context(|| format!("cannot read this {source_format} image"))?;
    if width == 0 || height == 0 {
        bail!("the {source_format} image is empty ({width}x{height})");
    }

    // Already acceptable: the very bytes of the file.
    if let Some(media_type) = api_media_type(format) {
        if bytes.len() <= budget.max_bytes && width <= budget.max_side && height <= budget.max_side {
            return Ok(Prepared {
                image: encode_base64(media_type, bytes),
                source_format,
                source_bytes: bytes.len(),
                original: (width, height),
                sent: (width, height),
            });
        }
    }

    let mut decoder = reader(bytes, format)
        .into_decoder()
        .with_context(|| format!("cannot decode this {source_format} image"))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder).with_context(|| format!("cannot decode this {source_format} image"))?;
    picture.apply_orientation(orientation);
    let original = picture.dimensions();

    let mut sent = picture;
    if sent.width() > budget.max_side || sent.height() > budget.max_side {
        sent = sent.resize(budget.max_side, budget.max_side, image::imageops::FilterType::CatmullRom);
    }
    let prepared = |media_type: &'static str, data: &[u8], sent: (u32, u32)| Prepared {
        image: encode_base64(media_type, data),
        source_format,
        source_bytes: bytes.len(),
        original,
        sent,
    };

    // The source's own kind first: a photo stays JPEG, a screenshot or drawing becomes PNG.
    let first = if format == ImageFormat::Jpeg {
        (JPEG, jpeg(&sent, JPEG_QUALITIES[0])?)
    } else {
        (PNG, png(&sent)?)
    };
    if first.1.len() <= budget.max_bytes {
        return Ok(prepared(first.0, &first.1, sent.dimensions()));
    }
    for quality in JPEG_QUALITIES {
        let data = jpeg(&sent, quality)?;
        if data.len() <= budget.max_bytes {
            return Ok(prepared(JPEG, &data, sent.dimensions()));
        }
    }
    let width = sent.width().min(LAST_RESORT_WIDTH);
    let height = (u64::from(sent.height()) * u64::from(width) / u64::from(sent.width().max(1))).max(1) as u32;
    let small = sent.resize_exact(width, height, image::imageops::FilterType::Triangle);
    let data = jpeg(&small, *JPEG_QUALITIES.last().unwrap_or(&20))?;
    if data.len() > budget.max_bytes {
        bail!(
            "the image is still too large for Claude after compressing it ({})",
            size_label(data.len())
        );
    }
    Ok(prepared(JPEG, &data, small.dimensions()))
}

const PNG: &str = "image/png";
const JPEG: &str = "image/jpeg";

fn reader(bytes: &[u8], format: ImageFormat) -> ImageReader<Cursor<&[u8]>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODED_SIDE);
    limits.max_image_height = Some(MAX_DECODED_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    reader
}

/// The formats the Messages API takes as they are.
fn api_media_type(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some(PNG),
        ImageFormat::Jpeg => Some(JPEG),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Tiff => "TIFF",
        _ => "image",
    }
}

fn encode_base64(media_type: &str, data: &[u8]) -> Image {
    Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(data),
    }
}

fn png(picture: &DynamicImage) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    // 16-bit and float images become 8-bit: the model sees no difference, the bytes halve.
    let picture = if picture.color().has_alpha() {
        DynamicImage::ImageRgba8(picture.to_rgba8())
    } else {
        DynamicImage::ImageRgb8(picture.to_rgb8())
    };
    picture
        .write_with_encoder(PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive))
        .context("cannot encode the image as PNG")?;
    Ok(out)
}

fn jpeg(picture: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(on_white(picture))
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality))
        .context("cannot encode the image as JPEG")?;
    Ok(out)
}

/// JPEG has no transparency: transparent pixels become white, as on a page.
fn on_white(picture: &DynamicImage) -> RgbImage {
    if !picture.color().has_alpha() {
        return picture.to_rgb8();
    }
    let rgba = picture.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend = |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

/// `850 bytes`, `12.3 KB`, `4.5 MB`.
pub fn size_label(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} bytes")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView as _, Rgb, RgbImage, Rgba, RgbaImage};

    fn encode(picture: DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    fn gradient(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 128])))
    }

    /// Noise does not compress: the way to go over a byte budget with a small image.
    fn noise(w: u32, h: u32) -> DynamicImage {
        let mut state = 0x1234_5678_u32;
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |_, _| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let [a, b, c, _] = state.to_le_bytes();
            Rgb([a, b, c])
        }))
    }

    fn decoded(prepared: &Prepared) -> DynamicImage {
        let bytes = prepared.image_bytes();
        image::load_from_memory(&bytes).unwrap()
    }

    impl Prepared {
        fn image_bytes(&self) -> Vec<u8> {
            self.image.bytes().unwrap()
        }
    }

    #[test]
    fn sniffs_images_by_content_only() {
        let png = encode(gradient(4, 4), ImageFormat::Png);
        assert_eq!(sniff(&png), Some(ImageFormat::Png));
        assert_eq!(sniff(&encode(gradient(4, 4), ImageFormat::Jpeg)), Some(ImageFormat::Jpeg));
        assert_eq!(sniff(&encode(gradient(4, 4), ImageFormat::Bmp)), Some(ImageFormat::Bmp));
        assert_eq!(sniff(b"fn main() {}\n"), None);
        assert_eq!(sniff(b"%PDF-1.7\n"), None);
        assert_eq!(sniff(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"), None);
        assert!(prepare(b"just text").is_err());
    }

    #[test]
    fn a_small_image_goes_byte_for_byte() {
        let png = encode(gradient(64, 32), ImageFormat::Png);
        let prepared = prepare(&png).unwrap();
        assert_eq!(prepared.image.media_type, "image/png");
        assert_eq!(prepared.image_bytes(), png);
        assert_eq!((prepared.original, prepared.sent), ((64, 32), (64, 32)));
        assert_eq!(prepared.scale_note(), None);
        assert_eq!(
            prepared.describe("a.png"),
            format!("Image a.png: PNG, 64x32, {}.", size_label(png.len()))
        );
    }

    #[test]
    fn a_large_image_is_scaled_to_fit_and_says_by_how_much() {
        let budget = Budget {
            max_side: 100,
            max_bytes: 1 << 20,
            soft_bytes: 1 << 20,
        };
        let png = encode(gradient(300, 120), ImageFormat::Png);
        let prepared = prepare_within(&png, budget).unwrap();
        assert_eq!(prepared.image.media_type, "image/png");
        assert_eq!(prepared.original, (300, 120));
        assert_eq!(prepared.sent, (100, 40));
        assert_eq!(decoded(&prepared).dimensions(), (100, 40));
        assert_eq!(
            prepared.scale_note().unwrap(),
            "[Image: original 300x120, displayed at 100x40. Multiply coordinates by 3.00 to map to original image.]"
        );

        // A photo stays a JPEG.
        let jpeg = encode(gradient(300, 120), ImageFormat::Jpeg);
        let prepared = prepare_within(&jpeg, budget).unwrap();
        assert_eq!(prepared.image.media_type, "image/jpeg");
        assert_eq!(prepared.sent, (100, 40));
    }

    #[test]
    fn formats_the_api_does_not_take_become_png() {
        let bmp = encode(gradient(20, 10), ImageFormat::Bmp);
        let prepared = prepare(&bmp).unwrap();
        assert_eq!(prepared.source_format, "BMP");
        assert_eq!(prepared.image.media_type, "image/png");
        assert_eq!(decoded(&prepared).dimensions(), (20, 10));
        assert!(prepared.describe("x.bmp").contains("Sent as image/png at 20x10."));
    }

    #[test]
    fn too_many_bytes_fall_back_to_jpeg_within_the_budget() {
        let png = encode(noise(200, 200), ImageFormat::Png);
        let budget = Budget {
            max_side: 2000,
            max_bytes: 40_000,
            soft_bytes: 40_000,
        };
        assert!(png.len() > budget.max_bytes);
        let prepared = prepare_within(&png, budget).unwrap();
        assert_eq!(prepared.image.media_type, "image/jpeg");
        assert!(prepared.image_bytes().len() <= budget.max_bytes);
        assert_eq!(decoded(&prepared).dimensions(), prepared.sent);
    }

    #[test]
    fn over_the_soft_target_a_lower_jpeg_quality_is_found() {
        // Within the hard limits, so the PNG would go as it is; but heavier than the soft target.
        let png = encode(noise(160, 160), ImageFormat::Png);
        let budget = Budget {
            max_side: 2000,
            max_bytes: 1 << 20,
            soft_bytes: 30_000,
        };
        assert!(png.len() > budget.soft_bytes);
        let prepared = prepare_within(&png, budget).unwrap();
        assert_eq!(prepared.image.media_type, "image/jpeg");
        assert!(prepared.image_bytes().len() <= budget.soft_bytes);
        assert_eq!((prepared.original, prepared.sent), ((160, 160), (160, 160)));

        // A target nothing fits: the image stays as it was.
        let impossible = Budget { soft_bytes: 10, ..budget };
        assert_eq!(prepare_within(&png, impossible).unwrap().image_bytes(), png);
    }

    #[test]
    fn transparency_becomes_white_in_jpeg() {
        let clear = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba([0, 0, 0, 0])));
        assert_eq!(on_white(&clear).get_pixel(0, 0).0, [255, 255, 255]);
        let solid = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba([10, 20, 30, 255])));
        assert_eq!(on_white(&solid).get_pixel(1, 1).0, [10, 20, 30]);
    }

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(size_label(850), "850 bytes");
        assert_eq!(size_label(12_595), "12.3 KB");
        assert_eq!(size_label(4_718_592), "4.5 MB");
    }
}

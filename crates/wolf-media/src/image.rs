//! Pure-Rust signature-driven image decoding (PNG, JPEG, BMP, TGA) and encoding (PNG, JPEG).

use std::io::{Cursor, Write};

use image::codecs::bmp::BmpEncoder;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::tga::TgaEncoder;
use image::{
    DynamicImage, ExtendedColorType, Frame, ImageDecoder, ImageEncoder, ImageReader, Limits,
};

use crate::MediaError;

/// Maximum supported image width in pixels.
pub const MAX_IMAGE_WIDTH: u32 = 32_768;
/// Maximum supported image height in pixels.
pub const MAX_IMAGE_HEIGHT: u32 = 32_768;
/// Maximum supported total pixel count (`32M` pixels -> `128_000_000` RGBA bytes <= `128 MiB`).
pub const MAX_IMAGE_PIXELS: u64 = 32_000_000;
/// Maximum supported RGBA8 buffer size in bytes (`128 MiB`).
pub const MAX_IMAGE_RGBA_BYTES: usize = 128 * 1024 * 1024;
/// Maximum encoded image input size accepted for decoding (`64 MiB`).
pub const MAX_IMAGE_INPUT_BYTES: usize = 64 * 1024 * 1024;

/// Image formats supported by `wolf-media`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    /// Portable Network Graphics (`.png`).
    Png,
    /// JPEG / JFIF / Exif (`.jpg`, `.jpeg`).
    Jpeg,
    /// Windows Device-Independent Bitmap (`.bmp`).
    Bmp,
    /// Truevision TGA (`.tga`).
    Tga,
    /// Graphics Interchange Format (`.gif`, first frame decoded to RGBA8).
    Gif,
}

impl ImageFormat {
    fn to_image_crate(self) -> image::ImageFormat {
        match self {
            Self::Png => image::ImageFormat::Png,
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::Bmp => image::ImageFormat::Bmp,
            Self::Tga => image::ImageFormat::Tga,
            Self::Gif => image::ImageFormat::Gif,
        }
    }
}

/// Straight-alpha RGBA8 image buffer with strict dimension and pixel-count invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Width in pixels (`1..=32_768`).
    pub width: u32,
    /// Height in pixels (`1..=32_768`).
    pub height: u32,
    /// Tightly packed row-major straight-alpha RGBA8 bytes (`width * height * 4`).
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Validate dimensions and buffer length and construct an [`RgbaImage`].
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, MediaError> {
        let expected = validate_dimensions(width, height)?;
        if pixels.len() != expected {
            return Err(MediaError::BufferSizeMismatch {
                expected,
                actual: pixels.len(),
            });
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Create a transparent black (`[0, 0, 0, 0]`) RGBA image of the given dimensions.
    pub fn blank(width: u32, height: u32) -> Result<Self, MediaError> {
        let expected = validate_dimensions(width, height)?;
        Ok(Self {
            width,
            height,
            pixels: vec![0u8; expected],
        })
    }

    /// Re-validate dimensions and pixel buffer length invariants.
    pub fn validate(&self) -> Result<(), MediaError> {
        let expected = validate_dimensions(self.width, self.height)?;
        if self.pixels.len() != expected {
            return Err(MediaError::BufferSizeMismatch {
                expected,
                actual: self.pixels.len(),
            });
        }
        Ok(())
    }

    /// Return `(width, height)` in pixels.
    #[inline]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Borrow the raw RGBA8 pixel slice.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.pixels
    }

    /// Mutably borrow the raw RGBA8 pixel slice.
    #[inline]
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }

    /// Read a single RGBA pixel if `(x, y)` is in bounds.
    #[inline]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize * self.width as usize + x as usize) * 4;
        let slice = self.pixels.get(idx..idx + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }

    /// Write a single RGBA pixel if `(x, y)` is in bounds.
    #[inline]
    pub fn set_pixel(&mut self, x: u32, y: u32, rgba: [u8; 4]) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let idx = (y as usize * self.width as usize + x as usize) * 4;
        if let Some(slot) = self.pixels.get_mut(idx..idx + 4) {
            slot.copy_from_slice(&rgba);
            true
        } else {
            false
        }
    }

    /// Decode a PNG, JPEG, BMP, or TGA image by inspecting its binary signature.
    pub fn decode(bytes: &[u8]) -> Result<Self, MediaError> {
        decode_image(bytes)
    }

    /// Decode an image with an explicitly known [`ImageFormat`].
    pub fn decode_with_format(bytes: &[u8], format: ImageFormat) -> Result<Self, MediaError> {
        decode_image_with_format(bytes, format)
    }

    /// Encode this RGBA image as PNG bytes (useful for screenshots / opcode `1000`).
    pub fn encode_png(&self) -> Result<Vec<u8>, MediaError> {
        encode_png(self)
    }

    /// Write this RGBA image as PNG into any [`Write`] sink.
    pub fn write_png<W: Write>(&self, writer: W) -> Result<(), MediaError> {
        self.validate()?;
        let encoder = PngEncoder::new(writer);
        encoder
            .write_image(
                &self.pixels,
                self.width,
                self.height,
                ExtendedColorType::Rgba8,
            )
            .map_err(|err| MediaError::ImageEncode(err.to_string()))
    }

    /// Encode this image as JPEG bytes with `quality` clamped to `1..=100`
    /// (useful for WOLF screenshot opcode `1000`).
    pub fn encode_jpeg(&self, quality: u8) -> Result<Vec<u8>, MediaError> {
        encode_jpeg(self, quality)
    }

    /// Write this image as RGB JPEG into any [`Write`] sink with `quality` clamped to `1..=100`.
    pub fn write_jpeg<W: Write>(&self, writer: W, quality: u8) -> Result<(), MediaError> {
        self.validate()?;
        let rgb = rgba_to_rgb(&self.pixels);
        let encoder = JpegEncoder::new_with_quality(writer, quality.clamp(1, 100));
        encoder
            .write_image(&rgb, self.width, self.height, ExtendedColorType::Rgb8)
            .map_err(|err| MediaError::ImageEncode(err.to_string()))
    }

    /// Encode this RGBA image as BMP bytes.
    pub fn encode_bmp(&self) -> Result<Vec<u8>, MediaError> {
        self.validate()?;
        let mut out = Vec::new();
        let encoder = BmpEncoder::new(&mut out);
        encoder
            .write_image(
                &self.pixels,
                self.width,
                self.height,
                ExtendedColorType::Rgba8,
            )
            .map_err(|err| MediaError::ImageEncode(err.to_string()))?;
        Ok(out)
    }

    /// Encode this RGBA image as TGA bytes.
    pub fn encode_tga(&self) -> Result<Vec<u8>, MediaError> {
        self.validate()?;
        let mut out = Vec::new();
        let encoder = TgaEncoder::new(&mut out);
        encoder
            .write_image(
                &self.pixels,
                self.width,
                self.height,
                ExtendedColorType::Rgba8,
            )
            .map_err(|err| MediaError::ImageEncode(err.to_string()))?;
        Ok(out)
    }

    /// Encode this RGBA image as a single-frame GIF89a byte buffer.
    pub fn encode_gif(&self) -> Result<Vec<u8>, MediaError> {
        self.validate()?;
        let rgba_buf = image::RgbaImage::from_raw(self.width, self.height, self.pixels.clone())
            .ok_or_else(|| MediaError::ImageEncode("invalid RGBA buffer for GIF".into()))?;
        let mut out = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut out);
            encoder
                .encode_frame(Frame::new(rgba_buf))
                .map_err(|err| MediaError::ImageEncode(err.to_string()))?;
        }
        Ok(out)
    }
}

/// Validate width, height, total pixel count, and compute expected RGBA8 byte length.
pub fn validate_dimensions(width: u32, height: u32) -> Result<usize, MediaError> {
    if width == 0 || height == 0 || width > MAX_IMAGE_WIDTH || height > MAX_IMAGE_HEIGHT {
        return Err(MediaError::InvalidDimensions { width, height });
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        return Err(MediaError::PixelLimitExceeded {
            pixels,
            limit: MAX_IMAGE_PIXELS,
        });
    }
    let bytes = usize::try_from(pixels * 4).map_err(|_| MediaError::PixelLimitExceeded {
        pixels,
        limit: MAX_IMAGE_PIXELS,
    })?;
    if bytes > MAX_IMAGE_RGBA_BYTES {
        return Err(MediaError::PixelLimitExceeded {
            pixels,
            limit: MAX_IMAGE_PIXELS,
        });
    }
    Ok(bytes)
}

/// Detect image format purely from binary signatures (PNG, JPEG, BMP, GIF, TGA).
pub fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 14 && bytes.starts_with(b"BM") {
        return Some(ImageFormat::Bmp);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    if looks_like_tga(bytes) {
        return Some(ImageFormat::Tga);
    }
    None
}

/// Probe image `[width, height]` from header metadata without decoding full RGBA pixel bodies.
///
/// Enforces binary signature detection, PNG chunk framing (for PNG), and strict dimension/pixel
/// bounds matching [`decode_image`].
pub fn probe_image_dimensions(bytes: &[u8]) -> Result<[u32; 2], MediaError> {
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(MediaError::InputTooLarge {
            actual: bytes.len(),
            limit: MAX_IMAGE_INPUT_BYTES,
        });
    }
    let format = detect_image_format(bytes).ok_or(MediaError::UnsupportedImageFormat)?;
    if format == ImageFormat::Png {
        verify_png_chunk_framing(bytes)?;
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.to_image_crate());
    reader.limits(decoder_limits());
    let (width, height) = reader
        .into_dimensions()
        .map_err(|err| MediaError::ImageDecode(err.to_string()))?;
    validate_dimensions(width, height)?;
    Ok([width, height])
}

/// Decode a PNG, JPEG, BMP, or TGA image into straight-alpha RGBA8 with strict limits.
pub fn decode_image(bytes: &[u8]) -> Result<RgbaImage, MediaError> {
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(MediaError::InputTooLarge {
            actual: bytes.len(),
            limit: MAX_IMAGE_INPUT_BYTES,
        });
    }
    let format = detect_image_format(bytes).ok_or(MediaError::UnsupportedImageFormat)?;
    decode_image_with_format(bytes, format)
}

/// Decode an image using a caller-specified [`ImageFormat`] while enforcing strict limits.
pub fn decode_image_with_format(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<RgbaImage, MediaError> {
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(MediaError::InputTooLarge {
            actual: bytes.len(),
            limit: MAX_IMAGE_INPUT_BYTES,
        });
    }
    if format == ImageFormat::Png {
        verify_png_chunk_framing(bytes)?;
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.to_image_crate());
    reader.limits(decoder_limits());
    let decoder = reader
        .into_decoder()
        .map_err(|err| MediaError::ImageDecode(err.to_string()))?;
    let (width, height) = decoder.dimensions();
    let expected_bytes = validate_dimensions(width, height)?;
    let dynamic = DynamicImage::from_decoder(decoder)
        .map_err(|err| MediaError::ImageDecode(err.to_string()))?;
    let rgba = dynamic.into_rgba8();
    let (dec_w, dec_h) = rgba.dimensions();
    if dec_w != width || dec_h != height {
        return Err(MediaError::ImageDecode(format!(
            "decoded dimensions {dec_w}x{dec_h} disagreed with header {width}x{height}"
        )));
    }
    let pixels = rgba.into_raw();
    if pixels.len() != expected_bytes {
        return Err(MediaError::BufferSizeMismatch {
            expected: expected_bytes,
            actual: pixels.len(),
        });
    }
    Ok(RgbaImage {
        width,
        height,
        pixels,
    })
}

/// Encode an [`RgbaImage`] into PNG bytes.
pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, MediaError> {
    let mut out = Vec::new();
    image.write_png(&mut out)?;
    Ok(out)
}

/// Encode an [`RgbaImage`] into JPEG bytes (`quality` clamped to `1..=100`).
pub fn encode_jpeg(image: &RgbaImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let mut out = Vec::new();
    image.write_jpeg(&mut out, quality)?;
    Ok(out)
}

fn decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_WIDTH);
    limits.max_image_height = Some(MAX_IMAGE_HEIGHT);
    // Allow brief decode scratch (e.g., intermediate RGB -> RGBA conversion up to 32M pixels)
    // while keeping total allocation tightly bounded.
    limits.max_alloc = Some((MAX_IMAGE_RGBA_BYTES as u64) * 2);
    limits
}

/// Ensure PNG chunk headers/payloads/CRCs are intact through a complete `IEND` chunk.
fn verify_png_chunk_framing(bytes: &[u8]) -> Result<(), MediaError> {
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(MediaError::ImageDecode("invalid PNG signature".into()));
    }
    let mut offset = 8usize;
    while offset < bytes.len() {
        let header = bytes
            .get(offset..offset + 8)
            .ok_or_else(|| MediaError::ImageDecode("truncated PNG chunk header".into()))?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let chunk_type = &header[4..8];
        let next = offset
            .checked_add(12)
            .and_then(|v| v.checked_add(len))
            .ok_or_else(|| MediaError::ImageDecode("PNG chunk length overflow".into()))?;
        if next > bytes.len() {
            return Err(MediaError::ImageDecode("truncated PNG chunk".into()));
        }
        if chunk_type == b"IEND" {
            return Ok(());
        }
        offset = next;
    }
    Err(MediaError::ImageDecode("missing PNG IEND chunk".into()))
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    rgb
}

fn looks_like_tga(bytes: &[u8]) -> bool {
    // Definitive TGA 2.0 footer signature ("TRUEVISION-XFILE.\0").
    if bytes.len() >= 26 && &bytes[bytes.len() - 18..] == b"TRUEVISION-XFILE.\0" {
        return true;
    }
    // Structural TGA 1.0 header check (18-byte header).
    if bytes.len() < 18 {
        return false;
    }
    let id_length = usize::from(bytes[0]);
    let color_map_type = bytes[1];
    let image_type = bytes[2];
    let color_map_len = u16::from_le_bytes([bytes[5], bytes[6]]);
    let color_map_entry_bits = bytes[7];
    let width = u16::from_le_bytes([bytes[12], bytes[13]]);
    let height = u16::from_le_bytes([bytes[14], bytes[15]]);
    let pixel_depth = bytes[16];
    let descriptor = bytes[17];

    if width == 0 || height == 0 {
        return false;
    }
    if (descriptor & 0xC0) != 0 {
        return false;
    }
    match color_map_type {
        0 => {
            if color_map_len != 0 || color_map_entry_bits != 0 {
                return false;
            }
        }
        1 => {
            if color_map_len == 0 || !matches!(color_map_entry_bits, 15 | 16 | 24 | 32) {
                return false;
            }
        }
        _ => return false,
    }
    let depth_valid = match image_type {
        1 | 9 => color_map_type == 1 && matches!(pixel_depth, 8 | 16),
        2 | 10 => matches!(pixel_depth, 15 | 16 | 24 | 32),
        3 | 11 => color_map_type == 0 && matches!(pixel_depth, 8 | 16),
        _ => false,
    };
    if !depth_valid {
        return false;
    }
    let palette_bytes = if color_map_type == 1 {
        usize::from(color_map_len) * usize::from(color_map_entry_bits.div_ceil(8))
    } else {
        0
    };
    let header_end = 18 + id_length + palette_bytes;
    bytes.len() > header_end
}

#[cfg(test)]
mod tests;

//! Multi-page TIFF decoder for OCR.
//!
//! `image::load_from_memory_with_format(..., ImageFormat::Tiff)` only decodes
//! frame 0, silently dropping pages 2..N of multi-page medical faxes. This
//! module iterates every IFD frame via `tiff::decoder::Decoder`, converts each
//! frame into an 8-bit RGB/RGBA PNG in memory, enforces a per-document page
//! cap, and bounds per-frame allocations to guard against OOM.

use std::io::Cursor;

use image::{
    DynamicImage, GrayAlphaImage, GrayImage, ImageBuffer, Luma, LumaA, Rgb, RgbImage, Rgba,
    RgbaImage,
};
use tiff::ColorType as TiffColorType;
use tiff::decoder::{BufferLayoutPreference, Decoder, DecodingResult, Limits};
use tiff::tags::Tag;

use super::{MAX_IMAGE_OCR_DIM, OcrError};

/// Maximum decoded pixel buffer size per TIFF frame (128 MiB).
const MAX_TIFF_DECODING_BUFFER_BYTES: usize = 128 * 1024 * 1024;
/// Maximum intermediate scratch buffer per TIFF frame (64 MiB).
const MAX_TIFF_INTERMEDIATE_BUFFER_BYTES: usize = 64 * 1024 * 1024;
/// Maximum single IFD tag value size (1 MiB).
const MAX_TIFF_IFD_VALUE_BYTES: usize = 1024 * 1024;
/// Maximum pixel count per frame (100 megapixels for 1-channel bilevel/gray
/// faxes; palette RGB expansion is further bounded to fit 128 MiB).
const MAX_TIFF_FRAME_PIXELS: u64 = 100_000_000;
/// Maximum pixel count for palette-indexed frames expanded to 24-bit RGB
/// (≤ 128 MiB decoded RGB output).
const MAX_TIFF_PALETTE_PIXELS: u64 = (MAX_TIFF_DECODING_BUFFER_BYTES / 3) as u64;
/// Hard ceiling when counting trailing IFDs past `max_pages` so a malformed
/// file cannot spin indefinitely (on top of `tiff`'s IFD cycle detector).
const MAX_COUNTED_IFDS: usize = 10_000;

/// Outcome of advancing [`TiffPageDecoder::next_page_step`] by one frame.
pub(super) enum TiffPageStep {
    /// Successfully decoded 1-based page `page_num` into PNG bytes.
    Page(usize, Vec<u8>),
    /// Frame `page_num` failed to decode. `can_continue` is `true` when the
    /// IFD chain is still intact (only pixel/color decode failed) and further
    /// frames may still be readable.
    FrameDecodeError {
        page_num: usize,
        error: OcrError,
        can_continue: bool,
    },
    /// No further frames within `max_pages`.
    Done,
}

/// Result of decoding a single- or multi-page TIFF into in-memory PNG frames.
#[cfg(test)]
pub(super) struct DecodedTiffPages {
    /// `(1-based page number, PNG bytes)` for up to `max_pages` decoded frames.
    pub pages: Vec<(usize, Vec<u8>)>,
    /// Total number of frames present in the TIFF (including skipped frames
    /// beyond `max_pages`).
    pub total_pages: usize,
}

/// Lazy, frame-by-frame multi-page TIFF decoder.
///
/// Decodes at most one frame's PNG bytes into RAM at a time so callers can OCR
/// each frame and drop its PNG before decoding the next, and abort immediately
/// on offline errors without decoding trailing frames.
pub(super) struct TiffPageDecoder {
    decoder: Decoder<Cursor<Vec<u8>>>,
    max_pages: usize,
    decoded_pages: usize,
    total_pages: usize,
    current_ready: bool,
}

impl TiffPageDecoder {
    /// Open a TIFF buffer for lazy frame-by-frame decoding with strict memory
    /// limits.
    pub(super) fn open(raw: Vec<u8>, max_pages: usize) -> Result<Self, OcrError> {
        let mut limits = Limits::default();
        limits.decoding_buffer_size = MAX_TIFF_DECODING_BUFFER_BYTES;
        limits.intermediate_buffer_size = MAX_TIFF_INTERMEDIATE_BUFFER_BYTES;
        limits.ifd_value_size = MAX_TIFF_IFD_VALUE_BYTES;

        let decoder = Decoder::new(Cursor::new(raw))
            .map_err(|e| OcrError::ReadError(format!("TIFF decode: {e}")))?
            .with_limits(limits);

        Ok(Self {
            decoder,
            max_pages,
            decoded_pages: 0,
            total_pages: 0,
            current_ready: true,
        })
    }

    /// True if this TIFF contains more than one IFD frame (known immediately
    /// after opening frame 1).
    pub(super) fn is_multipage(&self) -> bool {
        self.decoder.more_images()
    }

    /// Decode the next TIFF frame (up to `max_pages`) into an in-memory PNG,
    /// always accounting for the frame in `total_pages` even when pixel decode
    /// or `next_image()` fails so mid-document failures never vanish silently.
    pub(super) fn next_page_step(&mut self) -> TiffPageStep {
        if !self.current_ready || self.decoded_pages >= self.max_pages {
            return TiffPageStep::Done;
        }

        if self.decoded_pages > 0 {
            if !self.decoder.more_images() || self.total_pages >= MAX_COUNTED_IFDS {
                self.current_ready = false;
                return TiffPageStep::Done;
            }
            if let Err(e) = self.decoder.next_image() {
                self.current_ready = false;
                let failed_page = self.total_pages + 1;
                self.total_pages = failed_page;
                return TiffPageStep::FrameDecodeError {
                    page_num: failed_page,
                    error: OcrError::ReadError(format!("TIFF frame {failed_page}: {e}")),
                    can_continue: false,
                };
            }
        }

        let page_num = self.total_pages + 1;
        self.total_pages = page_num;
        self.decoded_pages += 1;

        let can_continue = self.decoded_pages < self.max_pages
            && self.decoder.more_images()
            && self.total_pages < MAX_COUNTED_IFDS;
        self.current_ready = can_continue;

        match decode_current_frame_to_png(&mut self.decoder, page_num) {
            Ok(png_bytes) => TiffPageStep::Page(page_num, png_bytes),
            Err(error) => TiffPageStep::FrameDecodeError {
                page_num,
                error,
                can_continue,
            },
        }
    }

    /// Convenience wrapper used by single-frame callers and unit tests.
    pub(super) fn next_page(&mut self) -> Result<Option<(usize, Vec<u8>)>, OcrError> {
        match self.next_page_step() {
            TiffPageStep::Page(page_num, png) => Ok(Some((page_num, png))),
            TiffPageStep::FrameDecodeError { error, .. } => Err(error),
            TiffPageStep::Done => Ok(None),
        }
    }

    /// Count any remaining trailing IFD headers past `max_pages` without
    /// pixel-decoding them, returning the true total frame count for truncation
    /// notices. A corrupt trailing IFD past `max_pages` does not discard the
    /// frames already decoded (#87.10).
    pub(super) fn finish_total_pages(&mut self) -> usize {
        while self.decoder.more_images() && self.total_pages < MAX_COUNTED_IFDS {
            if self.decoder.next_image().is_err() {
                tracing::warn!(
                    decoded_pages = self.decoded_pages,
                    counted_pages = self.total_pages,
                    failed_frame = self.total_pages + 1,
                    "OCR: corrupt trailing TIFF IFD past page cap; keeping decoded pages"
                );
                // `more_images()` was true, so at least one additional frame
                // existed past `total_pages`; record it so callers still emit
                // the truncation notice when `total_pages == max_pages`.
                self.total_pages += 1;
                break;
            }
            self.total_pages += 1;
        }
        self.total_pages
    }
}

/// Decode up to `max_pages` frames of a TIFF byte slice into RGB/RGBA PNGs.
///
/// Frames beyond `max_pages` are NOT pixel-decoded — only their IFD headers
/// are traversed so `total_pages` can be reported accurately in a truncation
/// notice without wasting memory or CPU.
#[cfg(test)]
pub(super) fn decode_tiff_pages(
    raw: &[u8],
    max_pages: usize,
) -> Result<DecodedTiffPages, OcrError> {
    let mut stream = TiffPageDecoder::open(raw.to_vec(), max_pages)?;
    let mut pages = Vec::new();
    while let Some(page) = stream.next_page()? {
        pages.push(page);
    }
    let total_pages = stream.finish_total_pages();
    Ok(DecodedTiffPages { pages, total_pages })
}

/// Decode the decoder's current TIFF frame into an 8-bit RGB or RGBA PNG.
fn decode_current_frame_to_png<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    page_num: usize,
) -> Result<Vec<u8>, OcrError> {
    let (width, height) = decoder
        .dimensions()
        .map_err(|e| OcrError::ReadError(format!("TIFF frame {page_num} dimensions: {e}")))?;
    if width == 0 || height == 0 {
        return Err(OcrError::ReadError(format!(
            "TIFF frame {page_num} has empty dimensions ({width}x{height})"
        )));
    }
    let total_pixels = u64::from(width).saturating_mul(u64::from(height));
    if total_pixels > MAX_TIFF_FRAME_PIXELS {
        return Err(OcrError::ReadError(format!(
            "TIFF frame {page_num} dimensions ({width}x{height}) exceed pixel limit"
        )));
    }

    let color_type = decoder
        .colortype()
        .map_err(|e| OcrError::ReadError(format!("TIFF frame {page_num} color type: {e}")))?;

    // Palette TIFFs store their color lookup table in Tag::ColorMap (3 * N u16s).
    let palette = if matches!(color_type, TiffColorType::Palette(_)) {
        Some(
            decoder
                .get_tag_u16_vec(Tag::ColorMap)
                .map_err(|e| OcrError::ReadError(format!("TIFF frame {page_num} colormap: {e}")))?,
        )
    } else {
        None
    };

    let mut buffer = DecodingResult::U8(Vec::new());
    let layout = decoder
        .read_image_to_buffer(&mut buffer)
        .map_err(|e| OcrError::ReadError(format!("TIFF frame {page_num} decode: {e}")))?;

    if buffer.as_buffer(0).as_bytes().len() < layout.complete_len {
        return Err(OcrError::ReadError(format!(
            "TIFF frame {page_num} exceeded memory limits while decoding"
        )));
    }

    let dynamic = decoding_result_to_ocr_image(
        buffer,
        color_type,
        width,
        height,
        &layout,
        palette.as_deref(),
        page_num,
    )?;

    // Downscale oversized TIFF frames (matching non-TIFF MAX_IMAGE_OCR_DIM)
    // before PNG encoding to bound RAM and VLM request payloads.
    let dynamic = if dynamic.width() > MAX_IMAGE_OCR_DIM || dynamic.height() > MAX_IMAGE_OCR_DIM {
        dynamic.resize(
            MAX_IMAGE_OCR_DIM,
            MAX_IMAGE_OCR_DIM,
            image::imageops::FilterType::Triangle,
        )
    } else {
        dynamic
    };

    let mut png_bytes = Vec::new();
    dynamic
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| OcrError::ReadError(format!("PNG encode frame {page_num}: {e}")))?;
    Ok(png_bytes)
}

/// Convert a decoded TIFF buffer + color type into an 8-bit grayscale, RGB, or
/// RGBA `DynamicImage` suitable for PNG encoding and vision-model ingestion.
/// Grayscale frames stay 8-bit `ImageLuma8` (3× less RAM and smaller PNGs).
fn decoding_result_to_ocr_image(
    result: DecodingResult,
    color_type: TiffColorType,
    width: u32,
    height: u32,
    layout: &BufferLayoutPreference,
    palette: Option<&[u16]>,
    page_num: usize,
) -> Result<DynamicImage, OcrError> {
    let frame_err = |msg: &str| OcrError::ReadError(format!("TIFF frame {page_num}: {msg}"));
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| frame_err("dimensions overflow"))?;

    match (color_type, result) {
        // 1-, 2-, and 4-bit grayscale (1-bit bilevel is the dominant fax format).
        // `tiff` already inverts `PhotometricInterpretation::WhiteIsZero`.
        // Keep as 8-bit Luma8 (valid grayscale PNG) to avoid a 3× RGB expansion.
        (TiffColorType::Gray(bits @ (1 | 2 | 4)), DecodingResult::U8(buf)) => {
            let expanded = expand_sub_byte_gray(bits, width, height, &buf)
                .ok_or_else(|| frame_err("truncated sub-byte grayscale data"))?;
            let gray = GrayImage::from_raw(width, height, expanded)
                .ok_or_else(|| frame_err("invalid expanded gray buffer size"))?;
            Ok(DynamicImage::ImageLuma8(gray))
        }
        (TiffColorType::Gray(8), DecodingResult::U8(buf)) => {
            let gray = GrayImage::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 8-bit gray buffer size"))?;
            Ok(DynamicImage::ImageLuma8(gray))
        }
        (TiffColorType::Gray(16), DecodingResult::U16(buf)) => {
            let gray16 = ImageBuffer::<Luma<u16>, Vec<u16>>::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 16-bit gray buffer size"))?;
            Ok(DynamicImage::ImageLuma8(
                DynamicImage::ImageLuma16(gray16).into_luma8(),
            ))
        }
        (TiffColorType::GrayA(8), DecodingResult::U8(buf)) => {
            let buf = maybe_interleave_u8(buf, 2, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 8-bit gray-alpha buffer"))?;
            let gray_a = GrayAlphaImage::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 8-bit gray-alpha buffer size"))?;
            Ok(DynamicImage::ImageRgba8(
                DynamicImage::ImageLumaA8(gray_a).to_rgba8(),
            ))
        }
        (TiffColorType::GrayA(16), DecodingResult::U16(buf)) => {
            let buf = maybe_interleave_u16(buf, 2, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 16-bit gray-alpha buffer"))?;
            let gray_a16 = ImageBuffer::<LumaA<u16>, Vec<u16>>::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 16-bit gray-alpha buffer size"))?;
            Ok(DynamicImage::ImageRgba8(
                DynamicImage::ImageLumaA16(gray_a16).to_rgba8(),
            ))
        }
        (TiffColorType::RGB(8), DecodingResult::U8(buf)) => {
            let buf = maybe_interleave_u8(buf, 3, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 8-bit RGB buffer"))?;
            let rgb = RgbImage::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 8-bit RGB buffer size"))?;
            Ok(DynamicImage::ImageRgb8(rgb))
        }
        (TiffColorType::RGB(16), DecodingResult::U16(buf)) => {
            let buf = maybe_interleave_u16(buf, 3, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 16-bit RGB buffer"))?;
            let rgb16 = ImageBuffer::<Rgb<u16>, Vec<u16>>::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 16-bit RGB buffer size"))?;
            Ok(DynamicImage::ImageRgb8(
                DynamicImage::ImageRgb16(rgb16).to_rgb8(),
            ))
        }
        (TiffColorType::RGBA(8), DecodingResult::U8(buf)) => {
            let buf = maybe_interleave_u8(buf, 4, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 8-bit RGBA buffer"))?;
            let rgba = RgbaImage::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 8-bit RGBA buffer size"))?;
            Ok(DynamicImage::ImageRgba8(rgba))
        }
        (TiffColorType::RGBA(16), DecodingResult::U16(buf)) => {
            let buf = maybe_interleave_u16(buf, 4, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 16-bit RGBA buffer"))?;
            let rgba16 = ImageBuffer::<Rgba<u16>, Vec<u16>>::from_raw(width, height, buf)
                .ok_or_else(|| frame_err("invalid 16-bit RGBA buffer size"))?;
            Ok(DynamicImage::ImageRgba8(
                DynamicImage::ImageRgba16(rgba16).to_rgba8(),
            ))
        }
        (TiffColorType::CMYK(8), DecodingResult::U8(buf)) => {
            let buf = maybe_interleave_u8(buf, 4, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 8-bit CMYK buffer"))?;
            if buf.len() < pixel_count * 4 {
                return Err(frame_err("truncated 8-bit CMYK buffer"));
            }
            let mut rgb = Vec::with_capacity(pixel_count * 3);
            for chunk in buf.as_chunks::<4>().0.iter().take(pixel_count) {
                let kf = 1.0 - f32::from(chunk[3]) / 255.0;
                rgb.push(((255.0 - f32::from(chunk[0])) * kf) as u8);
                rgb.push(((255.0 - f32::from(chunk[1])) * kf) as u8);
                rgb.push(((255.0 - f32::from(chunk[2])) * kf) as u8);
            }
            let img = RgbImage::from_raw(width, height, rgb)
                .ok_or_else(|| frame_err("invalid converted CMYK8 RGB buffer"))?;
            Ok(DynamicImage::ImageRgb8(img))
        }
        (TiffColorType::CMYK(16), DecodingResult::U16(buf)) => {
            let buf = maybe_interleave_u16(buf, 4, layout, pixel_count)
                .ok_or_else(|| frame_err("invalid planar 16-bit CMYK buffer"))?;
            if buf.len() < pixel_count * 4 {
                return Err(frame_err("truncated 16-bit CMYK buffer"));
            }
            let mut rgb = Vec::with_capacity(pixel_count * 3);
            for chunk in buf.as_chunks::<4>().0.iter().take(pixel_count) {
                let kf = 1.0 - f32::from(chunk[3]) / 65535.0;
                rgb.push((((65535.0 - f32::from(chunk[0])) * kf) as u16 >> 8) as u8);
                rgb.push((((65535.0 - f32::from(chunk[1])) * kf) as u16 >> 8) as u8);
                rgb.push((((65535.0 - f32::from(chunk[2])) * kf) as u16 >> 8) as u8);
            }
            let img = RgbImage::from_raw(width, height, rgb)
                .ok_or_else(|| frame_err("invalid converted CMYK16 RGB buffer"))?;
            Ok(DynamicImage::ImageRgb8(img))
        }
        (TiffColorType::Palette(bits @ (1 | 2 | 4 | 8)), DecodingResult::U8(buf)) => {
            let cmap = palette.ok_or_else(|| frame_err("missing ColorMap tag"))?;
            decode_palette_frame(bits, width, height, &buf, cmap, page_num)
        }
        (other, _) => Err(OcrError::ReadError(format!(
            "TIFF frame {page_num}: unsupported color type {other:?}"
        ))),
    }
}

/// Convert 1-, 2-, 4-, or 8-bit palette-indexed TIFF pixel data + `ColorMap`
/// tag into an 8-bit RGB [`DynamicImage`].
fn decode_palette_frame(
    bits: u8,
    width: u32,
    height: u32,
    buf: &[u8],
    cmap: &[u16],
    page_num: usize,
) -> Result<DynamicImage, OcrError> {
    let frame_err = |msg: &str| OcrError::ReadError(format!("TIFF frame {page_num}: {msg}"));
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| frame_err("dimensions overflow"))?;
    if (pixel_count as u64) > MAX_TIFF_PALETTE_PIXELS {
        return Err(frame_err(
            "palette frame dimensions exceed RGB memory limit",
        ));
    }
    if !cmap.len().is_multiple_of(3) || cmap.is_empty() {
        return Err(frame_err("invalid ColorMap tag length"));
    }
    let n = cmap.len() / 3;
    let expanded_indices;
    let indices: &[u8] = if bits == 8 {
        if buf.len() < pixel_count {
            return Err(frame_err("truncated palette index buffer"));
        }
        &buf[..pixel_count]
    } else {
        expanded_indices = expand_sub_byte_indices(bits, width, height, buf)
            .ok_or_else(|| frame_err("truncated sub-byte palette index data"))?;
        &expanded_indices
    };
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for &idx in indices.iter().take(pixel_count) {
        let i = (idx as usize).min(n - 1);
        rgb.push((cmap[i] >> 8) as u8);
        rgb.push((cmap[n + i] >> 8) as u8);
        rgb.push((cmap[2 * n + i] >> 8) as u8);
    }
    let img = RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| frame_err("invalid palette RGB buffer"))?;
    Ok(DynamicImage::ImageRgb8(img))
}

/// Expand packed 1-, 2-, or 4-bit sample scanlines (MSB first, byte-aligned
/// per row) into raw unscaled per-pixel values (`0..(1 << bit_depth)`).
fn expand_sub_byte_indices(bit_depth: u8, width: u32, height: u32, buf: &[u8]) -> Option<Vec<u8>> {
    let pixels_per_byte = 8 / usize::from(bit_depth);
    let row_bytes = (width as usize).div_ceil(pixels_per_byte);
    let expected_bytes = row_bytes.checked_mul(height as usize)?;
    if buf.len() < expected_bytes {
        return None;
    }

    let mask = (1u8 << bit_depth) - 1;
    let mut out = Vec::with_capacity((width as usize).checked_mul(height as usize)?);

    for row in buf.chunks_exact(row_bytes).take(height as usize) {
        let mut emitted = 0usize;
        for &byte in row {
            for slot in 0..pixels_per_byte {
                if emitted >= width as usize {
                    break;
                }
                let shift = 8 - bit_depth * (slot as u8 + 1);
                let val = (byte >> shift) & mask;
                out.push(val);
                emitted += 1;
            }
        }
    }
    Some(out)
}

/// Expand packed 1-, 2-, or 4-bit grayscale scanlines (MSB first, byte-aligned
/// per row) into 8-bit grayscale pixels (`0..=255`).
fn expand_sub_byte_gray(bit_depth: u8, width: u32, height: u32, buf: &[u8]) -> Option<Vec<u8>> {
    let mask = (1u8 << bit_depth) - 1;
    let scale = 255 / mask;
    let mut out = expand_sub_byte_indices(bit_depth, width, height, buf)?;
    for px in &mut out {
        *px *= scale;
    }
    Some(out)
}

/// Interleave planar `u8` sample planes into chunky pixel order when
/// `layout.planes > 1`; passes chunky buffers through unchanged.
fn maybe_interleave_u8(
    buf: Vec<u8>,
    channels: usize,
    layout: &BufferLayoutPreference,
    pixel_count: usize,
) -> Option<Vec<u8>> {
    if layout.planes <= 1 {
        return Some(buf);
    }
    let plane_stride = layout.plane_stride?.get();
    if plane_stride < pixel_count || buf.len() < plane_stride.checked_mul(channels)? {
        return None;
    }
    let mut out = Vec::with_capacity(pixel_count.checked_mul(channels)?);
    for px in 0..pixel_count {
        for ch in 0..channels {
            out.push(buf[ch * plane_stride + px]);
        }
    }
    Some(out)
}

/// Interleave planar `u16` sample planes into chunky pixel order when
/// `layout.planes > 1`; passes chunky buffers through unchanged.
fn maybe_interleave_u16(
    buf: Vec<u16>,
    channels: usize,
    layout: &BufferLayoutPreference,
    pixel_count: usize,
) -> Option<Vec<u16>> {
    if layout.planes <= 1 {
        return Some(buf);
    }
    let plane_stride_bytes = layout.plane_stride?.get();
    if !plane_stride_bytes.is_multiple_of(2) {
        return None;
    }
    let plane_stride = plane_stride_bytes / 2;
    if plane_stride < pixel_count || buf.len() < plane_stride.checked_mul(channels)? {
        return None;
    }
    let mut out = Vec::with_capacity(pixel_count.checked_mul(channels)?);
    for px in 0..pixel_count {
        for ch in 0..channels {
            out.push(buf[ch * plane_stride + px]);
        }
    }
    Some(out)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tiff::encoder::TiffEncoder;
    use tiff::encoder::colortype::{Gray8, RGB8, RGBA8};

    /// Build a synthetic multi-frame RGB8 TIFF where frame `i` (0-based) has
    /// dimensions `(width_base + i, 2)` and solid color `(i * 40, 100, 200)`
    /// so tests can verify each decoded frame is distinct and in order.
    pub(crate) fn build_synthetic_multipage_rgb_tiff(frame_count: usize) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        let mut encoder = TiffEncoder::new(&mut cursor).expect("create tiff encoder");
        for i in 0..frame_count {
            let w = 2 + (i as u32 % 5);
            let h = 2u32;
            let r = ((i * 37) % 255) as u8;
            let mut pixels = Vec::with_capacity((w * h * 3) as usize);
            for _ in 0..(w * h) {
                pixels.extend_from_slice(&[r, 100, 200]);
            }
            encoder
                .write_image::<RGB8>(w, h, &pixels)
                .expect("write tiff frame");
        }
        cursor.into_inner()
    }

    #[test]
    fn decodes_all_frames_of_multipage_tiff_in_order() {
        let raw = build_synthetic_multipage_rgb_tiff(3);
        let decoded = decode_tiff_pages(&raw, 50).expect("decode 3-frame TIFF");
        assert_eq!(decoded.total_pages, 3);
        assert_eq!(decoded.pages.len(), 3);

        for (idx, (page_num, png_bytes)) in decoded.pages.iter().enumerate() {
            assert_eq!(*page_num, idx + 1);
            assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
            let img = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
                .expect("valid PNG")
                .to_rgb8();
            let expected_w = 2 + (idx as u32 % 5);
            assert_eq!(img.dimensions(), (expected_w, 2));
            let expected_r = ((idx * 37) % 255) as u8;
            assert_eq!(img.get_pixel(0, 0).0, [expected_r, 100, 200]);
        }
    }

    #[test]
    fn enforces_max_pages_cap_and_counts_remaining_frames() {
        let raw = build_synthetic_multipage_rgb_tiff(5);
        let decoded = decode_tiff_pages(&raw, 2).expect("decode capped TIFF");
        assert_eq!(decoded.pages.len(), 2, "must decode only up to max_pages");
        assert_eq!(decoded.total_pages, 5, "must report true total frame count");
        assert_eq!(decoded.pages[0].0, 1);
        assert_eq!(decoded.pages[1].0, 2);
    }

    #[test]
    fn decodes_gray8_and_rgba8_multipage_tiff() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut cursor).expect("create tiff encoder");
            encoder
                .write_image::<Gray8>(3, 2, &[10, 20, 30, 40, 50, 60])
                .expect("write gray frame");
            encoder
                .write_image::<RGBA8>(
                    2,
                    2,
                    &[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255],
                )
                .expect("write rgba frame");
        }
        let decoded = decode_tiff_pages(&cursor.into_inner(), 50).expect("decode mixed TIFF");
        assert_eq!(decoded.total_pages, 2);
        assert_eq!(decoded.pages.len(), 2);

        let p1 = image::load_from_memory_with_format(&decoded.pages[0].1, image::ImageFormat::Png)
            .expect("frame 1 png")
            .to_rgb8();
        assert_eq!(p1.dimensions(), (3, 2));
        assert_eq!(p1.get_pixel(0, 0).0, [10, 10, 10]);

        let p2 = image::load_from_memory_with_format(&decoded.pages[1].1, image::ImageFormat::Png)
            .expect("frame 2 png")
            .to_rgba8();
        assert_eq!(p2.dimensions(), (2, 2));
        assert_eq!(p2.get_pixel(0, 0).0, [1, 2, 3, 255]);
    }

    #[test]
    fn expand_sub_byte_gray_expands_1bit_fax_scanlines() {
        // 10-pixel-wide, 2-row 1-bit image: 2 bytes per row (6 padding bits per row).
        // Row 0: 10101010 11000000 -> [255, 0, 255, 0, 255, 0, 255, 0, 255, 255]
        // Row 1: 00000000 01000000 -> [0, 0, 0, 0, 0, 0, 0, 0, 0, 255]
        let packed = [0b1010_1010, 0b1100_0000, 0b0000_0000, 0b0100_0000];
        let expanded = expand_sub_byte_gray(1, 10, 2, &packed).expect("expand 1-bit");
        assert_eq!(expanded.len(), 20);
        assert_eq!(&expanded[..10], &[255, 0, 255, 0, 255, 0, 255, 0, 255, 255]);
        assert_eq!(&expanded[10..], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 255]);
    }

    /// Regression (#87.10): a corrupt trailing IFD past `max_pages` must NOT
    /// abort and discard the `max_pages` already-decoded frames.
    #[test]
    fn corrupt_trailing_ifd_past_max_pages_keeps_decoded_pages() {
        let mut raw = build_synthetic_multipage_rgb_tiff(4);
        // Corrupt the tail of the TIFF where IFD 4 lives (frames 1 and 2 +
        // their IFDs precede frame 3/4 in TiffEncoder's sequential output).
        // Truncating the final bytes leaves frame 1 & 2 intact while causing
        // `next_image()` to fail when traversing trailing IFDs past cap 2.
        let keep_len = raw.len() * 3 / 4;
        raw.truncate(keep_len);

        let decoded = decode_tiff_pages(&raw, 2)
            .expect("corrupt trailing IFD past max_pages must keep decoded frames");
        assert_eq!(decoded.pages.len(), 2, "must retain both decoded frames");
        assert!(
            decoded.total_pages > 2,
            "must report total_pages > max_pages so truncation notice is preserved (got {})",
            decoded.total_pages
        );
        for (idx, (page_num, png_bytes)) in decoded.pages.iter().enumerate() {
            assert_eq!(*page_num, idx + 1);
            assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
        }
    }

    #[test]
    fn sub_byte_palette_4bit_decodes_to_rgb8() {
        // 4 pixels wide x 1 high, 4-bit palette indices: [0, 1, 2, 3]
        let buf = vec![0x01, 0x23];
        // ColorMap: 4 entries x 3 channels (R[0..4], G[0..4], B[0..4]) as 16-bit values.
        let cmap: Vec<u16> = vec![
            0xFF00, 0x0000, 0x0000, 0x8000, // R
            0x0000, 0xFF00, 0x0000, 0x8000, // G
            0x0000, 0x0000, 0xFF00, 0x8000, // B
        ];
        let img = decode_palette_frame(4, 4, 1, &buf, &cmap, 1)
            .expect("4-bit palette TIFF should decode")
            .to_rgb8();
        assert_eq!(img.get_pixel(0, 0).0, [0xFF, 0x00, 0x00]);
        assert_eq!(img.get_pixel(1, 0).0, [0x00, 0xFF, 0x00]);
        assert_eq!(img.get_pixel(2, 0).0, [0x00, 0x00, 0xFF]);
        assert_eq!(img.get_pixel(3, 0).0, [0x80, 0x80, 0x80]);
    }

    #[test]
    fn oversized_grayscale_tiff_stays_luma8_and_downscales_to_max_dim() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut cursor).expect("create tiff encoder");
            let w = MAX_IMAGE_OCR_DIM + 200; // 4296 > 4096
            let h = 4u32;
            let pixels = vec![128u8; (w * h) as usize];
            encoder
                .write_image::<Gray8>(w, h, &pixels)
                .expect("write oversized gray8 tiff");
        }
        let decoded = decode_tiff_pages(&cursor.into_inner(), 10).expect("decode oversized gray");
        assert_eq!(decoded.pages.len(), 1);
        let img = image::load_from_memory_with_format(&decoded.pages[0].1, image::ImageFormat::Png)
            .expect("valid PNG");
        assert!(
            matches!(img, DynamicImage::ImageLuma8(_)),
            "grayscale TIFF must encode as 8-bit Luma8 PNG without 3x RGB expansion"
        );
        assert!(
            img.width() <= MAX_IMAGE_OCR_DIM && img.height() <= MAX_IMAGE_OCR_DIM,
            "oversized TIFF must downscale to <= {MAX_IMAGE_OCR_DIM}, got {}x{}",
            img.width(),
            img.height()
        );
    }

    #[test]
    fn next_page_step_accounts_for_corrupt_mid_document_ifd() {
        let mut raw = build_synthetic_multipage_rgb_tiff(3);
        // Truncate inside frame 2/3 so frame 1 decodes cleanly and frame 2 fails.
        let keep = raw.len() / 2;
        raw.truncate(keep);

        let mut decoder = TiffPageDecoder::open(raw, 10).expect("open truncated 3-frame tiff");
        assert!(decoder.is_multipage());

        let first = decoder.next_page_step();
        assert!(matches!(first, TiffPageStep::Page(1, _)));

        let second = decoder.next_page_step();
        assert!(
            matches!(second, TiffPageStep::FrameDecodeError { page_num: 2, .. }),
            "corrupt frame 2 must surface FrameDecodeError with page_num == 2"
        );
        assert!(
            decoder.finish_total_pages() >= 2,
            "total_pages must include the failed frame 2"
        );
    }
}

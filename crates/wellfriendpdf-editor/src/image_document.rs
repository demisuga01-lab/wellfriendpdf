//! `imageDocument`: an image as a one-page PDF, so the PDF editor edits
//! images too (and its result is rendered back to an image).
//!
//! The page is the image's pixel size in points (1 px = 1 pt), so
//! `renderPage(1, 72)` gives back exactly the image's pixel grid, with the
//! same pixels when nothing was edited:
//! - JPEG keeps its compressed data (`DCTDecode`, no re-encoding); an EXIF
//!   orientation is applied by the placement matrix, the page taking the
//!   displayed size;
//! - PNG, WebP, GIF (first frame), BMP and TIFF (first page) are stored as
//!   lossless Flate samples (grey, RGB or CMYK), alpha as a soft mask.

use std::io::Cursor;

use crate::error::EditorError;

/// Largest image (pixels) turned into a page: 100 megapixels.
pub const MAX_PIXELS: u64 = 100_000_000;
/// Largest side: the PDF coordinate limit.
pub const MAX_SIDE: u32 = 14_400;

fn refused(message: impl Into<String>) -> EditorError {
    EditorError::new("EDITOR_IMAGE_REFUSED", message)
}

/// Decoded samples of a lossless source.
struct Samples {
    width: u32,
    height: u32,
    /// `DeviceGray`, `DeviceRGB` or `DeviceCMYK`.
    space: &'static str,
    components: usize,
    /// 8-bit samples, row by row, top row first.
    data: Vec<u8>,
    /// 8-bit alpha, when any pixel is not opaque.
    alpha: Option<Vec<u8>>,
}

/// The image formats `imageDocument` takes, from the leading bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Bmp,
    Tiff,
}

pub fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        Some(ImageFormat::Tiff)
    } else {
        None
    }
}

fn format_for(bytes: &[u8], mime_type: &str) -> Result<ImageFormat, EditorError> {
    let declared = match mime_type.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(ImageFormat::Jpeg),
        "image/png" | "image/apng" => Some(ImageFormat::Png),
        "image/webp" => Some(ImageFormat::WebP),
        "image/gif" => Some(ImageFormat::Gif),
        "image/bmp" | "image/x-bmp" | "image/x-ms-bmp" => Some(ImageFormat::Bmp),
        "image/tiff" | "image/tif" | "image/x-tiff" => Some(ImageFormat::Tiff),
        "" | "application/octet-stream" => None,
        other => return Err(refused(format!("{other} is not an image type this editor opens"))),
    };
    // The bytes decide (a mislabelled upload still opens); an unknown
    // signature falls back to the declared type.
    sniff(bytes).or(declared).ok_or_else(|| refused("the file is not a JPEG, PNG, WebP, GIF, BMP or TIFF image"))
}

fn check_size(width: u32, height: u32) -> Result<(), EditorError> {
    if width == 0 || height == 0 {
        return Err(refused("the image has no pixels"));
    }
    if width > MAX_SIDE || height > MAX_SIDE || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(refused(format!("images up to {MAX_SIDE} pixels a side and 100 megapixels open in the editor")));
    }
    Ok(())
}

/// The image as a one-page PDF (see the module documentation).
pub fn image_document(bytes: &[u8], mime_type: &str) -> Result<Vec<u8>, EditorError> {
    image_document_sized(bytes, mime_type).map(|(pdf, _, _)| pdf)
}

/// [`image_document`] with the page's pixel size (width, height).
pub fn image_document_sized(bytes: &[u8], mime_type: &str) -> Result<(Vec<u8>, u32, u32), EditorError> {
    let pdf = match format_for(bytes, mime_type)? {
        ImageFormat::Jpeg => jpeg_document(bytes),
        ImageFormat::Png => samples_document(png_samples(bytes)?),
        ImageFormat::WebP => samples_document(webp_samples(bytes)?),
        ImageFormat::Gif => samples_document(gif_samples(bytes)?),
        ImageFormat::Bmp => samples_document(bmp_samples(bytes)?),
        ImageFormat::Tiff => samples_document(tiff_samples(bytes)?),
    }?;
    let (width, height) = page_size(&pdf).ok_or_else(|| refused("the page size could not be read back"))?;
    Ok((pdf, width, height))
}

/// The MediaBox size this module wrote.
fn page_size(pdf: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(pdf.get(..pdf.len().min(512))?).ok().or_else(|| {
        let at = pdf.windows(9).position(|w| w == b"/MediaBox")?;
        std::str::from_utf8(&pdf[at..(at + 64).min(pdf.len())]).ok()
    })?;
    let at = text.find("/MediaBox [0 0 ")? + "/MediaBox [0 0 ".len();
    let mut parts = text[at..].split([' ', ']']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

// ---------------------------------------------------------------- writing

struct ImageObject {
    width: u32,
    height: u32,
    dict: String,
    data: Vec<u8>,
    smask: Option<Vec<u8>>,
}

fn real(v: f64) -> String {
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v:.6}")
    }
}

/// A one-page PDF of `page_width × page_height` points drawing `image` with
/// `matrix` (unit square to page).
fn write_pdf(image: &ImageObject, page_width: u32, page_height: u32, matrix: [f64; 6]) -> Vec<u8> {
    let mut out: Vec<u8> = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |out: &mut Vec<u8>, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    let content = format!("q {} cm /Im0 Do Q\n", matrix.iter().map(|v| real(*v)).collect::<Vec<_>>().join(" "));
    object(&mut out, b"<< /Type /Catalog /Pages 2 0 R >>");
    object(&mut out, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    object(
        &mut out,
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {page_width} {page_height}] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>"
        )
        .as_bytes(),
    );
    let mut body = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    body.extend_from_slice(content.as_bytes());
    body.extend_from_slice(b"\nendstream");
    object(&mut out, &body);
    let smask = if image.smask.is_some() { " /SMask 6 0 R" } else { "" };
    let mut body = format!(
        "<< /Type /XObject /Subtype /Image /Width {} /Height {} {}{smask} /Length {} >>\nstream\n",
        image.width,
        image.height,
        image.dict,
        image.data.len()
    )
    .into_bytes();
    body.extend_from_slice(&image.data);
    body.extend_from_slice(b"\nendstream");
    object(&mut out, &body);
    if let Some(mask) = &image.smask {
        let mut body = format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            image.width,
            image.height,
            mask.len()
        )
        .into_bytes();
        body.extend_from_slice(mask);
        body.extend_from_slice(b"\nendstream");
        object(&mut out, &body);
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for offset in &offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());
    out
}

fn samples_document(samples: Samples) -> Result<Vec<u8>, EditorError> {
    check_size(samples.width, samples.height)?;
    let expected = samples.width as usize * samples.height as usize * samples.components;
    if samples.data.len() != expected {
        return Err(refused("the image data is incomplete"));
    }
    let image = ImageObject {
        width: samples.width,
        height: samples.height,
        dict: format!("/ColorSpace /{} /BitsPerComponent 8 /Filter /FlateDecode", samples.space),
        data: wellfriendpdf_engine::filters::flate_encode(&samples.data, 6),
        smask: samples.alpha.as_ref().map(|a| wellfriendpdf_engine::filters::flate_encode(a, 6)),
    };
    let (w, h) = (f64::from(samples.width), f64::from(samples.height));
    Ok(write_pdf(&image, samples.width, samples.height, [w, 0.0, 0.0, h, 0.0, 0.0]))
}

// ---------------------------------------------------------------- JPEG

/// The EXIF orientation (1 to 8) of a JPEG, 1 when it has none.
pub fn jpeg_orientation(bytes: &[u8]) -> u16 {
    let mut at = 2;
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xFF {
            return 1;
        }
        let marker = bytes[at + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            at += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return 1;
        }
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        let segment = bytes.get(at + 4..at + 2 + length).unwrap_or(&[]);
        if marker == 0xE1 && segment.starts_with(b"Exif\0\0") {
            return exif_orientation(&segment[6..]).unwrap_or(1);
        }
        at += 2 + length;
    }
    1
}

fn exif_orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b = tiff.get(at..at + 2)?;
        Some(if little { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let b = tiff.get(at..at + 4)?;
        Some(if little { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    let ifd = u32_at(4)? as usize;
    let count = usize::from(u16_at(ifd)?);
    for entry in 0..count.min(256) {
        let at = ifd + 2 + entry * 12;
        if u16_at(at)? == 0x0112 {
            let value = u16_at(at + 8)?;
            return (1..=8).contains(&value).then_some(value);
        }
    }
    None
}

/// Page size and unit-square matrix showing a `width × height` image in
/// EXIF `orientation`.
pub fn oriented(width: u32, height: u32, orientation: u16) -> (u32, u32, [f64; 6]) {
    let (w, h) = (f64::from(width), f64::from(height));
    let swapped = orientation >= 5;
    let (page_w, page_h) = if swapped { (height, width) } else { (width, height) };
    let ph = f64::from(page_h);
    // Displayed position (top-left origin) of image pixel position (x, y).
    let display = |x: f64, y: f64| -> (f64, f64) {
        match orientation {
            2 => (w - x, y),
            3 => (w - x, h - y),
            4 => (x, h - y),
            5 => (y, x),
            6 => (h - y, x),
            7 => (h - y, w - x),
            8 => (y, w - x),
            _ => (x, y),
        }
    };
    let page = |u: f64, v: f64| -> (f64, f64) {
        let (x, y) = display(u * w, (1.0 - v) * h);
        (x, ph - y)
    };
    let (e, f) = page(0.0, 0.0);
    let (ax, ay) = page(1.0, 0.0);
    let (cx, cy) = page(0.0, 1.0);
    (page_w, page_h, [ax - e, ay - f, cx - e, cy - f, e, f])
}

fn jpeg_document(bytes: &[u8]) -> Result<Vec<u8>, EditorError> {
    let (width, height, channels) = wellfriendpdf_engine::ImageDecoder::jpeg_metadata(bytes)
        .map_err(|e| refused(format!("the JPEG could not be read: {e}")))?;
    check_size(width, height)?;
    let adobe = bytes.windows(7).take(65_536).any(|w| w[0] == 0xFF && w[1] == 0xEE && &w[4..7] == b"Ado");
    let dict = match channels {
        1 => "/ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /DCTDecode".to_owned(),
        3 => "/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode".to_owned(),
        4 if adobe => "/ColorSpace /DeviceCMYK /BitsPerComponent 8 /Decode [1 0 1 0 1 0 1 0] /Filter /DCTDecode".to_owned(),
        4 => "/ColorSpace /DeviceCMYK /BitsPerComponent 8 /Filter /DCTDecode".to_owned(),
        other => return Err(refused(format!("JPEG images with {other} channels cannot be opened"))),
    };
    let (page_w, page_h, matrix) = oriented(width, height, jpeg_orientation(bytes));
    let image = ImageObject { width, height, dict, data: bytes.to_vec(), smask: None };
    Ok(write_pdf(&image, page_w, page_h, matrix))
}

// ---------------------------------------------------------------- decoders

fn split_alpha(data: &[u8], components: usize) -> (Vec<u8>, Option<Vec<u8>>) {
    let colour = components - 1;
    let mut out = Vec::with_capacity(data.len() / components * colour);
    let mut alpha = Vec::with_capacity(data.len() / components);
    for px in data.chunks_exact(components) {
        out.extend_from_slice(&px[..colour]);
        alpha.push(px[colour]);
    }
    let opaque = alpha.iter().all(|&a| a == 255);
    (out, (!opaque).then_some(alpha))
}

fn with_alpha(width: u32, height: u32, data: Vec<u8>, components: usize, has_alpha: bool) -> Samples {
    let colour = if has_alpha { components - 1 } else { components };
    let (data, alpha) = if has_alpha { split_alpha(&data, components) } else { (data, None) };
    Samples {
        width,
        height,
        space: if colour == 1 { "DeviceGray" } else { "DeviceRGB" },
        components: colour,
        data,
        alpha,
    }
}

fn png_samples(bytes: &[u8]) -> Result<Samples, EditorError> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| refused(format!("the PNG could not be read: {e}")))?;
    let (width, height) = reader.info().size();
    check_size(width, height)?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer).map_err(|e| refused(format!("the PNG could not be read: {e}")))?;
    buffer.truncate(frame.buffer_size());
    let (components, alpha) = match frame.color_type {
        png::ColorType::Grayscale => (1, false),
        png::ColorType::GrayscaleAlpha => (2, true),
        png::ColorType::Rgb => (3, false),
        png::ColorType::Rgba => (4, true),
        png::ColorType::Indexed => return Err(refused("the PNG palette could not be expanded")),
    };
    // Rows are tightly packed for 8-bit output.
    Ok(with_alpha(width, height, buffer, components, alpha))
}

fn webp_samples(bytes: &[u8]) -> Result<Samples, EditorError> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| refused(format!("the WebP image could not be read: {e}")))?;
    let (width, height) = decoder.dimensions();
    check_size(width, height)?;
    let alpha = decoder.has_alpha();
    let size = decoder.output_buffer_size().ok_or_else(|| refused("the WebP image is too large"))?;
    let mut buffer = vec![0; size];
    decoder.read_image(&mut buffer).map_err(|e| refused(format!("the WebP image could not be read: {e}")))?;
    Ok(with_alpha(width, height, buffer, if alpha { 4 } else { 3 }, alpha))
}

fn gif_samples(bytes: &[u8]) -> Result<Samples, EditorError> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(Cursor::new(bytes)).map_err(|e| refused(format!("the GIF could not be read: {e}")))?;
    let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
    check_size(width, height)?;
    let frame = decoder
        .read_next_frame()
        .map_err(|e| refused(format!("the GIF could not be read: {e}")))?
        .ok_or_else(|| refused("the GIF has no frames"))?;
    // The first frame on a transparent canvas of the logical screen size.
    let mut canvas = vec![0u8; width as usize * height as usize * 4];
    let (fx, fy, fw, fh) = (usize::from(frame.left), usize::from(frame.top), usize::from(frame.width), usize::from(frame.height));
    for y in 0..fh {
        for x in 0..fw {
            let (cx, cy) = (fx + x, fy + y);
            if cx >= width as usize || cy >= height as usize {
                continue;
            }
            let from = (y * fw + x) * 4;
            let to = (cy * width as usize + cx) * 4;
            if let Some(px) = frame.buffer.get(from..from + 4) {
                canvas[to..to + 4].copy_from_slice(px);
            }
        }
    }
    Ok(with_alpha(width, height, canvas, 4, true))
}

fn tiff_samples(bytes: &[u8]) -> Result<Samples, EditorError> {
    use tiff::decoder::{Decoder, DecodingResult, Limits};
    use tiff::ColorType;
    let fail = |e: tiff::TiffError| refused(format!("the TIFF image could not be read: {e}"));
    let mut decoder = Decoder::new(Cursor::new(bytes)).map_err(fail)?;
    let mut limits = Limits::default();
    limits.decoding_buffer_size = 1 << 30;
    limits.intermediate_buffer_size = 1 << 30;
    decoder = decoder.with_limits(limits);
    let (width, height) = decoder.dimensions().map_err(fail)?;
    check_size(width, height)?;
    let colour = decoder.colortype().map_err(fail)?;
    let image = decoder.read_image().map_err(fail)?;
    let eight: Vec<u8> = match image {
        DecodingResult::U8(data) => data,
        DecodingResult::U16(data) => data.iter().map(|v| (v >> 8) as u8).collect(),
        _ => return Err(refused("this TIFF sample format cannot be opened")),
    };
    let pixels = width as usize * height as usize;
    match colour {
        ColorType::Gray(8) | ColorType::Gray(16) => Ok(with_alpha(width, height, eight, 1, false)),
        ColorType::GrayA(8) | ColorType::GrayA(16) => Ok(with_alpha(width, height, eight, 2, true)),
        ColorType::RGB(8) | ColorType::RGB(16) => Ok(with_alpha(width, height, eight, 3, false)),
        ColorType::RGBA(8) | ColorType::RGBA(16) => Ok(with_alpha(width, height, eight, 4, true)),
        ColorType::CMYK(8) => Ok(Samples { width, height, space: "DeviceCMYK", components: 4, data: eight, alpha: None }),
        ColorType::Gray(bits @ (1 | 2 | 4)) => {
            // Packed rows: expand to 8 bits (TIFF grey is black-is-zero here).
            let stride = (width as usize * usize::from(bits)).div_ceil(8);
            let max = (1u16 << bits) - 1;
            let mut data = Vec::with_capacity(pixels);
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let bit = x * usize::from(bits);
                    let byte = eight.get(y * stride + bit / 8).copied().unwrap_or(0);
                    let value = (u16::from(byte) >> (8 - usize::from(bits) - bit % 8)) & max;
                    data.push((value * 255 / max) as u8);
                }
            }
            Ok(with_alpha(width, height, data, 1, false))
        }
        other => Err(refused(format!("TIFF images in {other:?} cannot be opened"))),
    }
}

/// BMP (Windows and OS/2 headers; 1, 4, 8, 16, 24 and 32 bits; RLE4, RLE8
/// and bit-field compression).
fn bmp_samples(bytes: &[u8]) -> Result<Samples, EditorError> {
    let fail = || refused("the BMP image could not be read");
    let u16_at = |at: usize| bytes.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let data_offset = u32_at(10).ok_or_else(fail)? as usize;
    let header = u32_at(14).ok_or_else(fail)? as usize;
    let (width, raw_height, bpp, compression, colours_used) = if header == 12 {
        (i64::from(u16_at(18).ok_or_else(fail)?), i64::from(u16_at(20).ok_or_else(fail)? as i16), u16_at(24).ok_or_else(fail)?, 0, 0)
    } else {
        (
            i64::from(u32_at(18).ok_or_else(fail)? as i32),
            i64::from(u32_at(22).ok_or_else(fail)? as i32),
            u16_at(28).ok_or_else(fail)?,
            u32_at(30).ok_or_else(fail)?,
            u32_at(46).unwrap_or(0) as usize,
        )
    };
    if width <= 0 || raw_height == 0 {
        return Err(fail());
    }
    let top_down = raw_height < 0;
    let (width, height) = (width as u32, raw_height.unsigned_abs() as u32);
    check_size(width, height)?;
    let (w, h) = (width as usize, height as usize);
    // Bit-field masks (BI_BITFIELDS / BI_ALPHABITFIELDS, or V4/V5 headers).
    let masks = if compression == 3 || compression == 6 || (header >= 56 && (bpp == 16 || bpp == 32) && compression != 0) {
        let base = if header >= 52 { 14 + 40 } else { 14 + header };
        let alpha_mask = if compression == 6 || header >= 56 { u32_at(base + 12).unwrap_or(0) } else { 0 };
        Some([u32_at(base).ok_or_else(fail)?, u32_at(base + 4).ok_or_else(fail)?, u32_at(base + 8).ok_or_else(fail)?, alpha_mask])
    } else {
        None
    };
    let palette_at = 14 + header + if compression == 3 && header == 40 { 12 } else if compression == 6 && header == 40 { 16 } else { 0 };
    let entry = if header == 12 { 3 } else { 4 };
    let palette_len = if bpp <= 8 { if colours_used > 0 { colours_used.min(256) } else { 1 << bpp } } else { 0 };
    let palette: Vec<[u8; 3]> = (0..palette_len)
        .map(|i| {
            let at = palette_at + i * entry;
            bytes.get(at..at + 3).map(|p| [p[2], p[1], p[0]]).unwrap_or([0, 0, 0])
        })
        .collect();
    let pixels = bytes.get(data_offset..).ok_or_else(fail)?;
    let mut rgb = vec![0u8; w * h * 3];
    let mut alpha = vec![255u8; w * h];
    let mut put = |x: usize, y: usize, c: [u8; 3], a: u8| {
        if x < w && y < h {
            let row = if top_down { y } else { h - 1 - y };
            let i = row * w + x;
            rgb[i * 3..i * 3 + 3].copy_from_slice(&c);
            alpha[i] = a;
        }
    };
    let colour = |index: usize| palette.get(index).copied().unwrap_or([0, 0, 0]);
    match (compression, bpp) {
        (1, 8) | (2, 4) => {
            // RLE8 / RLE4, rows from the bottom.
            let (mut x, mut y, mut at) = (0usize, 0usize, 0usize);
            while at + 1 < pixels.len() && y < h {
                let (count, value) = (usize::from(pixels[at]), pixels[at + 1]);
                at += 2;
                if count > 0 {
                    for k in 0..count {
                        let index = if bpp == 8 { usize::from(value) } else if k % 2 == 0 { usize::from(value >> 4) } else { usize::from(value & 15) };
                        put(x, y, colour(index), 255);
                        x += 1;
                    }
                    continue;
                }
                match value {
                    0 => {
                        x = 0;
                        y += 1;
                    }
                    1 => break,
                    2 => {
                        x += usize::from(*pixels.get(at).unwrap_or(&0));
                        y += usize::from(*pixels.get(at + 1).unwrap_or(&0));
                        at += 2;
                    }
                    literal => {
                        let n = usize::from(literal);
                        let size = if bpp == 8 { n } else { n.div_ceil(2) };
                        for k in 0..n {
                            let byte = *pixels.get(at + if bpp == 8 { k } else { k / 2 }).unwrap_or(&0);
                            let index = if bpp == 8 { usize::from(byte) } else if k % 2 == 0 { usize::from(byte >> 4) } else { usize::from(byte & 15) };
                            put(x, y, colour(index), 255);
                            x += 1;
                        }
                        at += size + size % 2;
                    }
                }
            }
        }
        (0 | 3 | 6, 1 | 4 | 8 | 16 | 24 | 32) => {
            let stride = (w * usize::from(bpp)).div_ceil(32) * 4;
            let channel = |value: u32, mask: u32| -> u8 {
                if mask == 0 {
                    return 255;
                }
                let shift = mask.trailing_zeros();
                let bits = (mask >> shift).count_ones();
                let v = (value & mask) >> shift;
                let max = (1u64 << bits) - 1;
                ((u64::from(v) * 255 + max / 2) / max) as u8
            };
            for y in 0..h {
                let row = pixels.get(y * stride..(y + 1) * stride).unwrap_or(&[]);
                for x in 0..w {
                    match bpp {
                        1 | 4 | 8 => {
                            let bit = x * usize::from(bpp);
                            let byte = row.get(bit / 8).copied().unwrap_or(0);
                            let index = (byte >> (8 - usize::from(bpp) - bit % 8)) & ((1u16 << bpp) - 1) as u8;
                            put(x, y, colour(usize::from(index)), 255);
                        }
                        24 => {
                            let p = row.get(x * 3..x * 3 + 3).unwrap_or(&[0, 0, 0]);
                            put(x, y, [p[2], p[1], p[0]], 255);
                        }
                        16 => {
                            let v = u32::from(u16::from_le_bytes([row.get(x * 2).copied().unwrap_or(0), row.get(x * 2 + 1).copied().unwrap_or(0)]));
                            let m = masks.unwrap_or([0x7C00, 0x03E0, 0x001F, 0]);
                            put(x, y, [channel(v, m[0]), channel(v, m[1]), channel(v, m[2])], if m[3] != 0 { channel(v, m[3]) } else { 255 });
                        }
                        _ => {
                            let p = row.get(x * 4..x * 4 + 4).unwrap_or(&[0, 0, 0, 0]);
                            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                            let m = masks.unwrap_or([0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0]);
                            put(x, y, [channel(v, m[0]), channel(v, m[1]), channel(v, m[2])], if m[3] != 0 { channel(v, m[3]) } else { 255 });
                        }
                    }
                }
            }
        }
        _ => return Err(refused("this BMP compression cannot be opened")),
    }
    let opaque = alpha.iter().all(|&a| a == 255);
    Ok(Samples { width, height, space: "DeviceRGB", components: 3, data: rgb, alpha: (!opaque).then_some(alpha) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientations_map_the_unit_square_onto_the_displayed_page() {
        // Rotated 90° clockwise: a 40 × 30 image shows 30 wide, 40 high.
        let (w, h, m) = oriented(40, 30, 6);
        assert_eq!((w, h), (30, 40));
        // The image's top-left pixel corner (u 0, v 1) lands top-right.
        let (x, y) = (m[2] + m[4], m[3] + m[5]);
        assert_eq!((x, y), (30.0, 40.0));
        assert_eq!(oriented(40, 30, 1), (40, 30, [40.0, 0.0, 0.0, 30.0, 0.0, 0.0]));
        let (_, _, flipped) = oriented(40, 30, 2);
        assert_eq!(flipped, [-40.0, 0.0, 0.0, 30.0, 40.0, 0.0]);
    }

    #[test]
    fn formats_are_read_from_their_signatures() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some(ImageFormat::Png));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::WebP));
        assert_eq!(sniff(b"II*\0...."), Some(ImageFormat::Tiff));
        assert!(format_for(b"plain text", "text/plain").is_err());
    }

    #[test]
    fn a_bottom_up_24_bit_bmp_reads_row_by_row() {
        // 2 × 2: bottom row blue, red; top row green, white.
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&[0; 8]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0]);
        bmp.extend_from_slice(&[0, 255, 0, 255, 255, 255, 0, 0]);
        let samples = bmp_samples(&bmp).unwrap();
        assert_eq!(samples.data, vec![0, 255, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0]);
        assert!(samples.alpha.is_none());
    }
}

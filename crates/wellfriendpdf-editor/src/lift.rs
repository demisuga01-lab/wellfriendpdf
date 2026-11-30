//! `liftRegion`: the pixels of a raster image under a rectangle become an
//! image object of their own, drawn at exactly the same place.
//!
//! The lifted image is drawn right after the source image's own `Do` (or
//! inline image), inside the same graphics state, so the same CTM, clip,
//! soft mask, blend mode, transparency and (for stencil masks) fill colour
//! apply: `q S cm /WFlift1 Do Q`, where `S` maps the unit square onto the
//! cropped pixel rectangle of the source image. Under it the source area is
//! painted with the paper colour (a rectangle, or for masked images the same
//! mask filled with paper), so moving or deleting the lifted object leaves
//! clean paper behind and the page looks the same until then.
//!
//! Samples are copied losslessly whenever the source's filters are lossless
//! (Flate, LZW, RunLength, ASCII): the crop keeps the colour space, bits per
//! component, `/Decode`, `/Intent` and colour-key mask. Images in a codec
//! format (JPEG, JPEG 2000, JBIG2, CCITT) are decoded as the renderer decodes
//! them and stored as device grey or RGB samples (Flate).

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use wellfriendpdf_engine::{ContentEngine, ImageReference, RawImage, StreamDecodeStatus};

use crate::error::EditorError;
use crate::ops::{Paint, Rect};

fn refused(message: impl Into<String>) -> EditorError {
    EditorError::new("EDITOR_LIFT_REFUSED", message)
}

const CODEC_FILTERS: [&str; 8] = ["DCTDecode", "DCT", "JPXDecode", "JPX", "JBIG2Decode", "CCITTFaxDecode", "CCF", "JBIG2"];

/// The paper colour under a lifted region: given, or measured around it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum LiftFill {
    Keyword(FillKeyword),
    Paint(Paint),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FillKeyword {
    #[serde(rename = "auto")]
    Auto,
}

impl Default for LiftFill {
    fn default() -> Self {
        LiftFill::Keyword(FillKeyword::Auto)
    }
}

/// What is drawn under the lifted image.
pub(crate) enum Underlay {
    /// A rectangle in this colour.
    Rect(Paint),
    /// Nothing is painted: the source (a stencil mask) is replaced by this
    /// copy without the lifted samples.
    Cleared(ObjectId),
    /// A one-pixel paper image carrying the lifted image's mask.
    Image(ObjectId),
}

pub(crate) struct Lifted {
    pub image: ObjectId,
    pub underlay: Underlay,
    /// Unit square to the cropped part of the source image's unit square.
    pub sub: [f64; 6],
    /// Page-space box of the lifted pixels.
    pub changed: [f64; 4],
}

fn name_of(object: &Object) -> Option<&str> {
    object.as_name().ok().and_then(|n| std::str::from_utf8(n).ok())
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    match object {
        Object::Reference(id) => document.get_object(*id).unwrap_or(object),
        other => other,
    }
}

fn filters(dict: &Dictionary, document: &Document) -> Vec<String> {
    let entry = dict.get(b"Filter").or_else(|_| dict.get(b"F"));
    match entry.map(|o| resolve(document, o)) {
        Ok(Object::Name(n)) => vec![String::from_utf8_lossy(n).into_owned()],
        Ok(Object::Array(items)) => items.iter().filter_map(|i| name_of(resolve(document, i))).map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn integer(dict: &Dictionary, document: &Document, keys: &[&[u8]]) -> Option<i64> {
    keys.iter().find_map(|k| dict.get(k).ok()).map(|o| resolve(document, o)).and_then(|o| match o {
        Object::Integer(i) => Some(*i),
        Object::Real(r) => Some(*r as i64),
        _ => None,
    })
}

fn flag(dict: &Dictionary, keys: &[&[u8]]) -> bool {
    keys.iter().find_map(|k| dict.get(k).ok()).and_then(|o| o.as_bool().ok()).unwrap_or(false)
}

/// Components of a colour space (`None` when unknown).
fn components(document: &Document, space: &Object) -> Option<u32> {
    match resolve(document, space) {
        Object::Name(name) => match name.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" | b"Indexed" | b"I" | b"Separation" | b"Pattern" => Some(1),
            b"DeviceRGB" | b"RGB" | b"CalRGB" | b"Lab" => Some(3),
            b"DeviceCMYK" | b"CMYK" => Some(4),
            _ => None,
        },
        Object::Array(items) => {
            let family = items.first().and_then(name_of)?;
            match family {
                "ICCBased" => {
                    let stream = resolve(document, items.get(1)?).as_stream().ok()?;
                    stream.dict.get(b"N").ok().and_then(|n| n.as_i64().ok()).map(|n| n as u32)
                }
                "Indexed" | "I" | "Separation" => Some(1),
                "DeviceN" => resolve(document, items.get(1)?).as_array().ok().map(|a| a.len() as u32),
                "CalGray" => Some(1),
                "CalRGB" | "Lab" => Some(3),
                _ => components(document, items.first()?),
            }
        }
        _ => None,
    }
}

/// Copy the pixel rectangle `[c0, c1) × [r0, r1)` out of packed samples.
fn crop_packed(data: &[u8], width: usize, height: usize, bits_per_pixel: usize, [c0, r0, c1, r1]: [usize; 4]) -> Vec<u8> {
    let stride = (width * bits_per_pixel).div_ceil(8);
    let out_width = c1 - c0;
    let out_stride = (out_width * bits_per_pixel).div_ceil(8);
    let mut out = vec![0u8; out_stride * (r1 - r0)];
    let row = |y: usize| -> &[u8] {
        let start = (y * stride).min(data.len());
        &data[start..(start + stride).min(data.len())]
    };
    for y in r0..r1.min(height) {
        let source = row(y);
        let target = &mut out[(y - r0) * out_stride..(y - r0 + 1) * out_stride];
        if bits_per_pixel % 8 == 0 {
            let bytes = bits_per_pixel / 8;
            let from = (c0 * bytes).min(source.len());
            let to = (c1 * bytes).min(source.len());
            target[..to - from].copy_from_slice(&source[from..to]);
        } else {
            let bits = out_width * bits_per_pixel;
            let offset = c0 * bits_per_pixel;
            for bit in 0..bits {
                let at = offset + bit;
                let value = source.get(at / 8).map_or(0, |byte| (byte >> (7 - at % 8)) & 1);
                if value != 0 {
                    target[bit / 8] |= 1 << (7 - bit % 8);
                }
            }
        }
    }
    out
}

/// A Flate image stream.
fn image_stream(mut dict: Dictionary, samples: Vec<u8>) -> Stream {
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Image".to_vec()));
    dict.remove(b"Filter");
    dict.remove(b"DecodeParms");
    dict.remove(b"Length");
    let mut stream = Stream::new(dict, samples);
    let _ = stream.compress();
    stream
}

/// One image (or mask) of the source, cropped.
struct Cropped {
    dict: Dictionary,
    samples: Vec<u8>,
    /// Device grey or RGB pixels (8 bit) after the codec path, for masks
    /// that come with the decoded image (JPEG 2000 alpha).
    alpha: Option<Vec<u8>>,
}

/// Decode `object` (an image XObject) the way the renderer does.
fn decode_codec(engine: &ContentEngine, page: u32, id: ObjectId, dict: &Dictionary, document: &Document) -> Result<RawImage, EditorError> {
    let width = integer(dict, document, &[b"Width", b"W"]).unwrap_or(0) as u32;
    let height = integer(dict, document, &[b"Height", b"H"]).unwrap_or(0) as u32;
    let reference = ImageReference {
        page_number: page as usize,
        xobject_name: String::new(),
        object_number: id.0,
        generation_number: id.1,
        width,
        height,
        bits_per_component: integer(dict, document, &[b"BitsPerComponent", b"BPC"]).unwrap_or(1) as u8,
        color_space: dict.get(b"ColorSpace").ok().map(|o| resolve(document, o)).and_then(|o| match o {
            Object::Name(n) => Some(String::from_utf8_lossy(n).into_owned()),
            Object::Array(a) => a.first().and_then(name_of).map(str::to_owned),
            _ => None,
        }).unwrap_or_else(|| "DeviceGray".into()),
        filter: filters(dict, document),
        is_inline: false,
        is_mask: flag(dict, &[b"ImageMask"]),
        is_smask: false,
        inline_data: None,
    };
    engine.decode_image(&reference).map_err(|e| refused(format!("the image could not be decoded: {e}")))
}

/// Crop the image XObject `id` (or a mask of it) to the pixel box `crop` of
/// its own pixel grid.
fn crop_xobject(engine: &ContentEngine, page: u32, document: &Document, id: ObjectId, crop: [usize; 4]) -> Result<Cropped, EditorError> {
    let stream = document.get_object(id).and_then(Object::as_stream).map_err(|_| refused("the image no longer exists"))?;
    let dict = &stream.dict;
    let width = integer(dict, document, &[b"Width"]).unwrap_or(0).max(0) as usize;
    let height = integer(dict, document, &[b"Height"]).unwrap_or(0).max(0) as usize;
    let mask = flag(dict, &[b"ImageMask"]);
    let bpc = if mask { 1 } else { integer(dict, document, &[b"BitsPerComponent"]).unwrap_or(8).max(1) as usize };
    let [c0, r0, c1, r1] = crop;
    let mut out = Dictionary::new();
    out.set("Width", Object::Integer((c1 - c0) as i64));
    out.set("Height", Object::Integer((r1 - r0) as i64));
    let codec = filters(dict, document).iter().any(|f| CODEC_FILTERS.contains(&f.as_str()));
    let lossless = if codec {
        None
    } else {
        let object = engine.document().reader().get_object(id.0, id.1).map_err(|e| refused(e.to_string()))?;
        match wellfriendpdf_engine::decode_stream_lossless(&object, engine.document().reader()) {
            Ok(decoded) if decoded.status == StreamDecodeStatus::Complete => Some(decoded.data),
            _ => None,
        }
    };
    let comps = if mask { Some(1) } else { dict.get(b"ColorSpace").ok().and_then(|cs| components(document, cs)) };
    if let (Some(data), Some(comps)) = (lossless, comps) {
        // Same samples, same interpretation.
        for key in ["ColorSpace", "BitsPerComponent", "Decode", "Intent", "Interpolate", "ImageMask", "Matte", "OC"] {
            if let Ok(value) = dict.get(key.as_bytes()) {
                out.set(key, value.clone());
            }
        }
        if let Ok(Object::Array(key)) = dict.get(b"Mask").map(|m| resolve(document, m)) {
            out.set("Mask", Object::Array(key.clone()));
        }
        let samples = crop_packed(&data, width, height, bpc * comps as usize, crop);
        return Ok(Cropped { dict: out, samples, alpha: None });
    }
    if matches!(dict.get(b"Mask").map(|m| resolve(document, m)), Ok(Object::Array(_))) {
        return Err(refused("this image is masked by a colour key that only applies to its encoded samples"));
    }
    let raw = decode_codec(engine, page, id, dict, document)?;
    if raw.width as usize != width || raw.height as usize != height {
        return Err(refused("the image decodes to a different size than it declares"));
    }
    let channels = usize::from(raw.channels);
    if let Ok(value) = dict.get(b"OC") {
        out.set("OC", value.clone());
    }
    if mask {
        // Stencil samples come back as 0 / 255 before /Decode.
        let bits: Vec<u8> = raw.pixels.iter().map(|&p| u8::from(p > 127) * 255).collect();
        let packed = pack_bilevel(&bits, width, height);
        out.set("ImageMask", Object::Boolean(true));
        out.set("BitsPerComponent", Object::Integer(1));
        if let Ok(value) = dict.get(b"Decode") {
            out.set("Decode", value.clone());
        }
        return Ok(Cropped { dict: out, samples: crop_packed(&packed, width, height, 1, crop), alpha: None });
    }
    if let Ok(value) = dict.get(b"Interpolate") {
        out.set("Interpolate", value.clone());
    }
    let (colour, alpha) = match channels {
        1 => (raw.pixels, None),
        3 => (raw.pixels, None),
        4 => {
            let mut rgb = Vec::with_capacity(width * height * 3);
            let mut a = Vec::with_capacity(width * height);
            for px in raw.pixels.chunks_exact(4) {
                rgb.extend_from_slice(&px[..3]);
                a.push(px[3]);
            }
            (rgb, Some(a))
        }
        other => return Err(refused(format!("the image decodes to {other} channels"))),
    };
    let colour_channels = if channels == 1 { 1 } else { 3 };
    let bilevel = colour_channels == 1 && colour.iter().all(|&v| v == 0 || v == 255);
    out.set("ColorSpace", Object::Name(if colour_channels == 1 { b"DeviceGray".to_vec() } else { b"DeviceRGB".to_vec() }));
    let samples = if bilevel {
        out.set("BitsPerComponent", Object::Integer(1));
        // 1 = white: grey samples 255 become set bits.
        let packed = pack_bilevel(&colour, width, height);
        crop_packed(&packed, width, height, 1, crop)
    } else {
        out.set("BitsPerComponent", Object::Integer(8));
        crop_packed(&colour, width, height, 8 * colour_channels, crop)
    };
    let alpha = alpha.map(|a| crop_packed(&a, width, height, 8, crop));
    Ok(Cropped { dict: out, samples, alpha })
}

/// 0/255 samples to 1-bit rows (255 sets the bit).
fn pack_bilevel(values: &[u8], width: usize, height: usize) -> Vec<u8> {
    let stride = width.div_ceil(8);
    let mut out = vec![0u8; stride * height];
    for y in 0..height {
        for x in 0..width {
            if values.get(y * width + x).copied().unwrap_or(0) > 127 {
                out[y * stride + x / 8] |= 1 << (7 - x % 8);
            }
        }
    }
    out
}

fn invert(m: [f64; 6]) -> Option<[f64; 6]> {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-12 {
        return None;
    }
    let (a, b, c, d) = (m[3] / det, -m[1] / det, -m[2] / det, m[0] / det);
    Some([a, b, c, d, -(m[4] * a + m[5] * c), -(m[4] * b + m[5] * d)])
}

fn apply(m: [f64; 6], x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

/// The pixel box of a `width × height` image (unit square mapped to the
/// page by `matrix`) that covers the page rectangle `rect`.
pub(crate) fn pixel_box(matrix: [f64; 6], width: usize, height: usize, rect: &Rect) -> Option<[usize; 4]> {
    let inverse = invert(matrix)?;
    let corners = [(rect.x, rect.y), (rect.x + rect.width, rect.y), (rect.x, rect.y + rect.height), (rect.x + rect.width, rect.y + rect.height)];
    let (mut u0, mut v0, mut u1, mut v1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in corners {
        let (u, v) = apply(inverse, x, y);
        u0 = u0.min(u);
        v0 = v0.min(v);
        u1 = u1.max(u);
        v1 = v1.max(v);
    }
    let snap_down = |v: f64| (v + 1e-6).floor().max(0.0);
    let snap_up = |v: f64| (v - 1e-6).ceil().max(0.0);
    let (w, h) = (width as f64, height as f64);
    let c0 = snap_down(u0.clamp(0.0, 1.0) * w) as usize;
    let c1 = (snap_up(u1.clamp(0.0, 1.0) * w) as usize).min(width);
    let r0 = snap_down((1.0 - v1.clamp(0.0, 1.0)) * h) as usize;
    let r1 = (snap_up((1.0 - v0.clamp(0.0, 1.0)) * h) as usize).min(height);
    (c1 > c0 && r1 > r0).then_some([c0, r0, c1, r1])
}

/// The most common colour of the rendered page in a thin ring around `rect`.
fn measured_paper(input: &[u8], page: u32, rect: &Rect) -> Paint {
    const DPI: u32 = 72;
    let fallback = Paint::WHITE;
    let Ok(engine) = ContentEngine::open_bytes(input.to_vec()) else { return fallback };
    let Ok(buffer) = engine.render_page(page as usize, DPI) else { return fallback };
    let Ok(viewport) = engine.page_viewport(page as usize, DPI) else { return fallback };
    let m = viewport.to_transform().to_array();
    let raw = buffer.into_raw_image();
    let (w, h, channels) = (raw.width as i64, raw.height as i64, usize::from(raw.channels));
    let corners = [(rect.x, rect.y), (rect.x + rect.width, rect.y + rect.height)];
    let (ax, ay) = apply(m, corners[0].0, corners[0].1);
    let (bx, by) = apply(m, corners[1].0, corners[1].1);
    let (x0, x1) = (ax.min(bx).floor() as i64, ax.max(bx).ceil() as i64);
    let (y0, y1) = (ay.min(by).floor() as i64, ay.max(by).ceil() as i64);
    let mut counts: std::collections::HashMap<[u8; 3], usize> = std::collections::HashMap::new();
    let mut sums: std::collections::HashMap<[u8; 3], ([u64; 3], u64)> = std::collections::HashMap::new();
    for ring in 1..=3i64 {
        for y in (y0 - ring)..=(y1 + ring) {
            for x in (x0 - ring)..=(x1 + ring) {
                let edge = y == y0 - ring || y == y1 + ring || x == x0 - ring || x == x1 + ring;
                if !edge || x < 0 || y < 0 || x >= w || y >= h {
                    continue;
                }
                let at = (y * w + x) as usize * channels;
                let c = match channels {
                    1 => [raw.pixels[at]; 3],
                    _ => [raw.pixels[at], raw.pixels[at + 1], raw.pixels[at + 2]],
                };
                let key = c.map(|v| v & 0xF8);
                *counts.entry(key).or_default() += 1;
                let entry = sums.entry(key).or_default();
                for k in 0..3 {
                    entry.0[k] += u64::from(c[k]);
                }
                entry.1 += 1;
            }
        }
    }
    let Some((key, _)) = counts.into_iter().max_by_key(|(k, n)| (*n, *k)) else { return fallback };
    let (sum, n) = sums[&key];
    let c = |k: usize| ((sum[k] as f64 / n as f64) / 255.0 * 1000.0).round() / 1000.0;
    Paint::rgb(c(0), c(1), c(2))
}

/// Build the lifted image (and what goes under it) for the image object
/// drawn with `matrix` (`image` for an XObject; `inline` for an inline image
/// operator's stream).
pub(crate) fn lift(
    document: &mut Document,
    input: &[u8],
    page: u32,
    matrix: [f64; 6],
    image: Option<ObjectId>,
    inline: Option<&Stream>,
    rect: &Rect,
    fill: &LiftFill,
) -> Result<Lifted, EditorError> {
    let engine = ContentEngine::open_bytes(input.to_vec()).map_err(|e| refused(e.to_string()))?;
    // An inline image is lifted from a temporary XObject copy of itself.
    let source = match (image, inline) {
        (Some(id), _) => id,
        (None, Some(stream)) => return lift_inline(document, input, page, matrix, stream, rect, fill),
        _ => return Err(refused("only raster images can be lifted")),
    };
    let dict = document.get_object(source).and_then(Object::as_stream).map_err(|_| refused("the image no longer exists"))?.dict.clone();
    let width = integer(&dict, document, &[b"Width"]).unwrap_or(0).max(0) as usize;
    let height = integer(&dict, document, &[b"Height"]).unwrap_or(0).max(0) as usize;
    if width == 0 || height == 0 {
        return Err(refused("the image has no pixels"));
    }
    let crop = pixel_box(matrix, width, height, rect).ok_or_else(|| refused("the area does not cover any of the image's pixels"))?;
    let mut cropped = crop_xobject(&engine, page, document, source, crop)?;
    // Masks: cropped in their own pixel grid.
    let scaled = |mask_width: usize, mask_height: usize| -> [usize; 4] {
        let [c0, r0, c1, r1] = crop;
        let sx = |c: usize, up: bool| {
            let v = c as f64 * mask_width as f64 / width as f64;
            (if up { v.ceil() } else { v.floor() } as usize).min(mask_width)
        };
        let sy = |r: usize, up: bool| {
            let v = r as f64 * mask_height as f64 / height as f64;
            (if up { v.ceil() } else { v.floor() } as usize).min(mask_height)
        };
        [sx(c0, false), sy(r0, false), sx(c1, true).max(sx(c0, false) + 1), sy(r1, true).max(sy(r0, false) + 1)]
    };
    let mut mask_entry: Option<(&'static str, ObjectId)> = None;
    for key in ["SMask", "Mask"] {
        let Ok(Object::Reference(mask_id)) = dict.get(key.as_bytes()).cloned() else { continue };
        let Ok(mask_stream) = document.get_object(mask_id).and_then(Object::as_stream) else { continue };
        let mw = integer(&mask_stream.dict, document, &[b"Width"]).unwrap_or(0).max(1) as usize;
        let mh = integer(&mask_stream.dict, document, &[b"Height"]).unwrap_or(0).max(1) as usize;
        let mask = crop_xobject(&engine, page, document, mask_id, scaled(mw, mh))?;
        let stream = image_stream(mask.dict, mask.samples);
        let id = document.add_object(stream);
        cropped.dict.set(key, Object::Reference(id));
        mask_entry = Some((key, id));
        break;
    }
    if let Some(alpha) = cropped.alpha.take() {
        let mut dict = Dictionary::new();
        dict.set("Width", Object::Integer((crop[2] - crop[0]) as i64));
        dict.set("Height", Object::Integer((crop[3] - crop[1]) as i64));
        dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        dict.set("BitsPerComponent", Object::Integer(8));
        let id = document.add_object(image_stream(dict, alpha));
        cropped.dict.set("SMask", Object::Reference(id));
        mask_entry = Some(("SMask", id));
    }
    let stencil = flag(&cropped.dict, &[b"ImageMask"]);
    let lifted = document.add_object(image_stream(cropped.dict, cropped.samples));
    if stencil {
        // A stencil mask paints only its set samples, so the area is taken
        // out of the source mask (whatever is under it shows, as before)
        // rather than painted over: the placement draws a copy of the
        // source without the lifted samples.
        let mut whole = crop_xobject(&engine, page, document, source, [0, 0, width, height])?;
        let inverted = matches!(whole.dict.get(b"Decode").map(|d| resolve(document, d)), Ok(Object::Array(d)) if d.first().and_then(|v| v.as_i64().ok()) == Some(1) || d.first().and_then(|v| v.as_f32().ok()) == Some(1.0));
        let stride = width.div_ceil(8);
        let [c0, r0, c1, r1] = crop;
        for y in r0..r1 {
            for x in c0..c1 {
                let byte = &mut whole.samples[y * stride + x / 8];
                let bit = 1 << (7 - x % 8);
                // Not painted: 1 with the default /Decode [0 1], 0 with [1 0].
                if inverted { *byte &= !bit } else { *byte |= bit }
            }
        }
        whole.dict.set("Width", Object::Integer(width as i64));
        whole.dict.set("Height", Object::Integer(height as i64));
        let cleared = document.add_object(image_stream(whole.dict, whole.samples));
        return Ok(finish(matrix, width, height, crop, lifted, Underlay::Cleared(cleared)));
    }
    let paper = match fill {
        LiftFill::Paint(paint) => paint.clone(),
        LiftFill::Keyword(FillKeyword::Auto) => measured_paper(input, page, rect),
    };
    let underlay = if let Some((key, mask)) = mask_entry {
        let rgb = paper.approximate_rgb();
        let mut dict = Dictionary::new();
        dict.set("Width", Object::Integer(1));
        dict.set("Height", Object::Integer(1));
        dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        dict.set("BitsPerComponent", Object::Integer(8));
        dict.set(key, Object::Reference(mask));
        let samples = rgb.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect();
        Underlay::Image(document.add_object(image_stream(dict, samples)))
    } else {
        Underlay::Rect(paper)
    };
    Ok(finish(matrix, width, height, crop, lifted, underlay))
}

fn finish(matrix: [f64; 6], width: usize, height: usize, crop: [usize; 4], image: ObjectId, underlay: Underlay) -> Lifted {
    let [c0, r0, c1, r1] = crop;
    let (w, h) = (width as f64, height as f64);
    let sub = [(c1 - c0) as f64 / w, 0.0, 0.0, (r1 - r0) as f64 / h, c0 as f64 / w, 1.0 - r1 as f64 / h];
    let unit = [sub[4], sub[5], sub[4] + sub[0], sub[5] + sub[3]];
    let corners = [(unit[0], unit[1]), (unit[2], unit[1]), (unit[0], unit[3]), (unit[2], unit[3])];
    let mut changed = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (u, v) in corners {
        let (x, y) = apply(matrix, u, v);
        changed = [changed[0].min(x), changed[1].min(y), changed[2].max(x), changed[3].max(y)];
    }
    Lifted { image, underlay, sub, changed }
}

/// Inline images: the image becomes an XObject copy for decoding, then is
/// lifted like any XObject.
fn lift_inline(document: &mut Document, input: &[u8], page: u32, matrix: [f64; 6], inline: &Stream, rect: &Rect, fill: &LiftFill) -> Result<Lifted, EditorError> {
    let expand = |key: &[u8]| -> Option<&'static str> {
        Some(match key {
            b"W" | b"Width" => "Width",
            b"H" | b"Height" => "Height",
            b"BPC" | b"BitsPerComponent" => "BitsPerComponent",
            b"CS" | b"ColorSpace" => "ColorSpace",
            b"F" | b"Filter" => "Filter",
            b"DP" | b"DecodeParms" => "DecodeParms",
            b"IM" | b"ImageMask" => "ImageMask",
            b"D" | b"Decode" => "Decode",
            b"I" | b"Interpolate" => "Interpolate",
            b"Intent" => "Intent",
            _ => return None,
        })
    };
    let name = |n: &[u8]| -> Vec<u8> {
        match n {
            b"G" => b"DeviceGray".to_vec(),
            b"RGB" => b"DeviceRGB".to_vec(),
            b"CMYK" => b"DeviceCMYK".to_vec(),
            b"I" => b"Indexed".to_vec(),
            b"AHx" => b"ASCIIHexDecode".to_vec(),
            b"A85" => b"ASCII85Decode".to_vec(),
            b"LZW" => b"LZWDecode".to_vec(),
            b"Fl" => b"FlateDecode".to_vec(),
            b"RL" => b"RunLengthDecode".to_vec(),
            b"CCF" => b"CCITTFaxDecode".to_vec(),
            b"DCT" => b"DCTDecode".to_vec(),
            other => other.to_vec(),
        }
    };
    let fix = |object: &Object| -> Object {
        match object {
            Object::Name(n) => Object::Name(name(n)),
            Object::Array(items) => Object::Array(items.iter().map(|i| match i {
                Object::Name(n) => Object::Name(name(n)),
                other => other.clone(),
            }).collect()),
            other => other.clone(),
        }
    };
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Image".to_vec()));
    for (key, value) in inline.dict.iter() {
        if let Some(full) = expand(key) {
            dict.set(full, fix(value));
        }
    }
    if let Ok(Object::Name(space)) = dict.get(b"ColorSpace") {
        if !matches!(space.as_slice(), b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" | b"Indexed") {
            return Err(refused("this inline image uses a named colour space; lift the image it belongs to instead"));
        }
    }
    let copy = Stream::new(dict, inline.content.clone()).with_compression(false);
    let id = document.add_object(copy);
    // Decode from the document as it now is (with the copy).
    let mut scratch = document.clone();
    let bytes = crate::overlay::save(&mut scratch)?;
    let lifted = lift(document, &bytes, page, matrix, Some(id), None, rect, fill);
    let _ = input;
    document.objects.remove(&id);
    lifted
}

/// Lift the raster pixels under `rect` on `page` (`liftRegion`): the
/// topmost image under the rectangle's centre (else the one it overlaps
/// most) is lifted, then `edit` (when given) is applied to the lifted object
/// in the same operation. Returns the new bytes; the report carries the
/// lifted object's selector (`None` once `edit` deleted it).
pub fn lift_region(
    input: &[u8],
    page: u32,
    rect: &Rect,
    fill: &LiftFill,
    edit: Option<&crate::content_objects::ObjectEdit>,
    fonts: &dyn crate::fonts::FontSource,
    report: &mut crate::apply::OperationReport,
) -> Result<Vec<u8>, EditorError> {
    use crate::content_objects::{edit_object_with, page_content_objects, ContentObjectKind, ContentObjectSelector, ObjectAction};
    let document = crate::overlay::load(input)?;
    let listed = page_content_objects(&document, page)?;
    drop(document);
    let area = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
    let centre = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    let images: Vec<_> = listed
        .objects
        .iter()
        .filter(|o| matches!(o.selector.kind, ContentObjectKind::Image | ContentObjectKind::InlineImage) && o.matrix.is_some())
        .collect();
    let shared = |b: [f64; 4]| {
        let w = b[2].min(area[2]) - b[0].max(area[0]);
        let h = b[3].min(area[3]) - b[1].max(area[1]);
        if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
    };
    let target = images
        .iter()
        .rev()
        .find(|o| o.bounds[0] <= centre.0 && centre.0 <= o.bounds[2] && o.bounds[1] <= centre.1 && centre.1 <= o.bounds[3])
        .or_else(|| images.iter().filter(|o| shared(o.bounds) > 0.0).max_by(|a, b| shared(a.bounds).total_cmp(&shared(b.bounds))))
        .ok_or_else(|| refused("there is no raster image under this area"))?;
    let outcome = edit_object_with(input, &target.selector, &ObjectAction::Lift { rect, fill }, fonts)?;
    let lifted = outcome.lifted.ok_or_else(|| refused("the area could not be lifted"))?;
    let find = |bytes: &[u8]| -> Result<Option<ContentObjectSelector>, EditorError> {
        let document = crate::overlay::load(bytes)?;
        Ok(page_content_objects(&document, page)?
            .objects
            .into_iter()
            .find(|o| o.selector.kind == ContentObjectKind::Image && o.image_object.as_ref().is_some_and(|id| (id.number, id.generation) == lifted))
            .map(|o| o.selector))
    };
    let mut bytes = outcome.bytes;
    let mut changed = outcome.changed;
    report.notes.extend(outcome.notes);
    let mut selector = find(&bytes)?;
    if let Some(edit) = edit {
        let current = selector.clone().ok_or_else(|| refused("the lifted image could not be found again"))?;
        let edited = edit_object_with(&bytes, &current, &ObjectAction::Edit(edit), fonts)?;
        bytes = edited.bytes;
        changed = [changed[0].min(edited.changed[0]), changed[1].min(edited.changed[1]), changed[2].max(edited.changed[2]), changed[3].max(edited.changed[3])];
        report.notes.extend(edited.notes);
        selector = find(&bytes)?;
    }
    report.changed_region = Some(changed);
    report.object = Some(selector);
    Ok(bytes)
}

/// The operators drawn after the source image: the paper under the region,
/// then the lifted image (`name` its resource name).
pub(crate) fn operators(lifted: &Lifted, name: &[u8], underlay_name: Option<&[u8]>) -> Result<Vec<lopdf::content::Operation>, EditorError> {
    use lopdf::content::Operation;
    let real = |v: f64| Object::Real(v as f32);
    let cm = || Operation::new("cm", lifted.sub.iter().map(|v| real(*v)).collect());
    let colour = |paint: &Paint| -> Result<Operation, EditorError> {
        Ok(match paint {
            Paint::Cmyk { c, m, y, k } => Operation::new("k", vec![real(*c), real(*m), real(*y), real(*k)]),
            other => {
                let [r, g, b] = other.approximate_rgb();
                Operation::new("rg", vec![real(r), real(g), real(b)])
            }
        })
    };
    let mut out = vec![Operation::new("q", vec![])];
    match &lifted.underlay {
        Underlay::Rect(paint) => {
            out.push(colour(paint)?);
            out.push(cm());
            out.push(Operation::new("re", vec![Object::Integer(0), Object::Integer(0), Object::Integer(1), Object::Integer(1)]));
            out.push(Operation::new("f", vec![]));
        }
        Underlay::Cleared(_) => {
            out.pop();
            out.push(Operation::new("q", vec![]));
            out.push(cm());
            out.push(Operation::new("Do", vec![Object::Name(name.to_vec())]));
            out.push(Operation::new("Q", vec![]));
            return Ok(out);
        }
        Underlay::Image(_) => {
            out.push(cm());
            out.push(Operation::new("Do", vec![Object::Name(underlay_name.unwrap_or(b"").to_vec())]));
        }
    }
    out.push(Operation::new("Q", vec![]));
    out.push(Operation::new("q", vec![]));
    out.push(cm());
    out.push(Operation::new("Do", vec![Object::Name(name.to_vec())]));
    out.push(Operation::new("Q", vec![]));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_crops_keep_every_sample() {
        // 10 × 2 one-bit image: row 0 = 1010101010, row 1 = 0101010101.
        let data = [0b1010_1010, 0b1000_0000, 0b0101_0101, 0b0100_0000];
        let out = crop_packed(&data, 10, 2, 1, [3, 0, 9, 2]);
        assert_eq!(out, vec![0b0101_0100, 0b1010_1000]);
        // Three-byte pixels.
        let rgb: Vec<u8> = (0..4 * 3 * 3).map(|v| v as u8).collect();
        let out = crop_packed(&rgb, 4, 3, 24, [1, 1, 3, 3]);
        assert_eq!(out, vec![15, 16, 17, 18, 19, 20, 27, 28, 29, 30, 31, 32]);
    }

    #[test]
    fn a_page_rectangle_maps_to_whole_pixels_of_the_image() {
        // A 100 × 50 image drawn at 200 × 100 pt from (10, 20).
        let m = [200.0, 0.0, 0.0, 100.0, 10.0, 20.0];
        let rect = Rect { x: 30.0, y: 40.0, width: 41.0, height: 20.0 };
        // Columns 10..30.5 → 10..31; rows from the top: (1 - 0.4) * 50 = 30 .. (1 - 0.2) * 50 = 40.
        assert_eq!(pixel_box(m, 100, 50, &rect), Some([10, 30, 31, 40]));
        // Rotated 90°: the unit square's x runs up the page.
        let rotated = [0.0, 100.0, -50.0, 0.0, 100.0, 0.0];
        let whole = Rect { x: 50.0, y: 0.0, width: 50.0, height: 100.0 };
        assert_eq!(pixel_box(rotated, 10, 10, &whole), Some([0, 0, 10, 10]));
        assert_eq!(pixel_box(m, 100, 50, &Rect { x: 500.0, y: 500.0, width: 1.0, height: 1.0 }), None);
    }
}

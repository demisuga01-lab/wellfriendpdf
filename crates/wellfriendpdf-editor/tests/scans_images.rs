//! Scanned pages and images: `pageRegions`, `liftRegion` and
//! `imageDocument` (the document editor's scans-and-images work).

use std::io::Cursor;

use lopdf::{dictionary, Document, Object, Stream};
use serde_json::json;
use wellfriendpdf_editor::content_objects::{page_content_objects, ContentObjectKind};
use wellfriendpdf_editor::image_document::image_document;
use wellfriendpdf_editor::ops::{OperationList, OPERATION_LIST_VERSION};
use wellfriendpdf_editor::regions::{page_regions, RegionKind};
use wellfriendpdf_editor::{apply_operation, EditorOperation, MemoryFonts};
use wellfriendpdf_engine::{ContentEngine, RenderDocumentCache};

const IMAGE_ONLY: &[u8] = include_bytes!("../../engine/tests/fixtures/image_only.pdf");
const PAPER_SCANNED: &[u8] = include_bytes!("../../../extraction-benchmark/corpus/paper_scanned.pdf");

fn op(value: serde_json::Value) -> EditorOperation {
    serde_json::from_value(value).unwrap()
}

fn render(bytes: &[u8], dpi: u32) -> (u32, u32, Vec<u8>) {
    let raw = ContentEngine::open_bytes(bytes.to_vec()).unwrap().render_page(1, dpi).unwrap().into_raw_image();
    let c = usize::from(raw.channels);
    let rgb = raw.pixels.chunks_exact(c).flat_map(|p| if c >= 3 { [p[0], p[1], p[2]] } else { [p[0]; 3] }).collect();
    (raw.width, raw.height, rgb)
}

/// Pixels that differ by more than `tolerance` in any channel.
fn differing(a: &[u8], b: &[u8], tolerance: u8) -> usize {
    a.chunks_exact(3).zip(b.chunks_exact(3)).filter(|(p, q)| p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) > tolerance)).count()
}

/// A "scan": a 600 × 800 grey page image with dark text-like bars on light
/// paper, placed over a letter page; optionally DCT encoded, as a stencil
/// mask, or with a soft mask.
fn scan_pdf(kind: &str) -> Vec<u8> {
    let (w, h) = (600usize, 800usize);
    let mut grey = vec![236u8; w * h];
    for row in 0..12 {
        let y0 = 80 + row * 22;
        for word in 0..6 {
            let x0 = 60 + word * 80;
            for y in y0..y0 + 14 {
                for x in x0..x0 + 60 {
                    if (x / 7) % 2 == 0 {
                        grey[y * w + x] = 30;
                    }
                }
            }
        }
    }
    // A "photo": a gradient block.
    for y in 600..760 {
        for x in 300..560 {
            grey[y * w + x] = ((x + y) % 200) as u8;
        }
    }
    let mut doc = Document::with_version("1.7");
    let pages = doc.new_object_id();
    let image = match kind {
        "dct" => {
            let raw = wellfriendpdf_engine::RawImage { width: w as u32, height: h as u32, channels: 1, bits_per_sample: 8, pixels: grey.clone() };
            let jpeg = wellfriendpdf_engine::ImageEncoder::encode_jpeg(&raw, 92).unwrap();
            Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8, "Filter" => "DCTDecode" }, jpeg)
        }
        "stencil" => {
            let stride = w.div_ceil(8);
            let mut bits = vec![0xFFu8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    if grey[y * w + x] < 128 {
                        bits[y * stride + x / 8] &= !(1 << (7 - x % 8));
                    }
                }
            }
            let mut s = Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64, "ImageMask" => true, "BitsPerComponent" => 1 }, bits);
            let _ = s.compress();
            s
        }
        _ => {
            let mut dict = dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 };
            if kind == "smask" {
                let alpha: Vec<u8> = (0..w * h).map(|i| if (i % w) < 300 { 255 } else { 0 }).collect();
                let mut mask = Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 }, alpha);
                let _ = mask.compress();
                dict.set("SMask", Object::Reference(doc.add_object(mask)));
            }
            let mut s = Stream::new(dict, grey);
            let _ = s.compress();
            s
        }
    };
    let image = doc.add_object(image);
    let fill = if kind == "stencil" { "0.1 0.1 0.5 rg " } else { "" };
    let mut content = Stream::new(dictionary! {}, format!("{fill}q 612 0 0 792 0 0 cm /Scan Do Q").into_bytes());
    let _ = content.compress();
    let content = doc.add_object(content);
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => Object::Reference(pages), "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "Scan" => Object::Reference(image) } },
        "Contents" => Object::Reference(content),
    });
    doc.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(pages) });
    doc.trailer.set("Root", Object::Reference(catalog));
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[test]
fn a_scanned_page_has_text_lines_blocks_and_a_picture() {
    let bytes = scan_pdf("flate");
    let engine = ContentEngine::open_bytes(bytes).unwrap();
    let regions = page_regions(&engine, &mut RenderDocumentCache::new(), 1, None).unwrap();
    assert!(regions.scanned);
    let lines = regions.regions.iter().filter(|r| r.kind == RegionKind::TextLine).count();
    assert!(lines >= 10, "{lines} lines");
    assert!(regions.regions.iter().any(|r| r.kind == RegionKind::TextBlock));
    let picture = regions.regions.iter().find(|r| r.kind == RegionKind::Picture).expect("the photo is a picture");
    // The photo is at x 300..560, y 600..760 image pixels (612/600 pt each, from the top).
    assert!((picture.rect.x - 306.0).abs() < 4.0 && (picture.rect.width - 265.2).abs() < 6.0, "{:?}", picture.rect);
    assert!(regions.regions.iter().all(|r| r.image.is_some()), "every region lies on the scan image");
    // The JSON shape the editor reads.
    let value = serde_json::to_value(&regions).unwrap();
    assert!(value["regions"][0]["box"]["width"].is_number() && value["background"]["r"].is_number());
}

#[test]
fn the_benchmark_scans_read_as_lines() {
    let engine = ContentEngine::open_bytes(PAPER_SCANNED.to_vec()).unwrap();
    let regions = page_regions(&engine, &mut RenderDocumentCache::new(), 1, None).unwrap();
    assert!(regions.scanned);
    assert!(regions.regions.iter().filter(|r| r.kind == RegionKind::TextLine).count() >= 5);
    let engine = ContentEngine::open_bytes(IMAGE_ONLY.to_vec()).unwrap();
    assert!(page_regions(&engine, &mut RenderDocumentCache::new(), 1, Some(96)).is_ok());
}

fn lifted(bytes: &[u8], edit: Option<serde_json::Value>) -> (Vec<u8>, serde_json::Value) {
    let mut value = json!({ "op": "liftRegion", "page": 1, "rect": { "x": 50.0, "y": 600.0, "width": 220.0, "height": 60.0 }, "fill": "auto" });
    if let Some(edit) = edit {
        value["edit"] = edit;
    }
    let operation = op(value);
    OperationList { version: OPERATION_LIST_VERSION, operations: vec![operation.clone()] }.validate().unwrap();
    let (out, report) = apply_operation(bytes, &operation, &MemoryFonts::new(), false).unwrap();
    (out, serde_json::to_value(&report).unwrap())
}

#[test]
fn a_lifted_region_is_its_own_object_and_the_page_looks_the_same() {
    for kind in ["flate", "dct", "stencil", "smask"] {
        let bytes = scan_pdf(kind);
        let (out, report) = lifted(&bytes, None);
        let selector = &report["object"];
        assert_eq!(selector["kind"], "image", "{kind}: {report}");
        // Identical rendering, apart from anti-aliasing on the lifted area's
        // own edge (within 2 device pixels of it).
        let document = Document::load_mem(&out).unwrap();
        let objects = page_content_objects(&document, 1).unwrap();
        let bounds = objects.objects.iter().find(|o| serde_json::to_value(&o.selector).unwrap() == *selector).expect("the reported selector is listed").bounds;
        for dpi in [72, 150] {
            let (a, b) = (render(&bytes, dpi), render(&out, dpi));
            assert_eq!((a.0, a.1), (b.0, b.1));
            let s = f64::from(dpi) / 72.0;
            let (x0, x1) = (bounds[0] * s, bounds[2] * s);
            let (y0, y1) = ((792.0 - bounds[3]) * s, (792.0 - bounds[1]) * s);
            let near_edge = |x: f64, y: f64| {
                let inside_outer = x >= x0 - 2.0 && x <= x1 + 2.0 && y >= y0 - 2.0 && y <= y1 + 2.0;
                let inside_inner = x >= x0 + 2.0 && x <= x1 - 2.0 && y >= y0 + 2.0 && y <= y1 - 2.0;
                inside_outer && !inside_inner
            };
            let mut elsewhere = 0;
            for (i, (p, q)) in a.2.chunks_exact(3).zip(b.2.chunks_exact(3)).enumerate() {
                if p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) > 2) {
                    let (x, y) = ((i % a.0 as usize) as f64 + 0.5, (i / a.0 as usize) as f64 + 0.5);
                    if !near_edge(x, y) {
                        elsewhere += 1;
                    }
                }
            }
            assert_eq!(elsewhere, 0, "{kind} at {dpi} dpi: pixels changed away from the lifted edge");
        }
        // The lifted image holds only the area's pixels.
        let image = objects.objects.iter().find(|o| serde_json::to_value(&o.selector).unwrap() == *selector).unwrap();
        assert_eq!(image.selector.kind, ContentObjectKind::Image);
        let [x0, y0, x1, y1] = image.bounds;
        assert!(x0 >= 48.0 && x1 <= 272.0 && y0 >= 598.0 && y1 <= 662.0, "{kind}: {:?}", image.bounds);
    }
}

#[test]
fn a_lifted_region_moves_or_goes_in_the_same_operation() {
    let bytes = scan_pdf("flate");
    // Moved 200 pt down: the old place shows paper, the new place the words.
    let (moved, report) = lifted(&bytes, Some(json!({ "kind": "transform", "matrix": { "a": 1, "b": 0, "c": 0, "d": 1, "e": 0, "f": -200 } })));
    assert_eq!(report["object"]["kind"], "image");
    let (w, _, before) = render(&bytes, 72);
    let (_, _, after) = render(&moved, 72);
    let w = w as usize;
    let at = |pixels: &[u8], x: usize, y: usize| pixels[(y * w + x) * 3];
    // The area (x 50..270, y 600..660 pt; device rows 132..192) shows at
    // 200 px lower, pixel for pixel, and its old place is paper.
    let mut dark_before = 0;
    for y in 136..188 {
        for x in 54..266 {
            assert!(at(&after, x, y + 200).abs_diff(at(&before, x, y)) <= 2, "moved pixel ({x}, {y})");
            assert!(at(&after, x, y) > 200, "paper left at ({x}, {y}): {}", at(&after, x, y));
            dark_before += usize::from(at(&before, x, y) < 100);
        }
    }
    assert!(dark_before > 500, "the area had words: {dark_before}");
    // Outside the area nothing moved.
    for y in 20..120 {
        for x in 0..w {
            assert_eq!(at(&after, x, y), at(&before, x, y));
        }
    }
    // Deleted at once: the selector is null.
    let (gone, report) = lifted(&bytes, Some(json!({ "kind": "delete" })));
    assert!(report["object"].is_null(), "{report}");
    let (_, _, after) = render(&gone, 72);
    assert!((136..188).all(|y| (54..266).all(|x| at(&after, x, y) > 200)));
}

#[test]
fn lifting_where_there_is_no_image_is_refused() {
    let bytes = scan_pdf("flate");
    let operation = op(json!({ "op": "liftRegion", "page": 1, "rect": { "x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0 }, "fill": { "r": 1, "g": 1, "b": 1 } }));
    // The scan covers the whole page, so this lifts; a page with no images refuses.
    assert!(apply_operation(&bytes, &operation, &MemoryFonts::new(), false).is_ok());
    let blank = wellfriendpdf_editor::windows::blank_window(200.0, 200.0).unwrap();
    let error = apply_operation(&blank, &operation, &MemoryFonts::new(), false).unwrap_err();
    assert_eq!(error.code, "EDITOR_LIFT_REFUSED");
    let invalid = OperationList {
        version: OPERATION_LIST_VERSION,
        operations: vec![op(json!({ "op": "liftRegion", "page": 1, "rect": { "x": 0.0, "y": 0.0, "width": -1.0, "height": 10.0 } }))],
    };
    assert!(invalid.validate().is_err());
}

// ---------------------------------------------------------------- images

fn sample_rgba(w: u32, h: u32, alpha: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let a = if alpha { ((x * 255) / w.max(1)) as u8 } else { 255 };
            out.extend_from_slice(&[(x * 7 % 256) as u8, (y * 5 % 256) as u8, ((x ^ y) % 256) as u8, a]);
        }
    }
    out
}

fn png_bytes(w: u32, h: u32, rgba: &[u8], colour: png::ColorType) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(colour);
    encoder.set_depth(png::BitDepth::Eight);
    let data: Vec<u8> = match colour {
        png::ColorType::Rgb => rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect(),
        _ => rgba.to_vec(),
    };
    encoder.write_header().unwrap().write_image_data(&data).unwrap();
    out
}

#[test]
fn a_png_round_trips_pixel_for_pixel_through_render_page_72() {
    let (w, h) = (173, 91);
    let rgba = sample_rgba(w, h, false);
    let pdf = image_document(&png_bytes(w, h, &rgba, png::ColorType::Rgb), "image/png").unwrap();
    let (rw, rh, pixels) = render(&pdf, 72);
    assert_eq!((rw, rh), (w, h));
    let source: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    assert_eq!(differing(&pixels, &source, 0), 0, "identical pixels");
    // Alpha: a soft mask, shown over white.
    let rgba = sample_rgba(w, h, true);
    let pdf = image_document(&png_bytes(w, h, &rgba, png::ColorType::Rgba), "image/png").unwrap();
    assert!(String::from_utf8_lossy(&pdf).contains("/SMask"));
    let (_, _, pixels) = render(&pdf, 72);
    let over_white: Vec<u8> = rgba
        .chunks_exact(4)
        .flat_map(|p| {
            let a = u32::from(p[3]);
            [0, 1, 2].map(|k| ((u32::from(p[k]) * a + 255 * (255 - a) + 127) / 255) as u8)
        })
        .collect();
    assert_eq!(differing(&pixels, &over_white, 2), 0);
}

#[test]
fn gif_webp_bmp_and_tiff_open_as_their_pixel_size() {
    let (w, h) = (40u32, 30u32);
    let rgba = sample_rgba(w, h, false);
    let rgb: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    // WebP (lossless).
    let mut webp = Vec::new();
    image_webp::WebPEncoder::new(&mut webp).encode(&rgb, w, h, image_webp::ColorType::Rgb8).unwrap();
    // GIF: a 4-colour palette.
    let mut gif = Vec::new();
    {
        let palette = [0u8, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let mut encoder = gif::Encoder::new(&mut gif, w as u16, h as u16, &palette).unwrap();
        let indexes: Vec<u8> = (0..w * h).map(|i| (i % 4) as u8).collect();
        encoder.write_frame(&gif::Frame { width: w as u16, height: h as u16, buffer: std::borrow::Cow::Owned(indexes), ..gif::Frame::default() }).unwrap();
    }
    // TIFF (uncompressed RGB).
    let mut tiff = Cursor::new(Vec::new());
    tiff::encoder::TiffEncoder::new(&mut tiff).unwrap().write_image::<tiff::encoder::colortype::RGB8>(w, h, &rgb).unwrap();
    // BMP (24-bit, bottom-up).
    let stride = (w as usize * 3).div_ceil(4) * 4;
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&((54 + stride * h as usize) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&(w as i32).to_le_bytes());
    bmp.extend_from_slice(&(h as i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&[0; 24]);
    for y in (0..h as usize).rev() {
        let mut row: Vec<u8> = (0..w as usize).flat_map(|x| { let p = &rgb[(y * w as usize + x) * 3..]; [p[2], p[1], p[0]] }).collect();
        row.resize(stride, 0);
        bmp.extend_from_slice(&row);
    }
    for (name, bytes, mime, exact) in [("webp", webp, "image/webp", true), ("gif", gif, "image/gif", false), ("tiff", tiff.into_inner(), "image/tiff", true), ("bmp", bmp, "image/bmp", true)] {
        let pdf = image_document(&bytes, mime).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let (rw, rh, pixels) = render(&pdf, 72);
        assert_eq!((rw, rh), (w, h), "{name}");
        if exact {
            assert_eq!(differing(&pixels, &rgb, 0), 0, "{name}: identical pixels");
        }
    }
}

#[test]
fn a_jpeg_keeps_its_data_and_its_exif_orientation() {
    let (w, h) = (64u32, 48u32);
    let rgba = sample_rgba(w, h, false);
    let raw = wellfriendpdf_engine::RawImage { width: w, height: h, channels: 3, bits_per_sample: 8, pixels: rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect() };
    let jpeg = wellfriendpdf_engine::ImageEncoder::encode_jpeg(&raw, 90).unwrap();
    let pdf = image_document(&jpeg, "image/jpeg").unwrap();
    assert!(pdf.windows(jpeg.len()).any(|win| win == jpeg.as_slice()), "the JPEG is embedded as it is");
    let (rw, rh, upright) = render(&pdf, 72);
    assert_eq!((rw, rh), (w, h));
    // The same JPEG with EXIF orientation 6 (rotate 90° clockwise).
    let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01".to_vec();
    exif.extend_from_slice(&[0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00]);
    exif.extend_from_slice(&[0, 0, 0, 0]);
    let mut rotated = vec![0xFF, 0xD8, 0xFF, 0xE1];
    rotated.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
    rotated.extend_from_slice(&exif);
    rotated.extend_from_slice(&jpeg[2..]);
    let pdf = image_document(&rotated, "image/jpeg").unwrap();
    let (rw, rh, turned) = render(&pdf, 72);
    assert_eq!((rw, rh), (h, w), "the page takes the displayed size");
    // Pixel (x, y) of the upright image shows at (h - 1 - y, x).
    let mut off = 0;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let a = &upright[(y * w as usize + x) * 3..][..3];
            let (tx, ty) = (h as usize - 1 - y, x);
            let b = &turned[(ty * h as usize + tx) * 3..][..3];
            if a.iter().zip(b).any(|(p, q)| p.abs_diff(*q) > 1) {
                off += 1;
            }
        }
    }
    assert_eq!(off, 0, "rotated pixel for pixel");
}

#[test]
fn a_png_with_alpha_renders_back_with_its_alpha_on_a_transparent_page() {
    let (w, h) = (64, 40);
    let rgba = sample_rgba(w, h, true);
    let pdf = image_document(&png_bytes(w, h, &rgba, png::ColorType::Rgba), "image/png").unwrap();
    let engine = ContentEngine::open_bytes(pdf).unwrap();
    let mut contract = engine
        .default_render_contract_for_page_box(1, 72, wellfriendpdf_engine::RenderMode::Compat, wellfriendpdf_engine::PageBox::Crop)
        .unwrap();
    contract.background.a = 0;
    let raw = engine
        .render_page_with_contract_and_cache(&contract, &wellfriendpdf_engine::CancelToken::none(), &mut RenderDocumentCache::new())
        .unwrap()
        .to_raw_image_rgba();
    assert_eq!((raw.width, raw.height, raw.channels), (w, h, 4));
    let mut colour_off = 0;
    for (got, want) in raw.pixels.chunks_exact(4).zip(rgba.chunks_exact(4)) {
        assert_eq!(got[3], want[3], "alpha is kept exactly");
        // Straight colour comes back exactly where the pixel is opaque, and
        // within the rounding of premultiplied storage elsewhere.
        let tolerance = if want[3] == 255 { 0 } else { (255 / u32::from(want[3].max(1))) as u8 + 1 };
        if want[3] > 0 && got[..3].iter().zip(&want[..3]).any(|(a, b)| a.abs_diff(*b) > tolerance) {
            colour_off += 1;
        }
    }
    assert_eq!(colour_off, 0);
}

#[test]
fn converting_ocr_lines_removes_the_invisible_text_under_them() {
    let mut document = Document::load_mem(&scan_pdf("flate")).unwrap();
    let page = *document.get_pages().get(&1).unwrap();
    let font = document.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding" });
    let layer = document.add_object(Stream::new(dictionary! {}, b"BT 3 Tr /F9 12 Tf 1 0 0 1 60 700 Tm (Hello world) Tj 1 0 0 1 60 600 Tm (Second line) Tj ET".to_vec()));
    {
        let page = document.get_object_mut(page).unwrap().as_dict_mut().unwrap();
        let contents = page.get(b"Contents").unwrap().clone();
        page.set("Contents", Object::Array(vec![contents, Object::Reference(layer)]));
        let resources = page.get_mut(b"Resources").unwrap().as_dict_mut().unwrap();
        resources.set("Font", dictionary! { "F9" => Object::Reference(font) });
    }
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).unwrap();
    let mut fonts = MemoryFonts::new();
    fonts.insert("liberation-serif-regular", include_bytes!("../../engine/fonts/LiberationSerif-Regular.ttf").to_vec());
    let operation = op(json!({ "op": "convertOcrText", "page": 1, "lines": [{ "text": "Hello world", "rect": { "x": 58.0, "y": 697.0, "width": 70.0, "height": 13.0 } }] }));
    let (out, report) = apply_operation(&bytes, &operation, &fonts, false).unwrap();
    let layout = wellfriendpdf_engine::PageTextLayout::from_bytes(&out, 1).unwrap();
    assert_eq!(layout.text.matches("Hello world").count(), 1, "{}", layout.text);
    assert!(layout.glyphs.iter().filter(|g| g.text == "H").all(|g| !g.invisible), "the converted line is visible text only");
    assert_eq!(layout.text.matches("Second line").count(), 1, "the other OCR line stays");
    assert!(report.notes.iter().any(|n| n.contains("invisible text")), "{:?}", report.notes);
}

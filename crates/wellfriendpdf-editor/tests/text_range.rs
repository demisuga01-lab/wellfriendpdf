//! `restyleTextRange`: only the characters of the range change; every pixel
//! outside the range's glyph boxes stays as it was.

use serde_json::{json, Value};
use wellfriendpdf_editor::{apply_operation, EditorOperation, MemoryFonts, OperationList};
use wellfriendpdf_engine::{AuthorPageSize, ContentEngine, PageTextLayout, PdfBuilder, TextStyle};

const SANS: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Regular.ttf");
const SANS_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Bold.ttf");
const SERIF: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Regular.ttf");
const SERIF_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Bold.ttf");

fn library() -> MemoryFonts {
    let mut fonts = MemoryFonts::new();
    fonts.insert("liberation-sans-regular", SANS.to_vec());
    fonts.insert("liberation-sans-bold", SANS_BOLD.to_vec());
    fonts.insert("liberation-serif-regular", SERIF.to_vec());
    fonts.insert("liberation-serif-bold", SERIF_BOLD.to_vec());
    fonts
}

fn source() -> Vec<u8> {
    let mut builder = PdfBuilder::new();
    let serif = builder.register_font_bytes("LiberationSerif", SERIF.to_vec()).unwrap();
    let page = builder.add_page(AuthorPageSize::custom(612.0, 792.0));
    page.draw_text("Revenue grew in every region this year.", 72.0, 700.0, &TextStyle::new(serif, 12.0)).unwrap();
    page.draw_text("Costs fell slightly over the same period.", 72.0, 680.0, &TextStyle::new(serif, 12.0)).unwrap();
    builder.to_bytes().unwrap()
}

fn range(bytes: &[u8], needle: &str) -> (usize, usize) {
    let layout = PageTextLayout::from_bytes(bytes, 1).unwrap();
    let text: Vec<char> = layout.text.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    let start = (0..=text.len() - n.len()).find(|&i| text[i..i + n.len()] == n[..]).unwrap();
    (start, start + n.len())
}

fn restyle(bytes: &[u8], needle: &str, extra: Value) -> (Vec<u8>, Value) {
    let (start, end) = range(bytes, needle);
    let mut value = json!({ "op": "restyleTextRange", "page": 1, "start": start, "end": end, "expected": needle });
    for (key, v) in extra.as_object().unwrap() {
        value[key] = v.clone();
    }
    let operation: EditorOperation = serde_json::from_value(value).unwrap();
    OperationList { version: 1, operations: vec![operation.clone()] }.validate().unwrap();
    let (out, report) = apply_operation(bytes, &operation, &library(), false).unwrap();
    qpdf_check(&out);
    (out, serde_json::to_value(report).unwrap())
}

fn qpdf_check(bytes: &[u8]) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("wf-range-qpdf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.pdf", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&path, bytes).unwrap();
    if let Ok(out) = std::process::Command::new("qpdf").arg("--check").arg(&path).output() {
        assert_eq!(out.status.code(), Some(0), "qpdf --check: {}", String::from_utf8_lossy(&out.stdout));
    }
    let _ = std::fs::remove_file(&path);
}

struct Raster {
    width: usize,
    height: usize,
    channels: usize,
    pixels: Vec<u8>,
}

/// Rendered at 144 dpi (2 px per point).
fn render(bytes: &[u8]) -> Raster {
    let raw = ContentEngine::open_bytes(bytes.to_vec()).unwrap().render_page(1, 144).unwrap().into_raw_image();
    Raster { width: raw.width as usize, height: raw.height as usize, channels: raw.channels as usize, pixels: raw.pixels }
}

/// Pixels that differ, as page-space points.
fn differing(a: &Raster, b: &Raster) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    for y in 0..a.height {
        for x in 0..a.width {
            let i = (y * a.width + x) * a.channels;
            if a.pixels[i..i + 3] != b.pixels[i..i + 3] {
                out.push([x as f64 / 2.0, 792.0 - y as f64 / 2.0]);
            }
        }
    }
    out
}

/// The union of the range's glyph boxes, grown by `margin` points.
fn range_box(bytes: &[u8], needle: &str, margin: f64) -> [f64; 4] {
    let (start, end) = range(bytes, needle);
    let layout = PageTextLayout::from_bytes(bytes, 1).unwrap();
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for g in layout.glyphs.iter().filter(|g| g.range[0] >= start && g.range[1] <= end) {
        b = [b[0].min(g.bbox[0]), b[1].min(g.bbox[1]), b[2].max(g.bbox[2]), b[3].max(g.bbox[3])];
    }
    [b[0] - margin, b[1] - margin, b[2] + margin, b[3] + margin]
}

fn inside(p: [f64; 2], b: [f64; 4]) -> bool {
    p[0] >= b[0] && p[0] <= b[2] && p[1] >= b[1] && p[1] <= b[3]
}

#[test]
fn a_colour_and_underline_change_only_the_range() {
    let before = source();
    let (after, _) = restyle(&before, "every region", json!({ "color": { "r": 0.85, "g": 0.0, "b": 0.0 }, "underline": true }));
    assert_eq!(PageTextLayout::from_bytes(&after, 1).unwrap().text, PageTextLayout::from_bytes(&before, 1).unwrap().text);
    let area = range_box(&before, "every region", 1.5);
    let changed = differing(&render(&before), &render(&after));
    assert!(!changed.is_empty());
    let outside: Vec<_> = changed.iter().filter(|p| !inside(**p, area)).collect();
    assert!(outside.is_empty(), "{} pixels changed outside the range, first {:?}", outside.len(), outside.first());
    // The glyphs are red now, and the underline is drawn below the baseline.
    let raster = render(&after);
    let reddest = (0..raster.width * raster.height)
        .map(|i| &raster.pixels[i * raster.channels..i * raster.channels + 3])
        .filter(|p| p[0] > 150 && p[1] < 60 && p[2] < 60)
        .count();
    assert!(reddest > 100, "red glyphs drawn: {reddest}");
}

#[test]
fn bold_sets_the_range_in_the_bold_face_and_nothing_else_moves() {
    let before = source();
    let (after, report) = restyle(&before, "grew", json!({ "bold": true }));
    assert_eq!(report["fontsAdded"], json!(["liberation-serif-bold"]), "{report}");
    let old = PageTextLayout::from_bytes(&before, 1).unwrap();
    let new = PageTextLayout::from_bytes(&after, 1).unwrap();
    assert_eq!(new.text, old.text);
    let (start, end) = range(&before, "grew");
    for (a, b) in old.glyphs.iter().zip(&new.glyphs) {
        if a.range[1] <= start || a.range[0] >= end {
            assert!((a.baseline[0][0] - b.baseline[0][0]).abs() < 0.01 && (a.baseline[0][1] - b.baseline[0][1]).abs() < 0.01, "{} moved", a.text);
        }
    }
    let changed = differing(&render(&before), &render(&after));
    let area = range_box(&before, "grew", 1.5);
    assert!(!changed.is_empty());
    assert!(changed.iter().all(|p| inside(*p, area)), "only the word changed");
    let bold = new.glyphs.iter().find(|g| g.range[0] == start).unwrap();
    assert_ne!(bold.font_resource, old.glyphs.iter().find(|g| g.range[0] == start).unwrap().font_resource);
}

#[test]
fn a_larger_size_mid_line_is_condensed_so_the_rest_of_the_line_stays() {
    let before = source();
    let (after, report) = restyle(&before, "every", json!({ "size": 18.0 }));
    assert!(report["notes"].to_string().contains("condensed"), "{report}");
    let (start, end) = range(&before, "every");
    let old = PageTextLayout::from_bytes(&before, 1).unwrap();
    let new = PageTextLayout::from_bytes(&after, 1).unwrap();
    assert_eq!(new.text, old.text);
    let grown = new.glyphs.iter().find(|g| g.range[0] == start).unwrap();
    assert!((grown.font_size - 18.0).abs() < 0.1, "{}", grown.font_size);
    for (a, b) in old.glyphs.iter().zip(&new.glyphs).filter(|(a, _)| a.range[0] >= end) {
        assert!((a.baseline[0][0] - b.baseline[0][0]).abs() < 0.01, "{} moved", a.text);
    }
}

#[test]
fn a_range_across_lines_restyles_both_parts() {
    let before = source();
    let layout = PageTextLayout::from_bytes(&before, 1).unwrap();
    let (from, _) = range(&before, "year.");
    let (_, to) = range(&before, "Costs");
    let across = layout.text_in([from, to]);
    let (after, _) = restyle(&before, &across, json!({ "color": { "r": 0.0, "g": 0.4, "b": 0.0 } }));
    let changed = differing(&render(&before), &render(&after));
    let first = range_box(&before, "year.", 1.5);
    let second = range_box(&before, "Costs", 1.5);
    assert!(changed.iter().any(|p| inside(*p, first)) && changed.iter().any(|p| inside(*p, second)));
    assert!(changed.iter().all(|p| inside(*p, first) || inside(*p, second)));
}

#[test]
fn stale_ranges_are_refused() {
    let before = source();
    let (start, end) = range(&before, "grew");
    let operation: EditorOperation =
        serde_json::from_value(json!({ "op": "restyleTextRange", "page": 1, "start": start, "end": end, "expected": "grow", "bold": true })).unwrap();
    assert_eq!(apply_operation(&before, &operation, &library(), false).unwrap_err().code, "EDITOR_TEXT_STALE");
    let nothing = json!({ "version": 1, "operations": [{ "op": "restyleTextRange", "page": 1, "start": start, "end": end, "expected": "grew" }] });
    assert!(serde_json::from_value::<OperationList>(nothing).unwrap().validate().is_err());
}

const WIKIPEDIA: &[u8] = include_bytes!("../../../tests/corpus/pdfs/pdfjs/pdfjs_wikipedia.pdf");

#[test]
fn a_real_document_keeps_everything_outside_the_range() {
    for (needle, extra) in [
        ("project", json!({ "color": { "r": 0.0, "g": 0.3, "b": 0.9 }, "underline": true })),
        ("project", json!({ "font": "liberation-sans-bold" })),
    ] {
        let (after, report) = restyle(WIKIPEDIA, needle, extra);
        let changed = differing(&render(WIKIPEDIA), &render(&after));
        let area = range_box(WIKIPEDIA, needle, 2.0);
        assert!(!changed.is_empty(), "{report}");
        let outside: Vec<_> = changed.iter().filter(|p| !inside(**p, area)).collect();
        assert!(outside.is_empty(), "{needle}: {} pixels outside {area:?}, first {:?}; {report}", outside.len(), outside.first());
        assert_eq!(PageTextLayout::from_bytes(&after, 1).unwrap().text, PageTextLayout::from_bytes(WIKIPEDIA, 1).unwrap().text);
    }
}

/// Offsets index the layout text with its virtual (positioned) word spaces:
/// a range across one restyles both words and nothing else.
#[test]
fn a_range_across_a_positioned_word_space_restyles_both_words() {
    let bytes = std::fs::read(format!("{}/../../tests/corpus/pdfs/existing/tracemonkey.pdf", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let layout = PageTextLayout::from_bytes(&bytes, 1).unwrap();
    let chars: Vec<char> = layout.text.chars().collect();
    let drawn = |i: usize| layout.glyphs.iter().any(|g| g.range[0] <= i && i < g.range[1]);
    // A space no glyph draws, between two words of 3+ letters.
    let at = (chars.len() / 4..chars.len() - 8)
        .find(|&i| {
            chars[i] == ' '
                && !drawn(i)
                && chars[i - 3..i].iter().all(|c| c.is_alphabetic())
                && chars[i + 1..i + 4].iter().all(|c| c.is_alphabetic())
        })
        .expect("a positioned word space");
    let (start, end) = (at - 3, at + 4);
    let expected: String = chars[start..end].iter().collect();
    let operation: EditorOperation = serde_json::from_value(
        json!({ "op": "restyleTextRange", "page": 1, "start": start, "end": end, "expected": expected, "color": { "r": 0.9, "g": 0.0, "b": 0.0 } }),
    )
    .unwrap();
    let (after, _) = apply_operation(&bytes, &operation, &library(), false).unwrap();
    qpdf_check(&after);
    assert_eq!(PageTextLayout::from_bytes(&after, 1).unwrap().text, layout.text);
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for g in layout.glyphs.iter().filter(|g| g.range[0] >= start && g.range[1] <= end) {
        b = [b[0].min(g.bbox[0]), b[1].min(g.bbox[1]), b[2].max(g.bbox[2]), b[3].max(g.bbox[3])];
    }
    let area = [b[0] - 1.5, b[1] - 1.5, b[2] + 1.5, b[3] + 1.5];
    let changed = differing(&render(&bytes), &render(&after));
    assert!(!changed.is_empty());
    assert!(changed.iter().all(|p| inside(*p, area)), "only the two words changed");
}

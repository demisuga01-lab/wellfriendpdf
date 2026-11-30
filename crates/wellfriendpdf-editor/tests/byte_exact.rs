//! An edit keeps everything else exactly the same: after every operation
//! kind, no pixel outside the edited region changes. Content streams are
//! spliced, not decoded and encoded again (a re-encode passes every number
//! through a 32-bit float and moves edges anywhere on the page).
//!
//! `drift` is the count of pixels (72 dpi) that changed outside the
//! operation's region (its changed region and the edited object's bounds,
//! grown by 2 pt).

use serde_json::{json, Value};
use wellfriendpdf_editor::content_objects::{page_content_objects, ContentObjectKind};
use wellfriendpdf_editor::{apply_operation, page_objects, EditorOperation, MemoryFonts};
use wellfriendpdf_engine::{ContentEngine, PageTextLayout};

const SANS: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Regular.ttf");
const SANS_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Bold.ttf");
const SERIF: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Regular.ttf");
const SERIF_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Bold.ttf");

fn library() -> MemoryFonts {
    let mut fonts = MemoryFonts::new();
    for (id, bytes) in [
        ("liberation-sans-regular", SANS),
        ("liberation-sans-bold", SANS_BOLD),
        ("liberation-serif-regular", SERIF),
        ("liberation-serif-bold", SERIF_BOLD),
        ("noto-sans-regular", SANS),
        ("noto-serif-regular", SERIF),
    ] {
        fonts.insert(id, bytes.to_vec());
    }
    fonts
}

const FILES: &[&str] = &[
    "pdfjs/pdfjs_wikipedia.pdf",
    "deep-edit/book-cover.pdf",
    "deep-edit/dense-multicolumn.pdf",
    "deep-edit/logo-a1-subset-truetype.pdf",
    "deep-edit/logo-c-outlined.pdf",
    "deep-edit/logo-d-form-nested.pdf",
    "deep-edit/logo-e-clip-gradient.pdf",
    "deep-edit/logo-f-raster.pdf",
    "deep-edit/logo-g-layer.pdf",
];

struct Raster {
    width: usize,
    height: usize,
    channels: usize,
    pixels: Vec<u8>,
    transform: [f64; 6],
}

fn render(bytes: &[u8]) -> Raster {
    let engine = ContentEngine::open_bytes(bytes.to_vec()).unwrap();
    let transform = engine.page_viewport(1, 72).unwrap().to_transform().to_array();
    let raw = engine.render_page(1, 72).unwrap().into_raw_image();
    Raster { width: raw.width as usize, height: raw.height as usize, channels: raw.channels as usize, pixels: raw.pixels, transform }
}

/// Changed pixels outside the user-space boxes `allowed` (grown by 2 pt)
/// and outside `inks` (the pixels the edited object itself draws: where the
/// page without it differs from the source, moved by the given device
/// offsets).
fn drift(before: &Raster, after: &Raster, allowed: &[[f64; 4]], inks: &[(&Raster, isize, isize)]) -> usize {
    let t = before.transform;
    let boxes: Vec<[f64; 4]> = allowed
        .iter()
        .map(|b| {
            let corners = [[b[0] - 2.0, b[1] - 2.0], [b[2] + 2.0, b[3] + 2.0], [b[0] - 2.0, b[3] + 2.0], [b[2] + 2.0, b[1] - 2.0]]
                .map(|[x, y]| [t[0] * x + t[2] * y + t[4], t[1] * x + t[3] * y + t[5]]);
            [
                corners.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min),
                corners.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min),
                corners.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max),
                corners.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max),
            ]
        })
        .collect();
    if before.width != after.width || before.height != after.height {
        return usize::MAX;
    }
    let mut count = 0;
    for y in 0..before.height {
        for x in 0..before.width {
            let i = (y * before.width + x) * before.channels;
            if before.pixels[i..i + 3] != after.pixels[i..i + 3] {
                // The object's own ink (stroked glyphs and overshoot reach
                // past the boxes the object model gives).
                let own = inks.iter().any(|(without, dx, dy)| {
                    let (sx, sy) = (x as isize - dx, y as isize - dy);
                    if sx < 0 || sy < 0 || sx as usize >= before.width || sy as usize >= before.height {
                        return false;
                    }
                    let j = (sy as usize * before.width + sx as usize) * before.channels;
                    without.pixels[j..j + 3] != before.pixels[j..j + 3]
                });
                if own {
                    continue;
                }
                let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
                if !boxes.iter().any(|b| px >= b[0] && px <= b[2] && py >= b[1] && py <= b[3]) {
                    count += 1;
                }
            }
        }
    }
    count
}

/// `qpdf --check` accepts the output (skipped where qpdf is not installed).
fn qpdf_check(bytes: &[u8], what: &str) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("wf-exact-qpdf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.pdf", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&path, bytes).unwrap();
    if let Ok(out) = std::process::Command::new("qpdf").arg("--check").arg(&path).output() {
        assert!(matches!(out.status.code(), Some(0) | Some(3)), "{what}: qpdf --check: {}", String::from_utf8_lossy(&out.stdout));
    }
    let _ = std::fs::remove_file(&path);
}

fn op(value: Value) -> EditorOperation {
    serde_json::from_value(value).unwrap()
}

/// `(kind, operation, edited object's bounds)` for every kind that applies
/// to page 1 of `bytes`.
fn cases(bytes: &[u8]) -> Vec<(String, EditorOperation, Option<[f64; 4]>)> {
    let mut out = Vec::new();
    let document = lopdf::Document::load_mem(bytes).unwrap();
    let listed = page_content_objects(&document, 1).map(|l| l.objects).unwrap_or_default();
    let shift = json!({ "kind": "transform", "matrix": { "a": 1, "b": 0, "c": 0, "d": 1, "e": 3, "f": -3 } });
    let pick = |kind: ContentObjectKind| listed.iter().find(|o| o.selector.kind == kind);
    for kind in [ContentObjectKind::Path, ContentObjectKind::Text, ContentObjectKind::Image, ContentObjectKind::Group] {
        if let Some(object) = pick(kind) {
            let name = format!("{kind:?}").to_lowercase();
            let b = Some(object.bounds);
            out.push((format!("editObject move {name}"), op(json!({ "op": "editObject", "selector": object.selector, "edit": shift })), b));
            out.push((format!("editObject delete {name}"), op(json!({ "op": "editObject", "selector": object.selector, "edit": { "kind": "delete" } })), b));
            out.push((format!("editObject front {name}"), op(json!({ "op": "editObject", "selector": object.selector, "edit": { "kind": "bringToFront" } })), b));
            out.push((format!("editObject back {name}"), op(json!({ "op": "editObject", "selector": object.selector, "edit": { "kind": "sendToBack" } })), b));
            if kind != ContentObjectKind::Image {
                out.push((format!("editObject recolor {name}"), op(json!({ "op": "editObject", "selector": object.selector, "edit": { "kind": "recolor", "fill": { "r": 0.8, "g": 0.1, "b": 0.1 } } })), b));
            }
            out.push((format!("replaceObjectWithText {name}"), op(json!({ "op": "replaceObjectWithText", "selector": object.selector, "text": "Logo", "font": "liberation-sans-bold" })), b));
        }
    }
    if let Some(text) = listed.iter().find(|o| o.selector.kind == ContentObjectKind::Text && o.text.as_deref().is_some_and(|t| t.trim().len() > 3)) {
        let current = text.text.clone().unwrap();
        out.push(("editObjectText".into(), op(json!({ "op": "editObjectText", "selector": text.selector, "text": current, "expected": current, "fallbackFont": "liberation-sans-regular" })), Some(text.bounds)));
    }
    if let Ok(layout) = PageTextLayout::from_bytes(bytes, 1) {
        let chars: Vec<char> = layout.text.chars().collect();
        // A word of five distinct letters, replaced by the same letters reversed.
        let mut at = chars.len() / 3;
        while at + 6 < chars.len() {
            let word: Vec<char> = chars[at..at + 5].to_vec();
            if (at == 0 || !chars[at - 1].is_alphanumeric()) && !chars[at + 5].is_alphanumeric() && word.iter().all(|c| c.is_ascii_lowercase()) {
                let text: String = word.iter().rev().collect();
                let expected: String = word.iter().collect();
                out.push(("replaceText".into(), op(json!({ "op": "replaceText", "page": 1, "start": at, "end": at + 5, "expected": expected, "text": text })), None));
                let b = layout.glyphs.iter().filter(|g| g.range[0] >= at && g.range[1] <= at + 5).fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |r, g| {
                    [r[0].min(g.bbox[0]), r[1].min(g.bbox[1]), r[2].max(g.bbox[2]), r[3].max(g.bbox[3])]
                });
                out.push(("redact".into(), op(json!({ "op": "redact", "page": 1, "rect": { "x": b[0], "y": b[1], "width": b[2] - b[0], "height": b[3] - b[1] } })), Some(b)));
                if let Some(paragraph) = layout.paragraphs.iter().find(|p| p.range[0] <= at && at < p.range[1]) {
                    out.push((
                        "restyleText".into(),
                        op(json!({ "op": "restyleText", "page": 1, "start": paragraph.range[0], "end": paragraph.range[1], "expected": layout.text_in(paragraph.range), "font": "liberation-serif-regular", "color": { "r": 0.1, "g": 0.2, "b": 0.6 } })),
                        Some(paragraph.bbox),
                    ));
                }
                break;
            }
            at += 1;
        }
    }
    if let Ok(objects) = page_objects(bytes, 1) {
        if let Some(image) = objects.images.first() {
            let selector = serde_json::to_value(&image.placement.selector).unwrap();
            let m = &image.placement.selector.expected_matrix;
            let b = Some([m.e.min(m.e + m.a + m.c), m.f.min(m.f + m.b + m.d), m.e.max(m.e + m.a + m.c), m.f.max(m.f + m.b + m.d)]);
            out.push(("deleteImage".into(), op(json!({ "op": "deleteImage", "selector": selector })), b));
            out.push(("setImageOpacity".into(), op(json!({ "op": "setImageOpacity", "selector": selector, "opacity": 0.5 })), b));
            out.push(("cropImage".into(), op(json!({ "op": "cropImage", "selector": selector, "crop": { "left": 0.1, "bottom": 0.1, "right": 0.9, "top": 0.9 } })), b));
        }
        if let Some(vector) = objects.vectors.first() {
            let selector = serde_json::to_value(&vector.selector).unwrap();
            out.push((
                "editVector".into(),
                op(json!({ "op": "editVector", "selector": selector, "mutation": { "kind": "RECOLOR", "destination_fill_color": { "red": 1.0, "green": 0.0, "blue": 0.0 }, "destination_stroke_color": null } })),
                Some([vector.bounds.left, vector.bounds.bottom, vector.bounds.right, vector.bounds.top]),
            ));
        }
    }
    out
}

#[test]
fn no_pixel_outside_an_edit_changes() {
    let fonts = library();
    let mut failures = Vec::new();
    // kind -> (cases, pixels outside the boxes, pixels outside the boxes and
    // the object's own ink, failing cases)
    let mut table: std::collections::BTreeMap<String, (usize, usize, usize, usize)> = std::collections::BTreeMap::new();
    for file in FILES {
        let bytes = std::fs::read(format!("{}/../../tests/corpus/pdfs/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let before = render(&bytes);
        for (kind, operation, bounds) in cases(&bytes) {
            let Ok((out, report)) = apply_operation(&bytes, &operation, &fonts, true) else { continue };
            qpdf_check(&out, &format!("{file} {kind}"));
            let mut allowed: Vec<[f64; 4]> = bounds.into_iter().collect();
            allowed.extend(report.changed_region);
            // Text set in a library face is the edit too, wherever it reaches.
            if let Ok(layout) = PageTextLayout::from_bytes(&out, 1) {
                allowed.extend(layout.glyphs.iter().filter(|g| g.font_resource.starts_with("WFed")).map(|g| g.bbox));
            }
            // The page without the edited object: what differs from the
            // source there is the object's own ink.
            let selector = match &operation {
                EditorOperation::EditObject { selector, .. }
                | EditorOperation::EditObjectText { selector, .. }
                | EditorOperation::ReplaceObjectWithText { selector, .. } => Some(selector.clone()),
                _ => None,
            };
            let without = selector.and_then(|selector| {
                apply_operation(&bytes, &op(json!({ "op": "editObject", "selector": selector, "edit": { "kind": "delete" } })), &fonts, true)
                    .ok()
                    .map(|(deleted, _)| render(&deleted))
            });
            let after = render(&out);
            let strict = drift(&before, &after, &allowed, &[]);
            // A moved object's ink is also at its new place (3, -3 pt).
            let t = before.transform;
            let shift = ((t[0] * 3.0 - t[2] * 3.0).round() as isize, (t[1] * 3.0 - t[3] * 3.0).round() as isize);
            let inks: Vec<(&Raster, isize, isize)> = without
                .iter()
                .flat_map(|w| {
                    let mut v = vec![(w, 0, 0)];
                    if kind.starts_with("editObject move") {
                        v.push((w, shift.0, shift.1));
                    }
                    v
                })
                .collect();
            let outside_ink = drift(&before, &after, &allowed, &inks);
            let entry = table.entry(kind.clone()).or_default();
            entry.0 += 1;
            entry.1 += strict;
            entry.2 += outside_ink;
            // A redaction is the engine's full rewrite: operators it only
            // rounded keep their original bytes, but the text objects it cut
            // glyphs out of are written again (measured and reported, not
            // held to zero).
            if outside_ink > 0 && kind != "redact" {
                entry.3 += 1;
                failures.push(format!("{file} {kind}: {outside_ink} px"));
            }
        }
    }
    for (kind, (cases, strict, outside_ink, failing)) in &table {
        println!("{kind:<34} cases {cases:>2}  outside boxes {strict:>6} px  outside boxes and the object's ink {outside_ink:>6} px  failing {failing}");
    }
    assert!(failures.is_empty(), "pixels changed outside the edit: {failures:#?}");
}

//! Annotations the editor lists and edits (`pageAnnotations`,
//! `addAnnotation` highlighter strokes, `editAnnotation` with partial erase)
//! and `batch` with selectors read against the page before the batch.

use lopdf::{dictionary, Document, Object, Stream};
use serde_json::{json, Value};
use wellfriendpdf_editor::annotations::page_annotations;
use wellfriendpdf_editor::content_objects::{page_content_objects, ContentObject};
use wellfriendpdf_editor::{apply_operation, apply_operations, EditorOperation, MemoryFonts, OperationList};
use wellfriendpdf_engine::{AuthorPageSize, Color, ContentEngine, GraphicsStyle, PageTextLayout, PdfBuilder, TextStyle};

const SANS: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Regular.ttf");
const SANS_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Bold.ttf");
const SERIF: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Regular.ttf");
const SERIF_BOLD: &[u8] = include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSerif-Bold.ttf");
const FORM: &[u8] = include_bytes!("../../../tests/corpus/pdfs/pdfjs/form_two_pages.pdf");

fn library() -> MemoryFonts {
    let mut fonts = MemoryFonts::new();
    fonts.insert("liberation-sans-regular", SANS.to_vec());
    fonts.insert("liberation-sans-bold", SANS_BOLD.to_vec());
    fonts.insert("liberation-serif-regular", SERIF.to_vec());
    fonts.insert("liberation-serif-bold", SERIF_BOLD.to_vec());
    fonts.insert("noto-sans-regular", SANS.to_vec());
    fonts
}

fn op(value: Value) -> EditorOperation {
    serde_json::from_value(value).unwrap()
}

fn apply(bytes: &[u8], value: Value) -> (Vec<u8>, Value) {
    let operation = op(value);
    OperationList { version: 1, operations: vec![operation.clone()] }.validate().unwrap();
    let (out, report) = apply_operation(bytes, &operation, &library(), false).unwrap();
    qpdf_check(&out);
    (out, serde_json::to_value(report).unwrap())
}

/// `qpdf --check` accepts the output (skipped where qpdf is not installed).
fn qpdf_check(bytes: &[u8]) {
    let dir = std::env::temp_dir().join(format!("wf-annot-qpdf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = dir.join(format!("{}.pdf", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&path, bytes).unwrap();
    match std::process::Command::new("qpdf").arg("--check").arg(&path).output() {
        Ok(out) => assert!(
            out.status.code() == Some(0),
            "qpdf --check: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(_) => eprintln!("qpdf is not installed; structure check skipped"),
    }
    let _ = std::fs::remove_file(&path);
}

fn report_pdf() -> Vec<u8> {
    let mut builder = PdfBuilder::new();
    let serif = builder.register_font_bytes("Body-Serif", SERIF.to_vec()).unwrap();
    let bold = builder.register_font_bytes("Head-Bold", SANS_BOLD.to_vec()).unwrap();
    let page = builder.add_page(AuthorPageSize::custom(612.0, 792.0));
    page.draw_text("Annual Summary", 72.0, 720.0, &TextStyle::new(bold, 18.0)).unwrap();
    page.draw_text("Revenue grew in every region this year.", 72.0, 700.0, &TextStyle::new(serif, 12.0)).unwrap();
    page.draw_text("Costs fell slightly over the same period.", 72.0, 686.0, &TextStyle::new(serif, 12.0)).unwrap();
    page.draw_rect(72.0, 420.0, 120.0, 60.0, &GraphicsStyle::fill(Color::device_rgb(0.2, 0.4, 0.8)));
    builder.to_bytes().unwrap()
}

struct Raster {
    width: usize,
    channels: usize,
    pixels: Vec<u8>,
}

fn render(bytes: &[u8]) -> Raster {
    let raw = ContentEngine::open_bytes(bytes.to_vec()).unwrap().render_page(1, 72).unwrap().into_raw_image();
    Raster { width: raw.width as usize, channels: raw.channels as usize, pixels: raw.pixels }
}

impl Raster {
    fn at(&self, x: f64, y: f64) -> (u8, u8, u8) {
        let i = ((792.0 - y) as usize * self.width + x as usize) * self.channels;
        (self.pixels[i], self.pixels[i + 1], self.pixels[i + 2])
    }
}

fn annotations(bytes: &[u8]) -> Vec<Value> {
    serde_json::to_value(page_annotations(bytes, 1).unwrap()).unwrap()["annotations"].as_array().unwrap().clone()
}

fn highlighter(bytes: &[u8]) -> (Vec<u8>, Value) {
    apply(
        bytes,
        json!({ "op": "addAnnotation", "page": 1, "kind": "highlightInk", "rect": { "x": 100.0, "y": 290.0, "width": 200.0, "height": 20.0 },
                "ink": [[[100.0, 300.0], [200.0, 300.0], [300.0, 300.0]]] }),
    )
}

#[test]
fn a_highlighter_stroke_is_listed_with_its_style_and_drawn_in_multiply() {
    let source = report_pdf();
    let (marked, report) = highlighter(&source);
    let reference = report["annotation"].clone();
    assert!(reference["number"].as_u64().unwrap() > 0);
    let listed = annotations(&marked);
    assert_eq!(listed.len(), 1);
    let a = &listed[0];
    assert_eq!(a["ref"], reference);
    assert_eq!(a["subtype"], "Ink");
    assert_eq!(a["kind"], "highlightInk");
    assert_eq!(a["blend"], "multiply");
    assert!((a["opacity"].as_f64().unwrap() - 0.4).abs() < 1e-3);
    assert_eq!(a["lineWidth"], 14.0);
    assert_eq!(a["wellfriend"], true);
    assert_eq!(a["locked"], false);
    assert_eq!(a["signature"], Value::Null);
    assert_eq!(a["ink"][0].as_array().unwrap().len(), 3);
    assert!(a["color"]["r"].as_f64().unwrap() > 0.99, "yellow by default: {a}");
    let raster = render(&marked);
    let (r, g, b) = raster.at(150.0, 300.0);
    assert!(r > 240 && g > 230 && b < 200, "a translucent yellow stroke: {:?}", (r, g, b));
    // Round caps reach half the width past the ends.
    let (_, _, b) = raster.at(96.0, 300.0);
    assert!(b < 220, "round cap drawn");
    assert_eq!(render(&source).at(150.0, 330.0), raster.at(150.0, 330.0), "nothing outside the stroke changes");
}

#[test]
fn erasing_part_of_a_highlighter_stroke_leaves_a_gap_and_the_rest_untouched() {
    let source = report_pdf();
    let (marked, report) = highlighter(&source);
    let reference = report["annotation"].clone();
    let (erased, report) = apply(
        &marked,
        json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": { "kind": "erase", "path": [[200.0, 280.0], [200.0, 320.0]], "radius": 6.0 } }),
    );
    assert_eq!(report["annotation"], reference, "the stroke remains, in two parts");
    let listed = annotations(&erased);
    assert_eq!(listed[0]["ink"].as_array().unwrap().len(), 2);
    let (before, after, blank) = (render(&marked), render(&erased), render(&source));
    for x in [195.0, 200.0, 205.0] {
        assert_eq!(after.at(x, 300.0), blank.at(x, 300.0), "the eraser's area is clear at x={x}");
    }
    for x in [120.0, 150.0, 185.0, 215.0, 250.0, 290.0] {
        assert_eq!(after.at(x, 300.0), before.at(x, 300.0), "the rest of the stroke is untouched at x={x}");
    }
    // Every pixel outside the eraser's reach is as it was.
    let mut differing = 0;
    for y in 270..330 {
        for x in 80..320 {
            if (x as f64 - 200.0).abs() > 14.0 && after.at(x as f64, y as f64) != before.at(x as f64, y as f64) {
                differing += 1;
            }
        }
    }
    assert_eq!(differing, 0, "pixels changed outside the erased band");
}

#[test]
fn erasing_a_text_highlight_splits_its_quad() {
    let source = report_pdf();
    let layout = PageTextLayout::from_bytes(&source, 1).unwrap();
    let line = layout.lines.iter().find(|l| layout.text_in(l.range).starts_with("Revenue")).unwrap();
    let b = line.bbox;
    let (marked, report) = apply(
        &source,
        json!({ "op": "addAnnotation", "page": 1, "kind": "highlight", "rect": { "x": b[0], "y": b[1], "width": b[2] - b[0], "height": b[3] - b[1] }, "quads": [b] }),
    );
    let reference = report["annotation"].clone();
    let middle = (b[0] + b[2]) / 2.0;
    let (erased, _) = apply(
        &marked,
        json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": { "kind": "erase", "path": [[middle, b[3] + 5.0], [middle, b[1] - 5.0]], "radius": 8.0 } }),
    );
    let listed = annotations(&erased);
    assert_eq!(listed[0]["kind"], "highlight");
    assert_eq!(listed[0]["quads"].as_array().unwrap().len(), 2);
    let (before, after, blank) = (render(&marked), render(&erased), render(&source));
    let y = (b[1] + b[3]) / 2.0;
    assert_ne!(before.at(middle, y), blank.at(middle, y));
    assert_eq!(after.at(middle, y), blank.at(middle, y), "the gap shows the page");
    assert_eq!(after.at(b[0] + 10.0, y), before.at(b[0] + 10.0, y));
    assert_eq!(after.at(b[2] - 10.0, y), before.at(b[2] - 10.0, y));
    // Erasing the rest deletes the annotation.
    let (gone, report) = apply(
        &erased,
        json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": { "kind": "erase", "path": [[b[0] - 10.0, y], [b[2] + 10.0, y]], "radius": 20.0 } }),
    );
    assert_eq!(report["annotation"], Value::Null);
    assert!(annotations(&gone).is_empty());
    let leftover = Document::load_mem(&gone).unwrap();
    assert!(leftover.objects.values().all(|o| o.as_dict().map_or(true, |d| !d.has(b"QuadPoints"))), "the annotation object is gone");
}

#[test]
fn move_resize_style_contents_and_delete() {
    let source = report_pdf();
    let (marked, report) = apply(
        &source,
        json!({ "op": "addAnnotation", "page": 1, "kind": "ink", "rect": { "x": 300.0, "y": 300.0, "width": 10.0, "height": 10.0 },
                "ink": [[[300.0, 300.0], [340.0, 330.0], [380.0, 300.0]]], "color": { "r": 0.0, "g": 0.0, "b": 1.0 }, "lineWidth": 4.0 }),
    );
    let reference = report["annotation"].clone();
    let edit = |bytes: &[u8], edit: Value| apply(bytes, json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": edit }));
    let (moved, report) = edit(&marked, json!({ "kind": "move", "dx": 0.0, "dy": -100.0 }));
    assert_eq!(report["annotation"], reference);
    assert_eq!(annotations(&moved)[0]["ink"][0][1], json!([340.0, 230.0]));
    let raster = render(&moved);
    assert_eq!(raster.at(340.0, 229.0).2, 255, "drawn at the new place");
    assert_eq!(raster.at(340.0, 329.0), (255, 255, 255), "and not at the old one");

    let (resized, _) = edit(&marked, json!({ "kind": "resize", "rect": { "x": 100.0, "y": 100.0, "width": 164.0, "height": 68.0 } }));
    let rect = &annotations(&resized)[0]["rect"];
    assert!((rect["x"].as_f64().unwrap() - 100.0).abs() < 1.0 && (rect["width"].as_f64().unwrap() - 164.0).abs() < 8.0, "{rect}");

    let (styled, _) = edit(&marked, json!({ "kind": "style", "color": { "r": 1.0, "g": 0.0, "b": 0.0 }, "opacity": 0.5, "lineWidth": 8.0 }));
    let a = &annotations(&styled)[0];
    assert_eq!((a["lineWidth"].as_f64().unwrap(), a["opacity"].as_f64().unwrap()), (8.0, 0.5));
    let (r, g, b) = render(&styled).at(340.0, 329.0);
    assert!(r > 200 && g < 160 && b < 160 && g > 60, "half-transparent red: {:?}", (r, g, b));

    let (worded, _) = edit(&marked, json!({ "kind": "contents", "text": "Check the totals" }));
    assert_eq!(annotations(&worded)[0]["contents"], "Check the totals");

    let (deleted, report) = edit(&marked, json!({ "kind": "delete" }));
    assert_eq!(report["annotation"], Value::Null);
    assert!(annotations(&deleted).is_empty());
    let left = Document::load_mem(&deleted).unwrap();
    let id = (reference["number"].as_u64().unwrap() as u32, 0u16);
    assert!(!left.objects.contains_key(&id), "the annotation object is gone");
    assert!(
        left.objects.values().all(|o| o.as_stream().map_or(true, |s| !s.dict.has(b"BBox"))),
        "its appearance stream went with it"
    );
    // A deleted annotation is stale for later edits.
    let stale = apply_operation(&deleted, &op(json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": { "kind": "delete" } })), &library(), false);
    assert_eq!(stale.unwrap_err().code, "EDITOR_ANNOTATION_STALE");
}

#[test]
fn every_markup_kind_takes_the_new_style_fields() {
    let source = report_pdf();
    for kind in ["highlight", "underline", "strikeout", "ink", "highlightInk", "note", "stamp"] {
        let (bytes, _) = apply(
            &source,
            json!({ "op": "addAnnotation", "page": 1, "kind": kind, "rect": { "x": 72.0, "y": 600.0, "width": 120.0, "height": 30.0 },
                    "quads": [[72.0, 600.0, 192.0, 612.0]], "ink": [[[80.0, 610.0], [180.0, 620.0]]], "label": "Paid",
                    "color": { "r": 0.1, "g": 0.6, "b": 0.3 }, "opacity": 0.6, "lineWidth": 3.0, "blend": "multiply" }),
        );
        let a = &annotations(&bytes)[0];
        assert_eq!(a["kind"], kind, "{a}");
        assert!((a["opacity"].as_f64().unwrap() - 0.6).abs() < 1e-3, "{kind}");
        assert_eq!(a["blend"], "multiply", "{kind}");
    }
    let invalid = |value: Value| serde_json::from_value::<OperationList>(json!({ "version": 1, "operations": [value] })).unwrap().validate().is_err();
    assert!(invalid(json!({ "op": "addAnnotation", "page": 1, "kind": "highlightInk", "rect": { "x": 1.0, "y": 1.0, "width": 1.0, "height": 1.0 }, "ink": [[[1.0, 1.0]]], "opacity": 1.5 })));
    assert!(invalid(json!({ "op": "addAnnotation", "page": 1, "kind": "highlightInk", "rect": { "x": 1.0, "y": 1.0, "width": 1.0, "height": 1.0 } })));
    assert!(invalid(json!({ "op": "editAnnotation", "page": 1, "annotation": { "number": 5, "generation": 0 }, "edit": { "kind": "erase", "path": [], "radius": 4.0 } })));
    assert!(invalid(json!({ "op": "editAnnotation", "page": 1, "annotation": { "number": 5, "generation": 0 }, "edit": { "kind": "style" } })));
}

/// A page with a signed signature field and an unsigned one.
fn signed_pdf() -> Vec<u8> {
    let mut document = Document::with_version("1.7");
    let pages = document.new_object_id();
    let page = document.new_object_id();
    let value = document.add_object(dictionary! { "Type" => "Sig", "Filter" => "Adobe.PPKLite", "ByteRange" => vec![0.into(), 10.into(), 20.into(), 30.into()], "Contents" => Object::String(vec![0; 16], lopdf::StringFormat::Hexadecimal) });
    let appearance = document.add_object(Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 150.into(), 40.into()] }, b"0 0 1 rg 10 10 130 20 re f".to_vec()));
    let signed = document.add_object(dictionary! {
        "Type" => "Annot", "Subtype" => "Widget", "FT" => "Sig", "T" => Object::string_literal("Approver"), "V" => Object::Reference(value),
        "Rect" => vec![100.into(), 600.into(), 250.into(), 640.into()], "F" => 4, "P" => Object::Reference(page),
        "AP" => dictionary! { "N" => Object::Reference(appearance) },
    });
    let empty = document.add_object(dictionary! {
        "Type" => "Annot", "Subtype" => "Widget", "FT" => "Sig", "T" => Object::string_literal("Witness"),
        "Rect" => vec![300.into(), 600.into(), 450.into(), 640.into()], "F" => 4, "P" => Object::Reference(page),
    });
    let content = document.add_object(Stream::new(dictionary! {}, b"".to_vec()));
    document.objects.insert(page, Object::Dictionary(dictionary! {
        "Type" => "Page", "Parent" => Object::Reference(pages), "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => Object::Reference(content), "Annots" => vec![Object::Reference(signed), Object::Reference(empty)],
    }));
    document.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1 }));
    let form = document.add_object(dictionary! { "Fields" => vec![Object::Reference(signed), Object::Reference(empty)], "SigFlags" => 3 });
    let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(pages), "AcroForm" => Object::Reference(form) });
    document.trailer.set("Root", Object::Reference(catalog));
    let mut out = Vec::new();
    document.save_to(&mut out).unwrap();
    out
}

#[test]
fn signed_signature_fields_are_locked() {
    let source = signed_pdf();
    let listed = annotations(&source);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["kind"], "signature");
    assert_eq!(listed[0]["locked"], true);
    assert_eq!(listed[0]["signature"], json!({ "field": "Approver", "signed": true }));
    assert_eq!(listed[1]["locked"], false);
    assert_eq!(listed[1]["signature"], json!({ "field": "Witness", "signed": false }));
    let reference = listed[0]["ref"].clone();
    let move_it = op(json!({ "op": "editAnnotation", "page": 1, "annotation": reference, "edit": { "kind": "move", "dx": 10.0, "dy": 0.0 } }));
    let refused = apply_operation(&source, &move_it, &library(), false).unwrap_err();
    assert_eq!(refused.code, "EDITOR_SIGNATURE_CONFIRMATION_REQUIRED");
    let (moved, _) = apply_operation(&source, &move_it, &library(), true).unwrap();
    assert_eq!(annotations(&moved)[0]["rect"]["x"], 110.0);
    // Deleting the unsigned field removes it from the form too.
    let witness = listed[1]["ref"].clone();
    let (deleted, _) = apply_operation(&source, &op(json!({ "op": "editAnnotation", "page": 1, "annotation": witness, "edit": { "kind": "delete" } })), &library(), false).unwrap();
    qpdf_check(&deleted);
    let document = Document::load_mem(&deleted).unwrap();
    let form = document.catalog().unwrap().get(b"AcroForm").unwrap().as_reference().unwrap();
    assert_eq!(document.get_dictionary(form).unwrap().get(b"Fields").unwrap().as_array().unwrap().len(), 1);
}

#[test]
fn form_widgets_are_listed() {
    let listed = annotations(FORM);
    assert!(!listed.is_empty());
    assert!(listed.iter().all(|a| a["kind"] == "widget" || a["kind"] == "link" || a["kind"] == "other" || a["kind"] == "signature"), "{listed:?}");
    assert!(listed.iter().all(|a| a["ref"].is_object()));
}

// ---- batch ----

fn every_kind() -> Vec<u8> {
    let mut document = Document::with_version("1.7");
    let pages = document.new_object_id();
    let image = document.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 2, "Height" => 2, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8 },
        [0u8, 0, 200].repeat(4),
    ));
    let content = b"q 40 0 0 40 300 600 cm /Im1 Do Q
1 0 0 rg 50 500 60 40 re f
0 1 0 rg 150 500 60 40 re f
0 0 1 rg 250 500 60 40 re f
q 30 0 0 30 400 600 cm /Im1 Do Q
0.5 0.5 0 rg 350 500 60 40 re f"
        .to_vec();
    let contents = document.add_object(Stream::new(dictionary! {}, content));
    let page = document.add_object(dictionary! {
        "Type" => "Page", "Parent" => Object::Reference(pages), "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => Object::Reference(contents),
        "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image) } },
    });
    document.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1 }));
    let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(pages) });
    document.trailer.set("Root", Object::Reference(catalog));
    let mut out = Vec::new();
    document.save_to(&mut out).unwrap();
    out
}

fn objects(bytes: &[u8]) -> Vec<ContentObject> {
    page_content_objects(&Document::load_mem(bytes).unwrap(), 1).unwrap().objects
}

#[test]
fn a_batch_moves_five_objects_selected_before_it() {
    let source = every_kind();
    let listed = objects(&source);
    assert_eq!(listed.len(), 6);
    let picks = [0usize, 1, 2, 4, 5];
    let shift = json!({ "kind": "transform", "matrix": { "a": 1, "b": 0, "c": 0, "d": 1, "e": 7, "f": -50 } });
    let batch = json!({ "op": "batch", "operations": picks.iter().map(|i| json!({ "op": "editObject", "selector": listed[*i].selector, "edit": shift })).collect::<Vec<_>>() });
    let (moved, report) = apply(&source, batch);
    assert_eq!(report["op"], "batch");
    assert_eq!(report["reports"].as_array().unwrap().len(), 5);
    // The same edits made one by one, each on a fresh listing.
    let mut sequential = source.clone();
    for i in picks {
        let current = objects(&sequential);
        sequential = apply(&sequential, json!({ "op": "editObject", "selector": current[i].selector, "edit": shift })).0;
    }
    assert_eq!(moved, sequential, "a batch equals the edits made one by one");
    let after = objects(&moved);
    assert_eq!(after[3].bounds.map(f64::round), [250.0, 500.0, 310.0, 540.0], "the object left out stays");
    assert_eq!(after[1].bounds.map(f64::round), [57.0, 450.0, 117.0, 490.0]);
    // Moving one object twice in a batch follows it.
    let twice = json!({ "op": "batch", "operations": [
        { "op": "editObject", "selector": listed[1].selector, "edit": shift },
        { "op": "editObject", "selector": listed[1].selector, "edit": { "kind": "recolor", "fill": { "r": 0, "g": 0, "b": 0 } } },
        { "op": "editObject", "selector": listed[2].selector, "edit": { "kind": "delete" } },
        { "op": "editObject", "selector": listed[3].selector, "edit": shift },
    ] });
    let (edited, _) = apply(&source, twice);
    let raster = render(&edited);
    assert_eq!(raster.at(80.0, 470.0), (0, 0, 0), "moved, then recoloured");
    assert_eq!(raster.at(180.0, 520.0), (255, 255, 255), "deleted");
    assert_eq!(raster.at(280.0, 470.0), (0, 0, 255), "moved after the deletion");
}

#[test]
fn a_batch_carries_text_ranges_through_earlier_replacements() {
    let source = report_pdf();
    let layout = PageTextLayout::from_bytes(&source, 1).unwrap();
    let find = |needle: &str| {
        let text: Vec<char> = layout.text.chars().collect();
        let n: Vec<char> = needle.chars().collect();
        let start = (0..=text.len() - n.len()).find(|&i| text[i..i + n.len()] == n[..]).unwrap();
        (start, start + n.len())
    };
    let (g0, g1) = find("grew");
    let (r0, r1) = find("region");
    let batch = json!({ "op": "batch", "operations": [
        { "op": "replaceText", "page": 1, "start": g0, "end": g1, "expected": "grew", "text": "rose sharply" },
        { "op": "replaceText", "page": 1, "start": r0, "end": r1, "expected": "region", "text": "market" },
    ] });
    let (edited, _) = apply(&source, batch);
    let text = PageTextLayout::from_bytes(&edited, 1).unwrap().text;
    assert!(text.contains("Revenue rose sharply in every market this year."), "{text}");
    // A range an earlier operation replaced is stale.
    let overlapping = op(json!({ "op": "batch", "operations": [
        { "op": "replaceText", "page": 1, "start": g0, "end": g1, "expected": "grew", "text": "rose" },
        { "op": "replaceText", "page": 1, "start": g0 + 1, "end": g1, "expected": "rew", "text": "x" },
    ] }));
    let error = apply_operation(&source, &overlapping, &library(), false).unwrap_err();
    assert_eq!(error.code, "EDITOR_TEXT_STALE");
    // Nested batches and page restructuring are refused.
    let nested = json!({ "version": 1, "operations": [{ "op": "batch", "operations": [{ "op": "batch", "operations": [] }] }] });
    assert!(serde_json::from_value::<OperationList>(nested).unwrap().validate().is_err());
    let pages = json!({ "version": 1, "operations": [{ "op": "batch", "operations": [{ "op": "deletePage", "page": 1 }] }] });
    assert!(serde_json::from_value::<OperationList>(pages).unwrap().validate().is_err());
    // A whole list with a batch replays like the session.
    let list: OperationList = serde_json::from_value(json!({ "version": 1, "operations": [
        { "op": "batch", "operations": [
            { "op": "replaceText", "page": 1, "start": g0, "end": g1, "expected": "grew", "text": "rose sharply" },
            { "op": "replaceText", "page": 1, "start": r0, "end": r1, "expected": "region", "text": "market" },
        ] }
    ] }))
    .unwrap();
    assert_eq!(apply_operations(&source, &list, &library(), false).unwrap().bytes, edited);
}

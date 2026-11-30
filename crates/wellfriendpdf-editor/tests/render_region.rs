//! `renderRegion`: a region of a page renders exactly the full page's pixels
//! there, whichever path draws it, including annotations.

use wellfriendpdf_editor::render::{region_tile, render_tile};
use wellfriendpdf_engine::{CancelToken, ContentEngine, RawImage, RenderDocumentCache, RenderMode};

fn rgba(image: &RawImage) -> Vec<[u8; 4]> {
    let c = image.channels as usize;
    image
        .pixels
        .chunks(c)
        .map(|p| match c {
            4 => [p[0], p[1], p[2], p[3]],
            3 => [p[0], p[1], p[2], 255],
            _ => [p[0], p[0], p[0], 255],
        })
        .collect()
}

#[test]
fn a_region_is_the_full_render_cropped() {
    for file in ["existing/tracemonkey.pdf", "deep-edit/dense-multicolumn.pdf", "deep-edit/vector-annots-inline.pdf", "pdfjs/pdfjs_wikipedia.pdf"] {
        let bytes = std::fs::read(format!("{}/../../tests/corpus/pdfs/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let engine = ContentEngine::open_bytes(bytes).unwrap();
        for dpi in [72u32, 144] {
            let full = engine
                .render_page_cancellable_with_mode_and_cache(1, dpi, &CancelToken::none(), RenderMode::Compat, &mut RenderDocumentCache::new())
                .unwrap()
                .into_raw_image();
            let full_pixels = rgba(&full);
            let mut cache = RenderDocumentCache::new();
            for rect in [[72.0, 600.0, 300.0, 640.0], [0.0, 0.0, 50.5, 33.3], [400.25, 100.5, 900.0, 300.0], [-20.0, 700.0, 30.0, 900.0]] {
                let tile = region_tile(&engine, 1, dpi, rect).unwrap().expect("the rectangle meets the page");
                let region = render_tile(&engine, &mut cache, 1, dpi, tile).unwrap();
                assert_eq!((region.width, region.height), (tile.width, tile.height));
                let pixels = rgba(&region);
                for row in 0..tile.height {
                    for col in 0..tile.width {
                        let full_at = full_pixels[((tile.y + row) * full.width + tile.x + col) as usize];
                        let at = pixels[(row * tile.width + col) as usize];
                        assert_eq!(at, full_at, "{file} at {dpi} dpi, {rect:?}: pixel ({}, {}) differs", tile.x + col, tile.y + row);
                    }
                }
            }
            assert!(region_tile(&engine, 1, dpi, [5000.0, 5000.0, 6000.0, 6000.0]).unwrap().is_none(), "off the page");
        }
    }
}

/// A render cache kept across edits (only what the changed objects affect
/// is dropped) renders every page exactly as a fresh cache does.
#[test]
fn a_cache_carried_across_edits_renders_as_a_fresh_one() {
    use serde_json::json;
    use wellfriendpdf_editor::content_objects::page_content_objects;
    use wellfriendpdf_editor::render::carry_cache;
    use wellfriendpdf_editor::{apply_operation, delta, EditorOperation, MemoryFonts};
    let mut fonts = MemoryFonts::new();
    fonts.insert("liberation-sans-regular", include_bytes!("../../wellfriendpdf-edit/fonts/LiberationSans-Regular.ttf").to_vec());
    let mut bytes = std::fs::read(format!("{}/../../tests/corpus/pdfs/existing/tracemonkey.pdf", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut engine = ContentEngine::open_bytes(bytes.clone()).unwrap();
    let mut cache = RenderDocumentCache::new();
    let render = |engine: &ContentEngine, cache: &mut RenderDocumentCache, page: usize| {
        rgba(&engine.render_page_cancellable_with_mode_and_cache(page, 72, &CancelToken::none(), RenderMode::Compat, cache).unwrap().into_raw_image())
    };
    for page in [1, 2] {
        render(&engine, &mut cache, page);
    }
    let edits: Vec<Box<dyn Fn(&[u8]) -> serde_json::Value>> = vec![
        Box::new(|_| json!({ "op": "addAnnotation", "page": 1, "kind": "highlightInk", "rect": { "x": 100.0, "y": 600.0, "width": 200.0, "height": 20.0 }, "ink": [[[100.0, 610.0], [300.0, 610.0]]] })),
        Box::new(|b| {
            let objects = page_content_objects(&lopdf::Document::load_mem(b).unwrap(), 1).unwrap().objects;
            json!({ "op": "editObject", "selector": objects[0].selector, "edit": { "kind": "transform", "matrix": { "a": 1, "b": 0, "c": 0, "d": 1, "e": 6, "f": -6 } } })
        }),
        Box::new(|b| {
            let objects = page_content_objects(&lopdf::Document::load_mem(b).unwrap(), 1).unwrap().objects;
            json!({ "op": "editObject", "selector": objects[1].selector, "edit": { "kind": "recolor", "fill": { "r": 0.8, "g": 0.1, "b": 0.1 } } })
        }),
        Box::new(|_| json!({ "op": "addText", "page": 1, "rect": { "x": 100.0, "y": 100.0, "width": 300.0, "height": 40.0 }, "text": "Reviewed", "font": "liberation-sans-regular", "size": 12.0, "color": { "r": 0, "g": 0, "b": 0 } })),
    ];
    let mut carried = 0;
    for make in edits {
        let _ = wellfriendpdf_editor::overlay::layout(&bytes, 1);
        let operation: EditorOperation = serde_json::from_value(make(&bytes)).unwrap();
        let (next, _) = apply_operation(&bytes, &operation, &fonts, true).unwrap();
        let changed: Vec<(u32, u16)> = delta::compute(&bytes, &next).unwrap().entries.iter().map(|(id, _, _)| *id).collect();
        let next_engine = ContentEngine::open_bytes(next.clone()).unwrap();
        carried += usize::from(carry_cache(&engine, &next_engine, &mut cache, &changed));
        for page in [1, 2] {
            let kept = render(&next_engine, &mut cache, page);
            let fresh = render(&next_engine, &mut RenderDocumentCache::new(), page);
            assert!(kept == fresh, "{}: page {page} renders differently with the carried cache", operation.name());
        }
        // The page reads as before an annotation, from the shared layout.
        if operation.name() == "addAnnotation" {
            let shared = wellfriendpdf_editor::overlay::layout(&next, 1).unwrap();
            let built = wellfriendpdf_engine::PageTextLayout::from_bytes(&next, 1).unwrap();
            assert_eq!(serde_json::to_string(&shared).unwrap(), serde_json::to_string(&built).unwrap());
        }
        bytes = next;
        engine = next_engine;
    }
    // After the first save renumbers nothing more, edits keep the cache.
    assert!(carried >= 2, "the cache was carried across {carried} edits");
}

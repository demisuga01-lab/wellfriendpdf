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

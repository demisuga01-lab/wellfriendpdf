//! Rendering one rectangle of a page (`renderRegion`): after an edit the
//! editor repaints only the region the operation's report names instead of
//! the whole page. The pixels are exactly those of the full page render at
//! the same dpi, cropped.

use wellfriendpdf_engine::{CancelToken, ContentEngine, RawImage, RenderDocumentCache, RenderMode, RenderTile};

use crate::error::EditorError;

/// The device-pixel rectangle at `dpi` that covers the user-space `rect`
/// (`[x0, y0, x1, y1]`) and two more pixels on every side for anti-aliasing,
/// clipped to the page. `None` when it misses the page.
pub fn region_tile(engine: &ContentEngine, page: usize, dpi: u32, rect: [f64; 4]) -> Result<Option<RenderTile>, EditorError> {
    let viewport = engine.page_viewport(page, dpi)?;
    let t = viewport.to_transform().to_array();
    let corners = [[rect[0], rect[1]], [rect[2], rect[3]], [rect[0], rect[3]], [rect[2], rect[1]]]
        .map(|[x, y]| [t[0] * x + t[2] * y + t[4], t[1] * x + t[3] * y + t[5]]);
    let min = |i: usize| corners.iter().map(|p| p[i]).fold(f64::INFINITY, f64::min);
    let max = |i: usize| corners.iter().map(|p| p[i]).fold(f64::NEG_INFINITY, f64::max);
    if !(min(0).is_finite() && min(1).is_finite() && max(0).is_finite() && max(1).is_finite()) {
        return Ok(None);
    }
    let (w, h) = (f64::from(viewport.width_px), f64::from(viewport.height_px));
    let x0 = (min(0).floor() - 2.0).clamp(0.0, w);
    let y0 = (min(1).floor() - 2.0).clamp(0.0, h);
    let x1 = (max(0).ceil() + 2.0).clamp(0.0, w);
    let y1 = (max(1).ceil() + 2.0).clamp(0.0, h);
    if x1 <= x0 || y1 <= y0 {
        return Ok(None);
    }
    Ok(Some(RenderTile { x: x0 as u32, y: y0 as u32, width: (x1 - x0) as u32, height: (y1 - y0) as u32 }))
}

/// Keep a render cache across an edit. `changed` are the objects the edit
/// wrote (an undo delta's entries). The engine's source identities number
/// the objects in order, so the cache's entries stay attributable only when
/// every object of the old document keeps its place (the edit only changed
/// or appended objects); then exactly the renders that depend on a changed
/// object are dropped. Otherwise the cache starts again. Returns whether the
/// cache was kept.
pub fn carry_cache(old: &ContentEngine, new: &ContentEngine, cache: &mut RenderDocumentCache, changed: &[(u32, u16)]) -> bool {
    let before = old.canonical_document().object_identities();
    let after = new.canonical_document().object_identities();
    let kept = before.len() <= after.len()
        && before.iter().zip(after).all(|(a, b)| a.number == b.number && a.generation == b.generation && a.id == b.id);
    if kept {
        new.invalidate_render_cache_for_changed_objects(cache, changed);
    } else {
        *cache = RenderDocumentCache::new();
    }
    kept
}

/// `image` cut to `tile`.
fn crop(image: &RawImage, tile: RenderTile) -> RawImage {
    let channels = image.channels as usize;
    let mut pixels = Vec::with_capacity(tile.width as usize * tile.height as usize * channels);
    for row in tile.y..tile.y + tile.height {
        let start = (row as usize * image.width as usize + tile.x as usize) * channels;
        pixels.extend_from_slice(&image.pixels[start..start + tile.width as usize * channels]);
    }
    RawImage { width: tile.width, height: tile.height, channels: image.channels, bits_per_sample: image.bits_per_sample, pixels }
}

/// Render `tile` of `page`: the retained display list replayed for the tile
/// when the page's list covers everything it draws, else the full page
/// cropped. Either way the pixels equal the full render's.
pub fn render_tile(engine: &ContentEngine, cache: &mut RenderDocumentCache, page: usize, dpi: u32, tile: RenderTile) -> Result<RawImage, EditorError> {
    let cancel = CancelToken::none();
    if let Ok(buffer) = engine.render_page_display_list_tile_cancellable_with_mode_and_cache(page, dpi, tile, &cancel, RenderMode::Compat, cache) {
        let image = buffer.into_raw_image();
        if image.width == tile.width && image.height == tile.height {
            return Ok(image);
        }
    }
    let full = engine.render_page_cancellable_with_mode_and_cache(page, dpi, &cancel, RenderMode::Compat, cache)?.into_raw_image();
    Ok(crop(&full, tile))
}

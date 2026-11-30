//! The browser PDF editor's engine session: render pages, map text and
//! objects for selection, and preview operations with the same
//! `wellfriendpdf-editor` code the server replays on save.
use js_sys::{Object, Reflect, Uint8ClampedArray};
use wasm_bindgen::prelude::*;
use wellfriendpdf_editor::{
    apply_operation, ops::validate_operation, EditorOperation, MemoryFonts,
};
use wellfriendpdf_engine::{
    CancelToken, ContentEngine, RenderDocumentCache, RenderMode,
};

fn js_err(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}

fn editor_err(error: wellfriendpdf_editor::EditorError) -> JsValue {
    JsValue::from_str(&serde_json::to_string(&error).unwrap_or_else(|_| error.to_string()))
}

fn lopdf_fonts(bytes: &[u8], page: u32) -> Vec<wellfriendpdf_editor::SourceFont> {
    wellfriendpdf_editor::overlay::load(bytes)
        .map(|document| wellfriendpdf_editor::fonts::page_fonts(&document, page))
        .unwrap_or_default()
}

/// `{width, height, data}` with the image's pixels as RGBA.
fn rgba_object(raw: wellfriendpdf_engine::RawImage) -> Result<Object, JsValue> {
    let pixels = raw.width as usize * raw.height as usize;
    let mut rgba = Vec::with_capacity(pixels * 4);
    match raw.channels {
        4 => rgba = raw.pixels,
        3 => {
            for chunk in raw.pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        1 => {
            for g in raw.pixels {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        other => return Err(js_err(format!("unexpected render channel count {other}"))),
    }
    let result = Object::new();
    Reflect::set(&result, &"width".into(), &raw.width.into())?;
    Reflect::set(&result, &"height".into(), &raw.height.into())?;
    Reflect::set(&result, &"data".into(), &Uint8ClampedArray::from(rgba.as_slice()).into())?;
    Ok(result)
}

#[wasm_bindgen]
pub struct PdfEditorSession {
    bytes: Vec<u8>,
    engine: ContentEngine,
    cache: RenderDocumentCache,
    fonts: MemoryFonts,
    /// The object-level delta of the last applied operation (undo/redo).
    last_delta: Option<Vec<u8>>,
}

fn direction(forward: bool) -> wellfriendpdf_editor::delta::Direction {
    if forward {
        wellfriendpdf_editor::delta::Direction::Forward
    } else {
        wellfriendpdf_editor::delta::Direction::Backward
    }
}

#[wasm_bindgen]
impl PdfEditorSession {
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8]) -> Result<PdfEditorSession, JsValue> {
        console_error_panic_hook::set_once();
        wellfriendpdf_editor::apply::host_independent();
        // Fonts without a Unicode mapping are read from their glyph shapes
        // (the server replays from the same recognised bytes).
        let bytes = wellfriendpdf_editor::recognise::with_recognised_text(bytes);
        let engine = ContentEngine::open_bytes(bytes.clone()).map_err(js_err)?;
        Ok(Self {
            bytes,
            engine,
            cache: RenderDocumentCache::new(),
            fonts: MemoryFonts::new(),
            last_delta: None,
        })
    }

    #[wasm_bindgen(js_name = pageCount)]
    pub fn page_count(&self) -> Result<usize, JsValue> {
        self.engine.page_count().map_err(js_err)
    }

    /// Every page's displayed size in points (rotation and `/UserUnit`
    /// applied): `[[width, height], ...]`. Cheap: no content is parsed.
    #[wasm_bindgen(js_name = pageSizes)]
    pub fn page_sizes(&self) -> Result<String, JsValue> {
        let count = self.engine.page_count().map_err(js_err)?;
        let mut sizes = Vec::with_capacity(count);
        for page in 1..=count {
            let viewport = self.engine.page_viewport(page, 720).map_err(js_err)?;
            sizes.push([
                f64::from(viewport.width_px) / 10.0,
                f64::from(viewport.height_px) / 10.0,
            ]);
        }
        serde_json::to_string(&sizes).map_err(js_err)
    }

    /// `{width, height, transform72}`: the displayed size in points and the
    /// user-space to 72-dpi pixel matrix `[a, b, c, d, e, f]` (crop box,
    /// rotation and `/UserUnit` applied). Cheap: no content is parsed.
    #[wasm_bindgen(js_name = pageInfo)]
    pub fn page_info(&self, page: usize) -> Result<String, JsValue> {
        let viewport = self.engine.page_viewport(page, 72).map_err(js_err)?;
        serde_json::to_string(&serde_json::json!({
            "width": viewport.width_px,
            "height": viewport.height_px,
            "transform72": viewport.to_transform().to_array(),
        }))
        .map_err(js_err)
    }

    /// Render a page at `dpi`: `{width, height, data}` with RGBA pixels.
    /// With `transparent` the page background stays transparent (alpha 0,
    /// straight alpha), as the CLI's `render --transparent` writes it.
    #[wasm_bindgen(js_name = renderPage)]
    pub fn render_page(&mut self, page: usize, dpi: u32, transparent: Option<bool>) -> Result<JsValue, JsValue> {
        if transparent == Some(true) {
            let mut contract = self
                .engine
                .default_render_contract_for_page_box(page, dpi, RenderMode::Compat, wellfriendpdf_engine::render::PageBox::Crop)
                .map_err(js_err)?;
            contract.background.a = 0;
            let buffer = self
                .engine
                .render_page_with_contract_and_cache(&contract, &CancelToken::none(), &mut self.cache)
                .map_err(js_err)?;
            let raw = buffer.to_raw_image_rgba();
            let result = Object::new();
            Reflect::set(&result, &"width".into(), &raw.width.into())?;
            Reflect::set(&result, &"height".into(), &raw.height.into())?;
            Reflect::set(&result, &"data".into(), &Uint8ClampedArray::from(raw.pixels.as_slice()).into())?;
            return Ok(result.into());
        }
        let buffer = self
            .engine
            .render_page_cancellable_with_mode_and_cache(
                page,
                dpi,
                &CancelToken::none(),
                RenderMode::Compat,
                &mut self.cache,
            )
            .map_err(js_err)?;
        Ok(rgba_object(buffer.into_raw_image())?.into())
    }

    /// Render only the part of a page under the user-space rectangle
    /// `rect_json` (`{x, y, width, height}`, e.g. an operation report's
    /// `changedRegion` as `[x0, y0, x1, y1]` turned into a rectangle) at
    /// `dpi`: `{x, y, width, height, data}`, where `x` and `y` are the
    /// region's pixel offset in the full page bitmap at that dpi and `data`
    /// its RGBA pixels, exactly the full render's pixels there. The region is
    /// grown by two pixels and clipped to the page; `null` when it misses
    /// the page.
    #[wasm_bindgen(js_name = renderRegion)]
    pub fn render_region(&mut self, page: usize, dpi: u32, rect_json: &str) -> Result<JsValue, JsValue> {
        let value: serde_json::Value = serde_json::from_str(rect_json).map_err(js_err)?;
        let field = |name: &str| value.get(name).and_then(serde_json::Value::as_f64).ok_or_else(|| js_err(format!("the region needs a numeric {name}")));
        let (x, y, width, height) = (field("x")?, field("y")?, field("width")?, field("height")?);
        let rect = [x, y, x + width, y + height];
        let Some(tile) = wellfriendpdf_editor::render::region_tile(&self.engine, page, dpi, rect).map_err(editor_err)? else {
            return Ok(JsValue::NULL);
        };
        let raw = wellfriendpdf_editor::render::render_tile(&self.engine, &mut self.cache, page, dpi, tile).map_err(editor_err)?;
        let result = rgba_object(raw)?;
        Reflect::set(&result, &"x".into(), &tile.x.into())?;
        Reflect::set(&result, &"y".into(), &tile.y.into())?;
        Ok(result.into())
    }

    /// Editable text layout of a page (user space): text, glyph quads and
    /// boxes with font resources and sizes, lines, paragraphs.
    #[wasm_bindgen(js_name = textLayout)]
    pub fn text_layout(&self, page: usize) -> Result<String, JsValue> {
        // The layout the last edit's checks built for these bytes, if any.
        let layout = wellfriendpdf_editor::overlay::layout(&self.bytes, page).map_err(js_err)?;
        let fonts = lopdf_fonts(&self.bytes, page as u32);
        let mut value = serde_json::to_value(&layout).map_err(js_err)?;
        value["transform72"] = serde_json::json!(layout.device_transform(72));
        value["fonts"] = serde_json::to_value(fonts).map_err(js_err)?;
        serde_json::to_string(&value).map_err(js_err)
    }

    /// Selectable objects of a page: image placements, vector paths and the
    /// page fonts with their library matches.
    #[wasm_bindgen(js_name = pageObjects)]
    pub fn page_objects(&self, page: u32) -> Result<String, JsValue> {
        let objects = wellfriendpdf_editor::page_objects(&self.bytes, page).map_err(editor_err)?;
        serde_json::to_string(&objects).map_err(js_err)
    }

    /// The page's annotations: `{page, annotations: [...]}` with each
    /// annotation's reference, kind, geometry, style, text and lock state.
    #[wasm_bindgen(js_name = pageAnnotations)]
    pub fn page_annotations(&self, page: u32) -> Result<String, JsValue> {
        let annotations = wellfriendpdf_editor::annotations::page_annotations(&self.bytes, page).map_err(editor_err)?;
        serde_json::to_string(&annotations).map_err(js_err)
    }

    /// The signature fields drawn on the pages, as JSON
    /// `[{name, page, rect: [x0, y0, x1, y1], signed}]` (QF-9121): the editor
    /// badges signed fields and offers empty ones for signing.
    #[wasm_bindgen(js_name = signatureFields)]
    pub fn signature_fields(&self) -> Result<String, JsValue> {
        let fields = wellfriendpdf_editor::signature_fields::signature_fields(&self.bytes).map_err(editor_err)?;
        serde_json::to_string(&fields).map_err(js_err)
    }

    /// Regions of a page found on its rendering (text lines, text blocks,
    /// pictures and rules), for scanned and raster pages:
    /// `{page, scanned, background, regions: [{id, kind, box, ink, image, parent?}], dpi}`.
    #[wasm_bindgen(js_name = pageRegions)]
    pub fn page_regions(&mut self, page: usize, dpi: Option<u32>) -> Result<String, JsValue> {
        let regions = wellfriendpdf_editor::regions::page_regions(&self.engine, &mut self.cache, page, dpi).map_err(editor_err)?;
        serde_json::to_string(&regions).map_err(js_err)
    }

    /// Make a library font available to added text and substitutions.
    #[wasm_bindgen(js_name = registerFont)]
    pub fn register_font(&mut self, id: &str, bytes: &[u8]) -> bool {
        self.fonts.insert(id, bytes.to_vec())
    }

    #[wasm_bindgen(js_name = hasFont)]
    pub fn has_font(&self, id: &str) -> bool {
        self.fonts.contains(id)
    }

    /// Validate and apply one operation (JSON) to the current bytes. Returns
    /// the operation report JSON; on refusal throws the error JSON and the
    /// document is unchanged.
    pub fn apply(
        &mut self,
        operation_json: &str,
        allow_signature_invalidation: bool,
    ) -> Result<String, JsValue> {
        let operation: EditorOperation = serde_json::from_str(operation_json).map_err(|e| {
            editor_err(wellfriendpdf_editor::EditorError::new(
                "EDITOR_OPERATION_INVALID",
                e.to_string(),
            ))
        })?;
        let mut image_bytes = 0;
        validate_operation(&operation, &mut image_bytes).map_err(editor_err)?;
        let (bytes, report) = apply_operation(
            &self.bytes,
            &operation,
            &self.fonts,
            allow_signature_invalidation,
        )
        .map_err(editor_err)?;
        // The history step keeps what changed, not the document (undo and
        // redo restore those objects). `None` when either side cannot be
        // read as an object graph: the worker then keeps snapshots.
        let delta = wellfriendpdf_editor::delta::compute(&self.bytes, &bytes).ok();
        self.last_delta = delta.as_ref().map(|delta| delta.to_bytes());
        self.replace(&bytes, delta.as_ref())?;
        serde_json::to_string(&report).map_err(js_err)
    }

    /// Open `bytes` as the current document. With the delta that produced
    /// them, the render cache keeps everything the changed objects do not
    /// affect (fonts, images, other pages), so the next render is quick.
    fn replace(&mut self, bytes: &[u8], delta: Option<&wellfriendpdf_editor::delta::ObjectDelta>) -> Result<(), JsValue> {
        let engine = ContentEngine::open_bytes(bytes.to_vec()).map_err(js_err)?;
        match delta {
            Some(delta) => {
                let changed: Vec<(u32, u16)> = delta.entries.iter().map(|(id, _, _)| *id).collect();
                wellfriendpdf_editor::render::carry_cache(&self.engine, &engine, &mut self.cache, &changed);
            }
            None => self.cache = RenderDocumentCache::new(),
        }
        self.engine = engine;
        self.bytes = bytes.to_vec();
        Ok(())
    }

    /// The object-level delta of the last `apply` (taken once).
    #[wasm_bindgen(js_name = takeDelta)]
    pub fn take_delta(&mut self) -> Option<Vec<u8>> {
        self.last_delta.take()
    }

    /// Undo (`forward = false`) or redo a history step from its delta.
    #[wasm_bindgen(js_name = applyDelta)]
    pub fn apply_delta(&mut self, delta: &[u8], forward: bool) -> Result<(), JsValue> {
        let bytes = apply_object_delta(&self.bytes, delta, forward)?;
        let parsed = wellfriendpdf_editor::delta::ObjectDelta::from_bytes(delta).ok();
        self.replace(&bytes, parsed.as_ref())
    }

    /// Replace the current document (undo/redo restores a snapshot).
    #[wasm_bindgen(js_name = setBytes)]
    pub fn set_bytes(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        let engine = ContentEngine::open_bytes(bytes.to_vec()).map_err(js_err)?;
        self.engine = engine;
        self.cache = RenderDocumentCache::new();
        self.bytes = bytes.to_vec();
        Ok(())
    }

    /// A new PDF with the listed pages (JSON array of 1-based numbers).
    #[wasm_bindgen(js_name = extractPages)]
    pub fn extract_pages(&self, pages_json: &str) -> Result<Vec<u8>, JsValue> {
        let pages: Vec<u32> = serde_json::from_str(pages_json).map_err(js_err)?;
        wellfriendpdf_editor::pages::extract_pages(&self.bytes, &pages).map_err(editor_err)
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    #[wasm_bindgen(js_name = byteLength)]
    pub fn byte_length(&self) -> usize {
        self.bytes.len()
    }
}

/// Verify every digital signature of `bytes` offline, at `now_unix` (seconds;
/// the browser has no system clock the engine can read): the ByteRange
/// layout, the digest of the signed bytes, the CMS signature, whether bytes
/// were appended after signing (`coverage`, `signed_revision_end`) and the
/// signer certificate, timestamp and embedded long-term validation material.
/// No trust anchors are configured here, so `trust` is `not_verified`: chain
/// trust and online revocation are the server validator's job. Returns the
/// engine's `SignatureReport` list as JSON (snake_case fields).
#[wasm_bindgen(js_name = verifySignatures)]
pub fn verify_signatures(bytes: &[u8], now_unix: f64) -> Result<String, JsValue> {
    let document = wellfriendpdf_engine::PdfDocument::open_bytes(bytes.to_vec()).map_err(js_err)?;
    let options = wellfriendpdf_engine::VerifyOptions::default()
        .with_validation_time_unix(now_unix.max(0.0) as u64);
    let reports = wellfriendpdf_engine::verify_signatures_with_options(&document, &options).map_err(js_err)?;
    serde_json::to_string(&reports).map_err(js_err)
}

/// Undo (`forward = false`) or redo an object-level delta on `bytes`
/// (a page window that has no live session).
#[wasm_bindgen(js_name = applyObjectDelta)]
pub fn apply_object_delta(bytes: &[u8], delta: &[u8], forward: bool) -> Result<Vec<u8>, JsValue> {
    let delta = wellfriendpdf_editor::delta::ObjectDelta::from_bytes(delta).map_err(editor_err)?;
    delta.apply(bytes, direction(forward)).map_err(editor_err)
}

/// The window of a blank page inserted into a large (windowed) document,
/// the same bytes the server builds when it saves the insertion.
#[wasm_bindgen(js_name = blankWindow)]
pub fn blank_window(width: f64, height: f64) -> Result<Vec<u8>, JsValue> {
    wellfriendpdf_editor::windows::blank_window(width, height).map_err(editor_err)
}

/// The windows of pages of another PDF inserted into a large document (all
/// pages when `pages_json` is `[]`), one per page, as the server builds them.
#[wasm_bindgen(js_name = insertedWindows)]
pub fn inserted_windows(pdf: &[u8], pages_json: &str) -> Result<js_sys::Array, JsValue> {
    wellfriendpdf_editor::apply::host_independent();
    let pages: Vec<u32> = serde_json::from_str(pages_json).map_err(js_err)?;
    let windows = wellfriendpdf_editor::windows::inserted_windows(pdf, &pages).map_err(editor_err)?;
    let out = js_sys::Array::new();
    for window in windows {
        out.push(&js_sys::Uint8Array::from(window.as_slice()));
    }
    Ok(out)
}

/// An image (JPEG, PNG, WebP, GIF, BMP or TIFF) as a one-page PDF whose page
/// is the image's pixel size in points: `renderPage(1, 72)` gives back the
/// image's pixels.
#[wasm_bindgen(js_name = imageDocument)]
pub fn image_document(bytes: &[u8], mime_type: &str) -> Result<Vec<u8>, JsValue> {
    wellfriendpdf_editor::image_document::image_document(bytes, mime_type).map_err(editor_err)
}

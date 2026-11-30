# Interactive editor (operation lists)

`crates/wellfriendpdf-editor` is the editing model behind Wellfriend's
in-browser PDF editor. An edit is an operation in an `OperationList`
(`ops.rs`); the browser applies each operation with the WebAssembly build
(`crates/wellfriendpdf-editor-wasm`) to preview it, and the server replays the
saved list with the native build (`wellfriendpdf pdf-editor-apply`). Both run
`OperationList::validate` first and apply operations with the same code, so the
preview is the saved result; applying a list twice yields identical bytes.

## Operations

| Operation | Implementation |
| --- | --- |
| `replaceText` | `text_reflow::apply_reflow_region` (the style-preserving reflow transaction `TextEditSession` uses). The source font program is kept when it can draw the text; otherwise the edit is retried with the operation's `fallbackFont` as `approved_substitute`. An attempt is accepted only when the page reads back as the requested text and the edited lines gain no overlapping glyphs. |
| `transformImage`, `deleteImage`, `replaceImage`, `editVector` | `wellfriendpdf-edit` object edits (`transform_image`, `delete_image`, `replace_image`, `edit_vector_path`), run on bytes through `scratch.rs` (a private temp directory natively, `wellfriendpdf_edit::vfs` in-memory files on wasm32). |
| `addText`, `addImage`, `addShape`, `addLine`, `addWhiteout` | Authored with `PdfBuilder` on a page the size of the target MediaBox, then merged into the page content with renamed resources (`overlay::merge`), so added text is ordinary page text. |
| `addLink` | A `/Link` annotation (`overlay::add_link`). |
| `redact` | `PdfEditor::redact` (full rewrite). The save is refused if any glyph remains under the area. |
| `addAnnotation` | `annotations.rs`: highlight, underline, strike-out, note, ink, `highlightInk` (a freehand highlighter: Ink with round caps and joins in Multiply, 0.4 opacity, 14 pt, yellow by default) and stamp, each with a normal appearance. Optional `opacity`, `lineWidth` and `blend`. The report names the new annotation (`annotation: {number, generation}`). |
| `editAnnotation` | `annotations.rs`: `move`, `resize`, `style`, `contents`, `delete` and `erase` on any annotation of the page. Highlight, underline, strike-out and ink (of any producer) and the editor's notes and stamps get a regenerated appearance; other annotations keep theirs (a resize fits it to the new `/Rect`). `erase` splits ink strokes where the painted stroke lies within `radius` of the eraser path and cuts the covered span out of text markup quads; an annotation with nothing left is deleted with its appearance and pop-up. A signed signature field is refused without `allowSignatureInvalidation`. |
| `batch` | `batch.rs`: operations applied in order as one (one report with `reports`, one delta). Object selectors and text ranges inside name the page before the batch: object listings are aligned after each operation (unchanged operators keep their identity; an edited object is the new object in its place) and text ranges are mapped through each change to the page text. |
| `restyleTextRange` | `text_range.rs`: colour, underline, size, font, bold or italic of `[start, end)` only. The range's glyphs are found in the show operators by position and text and each run is rewritten in its own text object; the pen returns to where the run ended, so everything else stays in place (a wider run with text after it on the line is condensed to its width). Replaced operators are spliced into the stream's bytes (`content_bytes.rs`), so no other operator is re-encoded. |

After every operation but a batch (whose operations each do it) and page
structure, `content_bytes::preserve` gives each content stream (page contents
and Form XObjects) its original bytes outside the operators the operation
changed: the operator sequences are diffed (Myers, both directions, the one
with fewer runs kept), only the changed runs are written, an inserted
operator equal to an existing one reuses its bytes, and the result must read
back as exactly the operation's operators. `tests/byte_exact.rs` checks that
no pixel outside an edit changes for every content-editing kind.

Fonts come only from the caller's library (`FontSource`: `MemoryFonts` in the
browser, `DirectoryFonts` on the server); host-installed fonts are disabled
before every apply (`apply::host_independent`).

## Page model for the UI

- `PdfEditorSession` (wasm): `pageSizes`, `pageInfo` (user space to 72-dpi
  pixels), `renderPage` (RGBA), `textLayout` (glyph quads, lines, paragraphs,
  page fonts with their library matches), `pageObjects` (image placements,
  vector paths), `pageAnnotations` (every annotation but pop-ups: reference,
  kind, rectangle, colour, opacity, blend, line width, quads, ink, text,
  editor origin and the lock of a signed signature field), `apply`,
  `setBytes`, `bytes`. The CLI's `pdf-editor-annotations` reads
  `{input_path, page}` and prints the same JSON.
- `renderRegion(page, dpi, rectJson)` renders only a rectangle of a page:
  `rectJson` is `{x, y, width, height}` in user space (an operation report's
  `changedRegion` `[x0, y0, x1, y1]` becomes `{x: x0, y: y0, width: x1 - x0,
  height: y1 - y0}`). It returns `{x, y, width, height, data}`: the region's
  pixel offset in the full page bitmap at that dpi, its size and its RGBA
  pixels, exactly the full render's pixels there (the retained display list
  replays the tile; a page it cannot replay is rendered whole and cropped).
  The region is grown by two pixels for anti-aliasing and clipped to the
  page; `null` when it misses the page. After an edit the editor patches its
  page bitmap with it instead of rendering the page again
  (`render::region_tile`, `render::render_tile`).
- Parsed documents and page text layouts are kept per input (by content,
  `overlay::parse`, `overlay::layout`): one edit reads its input, its output
  and the page layout several times (the operation, its checks, the undo
  delta, `textLayout` afterwards) and each is built once. Reads share the
  parsed document; a copy is made only to change it. Annotation and link
  edits share their input's layouts (annotations are not page text).
- After `apply` and `applyDelta` the session keeps its render cache and
  drops only what the delta's objects affect (`render::carry_cache`; a
  fresh cache when an object of the old document moved in the engine's
  object order), so the render after an edit reuses fonts and images.
- `fonts::page_fonts` names each font resource's family, subset/embedding and
  the metric-compatible or same-family library face.

## Builds

```sh
cargo test --release -p wellfriendpdf-editor   # WELLFRIENDPDF_REAL_PDF_DIR=<dir> adds real-PDF round trips
cargo build --release -p wellfriendpdf-cli      # pdf-editor-apply
cargo build --release -p wellfriendpdf-editor-wasm --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir pkg target/wasm32-unknown-unknown/release/wellfriendpdf_editor_wasm.wasm
wasm-opt -Oz pkg/wellfriendpdf_editor_wasm_bg.wasm -o pkg/wellfriendpdf_editor_wasm_bg.wasm
```

`pdf-editor-apply` reads `{input_path, output_path, font_dir,
operations_path | operations, allow_signature_invalidation}` on stdin and prints
the `pdf-edit` envelope; failure codes are `PDF_EDITOR_*`.

## Known limits

- Text in a few authored layouts (per-glyph `TJ` runs inside `/ActualText`
  spans) cannot reuse the source program; such edits use the library font and
  say so.
- Vector paths are selectable only inside an isolated `q … Q` group.
- Image replacement takes JPEG; placements must be isolated `q cm Do Q`.
- Object inspection (`pageObjects`) inspects the whole document each time.

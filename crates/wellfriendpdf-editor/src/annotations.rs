//! Annotations: adding markup (highlight, underline, strike-out, sticky
//! note, ink, highlighter, stamp), listing a page's annotations
//! (`pageAnnotations`) and editing any of them (`editAnnotation`: move,
//! resize, style, contents, delete and partial erase).
//!
//! Every annotation the editor draws has a normal appearance stream, so every
//! viewer and the engine's own renderer draw the same thing. Nothing
//! time-dependent is written: the browser preview and the server replay
//! produce equal bytes.

use std::collections::BTreeSet;

use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use serde::Serialize;
use wellfriend_pdf_edit::PdfObjectId;

use crate::error::EditorError;
use crate::ops::{AnnotationEdit, AnnotationKind, Blend, Paint, Rect};
use crate::overlay::{load, page_id, save};

/// `/NM` prefix of the annotations the editor creates.
pub const NAME_PREFIX: &str = "wf-annotation-";
/// Marks a highlighter stroke (an Ink annotation) the editor created.
const HIGHLIGHT_INK_MARK: &[u8] = b"WFKind";

fn refused(message: impl Into<String>) -> EditorError {
    EditorError::new("EDITOR_ANNOTATION_REFUSED", message)
}

fn stale() -> EditorError {
    EditorError::new(
        "EDITOR_ANNOTATION_STALE",
        "the annotation is no longer on this page; select it again",
    )
}

fn real(value: f64) -> Object {
    Object::Real(((value * 1000.0).round() / 1000.0) as f32)
}

fn fmt(value: f64) -> String {
    let rounded = (value * 1000.0).round() / 1000.0;
    if rounded.fract() == 0.0 {
        format!("{}", rounded as i64)
    } else {
        format!("{rounded}")
    }
}

fn pdf_string(text: &str) -> Object {
    // UTF-16BE with BOM: any Unicode text in /Contents and /T.
    let mut bytes = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    Object::String(bytes, lopdf::StringFormat::Hexadecimal)
}

/// A PDF text string: UTF-16 (with a byte order mark) or PDFDocEncoding.
fn text_of(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// WinAnsi-safe stamp label for the Helvetica-Bold appearance.
fn label_bytes(label: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for c in label.to_uppercase().chars().take(40) {
        let c = if c.is_ascii() && !c.is_ascii_control() { c } else { '?' };
        if matches!(c, '(' | ')' | '\\') {
            out.push(b'\\');
        }
        out.push(c as u8);
    }
    out
}

fn bounds_of(points: impl Iterator<Item = [f64; 2]>) -> Option<[f64; 4]> {
    let mut out: Option<[f64; 4]> = None;
    for [x, y] in points {
        out = Some(match out {
            None => [x, y, x, y],
            Some(b) => [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)],
        });
    }
    out
}

fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn number(object: &Object) -> Option<f64> {
    match object {
        Object::Integer(value) => Some(*value as f64),
        Object::Real(value) => Some(f64::from(*value)),
        _ => None,
    }
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    match object {
        Object::Reference(id) => document.get_object(*id).unwrap_or(object),
        other => other,
    }
}

fn numbers(document: &Document, object: &Object) -> Vec<f64> {
    resolve(document, object).as_array().map(|items| items.iter().filter_map(|o| number(resolve(document, o))).collect()).unwrap_or_default()
}

fn rect_of(document: &Document, dict: &Dictionary) -> [f64; 4] {
    let values = dict.get(b"Rect").map(|r| numbers(document, r)).unwrap_or_default();
    if values.len() == 4 {
        [values[0].min(values[2]), values[1].min(values[3]), values[0].max(values[2]), values[1].max(values[3])]
    } else {
        [0.0; 4]
    }
}

// ---- the appearance the editor draws ----

/// How the editor paints an annotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    pub rgb: [f64; 3],
    pub opacity: f64,
    /// Stroke width; `None` follows the text height (underline, strike-out).
    pub width: Option<f64>,
    pub blend: Blend,
}

fn default_width(kind: AnnotationKind) -> Option<f64> {
    match kind {
        AnnotationKind::Ink => Some(2.0),
        AnnotationKind::HighlightInk => Some(14.0),
        _ => None,
    }
}

fn default_opacity(kind: AnnotationKind) -> f64 {
    if kind == AnnotationKind::HighlightInk {
        0.4
    } else {
        1.0
    }
}

fn default_blend(kind: AnnotationKind) -> Blend {
    match kind {
        AnnotationKind::Highlight | AnnotationKind::HighlightInk => Blend::Multiply,
        _ => Blend::Normal,
    }
}

/// An annotation the editor draws: its kind, geometry and style.
#[derive(Debug, Clone)]
pub struct Markup {
    pub kind: AnnotationKind,
    /// The box of a note or a stamp.
    pub rect: [f64; 4],
    /// `/QuadPoints` quads: upper-left, upper-right, lower-left, lower-right.
    pub quads: Vec<[f64; 8]>,
    pub ink: Vec<Vec<[f64; 2]>>,
    pub style: Style,
    pub label: Option<String>,
}

fn is_text_markup(kind: AnnotationKind) -> bool {
    matches!(kind, AnnotationKind::Highlight | AnnotationKind::Underline | AnnotationKind::Strikeout)
}

fn is_ink(kind: AnnotationKind) -> bool {
    matches!(kind, AnnotationKind::Ink | AnnotationKind::HighlightInk)
}

/// A `[x0, y0, x1, y1]` box as a quad.
fn quad_of(q: [f64; 4]) -> [f64; 8] {
    let (x0, y0, x1, y1) = (q[0].min(q[2]), q[1].min(q[3]), q[0].max(q[2]), q[1].max(q[3]));
    [x0, y1, x1, y1, x0, y0, x1, y0]
}

impl Markup {
    fn ink_width(&self) -> f64 {
        self.style.width.or(default_width(self.kind)).unwrap_or(1.0)
    }

    /// The annotation's `/Rect`.
    pub fn bbox(&self) -> [f64; 4] {
        match self.kind {
            k if is_text_markup(k) => bounds_of(self.quads.iter().flat_map(|q| [[q[0], q[1]], [q[2], q[3]], [q[4], q[5]], [q[6], q[7]]])).unwrap_or(self.rect),
            k if is_ink(k) => {
                let pad = self.ink_width() / 2.0 + 1.0;
                let b = bounds_of(self.ink.iter().flatten().copied()).unwrap_or(self.rect);
                [b[0] - pad, b[1] - pad, b[2] + pad, b[3] + pad]
            }
            AnnotationKind::Note => [self.rect[0], self.rect[1], self.rect[0] + 20.0, self.rect[1] + 20.0],
            _ => self.rect,
        }
    }

    /// The normal appearance: its content (relative to the box's lower-left
    /// corner) and resources.
    fn appearance(&self, b: [f64; 4]) -> (String, Dictionary) {
        let [r, g, bl] = self.style.rgb;
        let rgb = format!("{} {} {}", fmt(r), fmt(g), fmt(bl));
        let (ox, oy) = (b[0], b[1]);
        let at = |x: f64, y: f64| format!("{} {}", fmt(x - ox), fmt(y - oy));
        let mut resources = Dictionary::new();
        let mut content = String::new();
        let mut state = Dictionary::new();
        if self.style.blend == Blend::Multiply {
            state.set("BM", "Multiply");
        }
        if self.style.opacity < 1.0 {
            state.set("ca", real(self.style.opacity));
            state.set("CA", real(self.style.opacity));
        }
        if !state.is_empty() {
            resources.set("ExtGState", dictionary! { "G0" => state });
            content.push_str("/G0 gs\n");
        }
        match self.kind {
            AnnotationKind::Highlight => {
                content.push_str(&format!("{rgb} rg\n"));
                for q in &self.quads {
                    // Lower-left, lower-right, upper-right, upper-left.
                    content.push_str(&format!("{} m {} l {} l {} l h f\n", at(q[4], q[5]), at(q[6], q[7]), at(q[2], q[3]), at(q[0], q[1])));
                }
            }
            AnnotationKind::Underline | AnnotationKind::Strikeout => {
                content.push_str(&format!("{rgb} RG\n"));
                let lift = if self.kind == AnnotationKind::Underline { 0.08 } else { 0.45 };
                for q in &self.quads {
                    let (vx, vy) = (q[0] - q[4], q[1] - q[5]);
                    let h = (vx * vx + vy * vy).sqrt();
                    let w = self.style.width.unwrap_or((h * 0.07).max(0.5));
                    content.push_str(&format!(
                        "{} w {} m {} l S\n",
                        fmt(w),
                        at(q[4] + vx * lift, q[5] + vy * lift),
                        at(q[6] + vx * lift, q[7] + vy * lift)
                    ));
                }
            }
            AnnotationKind::Note => {
                // A folded-note icon: filled square in the note colour, three lines.
                content.push_str(&format!(
                    "{rgb} rg 0.3 G 0.75 w 0.5 0.5 19 19 re B\n0 G 4 14 m 16 14 l S 4 10 m 16 10 l S 4 6 m 12 6 l S\n"
                ));
            }
            AnnotationKind::Ink | AnnotationKind::HighlightInk => {
                content.push_str(&format!("{rgb} RG {} w 1 J 1 j\n", fmt(self.ink_width())));
                for stroke in self.ink.iter().filter(|s| !s.is_empty()) {
                    for (i, [x, y]) in stroke.iter().enumerate() {
                        content.push_str(&format!("{} {}\n", at(*x, *y), if i == 0 { "m" } else { "l" }));
                    }
                    if stroke.len() == 1 {
                        // A dab: a zero-length line draws a round dot.
                        content.push_str(&format!("{} l\n", at(stroke[0][0], stroke[0][1])));
                    }
                    content.push_str("S\n");
                }
            }
            AnnotationKind::Stamp => {
                let label = self.label.as_deref().unwrap_or("APPROVED");
                let text = label_bytes(label);
                let (w, h) = (b[2] - b[0], b[3] - b[1]);
                let size = (h * 0.5).min(w / (text.len().max(1) as f64 * 0.62)).max(6.0);
                content.push_str(&format!(
                    "{rgb} RG 2.5 w 2 2 {} {} re S\nBT /Helv {} Tf {rgb} rg {} {} Td (",
                    fmt(w - 4.0),
                    fmt(h - 4.0),
                    fmt(size),
                    fmt(((w - text.len() as f64 * size * 0.62) / 2.0).max(4.0)),
                    fmt((h - size * 0.72) / 2.0)
                ));
                content.push_str(&String::from_utf8_lossy(&text));
                content.push_str(") Tj ET\n");
                resources.set(
                    "Font",
                    dictionary! { "Helv" => dictionary! {
                        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold", "Encoding" => "WinAnsiEncoding",
                    } },
                );
            }
        }
        (content, resources)
    }

    fn appearance_stream(&self, b: [f64; 4]) -> Stream {
        let (content, resources) = self.appearance(b);
        let mut stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), real(b[2] - b[0]), real(b[3] - b[1])],
                "Resources" => resources,
            },
            content.into_bytes(),
        );
        let _ = stream.compress();
        stream
    }

    /// Write the geometry, style and a fresh appearance into `dict`; the
    /// appearance stream is returned for the caller to store.
    fn write(&self, dict: &mut Dictionary) -> Stream {
        let b = self.bbox();
        dict.set("Rect", b.iter().map(|v| real(*v)).collect::<Vec<_>>());
        dict.set("C", self.style.rgb.iter().map(|v| real(*v)).collect::<Vec<_>>());
        if self.style.opacity < 1.0 {
            dict.set("CA", real(self.style.opacity));
        } else {
            dict.remove(b"CA");
        }
        if is_text_markup(self.kind) {
            dict.set("QuadPoints", self.quads.iter().flat_map(|q| q.iter().map(|v| real(*v))).collect::<Vec<_>>());
            match self.style.width {
                Some(w) if self.kind != AnnotationKind::Highlight => dict.set("BS", dictionary! { "W" => real(w) }),
                _ => {
                    dict.remove(b"BS");
                }
            }
        }
        if is_ink(self.kind) {
            let list: Vec<Object> = self
                .ink
                .iter()
                .map(|stroke| Object::Array(stroke.iter().flat_map(|p| [real(p[0]), real(p[1])]).collect()))
                .collect();
            dict.set("InkList", list);
            dict.set("BS", dictionary! { "W" => real(self.ink_width()) });
        }
        if self.kind == AnnotationKind::HighlightInk {
            dict.set(HIGHLIGHT_INK_MARK, Object::Name(b"HighlightInk".to_vec()));
        }
        self.appearance_stream(b)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn add_annotation(
    input: &[u8],
    page: u32,
    kind: AnnotationKind,
    rect: &Rect,
    quads: &[[f64; 4]],
    ink: &[Vec<[f64; 2]>],
    contents: Option<&str>,
    label: Option<&str>,
    color: &Paint,
    author: Option<&str>,
    opacity: Option<f64>,
    line_width: Option<f64>,
    blend: Option<Blend>,
) -> Result<(Vec<u8>, ObjectId), EditorError> {
    let mut document = load(input)?;
    let page_object = page_id(&document, page)?;
    let markup = Markup {
        kind,
        rect: [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height],
        quads: quads.iter().map(|q| quad_of(*q)).collect(),
        ink: match kind {
            AnnotationKind::Ink => ink.iter().filter(|s| s.len() >= 2).cloned().collect(),
            AnnotationKind::HighlightInk => ink.iter().filter(|s| !s.is_empty()).cloned().collect(),
            _ => Vec::new(),
        },
        style: Style {
            rgb: color.approximate_rgb(),
            opacity: opacity.unwrap_or(default_opacity(kind)),
            width: line_width.or(default_width(kind)),
            blend: blend.unwrap_or(default_blend(kind)),
        },
        label: (kind == AnnotationKind::Stamp).then(|| label.unwrap_or("APPROVED").to_owned()),
    };
    let subtype = match kind {
        AnnotationKind::Highlight => "Highlight",
        AnnotationKind::Underline => "Underline",
        AnnotationKind::Strikeout => "StrikeOut",
        AnnotationKind::Note => "Text",
        AnnotationKind::Ink | AnnotationKind::HighlightInk => "Ink",
        AnnotationKind::Stamp => "Stamp",
    };
    let mut annotation = dictionary! {
        "Type" => "Annot",
        "Subtype" => subtype,
        "F" => 4,
        "P" => Object::Reference(page_object),
    };
    match kind {
        AnnotationKind::Note => {
            annotation.set("Name", "Comment");
            annotation.set("Open", false);
        }
        AnnotationKind::Stamp => annotation.set("Name", "Approved"),
        _ => {}
    }
    let appearance = markup.write(&mut annotation);
    let appearance_id = document.add_object(appearance);
    annotation.set("AP", dictionary! { "N" => Object::Reference(appearance_id) });
    if let Some(contents) = contents.filter(|c| !c.is_empty()) {
        annotation.set("Contents", pdf_string(contents));
    }
    if let Some(author) = author.filter(|a| !a.is_empty()) {
        annotation.set("T", pdf_string(author));
    }
    let annotation_id = document.add_object(annotation);
    let name = format!("{NAME_PREFIX}{}", annotation_id.0);
    if let Ok(dict) = document.get_object_mut(annotation_id).and_then(Object::as_dict_mut) {
        dict.set("NM", Object::string_literal(name));
    }
    let mut annots = annots_of(&document, page_object);
    annots.push(Object::Reference(annotation_id));
    set_annots(&mut document, page_object, annots)?;
    Ok((save(&mut document)?, annotation_id))
}

/// The page's `/Annots` entries (resolved when the array is indirect).
fn annots_of(document: &Document, page_object: ObjectId) -> Vec<Object> {
    let existing = document.get_dictionary(page_object).ok().and_then(|d| d.get(b"Annots").ok().cloned());
    match existing {
        Some(Object::Array(items)) => items,
        Some(Object::Reference(id)) => document.get_object(id).ok().and_then(|o| o.as_array().ok().cloned()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Store `/Annots`, in its own indirect array when the page has one.
fn set_annots(document: &mut Document, page_object: ObjectId, annots: Vec<Object>) -> Result<(), EditorError> {
    let indirect = document
        .get_dictionary(page_object)
        .ok()
        .and_then(|d| d.get(b"Annots").ok())
        .and_then(|o| o.as_reference().ok())
        .filter(|id| document.get_object(*id).is_ok_and(|o| o.as_array().is_ok()));
    if let Some(id) = indirect {
        if let Ok(object) = document.get_object_mut(id) {
            *object = Object::Array(annots);
            return Ok(());
        }
    }
    document
        .get_object_mut(page_object)
        .and_then(Object::as_dict_mut)
        .map_err(|_| refused("page dictionary missing"))?
        .set("Annots", Object::Array(annots));
    Ok(())
}

// ---- listing ----

/// A signature field's state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureState {
    /// The field's fully qualified name.
    pub field: String,
    /// The field has a signature value.
    pub signed: bool,
}

/// One annotation of a page, as `pageAnnotations` reports it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationInfo {
    /// The annotation object (`null` for a dictionary written inline in
    /// `/Annots`, which cannot be edited by reference).
    #[serde(rename = "ref")]
    pub reference: Option<PdfObjectId>,
    pub subtype: String,
    pub kind: &'static str,
    pub rect: Rect,
    pub color: Option<Paint>,
    pub opacity: f64,
    pub blend: &'static str,
    pub line_width: Option<f64>,
    pub quads: Option<Vec<[f64; 8]>>,
    pub ink: Option<Vec<Vec<[f64; 2]>>>,
    pub contents: Option<String>,
    pub author: Option<String>,
    pub name: Option<String>,
    /// Created by the editor.
    pub wellfriend: bool,
    /// A signed signature field: edits are refused unless the signature may
    /// be invalidated.
    pub locked: bool,
    pub signature: Option<SignatureState>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAnnotations {
    pub page: u32,
    pub annotations: Vec<AnnotationInfo>,
}

fn name_of(dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get(key).ok().and_then(|o| o.as_name().ok()).map(|n| String::from_utf8_lossy(n).into_owned())
}

fn string_of(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    match dict.get(key).ok().map(|o| resolve(document, o)) {
        Some(Object::String(bytes, _)) => Some(text_of(bytes)),
        _ => None,
    }
}

fn colour_of(document: &Document, dict: &Dictionary) -> Option<[f64; 3]> {
    let values = dict.get(b"C").map(|c| numbers(document, c)).unwrap_or_default();
    let clamp = |v: f64| v.clamp(0.0, 1.0);
    match values.len() {
        1 => Some([clamp(values[0]); 3]),
        3 => Some([clamp(values[0]), clamp(values[1]), clamp(values[2])]),
        4 => {
            let k = clamp(values[3]);
            Some([(1.0 - clamp(values[0])) * (1.0 - k), (1.0 - clamp(values[1])) * (1.0 - k), (1.0 - clamp(values[2])) * (1.0 - k)])
        }
        _ => None,
    }
}

/// The normal appearance stream of an annotation (the `/AS` state of a
/// state dictionary).
fn normal_appearance<'a>(document: &'a Document, dict: &'a Dictionary) -> Option<(Option<ObjectId>, &'a Stream)> {
    let ap = match dict.get(b"AP").ok().map(|o| resolve(document, o)) {
        Some(Object::Dictionary(ap)) => ap,
        _ => return None,
    };
    let normal = ap.get(b"N").ok()?;
    let id = normal.as_reference().ok();
    match resolve(document, normal) {
        Object::Stream(stream) => Some((id, stream)),
        Object::Dictionary(states) => {
            let state = dict.get(b"AS").ok().and_then(|o| o.as_name().ok())?;
            let entry = states.get(state).ok()?;
            let id = entry.as_reference().ok();
            match resolve(document, entry) {
                Object::Stream(stream) => Some((id, stream)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether the annotation's appearance composites in Multiply.
fn multiplies(document: &Document, dict: &Dictionary) -> bool {
    let Some((_, stream)) = normal_appearance(document, dict) else { return false };
    let Some(Object::Dictionary(resources)) = stream.dict.get(b"Resources").ok().map(|o| resolve(document, o)) else { return false };
    let Some(Object::Dictionary(states)) = resources.get(b"ExtGState").ok().map(|o| resolve(document, o)) else { return false };
    states.iter().any(|(_, state)| match resolve(document, state) {
        Object::Dictionary(state) => state.get(b"BM").ok().map(|o| resolve(document, o)).is_some_and(|bm| match bm {
            Object::Name(name) => name == b"Multiply",
            Object::Array(items) => items.first().and_then(|o| o.as_name().ok()) == Some(b"Multiply".as_slice()),
            _ => false,
        }),
        _ => false,
    })
}

/// The field dictionaries from a widget up to its root field.
fn field_chain<'a>(document: &'a Document, dict: &'a Dictionary) -> Vec<&'a Dictionary> {
    let mut chain = vec![dict];
    let mut current = dict;
    for _ in 0..32 {
        let Some(parent) = current.get(b"Parent").ok().and_then(|o| o.as_reference().ok()) else { break };
        let Ok(parent) = document.get_dictionary(parent) else { break };
        chain.push(parent);
        current = parent;
    }
    chain
}

fn signature_state(document: &Document, dict: &Dictionary) -> Option<SignatureState> {
    if name_of(dict, b"Subtype").as_deref() != Some("Widget") {
        return None;
    }
    let chain = field_chain(document, dict);
    let field_type = chain.iter().find_map(|d| name_of(d, b"FT"))?;
    if field_type != "Sig" {
        return None;
    }
    let mut parts: Vec<String> = chain.iter().rev().filter_map(|d| string_of(document, d, b"T")).collect();
    parts.retain(|p| !p.is_empty());
    let signed = chain.iter().find_map(|d| d.get(b"V").ok()).is_some_and(|v| matches!(resolve(document, v), Object::Dictionary(_)));
    Some(SignatureState { field: parts.join("."), signed })
}

fn is_wellfriend(document: &Document, dict: &Dictionary) -> bool {
    string_of(document, dict, b"NM").is_some_and(|name| name.starts_with(NAME_PREFIX))
}

fn quads_of(document: &Document, dict: &Dictionary) -> Vec<[f64; 8]> {
    let values = dict.get(b"QuadPoints").map(|q| numbers(document, q)).unwrap_or_default();
    values.as_chunks::<8>().0.to_vec()
}

fn ink_of(document: &Document, dict: &Dictionary) -> Vec<Vec<[f64; 2]>> {
    match dict.get(b"InkList").ok().map(|o| resolve(document, o)) {
        Some(Object::Array(strokes)) => strokes
            .iter()
            .map(|stroke| numbers(document, stroke).as_chunks::<2>().0.to_vec())
            .collect(),
        _ => Vec::new(),
    }
}

fn border_width(document: &Document, dict: &Dictionary) -> Option<f64> {
    if let Some(Object::Dictionary(bs)) = dict.get(b"BS").ok().map(|o| resolve(document, o)) {
        if let Some(w) = bs.get(b"W").ok().and_then(|o| number(resolve(document, o))) {
            return Some(w);
        }
    }
    let border = dict.get(b"Border").map(|b| numbers(document, b)).unwrap_or_default();
    border.get(2).copied()
}

fn kind_name(document: &Document, dict: &Dictionary) -> &'static str {
    match name_of(dict, b"Subtype").as_deref() {
        Some("Highlight") => "highlight",
        Some("Underline") => "underline",
        Some("StrikeOut") => "strikeout",
        Some("Text") => "note",
        Some("Ink") if highlighter(document, dict) => "highlightInk",
        Some("Ink") => "ink",
        Some("Stamp") => "stamp",
        Some("Link") => "link",
        Some("Widget") if signature_state(document, dict).is_some() => "signature",
        Some("Widget") => "widget",
        _ => "other",
    }
}

/// A highlighter stroke: the editor's own are marked; another producer's
/// ink that composites in Multiply is one too.
fn highlighter(document: &Document, dict: &Dictionary) -> bool {
    if dict.get(HIGHLIGHT_INK_MARK).ok().and_then(|o| o.as_name().ok()) == Some(b"HighlightInk".as_slice()) {
        return true;
    }
    !is_wellfriend(document, dict) && multiplies(document, dict)
}

fn info(document: &Document, reference: Option<ObjectId>, dict: &Dictionary) -> AnnotationInfo {
    let subtype = name_of(dict, b"Subtype").unwrap_or_default();
    let kind = kind_name(document, dict);
    let r = rect_of(document, dict);
    let quads = quads_of(document, dict);
    let ink = ink_of(document, dict);
    let opacity = dict.get(b"CA").ok().and_then(|o| number(resolve(document, o))).map_or(1.0, |v| v.clamp(0.0, 1.0));
    let blend = if subtype == "Highlight" || multiplies(document, dict) { "multiply" } else { "normal" };
    let line_width = border_width(document, dict).or(match kind {
        "ink" | "highlightInk" => Some(1.0),
        _ => None,
    });
    let signature = signature_state(document, dict);
    AnnotationInfo {
        reference: reference.map(PdfObjectId::from),
        kind,
        rect: Rect { x: r[0], y: r[1], width: r[2] - r[0], height: r[3] - r[1] },
        color: colour_of(document, dict).map(|[r, g, b]| Paint::rgb(r, g, b)),
        opacity,
        blend,
        line_width,
        quads: (!quads.is_empty()).then_some(quads),
        ink: (subtype == "Ink").then_some(ink),
        contents: string_of(document, dict, b"Contents"),
        author: string_of(document, dict, b"T").filter(|_| subtype != "Widget"),
        name: string_of(document, dict, b"NM"),
        wellfriend: is_wellfriend(document, dict),
        locked: signature.as_ref().is_some_and(|s| s.signed),
        signature,
        subtype,
    }
}

/// Every annotation of a page except pop-up windows (they belong to the
/// annotation they open), in `/Annots` order.
pub fn page_annotations(input: &[u8], page: u32) -> Result<PageAnnotations, EditorError> {
    let document = load(input)?;
    let page_object = page_id(&document, page)?;
    let mut annotations = Vec::new();
    for entry in annots_of(&document, page_object) {
        let (reference, dict) = match &entry {
            Object::Reference(id) => match document.get_dictionary(*id) {
                Ok(dict) => (Some(*id), dict),
                Err(_) => continue,
            },
            Object::Dictionary(dict) => (None, dict),
            _ => continue,
        };
        if name_of(dict, b"Subtype").as_deref() == Some("Popup") {
            continue;
        }
        annotations.push(info(&document, reference, dict));
    }
    Ok(PageAnnotations { page, annotations })
}

// ---- editing ----

/// The stamp label written into an editor stamp's appearance.
fn stamp_label(document: &Document, dict: &Dictionary) -> Option<String> {
    let (_, stream) = normal_appearance(document, dict)?;
    let content = stream.decompressed_content().unwrap_or_else(|_| stream.content.clone());
    let text = String::from_utf8_lossy(&content);
    let start = text.find("Td (")? + 4;
    let end = text.rfind(") Tj")?;
    let raw = text.get(start..end)?;
    let mut label = String::new();
    let mut escaped = false;
    for c in raw.chars() {
        if escaped || c != '\\' {
            label.push(c);
            escaped = false;
        } else {
            escaped = true;
        }
    }
    Some(label)
}

/// The annotation as markup the editor can draw again: text markup and ink
/// of any producer, the editor's own notes and stamps.
fn read_markup(document: &Document, dict: &Dictionary) -> Option<Markup> {
    let subtype = name_of(dict, b"Subtype")?;
    let kind = match subtype.as_str() {
        "Highlight" => AnnotationKind::Highlight,
        "Underline" => AnnotationKind::Underline,
        "StrikeOut" => AnnotationKind::Strikeout,
        "Ink" if highlighter(document, dict) => AnnotationKind::HighlightInk,
        "Ink" => AnnotationKind::Ink,
        "Text" if is_wellfriend(document, dict) => AnnotationKind::Note,
        "Stamp" if is_wellfriend(document, dict) => AnnotationKind::Stamp,
        _ => return None,
    };
    let quads = quads_of(document, dict);
    if is_text_markup(kind) && quads.is_empty() {
        return None;
    }
    let default_rgb = if kind == AnnotationKind::Highlight || kind == AnnotationKind::HighlightInk { [1.0, 1.0, 0.0] } else { [0.0; 3] };
    let width = border_width(document, dict);
    Some(Markup {
        kind,
        rect: rect_of(document, dict),
        quads,
        ink: ink_of(document, dict),
        style: Style {
            rgb: colour_of(document, dict).unwrap_or(default_rgb),
            opacity: dict.get(b"CA").ok().and_then(|o| number(resolve(document, o))).map_or(1.0, |v| v.clamp(0.0, 1.0)),
            width: match kind {
                k if is_ink(k) => Some(width.unwrap_or(1.0)),
                AnnotationKind::Underline | AnnotationKind::Strikeout => width.filter(|w| *w > 0.0),
                _ => None,
            },
            blend: if kind == AnnotationKind::Highlight || multiplies(document, dict) { Blend::Multiply } else { Blend::Normal },
        },
        label: (kind == AnnotationKind::Stamp).then(|| stamp_label(document, dict).unwrap_or_else(|| "APPROVED".into())),
    })
}

/// References to `id` across the document (to know whether an appearance
/// stream is the annotation's own).
fn references_to(document: &Document, id: ObjectId) -> usize {
    fn count(object: &Object, id: ObjectId, total: &mut usize) {
        match object {
            Object::Reference(r) if *r == id => *total += 1,
            Object::Array(items) => items.iter().for_each(|o| count(o, id, total)),
            Object::Dictionary(dict) => dict.iter().for_each(|(_, o)| count(o, id, total)),
            Object::Stream(stream) => stream.dict.iter().for_each(|(_, o)| count(o, id, total)),
            _ => {}
        }
    }
    let mut total = 0;
    for object in document.objects.values() {
        count(object, id, &mut total);
    }
    for (_, object) in document.trailer.iter() {
        count(object, id, &mut total);
    }
    total
}

/// Store a regenerated appearance: in place of the annotation's own normal
/// appearance stream, else as a new object. Rollover and down appearances
/// would show the old geometry and are dropped.
fn store_appearance(document: &mut Document, annotation: ObjectId, stream: Stream) -> Result<(), EditorError> {
    let own = {
        let dict = document.get_dictionary(annotation).map_err(|_| stale())?;
        match dict.get(b"AP").ok().map(|o| resolve(document, o)) {
            Some(Object::Dictionary(ap)) => ap.get(b"N").ok().and_then(|o| o.as_reference().ok()).filter(|id| {
                document.get_object(*id).is_ok_and(|o| o.as_stream().is_ok()) && references_to(document, *id) == 1
            }),
            _ => None,
        }
    };
    let target = match own {
        Some(id) => {
            document.objects.insert(id, Object::Stream(stream));
            id
        }
        None => document.add_object(stream),
    };
    let dict = document.get_object_mut(annotation).and_then(Object::as_dict_mut).map_err(|_| stale())?;
    dict.set("AP", dictionary! { "N" => Object::Reference(target) });
    dict.remove(b"AS");
    Ok(())
}

/// Map every coordinate pair of the annotation's geometry entries.
fn map_points(dict: &mut Dictionary, f: &dyn Fn([f64; 2]) -> [f64; 2]) {
    fn pairs(object: &mut Object, f: &dyn Fn([f64; 2]) -> [f64; 2]) {
        let Object::Array(items) = object else { return };
        if items.iter().all(|o| number(o).is_some()) {
            for chunk in items.chunks_mut(2) {
                if let [x, y] = chunk {
                    if let (Some(a), Some(b)) = (number(x), number(y)) {
                        let [nx, ny] = f([a, b]);
                        *x = real(nx);
                        *y = real(ny);
                    }
                }
            }
        } else {
            for item in items.iter_mut() {
                pairs(item, f);
            }
        }
    }
    for key in [b"Rect".as_slice(), b"QuadPoints", b"InkList", b"Vertices", b"L", b"CL", b"Path"] {
        if let Ok(value) = dict.get_mut(key) {
            pairs(value, f);
        }
    }
    // A rectangle keeps its corners ordered after a mirror-free map.
    if let Ok(Object::Array(items)) = dict.get_mut(b"Rect") {
        let values: Vec<f64> = items.iter().filter_map(number).collect();
        if values.len() == 4 {
            *items = [values[0].min(values[2]), values[1].min(values[3]), values[0].max(values[2]), values[1].max(values[3])]
                .iter()
                .map(|v| real(*v))
                .collect();
        }
    }
}

/// Remove an annotation: from the page's `/Annots`, its field's `/Kids` or
/// the form's `/Fields` (a widget), with its pop-up and the appearance
/// streams only it uses.
fn delete(document: &mut Document, page_object: ObjectId, annotation: ObjectId) -> Result<(), EditorError> {
    let dict = document.get_dictionary(annotation).map_err(|_| stale())?.clone();
    let popup = dict.get(b"Popup").ok().and_then(|o| o.as_reference().ok());
    let mut annots = annots_of(document, page_object);
    annots.retain(|o| o.as_reference().ok() != Some(annotation) && popup.is_none_or(|p| o.as_reference().ok() != Some(p)));
    set_annots(document, page_object, annots)?;
    if name_of(&dict, b"Subtype").as_deref() == Some("Widget") {
        let holder = match dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok()) {
            Some(parent) => Some((parent, b"Kids".as_slice())),
            None => document
                .catalog()
                .ok()
                .and_then(|c| c.get(b"AcroForm").ok().cloned())
                .and_then(|o| o.as_reference().ok())
                .map(|form| (form, b"Fields".as_slice())),
        };
        if let Some((holder, key)) = holder {
            let list = document.get_dictionary(holder).ok().and_then(|d| d.get(key).ok().cloned());
            let (list_id, mut items) = match list {
                Some(Object::Reference(id)) => (Some(id), document.get_object(id).ok().and_then(|o| o.as_array().ok().cloned()).unwrap_or_default()),
                Some(Object::Array(items)) => (None, items),
                _ => (None, Vec::new()),
            };
            items.retain(|o| o.as_reference().ok() != Some(annotation));
            match list_id {
                Some(id) => {
                    document.objects.insert(id, Object::Array(items));
                }
                None => {
                    if let Ok(holder) = document.get_object_mut(holder).and_then(Object::as_dict_mut) {
                        holder.set(key.to_vec(), Object::Array(items));
                    }
                }
            }
        }
    }
    // Appearance streams referenced from this annotation only.
    let mut owned = BTreeSet::new();
    if let Some(Object::Dictionary(ap)) = dict.get(b"AP").ok().map(|o| resolve(document, o)) {
        for (_, entry) in ap.iter() {
            match entry {
                Object::Reference(id) => {
                    owned.insert(*id);
                }
                Object::Dictionary(states) => {
                    owned.extend(states.iter().filter_map(|(_, o)| o.as_reference().ok()));
                }
                _ => {}
            }
        }
        if let Ok(id) = dict.get(b"AP").and_then(Object::as_reference) {
            owned.insert(id);
        }
    }
    document.objects.remove(&annotation);
    if let Some(popup) = popup {
        document.objects.remove(&popup);
    }
    for id in owned {
        if references_to(document, id) == 0 {
            document.objects.remove(&id);
        }
    }
    Ok(())
}

/// An edited document, the annotation (`None` when deleted) and the region
/// that changed.
pub type Edited = (Vec<u8>, Option<ObjectId>, [f64; 4]);

/// Apply `edit` to the annotation `reference` of `page`. Returns the new
/// bytes, the annotation (`None` when it was deleted) and the region that
/// changed.
pub fn edit_annotation(
    input: &[u8],
    page: u32,
    reference: PdfObjectId,
    edit: &AnnotationEdit,
    allow_signature_invalidation: bool,
    notes: &mut Vec<String>,
) -> Result<Edited, EditorError> {
    let mut document = load(input)?;
    let page_object = page_id(&document, page)?;
    let id: ObjectId = reference.into();
    if !annots_of(&document, page_object).iter().any(|o| o.as_reference().ok() == Some(id)) {
        return Err(stale());
    }
    let dict = document.get_dictionary(id).map_err(|_| stale())?.clone();
    if signature_state(&document, &dict).is_some_and(|s| s.signed) && !allow_signature_invalidation {
        return Err(EditorError::new(
            "EDITOR_SIGNATURE_CONFIRMATION_REQUIRED",
            "this signature field is signed; confirm that the edit invalidates the signature",
        ));
    }
    let before = rect_of(&document, &dict);
    let markup = read_markup(&document, &dict);
    let mut kept = Some(id);
    match edit {
        AnnotationEdit::Move { dx, dy } => {
            let (dx, dy) = (*dx, *dy);
            let popup = dict.get(b"Popup").ok().and_then(|o| o.as_reference().ok());
            for target in std::iter::once(id).chain(popup) {
                if let Ok(d) = document.get_object_mut(target).and_then(Object::as_dict_mut) {
                    map_points(d, &|[x, y]| [x + dx, y + dy]);
                }
            }
        }
        AnnotationEdit::Resize { rect } => {
            let to = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
            let (sw, sh) = ((before[2] - before[0]).max(1e-6), (before[3] - before[1]).max(1e-6));
            let (kx, ky) = ((to[2] - to[0]) / sw, (to[3] - to[1]) / sh);
            let map = move |[x, y]: [f64; 2]| [to[0] + (x - before[0]) * kx, to[1] + (y - before[1]) * ky];
            match markup {
                Some(mut markup) => {
                    // The drawn geometry fills the new box (ink keeps its
                    // stroke's half width inside it).
                    let pad = if is_ink(markup.kind) { markup.ink_width() / 2.0 + 1.0 } else { 0.0 };
                    let inner = bounds_of(
                        markup.ink.iter().flatten().copied().chain(markup.quads.iter().flat_map(|q| [[q[0], q[1]], [q[2], q[3]], [q[4], q[5]], [q[6], q[7]]])),
                    )
                    .unwrap_or(before);
                    let target = if to[2] - to[0] > 2.0 * pad && to[3] - to[1] > 2.0 * pad {
                        [to[0] + pad, to[1] + pad, to[2] - pad, to[3] - pad]
                    } else {
                        to
                    };
                    let scale = |a: f64, b: f64, c: f64, d: f64| if (b - a).abs() < 1e-6 { 1.0 } else { (d - c) / (b - a) };
                    let (kx, ky) = (scale(inner[0], inner[2], target[0], target[2]), scale(inner[1], inner[3], target[1], target[3]));
                    let map = move |[x, y]: [f64; 2]| [target[0] + (x - inner[0]) * kx, target[1] + (y - inner[1]) * ky];
                    markup.quads = markup.quads.iter().map(|q| {
                        let mut out = *q;
                        for i in 0..4 {
                            let [x, y] = map([q[2 * i], q[2 * i + 1]]);
                            out[2 * i] = x;
                            out[2 * i + 1] = y;
                        }
                        out
                    }).collect();
                    markup.ink = markup.ink.iter().map(|s| s.iter().map(|p| map(*p)).collect()).collect();
                    markup.rect = to;
                    redraw(&mut document, id, &markup)?;
                }
                None => {
                    // The viewer fits the appearance's box to the new /Rect.
                    let d = document.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|_| stale())?;
                    map_points(d, &map);
                    d.set("Rect", to.iter().map(|v| real(*v)).collect::<Vec<_>>());
                }
            }
        }
        AnnotationEdit::Style { color, opacity, line_width } => match markup {
            Some(mut markup) => {
                if let Some(color) = color {
                    markup.style.rgb = color.approximate_rgb();
                }
                if let Some(opacity) = opacity {
                    markup.style.opacity = *opacity;
                }
                if let Some(width) = line_width {
                    if markup.kind != AnnotationKind::Highlight {
                        markup.style.width = Some(*width);
                    }
                }
                redraw(&mut document, id, &markup)?;
            }
            None => {
                let d = document.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|_| stale())?;
                if let Some(color) = color {
                    d.set("C", color.approximate_rgb().iter().map(|v| real(*v)).collect::<Vec<_>>());
                }
                if let Some(opacity) = opacity {
                    if *opacity < 1.0 {
                        d.set("CA", real(*opacity));
                    } else {
                        d.remove(b"CA");
                    }
                }
                if let Some(width) = line_width {
                    d.set("BS", dictionary! { "W" => real(*width) });
                }
                notes.push("This annotation keeps its own appearance; viewers that redraw it show the new style.".into());
            }
        },
        AnnotationEdit::Contents { text } => {
            let d = document.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|_| stale())?;
            if text.is_empty() {
                d.remove(b"Contents");
            } else {
                d.set("Contents", pdf_string(text));
            }
        }
        AnnotationEdit::Delete => {
            delete(&mut document, page_object, id)?;
            kept = None;
        }
        AnnotationEdit::Erase { path, radius } => {
            let Some(mut markup) = markup.filter(|m| is_ink(m.kind) || is_text_markup(m.kind)) else {
                return Err(refused("only ink, highlighter strokes and text highlights, underlines and strike-outs can be erased"));
            };
            let empty = if is_ink(markup.kind) {
                // The painted stroke reaches half its width past the path.
                markup.ink = erase_strokes(&markup.ink, path, *radius + markup.ink_width() / 2.0);
                markup.ink.is_empty()
            } else {
                markup.quads = erase_quads(&markup.quads, path, *radius);
                markup.quads.is_empty()
            };
            if empty {
                delete(&mut document, page_object, id)?;
                kept = None;
            } else {
                redraw(&mut document, id, &markup)?;
            }
        }
    }
    let after = match kept {
        Some(id) => document.get_dictionary(id).map(|d| rect_of(&document, d)).unwrap_or(before),
        None => before,
    };
    Ok((save(&mut document)?, kept, union(before, after)))
}

fn redraw(document: &mut Document, id: ObjectId, markup: &Markup) -> Result<(), EditorError> {
    let stream = {
        let d = document.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|_| stale())?;
        markup.write(d)
    };
    store_appearance(document, id, stream)
}

// ---- erasing ----

type P = [f64; 2];

fn sub(a: P, b: P) -> P {
    [a[0] - b[0], a[1] - b[1]]
}
fn dot(a: P, b: P) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}
fn lerp(a: P, b: P, t: f64) -> P {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

/// `t` in `[0, 1]` where `a + t (b - a)` lies within `r` of `c`.
fn disc_interval(a: P, b: P, c: P, r: f64) -> Option<(f64, f64)> {
    let d = sub(b, a);
    let f = sub(a, c);
    let qa = dot(d, d);
    let qb = 2.0 * dot(f, d);
    let qc = dot(f, f) - r * r;
    if qa < 1e-18 {
        return (qc <= 0.0).then_some((0.0, 1.0));
    }
    let disc = qb * qb - 4.0 * qa * qc;
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let (t0, t1) = ((-qb - root) / (2.0 * qa), (-qb + root) / (2.0 * qa));
    let (t0, t1) = (t0.max(0.0), t1.min(1.0));
    (t0 <= t1).then_some((t0, t1))
}

/// `t` in `[0, 1]` where `a + t (b - a)` lies within `r` of the segment
/// `c`–`d` (a capsule: two discs and the band between them).
fn capsule_interval(a: P, b: P, c: P, d: P, r: f64) -> Option<(f64, f64)> {
    let mut out: Option<(f64, f64)> = None;
    let mut add = |i: Option<(f64, f64)>| {
        if let Some((s, e)) = i {
            out = Some(match out {
                None => (s, e),
                Some((os, oe)) => (os.min(s), oe.max(e)),
            });
        }
    };
    add(disc_interval(a, b, c, r));
    add(disc_interval(a, b, d, r));
    let axis = sub(d, c);
    let length = dot(axis, axis).sqrt();
    if length > 1e-9 {
        let u = [axis[0] / length, axis[1] / length];
        let n = [-u[1], u[0]];
        let dir = sub(b, a);
        let rel = sub(a, c);
        // Liang–Barsky on 0 <= s(t) <= length, -r <= q(t) <= r.
        let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
        let mut feasible = true;
        for (p0, dp, lo, hi) in [(dot(rel, u), dot(dir, u), 0.0, length), (dot(rel, n), dot(dir, n), -r, r)] {
            if dp.abs() < 1e-12 {
                if p0 < lo || p0 > hi {
                    feasible = false;
                }
            } else {
                let (ta, tb) = ((lo - p0) / dp, (hi - p0) / dp);
                t0 = t0.max(ta.min(tb));
                t1 = t1.min(ta.max(tb));
            }
        }
        if feasible && t0 <= t1 {
            add(Some((t0, t1)));
        }
    }
    out
}

fn eraser_segments(path: &[P]) -> Vec<(P, P)> {
    if path.len() == 1 {
        return vec![(path[0], path[0])];
    }
    path.windows(2).map(|w| (w[0], w[1])).collect()
}

/// Merge intervals and return the complement within `[0, 1]`.
fn kept_intervals(mut removed: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    removed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut kept = Vec::new();
    let mut at = 0.0;
    for (s, e) in removed {
        if s > at {
            kept.push((at, s));
        }
        at = f64::max(at, e);
    }
    if at < 1.0 {
        kept.push((at, 1.0));
    }
    kept
}

/// Ink strokes without the parts within `r` of the eraser path; strokes are
/// split where the eraser crosses them.
pub fn erase_strokes(strokes: &[Vec<P>], path: &[P], r: f64) -> Vec<Vec<P>> {
    const EPS: f64 = 1e-6;
    let segments = eraser_segments(path);
    let boxes: Vec<[f64; 4]> = segments
        .iter()
        .map(|(c, d)| [c[0].min(d[0]) - r, c[1].min(d[1]) - r, c[0].max(d[0]) + r, c[1].max(d[1]) + r])
        .collect();
    let mut out: Vec<Vec<P>> = Vec::new();
    let flush = |current: &mut Vec<P>, out: &mut Vec<Vec<P>>| {
        let length: f64 = current.windows(2).map(|w| dot(sub(w[1], w[0]), sub(w[1], w[0])).sqrt()).sum();
        if current.len() >= 2 && length > 0.05 {
            out.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };
    for stroke in strokes {
        if stroke.len() == 1 {
            let p = stroke[0];
            let touched = segments.iter().any(|(c, d)| capsule_interval(p, p, *c, *d, r).is_some());
            if !touched {
                out.push(stroke.clone());
            }
            continue;
        }
        let mut current: Vec<P> = Vec::new();
        for w in stroke.windows(2) {
            let (a, b) = (w[0], w[1]);
            let seg = [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])];
            let removed: Vec<(f64, f64)> = segments
                .iter()
                .zip(&boxes)
                .filter(|(_, bx)| bx[0] <= seg[2] && bx[2] >= seg[0] && bx[1] <= seg[3] && bx[3] >= seg[1])
                .filter_map(|((c, d), _)| capsule_interval(a, b, *c, *d, r))
                .collect();
            let kept = kept_intervals(removed);
            if kept.is_empty() {
                flush(&mut current, &mut out);
                continue;
            }
            for (s, e) in kept {
                if s > EPS || current.is_empty() {
                    flush(&mut current, &mut out);
                    current.push(lerp(a, b, s));
                }
                current.push(lerp(a, b, e));
                if e < 1.0 - EPS {
                    flush(&mut current, &mut out);
                }
            }
        }
        flush(&mut current, &mut out);
    }
    out
}

/// Text markup quads without the horizontal span the eraser covers (within
/// `r` of its path, along each quad's baseline); quads are split.
pub fn erase_quads(quads: &[[f64; 8]], path: &[P], r: f64) -> Vec<[f64; 8]> {
    // Dense samples of the eraser path: discs at most r/4 apart.
    let step = (r / 4.0).clamp(0.05, 2.0);
    let mut samples: Vec<P> = Vec::new();
    for (c, d) in eraser_segments(path) {
        let length = dot(sub(d, c), sub(d, c)).sqrt();
        let n = ((length / step).ceil() as usize).clamp(1, 20_000);
        for i in 0..=n {
            samples.push(lerp(c, d, i as f64 / n as f64));
        }
        if samples.len() > 400_000 {
            break;
        }
    }
    let mut out = Vec::new();
    for q in quads {
        let (ul, ur, ll, lr) = ([q[0], q[1]], [q[2], q[3]], [q[4], q[5]], [q[6], q[7]]);
        let base = sub(lr, ll);
        let width = dot(base, base).sqrt();
        if width < 1e-9 {
            continue;
        }
        let u = [base[0] / width, base[1] / width];
        let n = [-u[1], u[0]];
        let rise = sub(ul, ll);
        let height = dot(rise, n).abs().max(1e-9);
        let skew = dot(rise, u);
        let _ = ur;
        // Heights measured towards the quad's top side.
        let sign = if dot(rise, n) < 0.0 { -1.0 } else { 1.0 };
        let mut covered: Vec<(f64, f64)> = Vec::new();
        for p in &samples {
            let rel = sub(*p, ll);
            let (x, y) = (dot(rel, u), dot(rel, n) * sign);
            let dy = if y < 0.0 { -y } else if y > height { y - height } else { 0.0 };
            if dy > r {
                continue;
            }
            let half = (r * r - dy * dy).max(0.0).sqrt();
            // The quad's sides lean with its skew: measure at the sample's height.
            let shift = skew * (y.clamp(0.0, height) / height);
            let (s, e) = ((x - shift - half) / width, (x - shift + half) / width);
            if e >= 0.0 && s <= 1.0 {
                covered.push((s.max(0.0), e.min(1.0)));
            }
        }
        for (s, e) in kept_intervals(covered) {
            if (e - s) * width < 0.5 {
                continue;
            }
            let (a, b) = (lerp(ll, lr, s), lerp(ll, lr, e));
            out.push([a[0] + rise[0], a[1] + rise[1], b[0] + rise[0], b[1] + rise[1], a[0], a[1], b[0], b[1]]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_eraser_crossing_a_stroke_splits_it_with_a_gap() {
        let stroke = vec![[0.0, 0.0], [100.0, 0.0]];
        let out = erase_strokes(&[stroke], &[[50.0, -20.0], [50.0, 20.0]], 5.0);
        assert_eq!(out.len(), 2);
        assert!((out[0][1][0] - 45.0).abs() < 1e-6, "{out:?}");
        assert!((out[1][0][0] - 55.0).abs() < 1e-6, "{out:?}");
        assert_eq!(out[1].last().unwrap(), &[100.0, 0.0]);
    }

    #[test]
    fn a_point_eraser_cuts_a_round_hole_and_far_strokes_stay() {
        let strokes = vec![vec![[0.0, 0.0], [10.0, 0.0], [20.0, 0.0]], vec![[0.0, 50.0], [20.0, 50.0]]];
        let out = erase_strokes(&strokes, &[[10.0, 3.0]], 5.0);
        // sqrt(25 - 9) = 4: the cut is [6, 14].
        assert_eq!(out.len(), 3);
        assert!((out[0].last().unwrap()[0] - 6.0).abs() < 1e-6);
        assert!((out[1][0][0] - 14.0).abs() < 1e-6);
        assert_eq!(out[2], strokes[1]);
    }

    #[test]
    fn erasing_everything_leaves_nothing() {
        let out = erase_strokes(&[vec![[0.0, 0.0], [10.0, 0.0]]], &[[-5.0, 0.0], [15.0, 0.0]], 3.0);
        assert!(out.is_empty());
    }

    #[test]
    fn an_eraser_splits_a_highlight_quad_horizontally() {
        let quad = quad_of([0.0, 0.0, 100.0, 10.0]);
        let out = erase_quads(&[quad], &[[50.0, 5.0], [50.0, 6.0]], 4.0);
        assert_eq!(out.len(), 2);
        let first = out[0];
        assert!((first[6] - 46.0).abs() < 0.2, "{out:?}");
        assert!((out[1][4] - 54.0).abs() < 0.2, "{out:?}");
        assert_eq!((first[1], first[5]), (10.0, 0.0), "the quad keeps its height");
        // An eraser above the line leaves the quad alone.
        assert_eq!(erase_quads(&[quad], &[[50.0, 30.0]], 4.0), vec![quad]);
    }
}

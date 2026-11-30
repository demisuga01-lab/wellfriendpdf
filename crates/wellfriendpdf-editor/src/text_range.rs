//! `restyleTextRange`: style only the characters `[start, end)` of a page's
//! layout text (the range may span lines and paragraphs), leaving every
//! glyph outside the range exactly where it was.
//!
//! The glyphs of the range are found in the page's text-showing operators
//! (by position and text) and each run of them is rewritten in place inside
//! its own text object, so it keeps its text matrix, rotation, rise and
//! rendering mode:
//!
//! - a colour change sets the colour before the run and restores the colour
//!   in force after it; the glyphs themselves are untouched;
//! - a font, bold or italic change sets the run in the library face
//!   (embedded as a subset) at the same pen position, a size change alone
//!   shows the same glyphs at the new size; then the pen moves to where the
//!   original run ended, so the text after it does not move. A run
//!   that comes out wider than the original, with text after it on the line,
//!   is condensed horizontally to the original width rather than drawn over
//!   its neighbour.
//!
//! Underline is a thin line under each line's part of the range, in the
//! text colour, drawn after the page content. Text inside a placed form is
//! restyled in the form's own content.

use std::collections::{BTreeMap, HashMap};

use lopdf::content::Operation;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use wellfriendpdf_engine::PageTextLayout;

use crate::apply::OperationReport;
use crate::content_objects::{add_resource, fresh_name, own_resources, set_resources, set_stream_content};
use crate::error::EditorError;
use crate::fonts::{page_fonts, page_resources, FontSource};
use crate::ops::{Paint, Rgb};
use crate::text_fonts::{self, FontInfo};
use crate::overlay;

pub struct RangeStyle<'a> {
    pub page: u32,
    pub start: usize,
    pub end: usize,
    pub expected: &'a str,
    pub font: Option<&'a str>,
    pub size: Option<f64>,
    pub color: Option<Rgb>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: bool,
}

impl RangeStyle<'_> {
    /// A typeface change sets the range in a library face; a size change
    /// alone keeps the text's own font.
    fn changes_face(&self) -> bool {
        self.font.is_some() || self.bold.is_some() || self.italic.is_some()
    }
}

fn unlocated() -> EditorError {
    EditorError::new(
        "EDITOR_TEXT_NOT_EDITABLE",
        "part of the selected text could not be located in the page content to restyle it",
    )
}

type M = [f64; 6];
const IDENTITY: M = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn mul(a: M, b: M) -> M {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn translate(x: f64, y: f64) -> M {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

fn point(m: M, x: f64, y: f64) -> [f64; 2] {
    [x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5]]
}

fn number(object: &Object) -> Option<f64> {
    match object {
        Object::Integer(v) => Some(*v as f64),
        Object::Real(v) => Some(f64::from(*v)),
        _ => None,
    }
}

fn real(value: f64) -> Object {
    let rounded = (value * 1e5).round() / 1e5;
    if rounded.fract() == 0.0 && rounded.abs() < 1e9 {
        Object::Integer(rounded as i64)
    } else {
        Object::Real(rounded as f32)
    }
}

fn op(operator: &str, operands: Vec<Object>) -> Operation {
    Operation::new(operator, operands)
}

/// The text state of a glyph run.
#[derive(Debug, Clone)]
struct TextState {
    font: Option<Vec<u8>>,
    size: f64,
    tc: f64,
    tw: f64,
    tz: f64,
    tl: f64,
    ts: f64,
}

impl Default for TextState {
    fn default() -> Self {
        Self { font: None, size: 0.0, tc: 0.0, tw: 0.0, tz: 100.0, tl: 0.0, ts: 0.0 }
    }
}

#[derive(Debug, Clone)]
struct Graphics {
    ctm: M,
    text: TextState,
    /// Operators that re-establish the fill and stroke colours.
    fill: Vec<Operation>,
    stroke: Vec<Operation>,
    fill_rgb: [f64; 3],
}

/// One glyph a text-showing operator draws.
#[derive(Debug, Clone)]
struct ContentGlyph {
    op: usize,
    /// Index in the `TJ` array (0 for the other operators).
    item: usize,
    /// Index of the code in its string.
    code: usize,
    text: Option<String>,
    /// Pen position on the baseline, with and without the rise.
    origin: [f64; 2],
    risen: [f64; 2],
    fill_rgb: [f64; 3],
}

/// The state at a text-showing operator, for rewriting it.
#[derive(Debug, Clone)]
struct ShowState {
    text: TextState,
    fill: Vec<Operation>,
    stroke: Vec<Operation>,
    /// The user-space length of one text-space unit (vertically).
    user_scale: f64,
}

struct Reading {
    glyphs: Vec<ContentGlyph>,
    shows: HashMap<usize, ShowState>,
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    match object {
        Object::Reference(id) => document.get_object(*id).unwrap_or(object),
        other => other,
    }
}

fn colour_of(operation: &Operation) -> Option<[f64; 3]> {
    let values: Vec<f64> = operation.operands.iter().filter_map(number).collect();
    match (operation.operator.as_str(), values.len()) {
        ("g", 1) => Some([values[0]; 3]),
        ("rg", 3) => Some([values[0], values[1], values[2]]),
        ("k", 4) => Some([
            (1.0 - values[0]) * (1.0 - values[3]),
            (1.0 - values[1]) * (1.0 - values[3]),
            (1.0 - values[2]) * (1.0 - values[3]),
        ]),
        ("sc" | "scn", 1) => Some([values[0]; 3]),
        ("sc" | "scn", 3) => Some([values[0], values[1], values[2]]),
        _ => None,
    }
}

/// Walk the page's operators and list every glyph shown at page level.
fn read(document: &Document, resources: &Dictionary, operations: &[Operation]) -> Reading {
    let fonts_dict = resources.get(b"Font").ok().map(|o| resolve(document, o)).and_then(|o| o.as_dict().ok()).cloned().unwrap_or_default();
    let mut cache: HashMap<Vec<u8>, Option<FontInfo>> = HashMap::new();
    let mut font = |name: &[u8]| -> Option<FontInfo> {
        cache
            .entry(name.to_vec())
            .or_insert_with(|| {
                let entry = fonts_dict.get(name).ok()?;
                let dict = resolve(document, entry).as_dict().ok()?;
                Some(text_fonts::load(document, dict))
            })
            .clone()
    };
    let mut stack: Vec<Graphics> = Vec::new();
    let mut g = Graphics { ctm: IDENTITY, text: TextState::default(), fill: Vec::new(), stroke: Vec::new(), fill_rgb: [0.0; 3] };
    let (mut tm, mut tlm) = (IDENTITY, IDENTITY);
    let mut glyphs = Vec::new();
    let mut shows = HashMap::new();
    for (index, operation) in operations.iter().enumerate() {
        let operands = &operation.operands;
        let n = |i: usize| operands.get(i).and_then(number).unwrap_or(0.0);
        match operation.operator.as_str() {
            "q" => stack.push(g.clone()),
            "Q" => {
                if let Some(previous) = stack.pop() {
                    g = previous;
                }
            }
            "cm" if operands.len() == 6 => g.ctm = mul([n(0), n(1), n(2), n(3), n(4), n(5)], g.ctm),
            "BT" => {
                tm = IDENTITY;
                tlm = IDENTITY;
            }
            "Tm" if operands.len() == 6 => {
                tlm = [n(0), n(1), n(2), n(3), n(4), n(5)];
                tm = tlm;
            }
            "Td" => {
                tlm = mul(translate(n(0), n(1)), tlm);
                tm = tlm;
            }
            "TD" => {
                g.text.tl = -n(1);
                tlm = mul(translate(n(0), n(1)), tlm);
                tm = tlm;
            }
            "T*" => {
                tlm = mul(translate(0.0, -g.text.tl), tlm);
                tm = tlm;
            }
            "Tf" => {
                g.text.font = operands.first().and_then(|o| o.as_name().ok()).map(<[u8]>::to_vec);
                g.text.size = n(1);
            }
            "Tc" => g.text.tc = n(0),
            "Tw" => g.text.tw = n(0),
            "Tz" => g.text.tz = n(0),
            "TL" => g.text.tl = n(0),
            "Ts" => g.text.ts = n(0),
            "g" | "rg" | "k" => {
                g.fill = vec![operation.clone()];
                g.fill_rgb = colour_of(operation).unwrap_or(g.fill_rgb);
            }
            "cs" => {
                g.fill = vec![operation.clone()];
                g.fill_rgb = [0.0; 3];
            }
            "sc" | "scn" => {
                g.fill.retain(|o| o.operator == "cs");
                g.fill.push(operation.clone());
                g.fill_rgb = colour_of(operation).unwrap_or(g.fill_rgb);
            }
            "G" | "RG" | "K" | "CS" => g.stroke = vec![operation.clone()],
            "SC" | "SCN" => {
                g.stroke.retain(|o| o.operator == "CS");
                g.stroke.push(operation.clone());
            }
            "'" | "\"" | "Tj" | "TJ" => {
                if operation.operator == "\"" {
                    g.text.tw = n(0);
                    g.text.tc = n(1);
                }
                if operation.operator == "'" || operation.operator == "\"" {
                    tlm = mul(translate(0.0, -g.text.tl), tlm);
                    tm = tlm;
                }
                let Some(info) = g.text.font.as_deref().and_then(&mut font) else { continue };
                let th = g.text.tz / 100.0;
                let tfs = g.text.size;
                let items: Vec<Object> = match operation.operator.as_str() {
                    "TJ" => operands.first().and_then(|o| o.as_array().ok()).cloned().unwrap_or_default(),
                    "\"" => operands.get(2).cloned().into_iter().collect(),
                    _ => operands.first().cloned().into_iter().collect(),
                };
                let frame = mul(tm, g.ctm);
                let user_scale = (frame[2] * frame[2] + frame[3] * frame[3]).sqrt();
                shows.insert(
                    index,
                    ShowState { text: g.text.clone(), fill: g.fill.clone(), stroke: g.stroke.clone(), user_scale },
                );
                for (item, object) in items.iter().enumerate() {
                    match object {
                        Object::String(bytes, _) => {
                            for (code_index, code) in info.codes(bytes).into_iter().enumerate() {
                                let trm = mul(tm, g.ctm);
                                glyphs.push(ContentGlyph {
                                    op: index,
                                    item,
                                    code: code_index,
                                    text: info.unicode(code).map(str::to_owned),
                                    origin: point(trm, 0.0, 0.0),
                                    risen: point(trm, 0.0, g.text.ts),
                                    fill_rgb: g.fill_rgb,
                                });
                                let tx = (info.width(code) * tfs + g.text.tc + if info.word_space(code) { g.text.tw } else { 0.0 }) * th;
                                tm = mul(translate(tx, 0.0), tm);
                            }
                        }
                        other => {
                            if let Some(adjust) = number(other) {
                                tm = mul(translate(-adjust / 1000.0 * tfs * th, 0.0), tm);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Reading { glyphs, shows }
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Match the layout glyphs of `[start, end)` to content glyphs: by text and
/// pen position. Returns `(content glyph, layout glyph)` index pairs.
fn locate(layout: &PageTextLayout, reading: &Reading, start: usize, end: usize) -> Result<Vec<(usize, usize)>, EditorError> {
    // A grid of content glyph origins, 8 pt cells.
    let cell = |p: [f64; 2]| ((p[0] / 8.0).floor() as i64, (p[1] / 8.0).floor() as i64);
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (index, glyph) in reading.glyphs.iter().enumerate() {
        grid.entry(cell(glyph.origin)).or_default().push(index);
    }
    let mut used = vec![false; reading.glyphs.len()];
    let mut out = Vec::new();
    for (layout_index, glyph) in layout.glyphs.iter().enumerate().filter(|(_, g)| g.range[0] >= start && g.range[1] <= end) {
        let at = glyph.baseline[0];
        let tolerance = (glyph.font_size * 0.3).max(1.0);
        let (cx, cy) = cell(at);
        let reach = (tolerance / 8.0).ceil() as i64 + 1;
        let mut best: Option<(f64, usize)> = None;
        for dx in -reach..=reach {
            for dy in -reach..=reach {
                for &index in grid.get(&(cx + dx, cy + dy)).into_iter().flatten() {
                    if used[index] {
                        continue;
                    }
                    let candidate = &reading.glyphs[index];
                    if candidate.text.as_deref().is_some_and(|t| t != glyph.text) {
                        continue;
                    }
                    let d = distance(candidate.origin, at).min(distance(candidate.risen, at));
                    if d <= tolerance && best.is_none_or(|(b, _)| d < b) {
                        best = Some((d, index));
                    }
                }
            }
        }
        match best {
            Some((_, index)) => {
                used[index] = true;
                out.push((index, layout_index));
            }
            // A space the layout inferred from a gap has no glyph.
            None if glyph.text.trim().is_empty() => {}
            None => return Err(unlocated()),
        }
    }
    // Overprinted copies (fake bold: the same glyph drawn again a fraction
    // of a point away) are left out of the layout; they take the style too.
    let matched: Vec<(usize, usize)> = out.clone();
    for (index, layout_index) in matched {
        let glyph = &reading.glyphs[index];
        let size = layout.glyphs[layout_index].font_size;
        let reach = (size * 0.12).max(0.75);
        let (cx, cy) = cell(glyph.origin);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for &copy in grid.get(&(cx + dx, cy + dy)).into_iter().flatten() {
                    let candidate = &reading.glyphs[copy];
                    if used[copy] || candidate.text != glyph.text || distance(candidate.origin, glyph.origin) > reach {
                        continue;
                    }
                    used[copy] = true;
                    out.push((copy, layout_index));
                }
            }
        }
    }
    Ok(out)
}

fn strip_style(id: &str) -> &str {
    for suffix in ["-bold-italic", "-bold", "-italic", "-regular"] {
        if let Some(base) = id.strip_suffix(suffix) {
            return base;
        }
    }
    id
}

fn styled_id(id: &str, bold: bool, italic: bool) -> String {
    let style = match (bold, italic) {
        (false, false) => "regular",
        (true, false) => "bold",
        (false, true) => "italic",
        (true, true) => "bold-italic",
    };
    format!("{}-{style}", strip_style(id))
}

fn has_style(id: &str, style: &str) -> bool {
    id.ends_with(&format!("-{style}")) || id.ends_with("-bold-italic") && (style == "bold" || style == "italic")
}

/// The library face a show operator's selected runs are re-set in.
struct Face<'a> {
    resource: String,
    embedded: &'a text_fonts::EmbeddedFont,
}

/// Restyle `[start, end)` of `style.page`.
pub fn restyle_range(
    input: &[u8],
    style: &RangeStyle<'_>,
    fonts: &dyn FontSource,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let layout = crate::overlay::layout(input, style.page as usize)?;
    if style.start >= style.end || style.end > layout.len() || layout.text_in([style.start, style.end]) != style.expected {
        return Err(EditorError::new(
            "EDITOR_TEXT_STALE",
            "the selected text no longer matches the page; reopen the current version",
        ));
    }
    // Text inside a placed form is restyled in the form's own content.
    if let Some(form) = crate::forms::target(&layout, style.start, style.end)? {
        let base = form.range[0];
        return crate::forms::edit_in_form(input, style.page, &form, report, |bytes, scratch, report| {
            let local = RangeStyle { page: scratch, start: style.start - base, end: style.end - base, color: style.color.clone(), ..*style };
            restyle_range(bytes, &local, fonts, report)
        });
    }
    let mut document = overlay::load(input)?;
    let page_id = overlay::page_id(&document, style.page)?;
    let (operations, origin) = crate::content_objects::page_operations(&document, page_id).ok_or_else(unlocated)?;
    let resources = page_resources(&document, page_id).unwrap_or_default();
    let reading = read(&document, &resources, &operations);
    let pairs = locate(&layout, &reading, style.start, style.end)?;
    let selected: Vec<usize> = pairs.iter().map(|(c, _)| *c).collect();
    if selected.is_empty() {
        return Err(EditorError::new("EDITOR_TEXT_NOT_EDITABLE", "the selection has no visible characters to restyle"));
    }
    // (op, item) -> selected code indexes; (op, item, code) -> layout glyph.
    let mut chosen: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    let mut in_layout: HashMap<(usize, usize, usize), usize> = HashMap::new();
    for &(index, layout_index) in &pairs {
        let g = &reading.glyphs[index];
        chosen.entry((g.op, g.item)).or_default().push(g.code);
        in_layout.insert((g.op, g.item, g.code), layout_index);
    }
    // The text a selected glyph reads as on the page (the layout's reading,
    // which also covers glyphs whose font has no Unicode for them).
    let glyph_text = |key: &(usize, usize, usize), own: Option<&str>| -> String {
        in_layout.get(key).map(|g| layout.glyphs[*g].text.clone()).or_else(|| own.map(str::to_owned)).unwrap_or_default()
    };

    // The library faces the range is set in, per source font.
    let source_fonts = page_fonts(&document, style.page);
    let mut faces: HashMap<Vec<u8>, String> = HashMap::new();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    if style.changes_face() {
        for &index in &selected {
            let g = &reading.glyphs[index];
            let show = &reading.shows[&g.op];
            let Some(resource) = show.text.font.clone() else { continue };
            let id = faces.entry(resource.clone()).or_insert_with(|| {
                let source = source_fonts.iter().find(|f| f.resource.as_bytes() == resource.as_slice());
                let base = style
                    .font
                    .map(str::to_owned)
                    .or_else(|| source.and_then(|f| f.library_match.as_ref()).map(|m| m.font.clone()))
                    .unwrap_or_else(|| "noto-sans-regular".to_owned());
                let bold = style.bold.unwrap_or_else(|| if style.font.is_some() { has_style(&base, "bold") } else { source.is_some_and(|f| f.bold) });
                let italic = style.italic.unwrap_or_else(|| if style.font.is_some() { has_style(&base, "italic") } else { source.is_some_and(|f| f.italic) });
                styled_id(&base, bold, italic)
            });
            texts.entry(id.clone()).or_default().push_str(&glyph_text(&(g.op, g.item, g.code), g.text.as_deref()));
        }
    }
    let mut embedded: HashMap<String, (String, text_fonts::EmbeddedFont)> = HashMap::new();
    if !texts.is_empty() {
        let mut page_resources = own_resources(&mut document, page_id, true)?;
        for (id, text) in &texts {
            let bytes = fonts
                .font_bytes(id)
                .ok_or_else(|| EditorError::new("EDITOR_FONT_UNAVAILABLE", format!("font {id} is not in the font library")))?;
            let font = text_fonts::embed(&mut document, &bytes, id, text)?;
            let name = fresh_name(&document, &page_resources, b"Font", "WFed");
            add_resource(&mut page_resources, &document, b"Font", &name, font.font);
            embedded.insert(id.clone(), (name, font));
            report.fonts_added.push(id.clone());
        }
        set_resources(&mut document, page_id, page_resources)?;
    }

    // Rewrite every show operator holding selected glyphs.
    let colour = style.color.as_ref();
    let mut condensed = false;
    let mut replacements: HashMap<usize, Vec<Operation>> = HashMap::new();
    let ops_touched: std::collections::BTreeSet<usize> = chosen.keys().map(|(o, _)| *o).collect();
    for index in ops_touched {
        let operation = &operations[index];
        let show = &reading.shows[&index];
        let face = show
            .text
            .font
            .as_ref()
            .and_then(|r| faces.get(r))
            .and_then(|id| embedded.get(id))
            .map(|(name, font)| Face { resource: name.clone(), embedded: font });
        // A new size as the `Tf` size of this operator's text space.
        let new_size = style.size.filter(|_| show.user_scale > 1e-9).map(|user| user / show.user_scale);
        let info = {
            let fonts_dict = resources.get(b"Font").ok().map(|o| resolve(&document, o)).and_then(|o| o.as_dict().ok());
            show.text
                .font
                .as_ref()
                .and_then(|name| fonts_dict.and_then(|d| d.get(name).ok()))
                .and_then(|entry| resolve(&document, entry).as_dict().ok())
                .map(|dict| text_fonts::load(&document, dict))
                .ok_or_else(unlocated)?
        };
        let mut out = Vec::new();
        let mut text_state = show.text.clone();
        if operation.operator == "\"" {
            out.push(op("Tw", vec![operation.operands[0].clone()]));
            out.push(op("Tc", vec![operation.operands[1].clone()]));
            text_state.tw = operation.operands.first().and_then(number).unwrap_or(0.0);
            text_state.tc = operation.operands.get(1).and_then(number).unwrap_or(0.0);
        }
        if operation.operator == "'" || operation.operator == "\"" {
            out.push(op("T*", vec![]));
        }
        let items: Vec<Object> = match operation.operator.as_str() {
            "TJ" => operation.operands.first().and_then(|o| o.as_array().ok()).cloned().unwrap_or_default(),
            "\"" => operation.operands.get(2).cloned().into_iter().collect(),
            _ => operation.operands.first().cloned().into_iter().collect(),
        };
        let th = text_state.tz / 100.0;
        let tfs = text_state.size;
        let mut pending: Vec<Object> = Vec::new();
        let flush = |pending: &mut Vec<Object>, out: &mut Vec<Operation>| {
            if !pending.is_empty() {
                out.push(op("TJ", vec![Object::Array(std::mem::take(pending))]));
            }
        };
        for (item_index, item) in items.iter().enumerate() {
            let Object::String(bytes, format) = item else {
                pending.push(item.clone());
                continue;
            };
            let picked = chosen.get(&(index, item_index)).cloned().unwrap_or_default();
            let codes = info.codes(bytes);
            let width = if info.two_byte { 2 } else { 1 };
            // Runs of consecutive codes, selected or not.
            let mut at = 0;
            while at < codes.len() {
                let selected = picked.contains(&at);
                let mut until = at + 1;
                while until < codes.len() && picked.contains(&until) == selected {
                    until += 1;
                }
                let piece = Object::String(bytes[at * width..until * width].to_vec(), *format);
                let run_text: String = (at..until).map(|c| glyph_text(&(index, item_index, c), info.unicode(codes[c]))).collect();
                if !selected || run_text.trim().is_empty() && (face.is_some() || new_size.is_some()) {
                    pending.push(piece);
                    at = until;
                    continue;
                }
                flush(&mut pending, &mut out);
                // Colour.
                if let Some(paint) = colour {
                    out.extend(colour_ops(paint));
                }
                if face.is_none() && new_size.is_none() {
                    out.push(op("TJ", vec![Object::Array(vec![piece])]));
                } else {
                    // The original run's advance in text space.
                    let advance = |size: f64| -> f64 {
                        codes[at..until]
                            .iter()
                            .map(|c| (info.width(*c) * size + text_state.tc + if info.word_space(*c) { text_state.tw } else { 0.0 }) * th)
                            .sum()
                    };
                    let original = advance(tfs);
                    let size = new_size.unwrap_or(tfs);
                    // The run in the new face (spacing off) or in its own
                    // font at the new size: what it shows and its advance.
                    let (font_op, show_op, natural, spacing_off) = match &face {
                        Some(face) => {
                            let (glyph_codes, units) = face.embedded.encode(&run_text).map_err(|missing| {
                                EditorError::new(
                                    "EDITOR_FONT_GLYPHS_MISSING",
                                    format!("the chosen font has no glyph for: {}", missing.iter().take(12).collect::<String>()),
                                )
                            })?;
                            (
                                op("Tf", vec![Object::Name(face.resource.clone().into_bytes()), real(size)]),
                                op("Tj", vec![Object::String(glyph_codes, StringFormat::Hexadecimal)]),
                                units * size * th,
                                text_state.tc != 0.0,
                            )
                        }
                        None => (
                            op("Tf", vec![Object::Name(text_state.font.clone().unwrap_or_default()), real(size)]),
                            op("TJ", vec![Object::Array(vec![piece])]),
                            advance(size),
                            false,
                        ),
                    };
                    // Text after the run on this line keeps its place.
                    let follows = in_layout.get(&(index, item_index, until - 1)).is_none_or(|g| followed(&layout, *g));
                    let squeeze = if follows && natural > original + 0.01 && natural > 0.0 { original / natural } else { 1.0 };
                    condensed |= squeeze < 0.999;
                    out.push(font_op);
                    if spacing_off {
                        out.push(op("Tc", vec![Object::Integer(0)]));
                    }
                    if (squeeze - 1.0).abs() > 1e-6 {
                        out.push(op("Tz", vec![real(text_state.tz * squeeze)]));
                    }
                    out.push(show_op);
                    let drawn = natural * squeeze;
                    // Back to the run's own state, then to where it ended.
                    if let Some(resource) = &text_state.font {
                        out.push(op("Tf", vec![Object::Name(resource.clone()), real(tfs)]));
                    }
                    if spacing_off {
                        out.push(op("Tc", vec![real(text_state.tc)]));
                    }
                    if (squeeze - 1.0).abs() > 1e-6 {
                        out.push(op("Tz", vec![real(text_state.tz)]));
                    }
                    let rest = original - drawn;
                    if rest.abs() > 1e-6 {
                        if (tfs * th).abs() < 1e-9 {
                            return Err(unlocated());
                        }
                        out.push(op("TJ", vec![Object::Array(vec![real(-rest * 1000.0 / (tfs * th))])]));
                    }
                }
                if colour.is_some() {
                    out.extend(restore(&show.fill, &show.stroke));
                }
                at = until;
            }
        }
        flush(&mut pending, &mut out);
        replacements.insert(index, out);
    }

    // Write the changed streams back: the replaced operators are spliced
    // into the stream's own bytes, so every other operator keeps its exact
    // text (a stream another page shares is copied for this page).
    let mut by_stream: BTreeMap<ObjectId, Vec<Operation>> = BTreeMap::new();
    let mut spliced: BTreeMap<ObjectId, Vec<(usize, Vec<Operation>)>> = BTreeMap::new();
    for (index, operation) in operations.iter().enumerate() {
        let (stream, local) = origin[index];
        by_stream.entry(stream).or_default().push(operation.clone());
        if let Some(ops) = replacements.remove(&index) {
            spliced.entry(stream).or_default().push((local, ops));
        }
    }
    for (stream_id, edits) in spliced {
        let shared = shared_stream(&document, stream_id, page_id);
        let mut stream = document.get_object(stream_id).and_then(Object::as_stream).map_err(|_| unlocated())?.clone();
        let plain = if stream.dict.has(b"Filter") { stream.decompressed_content().map_err(|_| unlocated())? } else { stream.content.clone() };
        match crate::content_bytes::splice(&plain, &by_stream[&stream_id], &edits) {
            Some(bytes) => {
                stream.dict.remove(b"Filter");
                stream.dict.remove(b"DecodeParms");
                stream.set_plain_content(bytes);
                let _ = stream.compress();
            }
            None => {
                // Bytes that do not tokenize as lopdf read them: re-encoded.
                let mut ops = by_stream[&stream_id].clone();
                let mut sorted = edits;
                sorted.sort_by_key(|(local, _)| std::cmp::Reverse(*local));
                for (local, replacement) in sorted {
                    ops.splice(local..=local, replacement);
                }
                set_stream_content(&mut stream, &ops)?;
            }
        }
        if shared {
            let copy = document.add_object(stream);
            replace_contents_entry(&mut document, page_id, stream_id, copy)?;
        } else {
            document.objects.insert(stream_id, Object::Stream(stream));
        }
    }
    let mut out = overlay::save(&mut document)?;

    // Underline under each line's part of the range.
    if style.underline {
        out = underline(&out, style, &reading, &selected)?;
    }
    let after = crate::overlay::layout(&out, style.page as usize)?;
    let visible = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    if visible(&after.text) != visible(&layout.text) {
        return Err(EditorError::new(
            "EDITOR_TEXT_LAYOUT_FAILED",
            "the restyled page does not read back as the same text",
        ));
    }
    let mut region: Option<[f64; 4]> = None;
    for g in layout.glyphs.iter().chain(after.glyphs.iter()).filter(|g| g.range[0] >= style.start && g.range[1] <= style.end) {
        region = Some(match region {
            None => g.bbox,
            Some(r) => [r[0].min(g.bbox[0]), r[1].min(g.bbox[1]), r[2].max(g.bbox[2]), r[3].max(g.bbox[3])],
        });
    }
    report.changed_region = region;
    if let Some(ids) = (!texts.is_empty()).then(|| texts.keys().cloned().collect::<Vec<_>>().join(", ")) {
        report.notes.push(format!("The selected text is set in {ids} from the font library; the text around it keeps its place."));
    }
    if condensed {
        report.notes.push("Part of the restyled text was condensed to its original width so it does not run into the text after it.".into());
    }
    Ok(out)
}

/// Whether visible text follows the layout glyph `glyph` on its line.
fn followed(layout: &PageTextLayout, glyph: usize) -> bool {
    let range = layout.lines[layout.glyphs[glyph].line].glyphs;
    layout.glyphs[(glyph + 1).max(range[0])..range[1]].iter().any(|g| !g.text.trim().is_empty())
}

fn colour_ops(paint: &Paint) -> Vec<Operation> {
    match paint {
        Paint::Rgb { r, g, b } => vec![op("rg", vec![real(*r), real(*g), real(*b)]), op("RG", vec![real(*r), real(*g), real(*b)])],
        Paint::Cmyk { c, m, y, k } => vec![op("k", vec![real(*c), real(*m), real(*y), real(*k)]), op("K", vec![real(*c), real(*m), real(*y), real(*k)])],
        Paint::Spot { tint, c, m, y, k, .. } => {
            let v = [c * tint, m * tint, y * tint, k * tint];
            vec![op("k", v.iter().map(|x| real(*x)).collect()), op("K", v.iter().map(|x| real(*x)).collect())]
        }
    }
}

/// The colours in force before the run, set again.
fn restore(fill: &[Operation], stroke: &[Operation]) -> Vec<Operation> {
    let mut out = Vec::new();
    if fill.is_empty() {
        out.push(op("g", vec![Object::Integer(0)]));
    } else {
        out.extend(fill.iter().cloned());
    }
    if stroke.is_empty() {
        out.push(op("G", vec![Object::Integer(0)]));
    } else {
        out.extend(stroke.iter().cloned());
    }
    out
}

/// Whether another page draws the same content stream.
fn shared_stream(document: &Document, stream: ObjectId, page: ObjectId) -> bool {
    document.get_pages().values().filter(|p| **p != page).any(|p| document.get_page_contents(*p).contains(&stream))
}

fn replace_contents_entry(document: &mut Document, page: ObjectId, from: ObjectId, to: ObjectId) -> Result<(), EditorError> {
    let contents = document.get_dictionary(page).ok().and_then(|d| d.get(b"Contents").ok().cloned());
    let updated = match contents {
        Some(Object::Reference(id)) if id == from => Object::Reference(to),
        Some(Object::Reference(id)) => {
            let items = document.get_object(id).ok().and_then(|o| o.as_array().ok().cloned()).unwrap_or_default();
            Object::Array(items.into_iter().map(|o| if o.as_reference().ok() == Some(from) { Object::Reference(to) } else { o }).collect())
        }
        Some(Object::Array(items)) => Object::Array(items.into_iter().map(|o| if o.as_reference().ok() == Some(from) { Object::Reference(to) } else { o }).collect()),
        _ => return Err(unlocated()),
    };
    document
        .get_object_mut(page)
        .and_then(Object::as_dict_mut)
        .map_err(|_| unlocated())?
        .set("Contents", updated);
    Ok(())
}

/// Draw a thin line under each line's part of the range (read from the
/// restyled page), in the colour of its text, after the page content.
fn underline(bytes: &[u8], style: &RangeStyle<'_>, reading: &Reading, selected: &[usize]) -> Result<Vec<u8>, EditorError> {
    let layout = crate::overlay::layout(bytes, style.page as usize)?;
    let mut drawing = String::new();
    let fmt = |v: f64| {
        let r = (v * 1000.0).round() / 1000.0;
        if r.fract() == 0.0 { format!("{}", r as i64) } else { format!("{r}") }
    };
    let text_colour = selected.first().map(|i| reading.glyphs[*i].fill_rgb).unwrap_or([0.0; 3]);
    let [r, g, b] = style.color.as_ref().map(Paint::approximate_rgb).unwrap_or(text_colour);
    for line in &layout.lines {
        let glyphs: Vec<_> = layout.glyphs[line.glyphs[0]..line.glyphs[1]]
            .iter()
            .filter(|g| g.range[0] >= style.start && g.range[1] <= style.end && !g.invisible)
            .collect();
        // Trailing and leading spaces are not underlined.
        let visible: Vec<_> = glyphs.iter().filter(|g| !g.text.trim().is_empty()).collect();
        let (Some(first), Some(last)) = (visible.first(), visible.last()) else { continue };
        let (a, e) = (first.baseline[0], last.baseline[1]);
        let (dx, dy) = (e[0] - a[0], e[1] - a[1]);
        let length = (dx * dx + dy * dy).sqrt();
        if length < 1e-6 {
            continue;
        }
        let size = visible.iter().map(|g| g.font_size).fold(0.0, f64::max).max(1.0);
        // Below the baseline, perpendicular to it.
        let (nx, ny) = (dy / length, -dx / length);
        let drop = size * 0.12;
        let width = (size * 0.06).max(0.5);
        drawing.push_str(&format!(
            "{} w {} {} m {} {} l S\n",
            fmt(width),
            fmt(a[0] + nx * drop),
            fmt(a[1] + ny * drop),
            fmt(e[0] + nx * drop),
            fmt(e[1] + ny * drop)
        ));
    }
    if drawing.is_empty() {
        return Ok(bytes.to_vec());
    }
    let mut document = overlay::load(bytes)?;
    let page_id = overlay::page_id(&document, style.page)?;
    let open = document.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec()));
    let mut close = Stream::new(
        Dictionary::new(),
        format!("Q q {} {} {} RG 0 J [] 0 d\n{drawing}Q\n", fmt(r), fmt(g), fmt(b)).into_bytes(),
    );
    let _ = close.compress();
    let close = document.add_object(close);
    let mut contents: Vec<Object> = vec![Object::Reference(open)];
    contents.extend(document.get_page_contents(page_id).into_iter().map(Object::Reference));
    contents.push(Object::Reference(close));
    document
        .get_object_mut(page_id)
        .and_then(Object::as_dict_mut)
        .map_err(|_| unlocated())?
        .set("Contents", Object::Array(contents));
    overlay::save(&mut document)
}

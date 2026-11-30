//! Text whose font has no Unicode mapping, recognised by its glyph shapes.
//!
//! Producers write fonts that only draw: a subset CID font without
//! `/ToUnicode` or a `cmap`, a symbolic TrueType font whose codes are
//! scrambled, a Type 3 font with glyphs named `c1`, `c2` …, a `/ToUnicode`
//! that covers half the codes. Such text renders, but reads as nothing or as
//! garbage, so it cannot be selected, searched or edited.
//!
//! Each such font's glyphs are drawn once on a grid page (the font object
//! itself, so whatever the renderer draws is what is read) and compared
//! with the bundled library faces drawn the same way (the standard 14
//! fonts, which the engine draws with its bundled Liberation faces): shape
//! on a 16 × 16 grid, height above and below the baseline, aspect. The
//! closest library character becomes the code's Unicode, and the font gets
//! a `/ToUnicode` map: the editor then reads, selects and edits the text
//! like any other (in the font's own glyphs where it has them).
//!
//! Recognition is deterministic and uses no host fonts, so the browser and
//! the server turn the same bytes into the same document: the editor
//! session applies it on open, the server before it replays the operations.
//! A font whose glyphs would render differently with the map is left alone,
//! and so is every signed document.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use wellfriendpdf_engine::{ContentEngine, FontDecodeSource, FontResolver, PdfObject};

use crate::error::EditorError;

/// Pixels per em on the recognition grids.
const EM: f64 = 32.0;
const CELL_W: f64 = 48.0;
const CELL_H: f64 = 56.0;
const BASELINE: f64 = 16.0;
const COLUMNS: usize = 24;
const GRID: usize = 16;
/// Codes recognised per font at most (larger CID fonts are left alone).
const MAX_CODES: usize = 2_000;
/// Pages whose fonts are examined.
const MAX_PAGES: usize = 5_000;

/// What recognition did to one font.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecognisedFont {
    pub font: (u32, u16),
    pub base_font: String,
    /// Codes the font draws.
    pub codes: usize,
    /// Codes whose Unicode now comes from their glyph shape.
    pub recognised: usize,
}

#[derive(Debug, Clone)]
struct Glyph {
    blank: bool,
    shape: Vec<f32>,
    /// Ink top and bottom above the baseline, width and height (em units).
    top: f32,
    bottom: f32,
    width: f32,
    height: f32,
}

impl Glyph {
    fn aspect(&self) -> f32 {
        (self.width.max(0.01) / self.height.max(0.01)).ln()
    }
}

/// The glyphs drawn in the cells of a rendered grid page.
fn read_cells(pixels: &[u8], channels: usize, width: usize, cells: usize, scale: f64) -> Vec<Glyph> {
    let (cw, ch, base, em) = (CELL_W * scale, CELL_H * scale, BASELINE * scale, EM * scale);
    (0..cells)
        .map(|i| {
            let (col, row) = (i % COLUMNS, i / COLUMNS);
            let (x0, y0) = ((col as f64 * cw).round() as usize, (row as f64 * ch).round() as usize);
            let (x1, y1) = (((col + 1) as f64 * cw).round() as usize, ((row + 1) as f64 * ch).round() as usize);
            let baseline_y = (row + 1) as f64 * ch - base;
            let coverage = |x: usize, y: usize| -> f32 {
                let at = (y * width + x) * channels;
                let l = if channels >= 3 { (u32::from(pixels[at]) * 77 + u32::from(pixels[at + 1]) * 150 + u32::from(pixels[at + 2]) * 29) >> 8 } else { u32::from(pixels[at]) };
                (255 - l.min(255)) as f32 / 255.0
            };
            let (mut bx0, mut by0, mut bx1, mut by1) = (usize::MAX, usize::MAX, 0, 0);
            for y in y0..y1 {
                for x in x0..x1 {
                    if coverage(x, y) > 0.25 {
                        bx0 = bx0.min(x);
                        by0 = by0.min(y);
                        bx1 = bx1.max(x + 1);
                        by1 = by1.max(y + 1);
                    }
                }
            }
            if bx0 == usize::MAX {
                return Glyph { blank: true, shape: vec![0.0; GRID * GRID], top: 0.0, bottom: 0.0, width: 0.0, height: 0.0 };
            }
            let (w, h) = (bx1 - bx0, by1 - by0);
            let side = w.max(h) as f64;
            let (ox, oy) = (bx0 as f64 - (side - w as f64) / 2.0, by0 as f64 - (side - h as f64) / 2.0);
            let mut shape = vec![0f32; GRID * GRID];
            let mut counts = vec![0f32; GRID * GRID];
            for y in by0..by1 {
                for x in bx0..bx1 {
                    let gx = (((x as f64 + 0.5 - ox) / side * GRID as f64) as usize).min(GRID - 1);
                    let gy = (((y as f64 + 0.5 - oy) / side * GRID as f64) as usize).min(GRID - 1);
                    shape[gy * GRID + gx] += coverage(x, y);
                    counts[gy * GRID + gx] += 1.0;
                }
            }
            // Cells the box covers average their pixels; the padding is empty.
            for (s, c) in shape.iter_mut().zip(&counts) {
                if *c > 0.0 {
                    *s /= *c;
                }
            }
            Glyph {
                blank: false,
                shape,
                top: ((baseline_y - by0 as f64) / em) as f32,
                bottom: ((baseline_y - by1 as f64) / em) as f32,
                width: (w as f64 / em) as f32,
                height: (h as f64 / em) as f32,
            }
        })
        .collect()
}

fn shape_distance(a: &Glyph, b: &Glyph) -> f32 {
    a.shape.iter().zip(&b.shape).map(|(x, y)| (x - y) * (x - y)).sum::<f32>() / (GRID * GRID) as f32
}

/// Distance between a source glyph (its geometry divided by `scale`) and a
/// library glyph.
fn distance(source: &Glyph, library: &Glyph, scale: f32) -> f32 {
    let geometry = (source.top / scale - library.top).powi(2) + (source.bottom / scale - library.bottom).powi(2);
    shape_distance(source, library) + 2.0 * geometry + 0.15 * (source.aspect() - library.aspect()).powi(2)
}

// ---------------------------------------------------------------- library

const FACES: [&str; 12] = [
    "Helvetica", "Helvetica-Bold", "Helvetica-Oblique", "Helvetica-BoldOblique",
    "Times-Roman", "Times-Bold", "Times-Italic", "Times-BoldItalic",
    "Courier", "Courier-Bold", "Courier-Oblique", "Courier-BoldOblique",
];

/// WinAnsi codes compared against, with their characters.
fn library_codes() -> Vec<(u8, char)> {
    let mut out: Vec<(u8, char)> = (0x21u8..=0x7E).map(|c| (c, c as char)).collect();
    for (code, ch) in [(0x91u8, '\u{2018}'), (0x92, '\u{2019}'), (0x93, '\u{201C}'), (0x94, '\u{201D}'), (0x95, '\u{2022}'), (0x96, '\u{2013}'), (0x97, '\u{2014}')] {
        out.push((code, ch));
    }
    for code in 0xC0u8..=0xFF {
        if code != 0xD7 && code != 0xF7 {
            out.push((code, char::from(code)));
        }
    }
    out.push((0xA9, '\u{A9}'));
    out.push((0xB0, '\u{B0}'));
    out
}

struct Library {
    glyphs: Vec<(char, Glyph)>,
}

fn grid_page(fonts: Dictionary, cells: &[(String, Vec<u8>, bool)], extra: Vec<(ObjectId, Object)>, max_id: u32) -> Vec<u8> {
    // cells: (font resource name, code bytes, two-byte)
    let rows = cells.len().div_ceil(COLUMNS).max(1);
    let (width, height) = (COLUMNS as f64 * CELL_W, rows as f64 * CELL_H);
    let mut content = String::new();
    for (i, (font, code, _)) in cells.iter().enumerate() {
        let (col, row) = (i % COLUMNS, i / COLUMNS);
        let x = col as f64 * CELL_W + (CELL_W - EM) / 2.0;
        let y = height - (row + 1) as f64 * CELL_H + BASELINE;
        let hex: String = code.iter().map(|b| format!("{b:02X}")).collect();
        content.push_str(&format!("BT /{font} {EM} Tf 1 0 0 1 {x} {y} Tm <{hex}> Tj ET\n"));
    }
    let mut doc = Document::with_version("1.7");
    doc.max_id = max_id;
    for (id, object) in extra {
        doc.objects.insert(id, object);
    }
    let pages = doc.new_object_id();
    let content = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => Object::Reference(pages),
        "MediaBox" => vec![0.into(), 0.into(), Object::Real(width as f32), Object::Real(height as f32)],
        "Resources" => dictionary! { "Font" => fonts },
        "Contents" => Object::Reference(content),
    });
    doc.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(pages) });
    doc.trailer.set("Root", Object::Reference(catalog));
    let mut out = Vec::new();
    let _ = doc.save_to(&mut out);
    out
}

fn render_cells(pdf: Vec<u8>, cells: usize) -> Option<Vec<Glyph>> {
    let engine = ContentEngine::open_bytes(pdf).ok()?;
    let raw = engine.render_page(1, 72).ok()?.into_raw_image();
    Some(read_cells(&raw.pixels, usize::from(raw.channels), raw.width as usize, cells, 1.0))
}

fn library() -> &'static Library {
    static LIBRARY: OnceLock<Library> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let codes = library_codes();
        let mut fonts = Dictionary::new();
        let mut cells = Vec::new();
        let mut chars = Vec::new();
        for (index, face) in FACES.iter().enumerate() {
            let name = format!("L{index}");
            fonts.set(name.as_bytes(), Object::Dictionary(dictionary! {
                "Type" => "Font", "Subtype" => "Type1", "BaseFont" => Object::Name(face.as_bytes().to_vec()), "Encoding" => "WinAnsiEncoding",
            }));
            for (code, ch) in &codes {
                cells.push((name.clone(), vec![*code], false));
                chars.push(*ch);
            }
        }
        let glyphs = render_cells(grid_page(fonts, &cells, Vec::new(), 0), cells.len()).unwrap_or_default();
        Library { glyphs: chars.into_iter().zip(glyphs).filter(|(_, g)| !g.blank).collect() }
    })
}

// ---------------------------------------------------------------- fonts

#[derive(Debug, Clone, Copy, PartialEq)]
enum Trust {
    /// A real Unicode source (ToUnicode, glyph names, the font's cmap).
    Strong,
    /// Read as the code itself (a symbolic font's codes may be scrambled).
    Suspect,
    /// Nothing, a replacement character, a control or private-use character.
    Missing,
}

fn trust(text: &str, source: FontDecodeSource) -> Trust {
    let bad = |c: char| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace()) || ('\u{E000}'..='\u{F8FF}').contains(&c);
    if text.is_empty() || text.chars().any(bad) {
        return Trust::Missing;
    }
    match source {
        FontDecodeSource::NativePdfText | FontDecodeSource::IdentityCid | FontDecodeSource::Unknown => Trust::Suspect,
        _ => Trust::Strong,
    }
}

fn number(object: &PdfObject) -> Option<f64> {
    object.as_number()
}

/// The codes a font can draw: simple fonts their `FirstChar..LastChar`
/// with a width (Type 3: the codes with a glyph procedure), Identity CID
/// fonts the CIDs of their `/W` array.
fn font_codes(engine: &ContentEngine, dict: &wellfriendpdf_engine::PdfDictionary) -> Option<(Vec<u32>, bool)> {
    let reader = engine.document().reader();
    let resolve = |o: &PdfObject| reader.resolve(o.clone()).ok();
    match dict.get_name("Subtype")? {
        "Type0" => {
            let encoding = dict.get_name("Encoding")?;
            if encoding != "Identity-H" && encoding != "Identity-V" {
                return None;
            }
            let descendants = resolve(dict.get("DescendantFonts")?)?;
            let descendant = resolve(descendants.as_array()?.first()?)?;
            let w = resolve(descendant.as_dict()?.get("W")?)?;
            let items = w.as_array()?;
            let mut codes = BTreeSet::new();
            let mut i = 0;
            while i < items.len() && codes.len() <= MAX_CODES {
                let first = number(&items[i])? as u32;
                match items.get(i + 1).and_then(|o| resolve(o)) {
                    Some(PdfObject::Array(widths)) => {
                        for k in 0..widths.len() as u32 {
                            codes.insert(first + k);
                        }
                        i += 2;
                    }
                    Some(last) => {
                        let last = number(&last)? as u32;
                        for c in first..=last.min(first + MAX_CODES as u32) {
                            codes.insert(c);
                        }
                        i += 3;
                    }
                    None => break,
                }
            }
            (codes.len() <= MAX_CODES).then(|| (codes.into_iter().collect(), true))
        }
        "Type3" => {
            let encoding = resolve(dict.get("Encoding")?)?;
            let differences = resolve(encoding.as_dict()?.get("Differences")?)?;
            let procs = resolve(dict.get("CharProcs")?)?;
            let procs = procs.as_dict()?;
            let mut codes = Vec::new();
            let mut code = 0u32;
            for item in differences.as_array()? {
                match item {
                    PdfObject::Name(name) => {
                        if procs.get(name).is_some() && code < 256 {
                            codes.push(code);
                        }
                        code += 1;
                    }
                    other => code = number(other).unwrap_or(0.0) as u32,
                }
            }
            Some((codes, false))
        }
        "Type1" | "TrueType" | "MMType1" => {
            let first = dict.get("FirstChar").and_then(number)? as u32;
            let widths = resolve(dict.get("Widths")?)?;
            let codes = widths
                .as_array()?
                .iter()
                .enumerate()
                .filter(|(_, w)| resolve(w).and_then(|w| number(&w)).is_some_and(|w| w > 0.0))
                .map(|(i, _)| first + i as u32)
                .filter(|c| *c < 256)
                .collect();
            Some((codes, false))
        }
        _ => None,
    }
}

/// Copy `id` and everything it references (but no page tree) from `from`.
fn closure(from: &Document, id: ObjectId, into: &mut BTreeMap<ObjectId, Object>) {
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        if into.contains_key(&id) {
            continue;
        }
        let Ok(object) = from.get_object(id) else { continue };
        into.insert(id, object.clone());
        let mut refs = Vec::new();
        collect_refs(object, &mut refs);
        stack.extend(refs);
    }
}

fn collect_refs(object: &Object, out: &mut Vec<ObjectId>) {
    match object {
        Object::Reference(id) => out.push(*id),
        Object::Array(items) => items.iter().for_each(|i| collect_refs(i, out)),
        Object::Dictionary(d) => d.iter().filter(|(k, _)| k.as_slice() != b"Parent").for_each(|(_, v)| collect_refs(v, out)),
        Object::Stream(s) => s.dict.iter().filter(|(k, _)| k.as_slice() != b"Parent").for_each(|(_, v)| collect_refs(v, out)),
        _ => {}
    }
}

fn to_unicode_cmap(entries: &BTreeMap<u32, String>, two_byte: bool) -> Vec<u8> {
    let mut cmap = String::from("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Wellfriend-Recognised def\n/CMapType 2 def\n1 begincodespacerange\n");
    cmap.push_str(if two_byte { "<0000> <FFFF>\n" } else { "<00> <FF>\n" });
    cmap.push_str("endcodespacerange\n");
    let list: Vec<_> = entries.iter().collect();
    for chunk in list.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (code, text) in chunk {
            let units: String = text.encode_utf16().map(|u| format!("{u:04X}")).collect();
            if two_byte {
                cmap.push_str(&format!("<{code:04X}> <{units}>\n"));
            } else {
                cmap.push_str(&format!("<{code:02X}> <{units}>\n"));
            }
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    cmap.into_bytes()
}

/// The closest library character to each source glyph, with its distance.
fn best_matches(glyphs: &[Glyph]) -> Vec<Option<(char, f32)>> {
    let library = &library().glyphs;
    // The font's size against the library's: from shape-only matches of its
    // clear glyphs (the median height ratio).
    let mut ratios: Vec<f32> = glyphs
        .iter()
        .filter(|g| !g.blank && g.height > 0.2)
        .filter_map(|g| {
            library
                .iter()
                .map(|(_, l)| (shape_distance(g, l) + 0.15 * (g.aspect() - l.aspect()).powi(2), l))
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .filter(|(d, l)| *d < 0.05 && l.height > 0.2)
                .map(|(_, l)| g.height / l.height)
        })
        .collect();
    ratios.sort_by(f32::total_cmp);
    let scale = ratios.get(ratios.len() / 2).copied().filter(|s| (0.4..=2.5).contains(s)).unwrap_or(1.0);
    glyphs
        .iter()
        .map(|g| {
            if g.blank {
                return Some((' ', 0.0));
            }
            library
                .iter()
                .map(|(c, l)| (*c, distance(g, l, scale)))
                .min_by(|a, b| a.1.total_cmp(&b.1))
        })
        .collect()
}

/// Largest distance accepted as a recognised character.
const ACCEPT: f32 = 0.09;

/// Recognise the fonts of `bytes` that have no usable Unicode mapping and
/// give them `/ToUnicode` maps. `None` when nothing needed (or allowed) it.
pub fn recognise_document(bytes: &[u8]) -> Result<Option<(Vec<u8>, Vec<RecognisedFont>)>, EditorError> {
    let engine = ContentEngine::open_bytes(bytes.to_vec()).map_err(EditorError::engine)?;
    let reader = engine.document().reader();
    let pages = engine.page_count().map_err(EditorError::engine)?.min(MAX_PAGES);
    // Fonts by object, from every page's resources.
    let mut fonts: BTreeMap<(u32, u16), String> = BTreeMap::new();
    for page in 1..=pages {
        let Ok(page) = engine.get_page(page) else { continue };
        let Some(font_dict) = page.resources.get("Font").and_then(|f| reader.resolve(f.clone()).ok()) else { continue };
        let Some(font_dict) = font_dict.as_dict() else { continue };
        for (_, value) in font_dict.iter() {
            if let PdfObject::Reference { number, generation } = value {
                fonts.entry((*number, *generation)).or_default();
            }
        }
    }
    // Which need recognition.
    struct Candidate {
        id: (u32, u16),
        base_font: String,
        codes: Vec<u32>,
        two_byte: bool,
        current: Vec<(String, Trust)>,
    }
    let mut candidates = Vec::new();
    for id in fonts.keys() {
        let Ok(object) = reader.get_and_resolve(id.0, id.1) else { continue };
        let Some(dict) = object.as_dict() else { continue };
        let Some((codes, two_byte)) = font_codes(&engine, dict) else { continue };
        if codes.is_empty() {
            continue;
        }
        let resolver = FontResolver::new(dict, reader);
        // An embedded simple font without /Encoding reads its codes through
        // the standard encoding, which a symbolic font's codes need not
        // follow at all: only a /ToUnicode entry vouches for them.
        let embedded = dict
            .get("FontDescriptor")
            .and_then(|d| reader.resolve(d.clone()).ok())
            .and_then(|d| d.as_dict().map(|d| d.get("FontFile").is_some() || d.get("FontFile2").is_some() || d.get("FontFile3").is_some()))
            .unwrap_or(false);
        let implicit_encoding = embedded && dict.get("Encoding").is_none() && matches!(dict.get_name("Subtype"), Some("TrueType" | "Type1"));
        let current: Vec<(String, Trust)> = codes
            .iter()
            .map(|c| {
                let (text, source) = resolver.decode_char_with_source(*c as u16);
                let mut t = trust(&text, source);
                if implicit_encoding && t == Trust::Strong && !matches!(source, FontDecodeSource::ToUnicode | FontDecodeSource::PredefinedCMap) {
                    t = Trust::Suspect;
                }
                (text, t)
            })
            .collect();
        if current.iter().all(|(_, t)| *t == Trust::Strong) {
            continue;
        }
        // A plain font read as its own codes (WinAnsi text in an unembedded
        // or standard-encoded font) is fine.
        let symbolic = dict.get_name("Subtype") != Some("Type1") || dict.get("Encoding").is_none();
        if !symbolic && current.iter().all(|(_, t)| *t != Trust::Missing) {
            continue;
        }
        let base_font = dict.get_name("BaseFont").unwrap_or("").to_owned();
        candidates.push(Candidate { id: *id, base_font, codes, two_byte, current });
    }
    if candidates.is_empty() || signed(bytes) {
        return Ok(None);
    }
    let mut document = crate::overlay::load(bytes)?;
    let mut done = Vec::new();
    for candidate in candidates {
        let id: ObjectId = candidate.id;
        let mut objects = BTreeMap::new();
        closure(&document, id, &mut objects);
        let cells: Vec<(String, Vec<u8>, bool)> = candidate
            .codes
            .iter()
            .map(|c| ("R".to_owned(), if candidate.two_byte { (*c as u16).to_be_bytes().to_vec() } else { vec![*c as u8] }, candidate.two_byte))
            .collect();
        let fonts = dictionary! { "R" => Object::Reference(id) };
        let extra: Vec<(ObjectId, Object)> = objects.into_iter().collect();
        let Some(glyphs) = render_cells(grid_page(fonts.clone(), &cells, extra.clone(), document.max_id), cells.len()) else { continue };
        let matches = best_matches(&glyphs);
        // Suspect codes the shapes confirm keep their reading; when most
        // disagree the font's codes were scrambled, and all are replaced.
        let (mut agree, mut checked) = (0, 0);
        for ((text, trust), m) in candidate.current.iter().zip(&matches) {
            if let (Trust::Suspect, Some((c, d))) = (trust, m) {
                if *d < ACCEPT && *c != ' ' {
                    checked += 1;
                    if text.chars().next() == Some(*c) {
                        agree += 1;
                    }
                }
            }
        }
        let scrambled = checked >= 3 && agree * 10 < checked * 6;
        let mut entries = BTreeMap::new();
        let mut recognised = 0;
        for ((code, (text, trust)), m) in candidate.codes.iter().zip(&candidate.current).zip(&matches) {
            let replace = *trust == Trust::Missing || (*trust == Trust::Suspect && scrambled);
            match (replace, m) {
                (true, Some((c, d))) if *d < ACCEPT => {
                    entries.insert(*code, c.to_string());
                    recognised += 1;
                }
                (true, _) => {}
                (false, _) => {
                    entries.insert(*code, text.clone());
                }
            }
        }
        if recognised == 0 {
            continue;
        }
        // The map must not change what the font draws.
        let cmap = to_unicode_cmap(&entries, candidate.two_byte);
        let mut with_map = extra.clone();
        let cmap_id = (document.max_id + 1, 0);
        with_map.push((cmap_id, Object::Stream(Stream::new(Dictionary::new(), cmap.clone()))));
        for (object_id, object) in with_map.iter_mut() {
            if *object_id == id {
                if let Object::Dictionary(d) = object {
                    d.set("ToUnicode", Object::Reference(cmap_id));
                }
            }
        }
        let after = render_cells(grid_page(fonts, &cells, with_map, document.max_id + 1), cells.len());
        let same = after.as_ref().is_some_and(|after| after.iter().zip(&glyphs).all(|(a, b)| a.blank == b.blank && a.shape == b.shape));
        if !same {
            continue;
        }
        let mut stream = Stream::new(Dictionary::new(), cmap);
        let _ = stream.compress();
        let cmap_id = document.add_object(stream);
        if let Ok(Object::Dictionary(d)) = document.get_object_mut(id) {
            d.set("ToUnicode", Object::Reference(cmap_id));
        } else {
            continue;
        }
        done.push(RecognisedFont { font: candidate.id, base_font: candidate.base_font, codes: candidate.codes.len(), recognised });
    }
    if done.is_empty() {
        return Ok(None);
    }
    Ok(Some((crate::overlay::save(&mut document)?, done)))
}

/// A signature would break: such documents are left as they are.
fn signed(bytes: &[u8]) -> bool {
    bytes.windows(10).any(|w| w == b"/ByteRange") || bytes.windows(9).any(|w| w == b"/SigFlags")
}

/// `bytes` with recognised fonts mapped (unchanged when none needed it).
pub fn with_recognised_text(bytes: &[u8]) -> Vec<u8> {
    match recognise_document(bytes) {
        Ok(Some((out, _))) => out,
        _ => bytes.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_reads_its_own_letters_back() {
        let library = library();
        assert!(library.glyphs.len() > 1500, "{}", library.glyphs.len());
        // Every Helvetica letter is closest to itself.
        let helvetica: Vec<&(char, Glyph)> = library.glyphs.iter().take(90).collect();
        let glyphs: Vec<Glyph> = helvetica.iter().map(|(_, g)| g.clone()).collect();
        let matches = best_matches(&glyphs);
        let wrong: Vec<(char, char)> = helvetica
            .iter()
            .zip(&matches)
            .filter_map(|((c, _), m)| m.filter(|(r, _)| r != c).map(|(r, _)| (*c, r)))
            .filter(|(c, r)| !matches!((c, r), ('l', 'I') | ('I', 'l') | ('|', 'l') | ('l', '|') | ('|', 'I') | ('I', '|')))
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_cmap_maps_each_code_to_its_text() {
        let mut entries = BTreeMap::new();
        entries.insert(0x21, "A".to_owned());
        entries.insert(0x22, "\u{1F600}".to_owned());
        let cmap = String::from_utf8(to_unicode_cmap(&entries, false)).unwrap();
        assert!(cmap.contains("<21> <0041>") && cmap.contains("<22> <D83DDE00>"));
    }
}

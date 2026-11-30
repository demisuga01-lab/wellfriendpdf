//! Writes the ugly-text corpus: born-digital PDFs whose text is drawn the
//! hard ways real producers draw it, each with the text a reader sees
//! (`truth.json`), for `examples/ugly_measure.rs`.
//!
//! ```text
//! cargo run --release -p wellfriendpdf-editor --example ugly_corpus -- OUT_DIR [--fonts DIR]
//! ```
//!
//! Fonts come from the engine's bundled faces (Liberation, DejaVu); `--fonts`
//! names a directory with `NotoSansDevanagari-Regular.ttf`,
//! `NotoSansBengali-Regular.ttf` and `NotoSansSC-Regular.ttf` (or `.otf`)
//! for the Devanagari, Assamese and CJK samples,
//! which are skipped without it. Every font is subset; files are rebuilt
//! byte for byte from the same inputs.
//!
//! | file | what makes it hard |
//! |---|---|
//! | identity-h-no-tounicode | CIDFontType2, Identity-H, subset without a cmap, no ToUnicode |
//! | symbolic-scrambled | symbolic TrueType, codes scrambled, (3,0) cmap only, no ToUnicode |
//! | type3-unnamed | Type 3 glyphs named c1, c2 …, no ToUnicode |
//! | type3-named | Type 3 glyphs with standard names, no ToUnicode |
//! | differences-control-codes | TrueType, Differences put the letters on codes 1 to 40 |
//! | glyph-per-tj | one glyph per Tj at an absolute Tm, no space glyphs |
//! | tj-kerning | TJ kerning arrays, word gaps as TJ numbers, letter-spacing |
//! | text-state | Tz 60 % and 160 %, Ts superscripts, Tc and Tw |
//! | rotated-skewed-vertical | 90° and 30° rotated lines, a skewed line, vertical (Identity-V) text |
//! | forms-clips | text in a Form XObject, in a nested form, and half clipped |
//! | ocr-layer | a scanned page with an invisible OCR text layer (Tr 3) |
//! | fake-bold | a heading drawn three times with small offsets |
//! | broken-producer | partial ToUnicode, text state set outside BT, a bad xref |
//! | arabic, arabic-no-tounicode | shaped Arabic (DejaVu Sans) |
//! | devanagari, devanagari-no-tounicode | shaped Devanagari (Noto Sans Devanagari) |
//! | cjk, cjk-no-tounicode | Chinese (Noto Sans SC) |
//! | tracemonkey | a real paper (engine fixture) whose words are spaced by TJ offsets only |
//! | certificate-assamese | Assamese headings, an English district line drawn three times (fake bold), values drawn before their labels |

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use serde_json::json;

const ENGINE_FONTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../engine/fonts");

const LINES: [&str; 3] = [
    "The quick brown fox jumps over the lazy dog.",
    "Pack my box with five dozen liquor jugs, 1234567890.",
    "Sphinx of black quartz, judge my vow!",
];

fn font_bytes(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(ENGINE_FONTS).join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A TrueType face with the glyphs a sample uses.
struct Face {
    bytes: Vec<u8>,
    upem: f64,
}

impl Face {
    fn new(bytes: Vec<u8>) -> Self {
        let face = ttf_parser::Face::parse(&bytes, 0).expect("font parses");
        let upem = f64::from(face.units_per_em());
        Face { bytes, upem }
    }
    fn face(&self) -> ttf_parser::Face<'_> {
        ttf_parser::Face::parse(&self.bytes, 0).unwrap()
    }
    fn gid(&self, ch: char) -> u16 {
        self.face().glyph_index(ch).map(|g| g.0).unwrap_or(0)
    }
    /// Advance in 1000-unit glyph space.
    fn width(&self, gid: u16) -> f64 {
        f64::from(self.face().glyph_hor_advance(ttf_parser::GlyphId(gid)).unwrap_or(0)) * 1000.0 / self.upem
    }
    fn ascent(&self) -> f64 {
        f64::from(self.face().ascender()) * 1000.0 / self.upem
    }
    fn descent(&self) -> f64 {
        f64::from(self.face().descender()) * 1000.0 / self.upem
    }
}

/// Subset to `gids` (renumbered from 1 in order; 0 stays .notdef).
fn subset(face: &Face, gids: &[u16]) -> (Vec<u8>, BTreeMap<u16, u16>) {
    let mut remapper = subsetter::GlyphRemapper::new();
    let mut map = BTreeMap::new();
    for &gid in gids {
        let new = remapper.remap(gid);
        map.insert(gid, new);
    }
    (subsetter::subset(&face.bytes, 0, &remapper).expect("subset"), map)
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}

/// Add a format 4 `cmap` (one subtable, `platform`/`encoding`) mapping
/// `entries` (code point, glyph) to an sfnt.
fn with_cmap(font: &[u8], entries: &[(u16, u16)], platform: u16, encoding: u16) -> Vec<u8> {
    let mut entries = entries.to_vec();
    entries.sort();
    entries.dedup_by_key(|e| e.0);
    let seg_count = entries.len() + 1;
    let mut sub = Vec::new();
    let length = 16 + seg_count * 8;
    for v in [4u16, length as u16, 0, (seg_count * 2) as u16] {
        sub.extend_from_slice(&v.to_be_bytes());
    }
    let mut search = 1usize;
    while search * 2 <= seg_count {
        search *= 2;
    }
    for v in [(search * 2) as u16, search.trailing_zeros() as u16, ((seg_count - search) * 2) as u16] {
        sub.extend_from_slice(&v.to_be_bytes());
    }
    let ends: Vec<u16> = entries.iter().map(|e| e.0).chain([0xFFFF]).collect();
    let starts = ends.clone();
    let deltas: Vec<u16> = entries.iter().map(|(c, g)| g.wrapping_sub(*c)).chain([1]).collect();
    for e in &ends {
        sub.extend_from_slice(&e.to_be_bytes());
    }
    sub.extend_from_slice(&[0, 0]);
    for s in &starts {
        sub.extend_from_slice(&s.to_be_bytes());
    }
    for d in &deltas {
        sub.extend_from_slice(&d.to_be_bytes());
    }
    for _ in 0..seg_count {
        sub.extend_from_slice(&[0, 0]);
    }
    let mut cmap = Vec::new();
    for v in [0u16, 1, platform, encoding] {
        cmap.extend_from_slice(&v.to_be_bytes());
    }
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&sub);

    let tables = u16::from_be_bytes([font[4], font[5]]) as usize;
    let mut records: Vec<([u8; 4], Vec<u8>)> = (0..tables)
        .map(|i| {
            let r = &font[12 + i * 16..28 + i * 16];
            let offset = u32::from_be_bytes([r[8], r[9], r[10], r[11]]) as usize;
            let len = u32::from_be_bytes([r[12], r[13], r[14], r[15]]) as usize;
            ([r[0], r[1], r[2], r[3]], font[offset..offset + len].to_vec())
        })
        .filter(|(tag, _)| tag != b"cmap")
        .collect();
    records.push((*b"cmap", cmap));
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let n = records.len();
    let mut out = font[..4].to_vec();
    let mut search = 1usize;
    while search * 2 <= n {
        search *= 2;
    }
    for v in [n as u16, (search * 16) as u16, search.trailing_zeros() as u16, ((n - search) * 16) as u16] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut offset = 12 + n * 16;
    let mut body = Vec::new();
    for (tag, data) in &records {
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(data).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        offset = 12 + n * 16 + body.len();
    }
    out.extend_from_slice(&body);
    out
}

fn real(v: f64) -> String {
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn hex(codes: &[u16], two_byte: bool) -> String {
    let mut s = String::from("<");
    for c in codes {
        if two_byte {
            s.push_str(&format!("{c:04X}"));
        } else {
            s.push_str(&format!("{:02X}", *c as u8));
        }
    }
    s.push('>');
    s
}

/// A page document under construction.
struct Pdf {
    doc: Document,
    pages: ObjectId,
    fonts: Dictionary,
    xobjects: Dictionary,
}

impl Pdf {
    fn new() -> Self {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        Pdf { doc, pages, fonts: Dictionary::new(), xobjects: Dictionary::new() }
    }

    fn add_font(&mut self, name: &str, font: ObjectId) {
        self.fonts.set(name, Object::Reference(font));
    }

    fn stream(&mut self, dict: Dictionary, data: Vec<u8>) -> ObjectId {
        let mut stream = Stream::new(dict, data);
        let _ = stream.compress();
        self.doc.add_object(stream)
    }

    fn descriptor(&mut self, face: &Face, base: &str, flags: i64, file: ObjectId) -> ObjectId {
        let dict = dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => Object::Name(base.as_bytes().to_vec()),
            "Flags" => flags,
            "FontBBox" => vec![Object::Integer(-200), Object::Integer(-300), Object::Integer(1200), Object::Integer(1000)],
            "ItalicAngle" => 0,
            "Ascent" => face.ascent().round() as i64,
            "Descent" => face.descent().round() as i64,
            "CapHeight" => 700,
            "StemV" => 80,
            "FontFile2" => Object::Reference(file),
        };
        self.doc.add_object(dict)
    }

    /// Write the page (`content`) and finish the document.
    fn finish(mut self, content: &str) -> Vec<u8> {
        let content_id = self.stream(Dictionary::new(), content.as_bytes().to_vec());
        let mut resources = Dictionary::new();
        if !self.fonts.is_empty() {
            resources.set("Font", Object::Dictionary(self.fonts.clone()));
        }
        if !self.xobjects.is_empty() {
            resources.set("XObject", Object::Dictionary(self.xobjects.clone()));
        }
        let page = self.doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(self.pages),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => resources,
            "Contents" => Object::Reference(content_id),
        });
        self.doc.objects.insert(self.pages, Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page)],
            "Count" => 1,
        }));
        let catalog = self.doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => Object::Reference(self.pages) });
        self.doc.trailer.set("Root", Object::Reference(catalog));
        let mut out = Vec::new();
        self.doc.save_to(&mut out).expect("save");
        out
    }
}

fn distinct(text: &str) -> Vec<char> {
    let mut seen = Vec::new();
    for c in text.chars() {
        if !seen.contains(&c) {
            seen.push(c);
        }
    }
    seen
}

fn all_text() -> String {
    LINES.join("")
}

/// Lines at 72 pt from the left, from y = 700 down by 24.
fn line_y(i: usize) -> f64 {
    700.0 - 24.0 * i as f64
}

// ------------------------------------------------------------- the samples

fn identity_h_no_tounicode() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSerif-Regular.ttf"));
    let chars = distinct(&all_text());
    let gids: Vec<u16> = chars.iter().map(|c| face.gid(*c)).collect();
    let (font, map) = subset(&face, &gids);
    let mut pdf = Pdf::new();
    let file = pdf.stream(dictionary! { "Length1" => font.len() as i64 }, font);
    let descriptor = pdf.descriptor(&face, "ABCDEF+LiberationSerif", 6, file);
    let widths: Vec<Object> = map.iter().map(|(old, new)| (*new, face.width(*old))).collect::<BTreeMap<_, _>>().into_iter().flat_map(|(new, w)| vec![Object::Integer(i64::from(new)), Object::Array(vec![Object::Real(w as f32)])]).collect();
    let cid = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "ABCDEF+LiberationSerif",
        "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0 },
        "FontDescriptor" => Object::Reference(descriptor), "CIDToGIDMap" => "Identity", "DW" => 500, "W" => widths,
    });
    let font = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "ABCDEF+LiberationSerif", "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(cid)],
    });
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 13 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        let codes: Vec<u16> = line.chars().map(|c| map[&face.gid(c)]).collect();
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), hex(&codes, true)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

/// A deterministic shuffle of `0..n`.
fn shuffled(n: usize, seed: u64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    let mut state = seed;
    for i in (1..n).rev() {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let j = (state >> 33) as usize % (i + 1);
        order.swap(i, j);
    }
    order
}

fn symbolic_scrambled() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let chars = distinct(&all_text());
    let order = shuffled(chars.len(), 7);
    // Character -> scrambled one-byte code from 0x21.
    let code_of: BTreeMap<char, u16> = chars.iter().enumerate().map(|(i, c)| (*c, 0x21 + order[i] as u16)).collect();
    let gids: Vec<u16> = chars.iter().map(|c| face.gid(*c)).collect();
    let (font, map) = subset(&face, &gids);
    let entries: Vec<(u16, u16)> = chars.iter().map(|c| (0xF000 + code_of[c], map[&face.gid(*c)])).collect();
    let font = with_cmap(&font, &entries, 3, 0);
    let mut pdf = Pdf::new();
    let file = pdf.stream(dictionary! { "Length1" => font.len() as i64 }, font);
    let descriptor = pdf.descriptor(&face, "QWERTY+Scrambled", 4, file);
    let first = 0x21i64;
    let last = 0x21 + chars.len() as i64 - 1;
    let mut widths = vec![Object::Integer(0); (last - first + 1) as usize];
    for c in &chars {
        widths[(code_of[c] as i64 - first) as usize] = Object::Real(face.width(face.gid(*c)) as f32);
    }
    let font = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => "QWERTY+Scrambled",
        "FirstChar" => first, "LastChar" => last, "Widths" => widths, "FontDescriptor" => Object::Reference(descriptor),
    });
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 12 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        let codes: Vec<u16> = line.chars().map(|c| code_of[&c]).collect();
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), hex(&codes, false)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

/// PDF path operators for a glyph outline in 1000-unit glyph space.
struct PathOut {
    ops: String,
    scale: f64,
    last: (f64, f64),
}

impl ttf_parser::OutlineBuilder for PathOut {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = (f64::from(x) * self.scale, f64::from(y) * self.scale);
        self.ops.push_str(&format!("{} {} m\n", real(x), real(y)));
        self.last = (x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = (f64::from(x) * self.scale, f64::from(y) * self.scale);
        self.ops.push_str(&format!("{} {} l\n", real(x), real(y)));
        self.last = (x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (x1, y1) = (f64::from(x1) * self.scale, f64::from(y1) * self.scale);
        let (x, y) = (f64::from(x) * self.scale, f64::from(y) * self.scale);
        let (x0, y0) = self.last;
        let c1 = (x0 + 2.0 / 3.0 * (x1 - x0), y0 + 2.0 / 3.0 * (y1 - y0));
        let c2 = (x + 2.0 / 3.0 * (x1 - x), y + 2.0 / 3.0 * (y1 - y));
        self.ops.push_str(&format!("{} {} {} {} {} {} c\n", real(c1.0), real(c1.1), real(c2.0), real(c2.1), real(x), real(y)));
        self.last = (x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let s = self.scale;
        let p = |v: f32| real(f64::from(v) * s);
        self.ops.push_str(&format!("{} {} {} {} {} {} c\n", p(x1), p(y1), p(x2), p(y2), p(x), p(y)));
        self.last = (f64::from(x) * s, f64::from(y) * s);
    }
    fn close(&mut self) {
        self.ops.push_str("h\n");
    }
}

fn type3(named: bool) -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSerif-Bold.ttf"));
    let chars = distinct(&all_text());
    let mut pdf = Pdf::new();
    let mut procs = Dictionary::new();
    let mut differences = vec![Object::Integer(32)];
    let mut widths = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        let gid = face.gid(*c);
        let width = face.width(gid);
        let mut out = PathOut { ops: String::new(), scale: 1000.0 / face.upem, last: (0.0, 0.0) };
        let bbox = face.face().outline_glyph(ttf_parser::GlyphId(gid), &mut out);
        let (llx, lly, urx, ury) = bbox.map_or((0.0, 0.0, 0.0, 0.0), |b| {
            let s = 1000.0 / face.upem;
            (f64::from(b.x_min) * s, f64::from(b.y_min) * s, f64::from(b.x_max) * s, f64::from(b.y_max) * s)
        });
        let body = format!("{} 0 {} {} {} {} d1\n{}f\n", real(width), real(llx), real(lly), real(urx), real(ury), out.ops);
        let name = if named {
            glyph_name(*c)
        } else {
            format!("c{}", i + 1)
        };
        let proc_id = pdf.stream(Dictionary::new(), body.into_bytes());
        procs.set(name.as_bytes(), Object::Reference(proc_id));
        differences.push(Object::Name(name.into_bytes()));
        widths.push(Object::Real(width as f32));
    }
    let font = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type3",
        "FontBBox" => vec![Object::Integer(-200), Object::Integer(-300), Object::Integer(1200), Object::Integer(1000)],
        "FontMatrix" => vec![0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into()],
        "CharProcs" => procs,
        "Encoding" => dictionary! { "Type" => "Encoding", "Differences" => differences },
        "FirstChar" => 32, "LastChar" => 32 + chars.len() as i64 - 1, "Widths" => widths,
    });
    pdf.add_font("T1", font);
    let mut content = String::from("BT /T1 13 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        let codes: Vec<u16> = line.chars().map(|c| 32 + chars.iter().position(|d| *d == c).unwrap() as u16).collect();
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), hex(&codes, false)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

fn glyph_name(c: char) -> String {
    match c {
        ' ' => "space".into(),
        '.' => "period".into(),
        ',' => "comma".into(),
        '!' => "exclam".into(),
        '0' => "zero".into(),
        '1' => "one".into(),
        '2' => "two".into(),
        '3' => "three".into(),
        '4' => "four".into(),
        '5' => "five".into(),
        '6' => "six".into(),
        '7' => "seven".into(),
        '8' => "eight".into(),
        '9' => "nine".into(),
        c if c.is_ascii_alphabetic() => c.to_string(),
        c => format!("uni{:04X}", c as u32),
    }
}

/// A subset TrueType font with a (3,1) cmap, `encoding` as its /Encoding,
/// codes from `code_of`.
fn simple_truetype(pdf: &mut Pdf, face: &Face, base: &str, chars: &[char], code_of: &BTreeMap<char, u16>, encoding: Object, flags: i64) -> ObjectId {
    let gids: Vec<u16> = chars.iter().map(|c| face.gid(*c)).collect();
    let (font, map) = subset(face, &gids);
    let entries: Vec<(u16, u16)> = chars.iter().map(|c| (*c as u16, map[&face.gid(*c)])).collect();
    let font = with_cmap(&font, &entries, 3, 1);
    let file = pdf.stream(dictionary! { "Length1" => font.len() as i64 }, font);
    let descriptor = pdf.descriptor(face, base, flags, file);
    let first = i64::from(*code_of.values().min().unwrap());
    let last = i64::from(*code_of.values().max().unwrap());
    let mut widths = vec![Object::Integer(0); (last - first + 1) as usize];
    for c in chars {
        widths[(i64::from(code_of[c]) - first) as usize] = Object::Real(face.width(face.gid(*c)) as f32);
    }
    let mut dict = dictionary! {
        "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => Object::Name(base.as_bytes().to_vec()),
        "FirstChar" => first, "LastChar" => last, "Widths" => widths, "FontDescriptor" => Object::Reference(descriptor),
    };
    if !matches!(encoding, Object::Null) {
        dict.set("Encoding", encoding);
    }
    pdf.doc.add_object(dict)
}

fn winansi(pdf: &mut Pdf, face: &Face, base: &str, text: &str) -> ObjectId {
    let chars = distinct(text);
    let code_of: BTreeMap<char, u16> = chars.iter().map(|c| (*c, *c as u16)).collect();
    simple_truetype(pdf, face, base, &chars, &code_of, Object::Name(b"WinAnsiEncoding".to_vec()), 32)
}

fn literal(text: &str) -> String {
    let mut s = String::from("(");
    for c in text.chars() {
        match c {
            '(' | ')' | '\\' => {
                s.push('\\');
                s.push(c);
            }
            c => s.push(c),
        }
    }
    s.push(')');
    s
}

fn differences_control_codes() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let chars = distinct(&all_text());
    let code_of: BTreeMap<char, u16> = chars.iter().enumerate().map(|(i, c)| (*c, 1 + i as u16)).collect();
    let mut differences = vec![Object::Integer(1)];
    differences.extend(chars.iter().map(|c| Object::Name(glyph_name(*c).into_bytes())));
    let encoding = Object::Dictionary(dictionary! { "Type" => "Encoding", "BaseEncoding" => "WinAnsiEncoding", "Differences" => differences });
    let mut pdf = Pdf::new();
    let font = simple_truetype(&mut pdf, &face, "XYZABC+LiberationSans", &chars, &code_of, encoding, 32);
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 12 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        let codes: Vec<u16> = line.chars().map(|c| code_of[&c]).collect();
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), hex(&codes, false)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

fn glyph_per_tj() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let mut pdf = Pdf::new();
    let font = winansi(&mut pdf, &face, "GHIJKL+LiberationSans", &all_text());
    pdf.add_font("F1", font);
    let size = 12.0;
    let mut content = String::from("BT /F1 12 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        let mut x = 72.0;
        for c in line.chars() {
            let w = face.width(face.gid(c)) / 1000.0 * size;
            if c != ' ' {
                content.push_str(&format!("1 0 0 1 {} {} Tm {} Tj\n", real(x), line_y(i), literal(&c.to_string())));
            }
            x += w;
        }
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

fn tj_kerning() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSerif-Regular.ttf"));
    let mut pdf = Pdf::new();
    let font = winansi(&mut pdf, &face, "MNOPQR+LiberationSerif", &all_text());
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 12 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        // Kerning between letters, word gaps as numbers (no space glyph).
        let mut array = String::from("[");
        for (k, word) in line.split(' ').enumerate() {
            if k > 0 {
                array.push_str(" -280 ");
            }
            for (j, c) in word.chars().enumerate() {
                if j > 0 && j % 2 == 0 {
                    array.push_str(" 15 ");
                }
                array.push_str(&literal(&c.to_string()));
            }
        }
        array.push(']');
        let spacing = if i == 2 { "1.6 Tc " } else { "0 Tc " };
        content.push_str(&format!("{spacing}1 0 0 1 72 {} Tm {array} TJ\n", line_y(i)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

fn text_state() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let mut pdf = Pdf::new();
    let extra = "E = mc2 and x2 + y2 = z2";
    let font = winansi(&mut pdf, &face, "STUVWX+LiberationSans", &format!("{}{extra}", all_text()));
    pdf.add_font("F1", font);
    let content = format!(
        "BT /F1 12 Tf\n60 Tz 1 0 0 1 72 700 Tm {} Tj\n160 Tz 1 0 0 1 72 676 Tm {} Tj\n100 Tz 3 Tc 1 0 0 1 72 652 Tm {} Tj\n0 Tc 1 0 0 1 72 628 Tm (E = mc) Tj 5 Ts 8 Tf (2) Tj 0 Ts 12 Tf ( and x) Tj 5 Ts 8 Tf (2) Tj 0 Ts 12 Tf ( + y) Tj 5 Ts 8 Tf (2) Tj 0 Ts 12 Tf ( = z) Tj 5 Ts 8 Tf (2) Tj 0 Ts\nET\n",
        literal(LINES[0]),
        literal(LINES[1]),
        literal(LINES[2]),
    );
    // A Tw line: word spacing applies to the space glyphs.
    let content = format!("{content}BT /F1 12 Tf 6 Tw 1 0 0 1 72 604 Tm {} Tj ET\n", literal("Word spacing stretches these words apart."));
    let mut truth: Vec<String> = LINES.iter().map(|s| s.to_string()).collect();
    truth.push(extra.into());
    truth.push("Word spacing stretches these words apart.".into());
    (pdf.finish(&content), truth)
}

fn rotated_skewed_vertical() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let mut pdf = Pdf::new();
    let vertical = "VERTICAL";
    let font = winansi(&mut pdf, &face, "ROTATE+LiberationSans", &format!("{}{vertical}", all_text()));
    pdf.add_font("F1", font);
    // Identity-V of the same face for the vertical column.
    let chars = distinct(vertical);
    let gids: Vec<u16> = chars.iter().map(|c| face.gid(*c)).collect();
    let (sub, map) = subset(&face, &gids);
    let file = pdf.stream(dictionary! { "Length1" => sub.len() as i64 }, sub);
    let descriptor = pdf.descriptor(&face, "VERTIC+LiberationSans", 32, file);
    let cid = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "VERTIC+LiberationSans",
        "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0 },
        "FontDescriptor" => Object::Reference(descriptor), "CIDToGIDMap" => "Identity", "DW" => 1000,
    });
    let mut cmap = String::from("/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /V def 1 begincodespacerange <0000> <FFFF> endcodespacerange\n");
    cmap.push_str(&format!("{} beginbfchar\n", map.len()));
    for c in &chars {
        cmap.push_str(&format!("<{:04X}> <{:04X}>\n", map[&face.gid(*c)], *c as u32));
    }
    cmap.push_str("endbfchar endcmap CMapName currentdict /CMap defineresource pop end end\n");
    let to_unicode = pdf.stream(Dictionary::new(), cmap.into_bytes());
    let v = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "VERTIC+LiberationSans", "Encoding" => "Identity-V",
        "DescendantFonts" => vec![Object::Reference(cid)], "ToUnicode" => Object::Reference(to_unicode),
    });
    pdf.add_font("V1", v);
    let codes: Vec<u16> = vertical.chars().map(|c| map[&face.gid(c)]).collect();
    let (s30, c30) = (30f64.to_radians().sin(), 30f64.to_radians().cos());
    let content = format!(
        "BT /F1 12 Tf\n0 1 -1 0 560 120 Tm {} Tj\n{} {} {} {} 72 500 Tm {} Tj\n1 0 0.45 1 72 700 Tm {} Tj\nET\nBT /V1 16 Tf 1 0 0 1 500 720 Tm {} Tj ET\n",
        literal(LINES[0]),
        real(c30),
        real(s30),
        real(-s30),
        real(c30),
        literal(LINES[1]),
        literal(LINES[2]),
        hex(&codes, true),
    );
    (pdf.finish(&content), vec![LINES[0].into(), LINES[1].into(), LINES[2].into(), vertical.into()])
}

fn forms_clips() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSerif-Regular.ttf"));
    let mut pdf = Pdf::new();
    let font = winansi(&mut pdf, &face, "FORMSS+LiberationSerif", &all_text());
    let fonts = dictionary! { "F1" => Object::Reference(font) };
    let inner = pdf.stream(
        dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 500.into(), 40.into()], "Resources" => dictionary! { "Font" => fonts.clone() } },
        format!("BT /F1 12 Tf 0 10 Td {} Tj ET", literal(LINES[1])).into_bytes(),
    );
    let outer = pdf.stream(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 500.into(), 80.into()],
            "Resources" => dictionary! { "Font" => fonts.clone(), "XObject" => dictionary! { "Fi" => Object::Reference(inner) } },
        },
        format!("BT /F1 12 Tf 0 50 Td {} Tj ET q 1 0 0 1 0 0 cm /Fi Do Q", literal(LINES[0])).into_bytes(),
    );
    pdf.add_font("F1", font);
    pdf.xobjects.set("Fo", Object::Reference(outer));
    // The third line under a clip that cuts the bottom of its letters.
    let content = format!("q 1 0 0 1 72 600 cm /Fo Do Q\nq 60 553 480 30 re W n BT /F1 12 Tf 1 0 0 1 72 550 Tm {} Tj ET Q\n", literal(LINES[2]));
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

/// A grey page image of `lines` rendered by the engine at `dpi`, with the
/// `Tm`s of its lines.
fn scanned_lines(lines: &[&str], dpi: u32) -> (u32, u32, Vec<u8>) {
    let face = Face::new(font_bytes("LiberationSerif-Regular.ttf"));
    let mut pdf = Pdf::new();
    let font = winansi(&mut pdf, &face, "SCANNN+LiberationSerif", &lines.concat());
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 13 Tf\n");
    for (i, line) in lines.iter().enumerate() {
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), literal(line)));
    }
    content.push_str("ET\n");
    let bytes = pdf.finish(&content);
    let engine = wellfriendpdf_engine::ContentEngine::open_bytes(bytes).unwrap();
    let raw = engine.render_page(1, dpi).unwrap().into_raw_image();
    let channels = usize::from(raw.channels);
    let mut grey = Vec::with_capacity(raw.width as usize * raw.height as usize);
    for (i, px) in raw.pixels.chunks_exact(channels).enumerate() {
        let l = if channels >= 3 { (u32::from(px[0]) * 77 + u32::from(px[1]) * 150 + u32::from(px[2]) * 29) >> 8 } else { u32::from(px[0]) };
        // Paper tone and a little deterministic noise, as a scanner leaves.
        let noise = ((i as u32).wrapping_mul(2654435761) >> 28) as i32 - 8;
        grey.push((l as i32 * 235 / 255 + 12 + noise / 3).clamp(0, 255) as u8);
    }
    (raw.width, raw.height, grey)
}

fn ocr_layer() -> (Vec<u8>, Vec<String>) {
    let (w, h, grey) = scanned_lines(&LINES, 150);
    let face = Face::new(font_bytes("LiberationSerif-Regular.ttf"));
    let mut pdf = Pdf::new();
    let image = pdf.stream(dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 }, grey);
    pdf.xobjects.set("Scan", Object::Reference(image));
    let font = winansi(&mut pdf, &face, "GLYPHL+LiberationSerif", &all_text());
    pdf.add_font("F1", font);
    let mut content = String::from("q 612 0 0 792 0 0 cm /Scan Do Q\nBT 3 Tr /F1 13 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), literal(line)));
    }
    content.push_str("ET\n");
    (pdf.finish(&content), LINES.iter().map(|s| s.to_string()).collect())
}

fn fake_bold() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let heading = "Annual Report 2026";
    let mut pdf = Pdf::new();
    let font = winansi(&mut pdf, &face, "BOLDFA+LiberationSans", &format!("{}{heading}", all_text()));
    pdf.add_font("F1", font);
    let mut content = String::from("BT /F1 20 Tf\n");
    for dx in [0.0, 0.35, 0.7] {
        content.push_str(&format!("1 0 0 1 {} 740 Tm {} Tj\n", real(72.0 + dx), literal(heading)));
    }
    content.push_str("/F1 12 Tf\n");
    for (i, line) in LINES.iter().enumerate() {
        content.push_str(&format!("1 0 0 1 72 {} Tm {} Tj\n", line_y(i), literal(line)));
    }
    content.push_str("ET\n");
    let mut truth = vec![heading.to_string()];
    truth.extend(LINES.iter().map(|s| s.to_string()));
    (pdf.finish(&content), truth)
}

fn broken_producer() -> (Vec<u8>, Vec<String>) {
    let face = Face::new(font_bytes("LiberationSans-Regular.ttf"));
    let chars = distinct(&all_text());
    let order = shuffled(chars.len(), 11);
    let code_of: BTreeMap<char, u16> = chars.iter().enumerate().map(|(i, c)| (*c, 0x21 + order[i] as u16)).collect();
    let gids: Vec<u16> = chars.iter().map(|c| face.gid(*c)).collect();
    let (font, map) = subset(&face, &gids);
    let entries: Vec<(u16, u16)> = chars.iter().map(|c| (0xF000 + code_of[c], map[&face.gid(*c)])).collect();
    let font = with_cmap(&font, &entries, 3, 0);
    let mut pdf = Pdf::new();
    let file = pdf.stream(dictionary! { "Length1" => font.len() as i64 }, font);
    let descriptor = pdf.descriptor(&face, "BROKEN+Producer", 4, file);
    // A ToUnicode for only the first half of the characters.
    let mut cmap = String::from("/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Partial def 1 begincodespacerange <00> <FF> endcodespacerange\n");
    let half: Vec<&char> = chars.iter().take(chars.len() / 2).collect();
    cmap.push_str(&format!("{} beginbfchar\n", half.len()));
    for c in &half {
        cmap.push_str(&format!("<{:02X}> <{:04X}>\n", code_of[c], **c as u32));
    }
    cmap.push_str("endbfchar endcmap CMapName currentdict /CMap defineresource pop end end\n");
    let to_unicode = pdf.stream(Dictionary::new(), cmap.into_bytes());
    let first = 0x21i64;
    let last = 0x21 + chars.len() as i64 - 1;
    let mut widths = vec![Object::Integer(0); (last - first + 1) as usize];
    for c in &chars {
        widths[(code_of[c] as i64 - first) as usize] = Object::Real(face.width(face.gid(*c)) as f32);
    }
    let font = pdf.doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => "BROKEN+Producer",
        "FirstChar" => first, "LastChar" => last, "Widths" => widths, "FontDescriptor" => Object::Reference(descriptor),
        "ToUnicode" => Object::Reference(to_unicode),
    });
    pdf.add_font("F1", font);
    // Font and position set outside BT; a later BT reuses the font.
    let mut content = String::from("/F1 12 Tf 14 TL\nBT 72 700 Td ");
    for (i, line) in LINES.iter().enumerate() {
        let codes: Vec<u16> = line.chars().map(|c| code_of[&c]).collect();
        if i == 1 {
            content.push_str("ET BT 72 676 Td ");
        }
        if i == 2 {
            content.push_str("0 -24 Td ");
        }
        content.push_str(&format!("{} Tj\n", hex(&codes, false)));
    }
    content.push_str("ET\n");
    let mut bytes = pdf.finish(&content);
    // Break the xref offsets: readers must repair the file.
    if let Some(at) = bytes.windows(4).rposition(|w| w == b"xref") {
        let tail = String::from_utf8_lossy(&bytes[at..]).replace(" 00000 n", " 00000 n").replacen("0000000", "0000001", 3);
        bytes.truncate(at);
        bytes.extend_from_slice(tail.as_bytes());
    }
    (bytes, LINES.iter().map(|s| s.to_string()).collect())
}

/// Shaped text through the engine's authoring (with its ToUnicode).
fn shaped(font: &[u8], lines: &[&str], rtl: bool) -> Vec<u8> {
    use wellfriendpdf_engine::{AuthorPageSize, Color, ParagraphStyle, PdfBuilder, TextAlign, TextStyle};
    let mut builder = PdfBuilder::new();
    let face = builder.register_font_bytes("Sample", font.to_vec()).expect("font registers");
    let page = builder.add_page(AuthorPageSize::custom(612.0, 792.0));
    let style = TextStyle::new(face, 18.0).fill(Color::device_rgb(0.0, 0.0, 0.0));
    let paragraph = ParagraphStyle::new().align(if rtl { TextAlign::Right } else { TextAlign::Left });
    for (i, line) in lines.iter().enumerate() {
        page.draw_paragraph(line, 72.0, 700.0 - 36.0 * i as f64, 468.0, &style, &paragraph).expect("draws");
    }
    builder.to_bytes().expect("pdf")
}

/// A government certificate as an older web form generator writes it:
/// Assamese headings (shaped Bengali script), English fields, the district
/// line drawn three times with small offsets (fake bold), and the values
/// drawn before their labels (content order is not reading order).
fn certificate(bengali: &[u8]) -> (Vec<u8>, Vec<String>) {
    use wellfriendpdf_engine::{AuthorPageSize, Color, PdfBuilder, TextStyle};
    let mut builder = PdfBuilder::new();
    let assamese = builder.register_font_bytes("Assamese", bengali.to_vec()).expect("font registers");
    let bold = builder.register_font_bytes("SerifBold", font_bytes("LiberationSerif-Bold.ttf")).expect("font registers");
    let body = builder.register_font_bytes("Serif", font_bytes("LiberationSerif-Regular.ttf")).expect("font registers");
    let page = builder.add_page(AuthorPageSize::custom(595.0, 842.0));
    let black = Color::device_rgb(0.0, 0.0, 0.0);
    let heading_as = ["অসম চৰকাৰ", "উপায়ুক্তৰ কাৰ্যালয়", "আয়ৰ প্ৰমাণ পত্ৰ"];
    for (i, line) in heading_as.iter().enumerate() {
        page.draw_text(*line, 200.0, 780.0 - 26.0 * i as f64, &TextStyle::new(assamese, 16.0).fill(black.clone())).expect("draws");
    }
    let district = "OFFICE OF THE DEPUTY COMMISSIONER, NAGAON DISTRICT";
    for dx in [0.0, 0.5, 1.1] {
        page.draw_text(district, 90.0 + dx, 690.0, &TextStyle::new(bold, 13.0).fill(black.clone())).expect("draws");
    }
    page.draw_text("INCOME CERTIFICATE", 220.0, 664.0, &TextStyle::new(bold, 14.0).fill(black.clone())).expect("draws");
    let fields = [("Name", "Rina Das"), ("Village", "Kampur"), ("Annual income", "Rs. 84,000"), ("Issued on", "12 March 2026")];
    // Values first, labels after: the producer fills the form, then prints its labels.
    for (i, (_, value)) in fields.iter().enumerate() {
        page.draw_text(*value, 260.0, 600.0 - 22.0 * i as f64, &TextStyle::new(body, 12.0).fill(black.clone())).expect("draws");
    }
    for (i, (label, _)) in fields.iter().enumerate() {
        page.draw_text(format!("{label}:"), 90.0, 600.0 - 22.0 * i as f64, &TextStyle::new(bold, 12.0).fill(black.clone())).expect("draws");
    }
    page.draw_text("প্ৰমাণ পত্ৰখন সঠিক বুলি প্ৰমাণিত কৰা হয়", 90.0, 480.0, &TextStyle::new(assamese, 13.0).fill(black.clone())).expect("draws");
    let bytes = builder.to_bytes().expect("pdf");
    let mut truth: Vec<String> = heading_as.iter().map(|s| s.to_string()).collect();
    truth.push(district.into());
    truth.push("INCOME CERTIFICATE".into());
    for (label, value) in fields {
        truth.push(format!("{label}: {value}"));
    }
    truth.push("প্ৰমাণ পত্ৰখন সঠিক বুলি প্ৰমাণিত কৰা হয়".into());
    (bytes, truth)
}

fn without_to_unicode(bytes: &[u8]) -> Vec<u8> {
    let mut doc = Document::load_mem(bytes).unwrap();
    for object in doc.objects.values_mut() {
        if let Ok(dict) = object.as_dict_mut() {
            if dict.get(b"Type").and_then(Object::as_name).ok() == Some(b"Font".as_slice()) {
                dict.remove(b"ToUnicode");
            }
        }
    }
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = PathBuf::from(args.first().expect("usage: ugly_corpus OUT_DIR [--fonts DIR]"));
    let fonts = args.iter().position(|a| a == "--fonts").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    std::fs::create_dir_all(&out).unwrap();
    // name, bytes, truth lines, word to replace, replacement.
    let mut samples: Vec<(String, Vec<u8>, Vec<String>, &str, &str)> = Vec::new();
    let mut add = |name: &str, (bytes, truth): (Vec<u8>, Vec<String>), word: &'static str, with: &'static str| {
        samples.push((name.to_owned(), bytes, truth, word, with));
    };
    add("identity-h-no-tounicode", identity_h_no_tounicode(), "quick", "brisk");
    add("symbolic-scrambled", symbolic_scrambled(), "quick", "brisk");
    add("type3-unnamed", type3(false), "quick", "brisk");
    add("type3-named", type3(true), "quick", "brisk");
    add("differences-control-codes", differences_control_codes(), "quick", "brisk");
    add("glyph-per-tj", glyph_per_tj(), "quick", "brisk");
    add("tj-kerning", tj_kerning(), "quick", "brisk");
    add("text-state", text_state(), "quick", "brisk");
    add("rotated-skewed-vertical", rotated_skewed_vertical(), "quick", "brisk");
    add("forms-clips", forms_clips(), "quick", "brisk");
    add("ocr-layer", ocr_layer(), "quick", "brisk");
    add("fake-bold", fake_bold(), "quick", "brisk");
    add("broken-producer", broken_producer(), "quick", "brisk");
    let arabic = ["مرحبا بالعالم الجميل", "النص العربي يكتب من اليمين"];
    let dejavu = font_bytes("DejaVuSans.ttf");
    let bytes = shaped(&dejavu, &arabic, true);
    add("arabic", (bytes.clone(), arabic.iter().map(|s| s.to_string()).collect()), "بالعالم", "بالكون");
    add("arabic-no-tounicode", (without_to_unicode(&bytes), arabic.iter().map(|s| s.to_string()).collect()), "بالعالم", "بالكون");
    if let Some(dir) = &fonts {
        let find = |stem: &str| ["ttf", "otf"].iter().map(|e| dir.join(format!("{stem}.{e}"))).find(|p| p.exists());
        if let Some(path) = find("NotoSansDevanagari-Regular") {
            let lines = ["नमस्ते दुनिया क्षमा करें", "हिन्दी में लिखा गया पाठ"];
            let bytes = shaped(&std::fs::read(path).unwrap(), &lines, false);
            add("devanagari", (bytes.clone(), lines.iter().map(|s| s.to_string()).collect()), "दुनिया", "संसार");
            add("devanagari-no-tounicode", (without_to_unicode(&bytes), lines.iter().map(|s| s.to_string()).collect()), "दुनिया", "संसार");
        }
        if let Some(path) = find("NotoSansBengali-Regular") {
            let (bytes, truth) = certificate(&std::fs::read(path).unwrap());
            add("certificate-assamese", (bytes.clone(), truth.clone()), "Kampur", "Raha");
            add("certificate-assamese-edit-as", (bytes, truth), "চৰকাৰ", "চৰকাৰৰ");
        }
        if let Some(path) = find("NotoSansSC-Regular") {
            let lines = ["你好世界，这是中文文本。", "编辑器必须读懂每一个字。"];
            let bytes = shaped(&std::fs::read(path).unwrap(), &lines, false);
            add("cjk", (bytes.clone(), lines.iter().map(|s| s.to_string()).collect()), "世界", "天下");
            add("cjk-no-tounicode", (without_to_unicode(&bytes), lines.iter().map(|s| s.to_string()).collect()), "世界", "天下");
        }
    }
    // A real paper whose words are placed by TJ offsets without space glyphs.
    let tracemonkey = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../engine/tests/fixtures/tracemonkey.pdf")).expect("fixture");
    samples.push((
        "tracemonkey".into(),
        tracemonkey,
        vec![
            "Dynamic languages such as JavaScript are more difficult to compile than statically typed ones.".into(),
            "Since no concrete type information is available, traditional compilers need to emit generic code".into(),
        ],
        "compile",
        "compute",
    ));
    let mut truth = Vec::new();
    for (name, bytes, lines, word, with) in &samples {
        std::fs::write(out.join(format!("{name}.pdf")), bytes).unwrap();
        truth.push(json!({ "file": format!("{name}.pdf"), "page": 1, "lines": lines, "word": word, "replacement": with }));
        println!("{name}.pdf {} bytes", bytes.len());
    }
    std::fs::write(out.join("truth.json"), serde_json::to_string_pretty(&truth).unwrap() + "\n").unwrap();
}

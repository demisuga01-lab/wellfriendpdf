//! Measures text detection and in-place editing on the ugly-text corpus
//! (`examples/ugly_corpus.rs`):
//!
//! - **read**: the share of the visible characters (`truth.json` lines,
//!   whitespace ignored) that `textLayout` reports with the right Unicode
//!   (each line aligned against the page text), and the share of reported
//!   characters that are right (duplicates from fake bold count against it);
//! - **outside**: after `replaceText` of one word, the rendered pixels that
//!   changed outside that word's line box (100 dpi);
//! - **kept**: the edited page reads back as the original text with only the
//!   word replaced (order kept), the new word starts where the old one did,
//!   on the same baseline, at the same size, and the gap to the next word is
//!   unchanged.
//!
//! ```text
//! cargo run --release -p wellfriendpdf-editor --example ugly_measure -- CORPUS_DIR [--json OUT] [--raw] [--fonts DIR]
//! ```

use std::path::PathBuf;

use serde_json::{json, Value};
use wellfriendpdf_editor::{apply_operation, EditorOperation, MemoryFonts};
use wellfriendpdf_engine::{ContentEngine, PageTextLayout};

const ENGINE_FONTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../engine/fonts");
const DPI: u32 = 100;

fn library() -> MemoryFonts {
    let mut fonts = MemoryFonts::new();
    for (id, file) in [
        ("liberation-sans-regular", "LiberationSans-Regular.ttf"),
        ("liberation-sans-bold", "LiberationSans-Bold.ttf"),
        ("liberation-serif-regular", "LiberationSerif-Regular.ttf"),
        ("liberation-serif-bold", "LiberationSerif-Bold.ttf"),
        ("liberation-mono-regular", "LiberationMono-Regular.ttf"),
        ("dejavu-sans-regular", "DejaVuSans.ttf"),
        ("noto-sans-regular", "DejaVuSans.ttf"),
    ] {
        if let Ok(bytes) = std::fs::read(format!("{ENGINE_FONTS}/{file}")) {
            fonts.insert(id, bytes);
        }
    }
    fonts
}

fn letters(text: &str) -> Vec<char> {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Characters of `needle` matched by the best alignment of it against any
/// substring of `hay` (semi-global edit distance).
fn matched(needle: &[char], hay: &[char]) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let n = needle.len();
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut best = n;
    for &h in hay {
        let mut cur = vec![0usize; n + 1];
        for i in 1..=n {
            let sub = prev[i - 1] + usize::from(needle[i - 1] != h);
            cur[i] = sub.min(prev[i] + 1).min(cur[i - 1] + 1);
        }
        best = best.min(cur[n]);
        prev = cur;
    }
    n.saturating_sub(best)
}

fn render(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>, usize)> {
    let engine = ContentEngine::open_bytes(bytes.to_vec()).ok()?;
    let raw = engine.render_page(1, DPI).ok()?.into_raw_image();
    Some((raw.width, raw.height, raw.pixels, usize::from(raw.channels)))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(args.first().expect("usage: ugly_measure CORPUS_DIR [--json OUT]"));
    let json_out = args.iter().position(|a| a == "--json").and_then(|i| args.get(i + 1)).cloned();
    let raw_mode = args.iter().any(|a| a == "--raw");
    let truth: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(dir.join("truth.json")).unwrap()).unwrap();
    let mut fonts = library();
    // Script faces for the edits of non-Latin samples (`--fonts DIR`).
    let script_fonts = args.iter().position(|a| a == "--fonts").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    if let Some(dir) = &script_fonts {
        for (id, file) in [("noto-sans-devanagari", "NotoSansDevanagari-Regular.ttf"), ("noto-sans-bengali", "NotoSansBengali-Regular.ttf"), ("noto-sans-sc", "NotoSansSC-Regular.ttf")] {
            if let Ok(bytes) = std::fs::read(dir.join(file)) {
                fonts.insert(id, bytes);
            }
        }
    }
    let mut rows = Vec::new();
    println!("{:<28} {:>6} {:>6} {:>6} {:>9} {:>8}  notes", "file", "read%", "prec%", "words%", "outside", "kept");
    for entry in &truth {
        let file = entry["file"].as_str().unwrap();
        let raw = std::fs::read(dir.join(file)).unwrap();
        // As the editor session opens it (`--raw`: the bytes as they are).
        let bytes = if raw_mode { raw } else { wellfriendpdf_editor::recognise::with_recognised_text(&raw) };
        let lines: Vec<String> = entry["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_owned()).collect();
        let mut notes = Vec::new();
        let layout = match PageTextLayout::from_bytes(&bytes, 1) {
            Ok(layout) => Some(layout),
            Err(e) => {
                notes.push(format!("layout failed: {e}"));
                None
            }
        };
        // The text as a reader reads it: the lines in reading order.
        let reading: String = layout
            .as_ref()
            .map(|l| l.reading_order.iter().map(|&i| l.text_in(l.lines[i].range)).collect::<Vec<_>>().join("
"))
            .unwrap_or_default();
        let got: Vec<char> = letters(&reading);
        // Words read as words: each truth word found as a whole token.
        let mut tokens: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for token in reading.split_whitespace() {
            *tokens.entry(token).or_default() += 1;
        }
        let truth_words: Vec<String> = lines.iter().flat_map(|l| l.split_whitespace().map(str::to_owned)).collect();
        let words_found = truth_words
            .iter()
            .filter(|w| match tokens.get_mut(w.as_str()) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            })
            .count();
        let words = 100.0 * words_found as f64 / truth_words.len().max(1) as f64;
        let expected: usize = lines.iter().map(|l| letters(l).len()).sum();
        let found: usize = lines.iter().map(|l| matched(&letters(l), &got)).sum();
        let read = 100.0 * found as f64 / expected.max(1) as f64;
        let precision = if got.is_empty() { 0.0 } else { 100.0 * (found as f64 / got.len() as f64).min(1.0) };
        if !layout.as_ref().is_some_and(|l| l.editable) {
            notes.push("not editable".into());
        }

        // Edit one word.
        let word = entry["word"].as_str().unwrap();
        let replacement = entry["replacement"].as_str().unwrap();
        let mut outside: Option<usize> = None;
        let mut kept: Option<bool> = None;
        if let Some(layout) = &layout {
            let chars: Vec<char> = layout.text.chars().collect();
            let target: Vec<char> = word.chars().collect();
            let start = (0..chars.len().saturating_sub(target.len() - 1)).find(|&i| chars[i..i + target.len()] == target[..]);
            match start {
                None => notes.push("word not found".into()),
                Some(start) => {
                    let end = start + target.len();
                    let non_latin = |c: char| !c.is_ascii();
                    let family = if file.contains("arabic") {
                        "dejavu-sans-regular"
                    } else if file.contains("devanagari") {
                        "noto-sans-devanagari"
                    } else if file.contains("cjk") {
                        "noto-sans-sc"
                    } else if replacement.chars().any(non_latin) {
                        "noto-sans-bengali"
                    } else {
                        "liberation-serif-regular"
                    };
                    let operation = EditorOperation::ReplaceText {
                        page: 1,
                        start,
                        end,
                        expected: word.to_owned(),
                        text: replacement.to_owned(),
                        fallback_font: Some(family.to_owned()),
                        overflow: Default::default(),
                    };
                    match apply_operation(&bytes, &operation, &fonts, false) {
                        Err(e) => notes.push(format!("edit refused: {} ({})", e.code, e.message.chars().take(160).collect::<String>())),
                        Ok((after, report)) => {
                            if !report.fonts_added.is_empty() {
                                notes.push(format!("font added {:?}", report.fonts_added));
                            }
                            // The edited line box (before and after), 1 pt margin.
                            let glyph = layout.glyphs.iter().find(|g| g.range[0] >= start).unwrap();
                            let line = &layout.lines[glyph.line];
                            let mut boxes = vec![line.bbox];
                            let after_layout = PageTextLayout::from_bytes(&after, 1).ok();
                            if let Some(al) = &after_layout {
                                if let Some(g) = al.glyphs.iter().find(|g| g.range[0] >= start) {
                                    boxes.push(al.lines[g.line].bbox);
                                }
                                // (c) order, place, baseline, size, gap.
                                let prefix: String = chars[..start].iter().collect();
                                let suffix: String = chars[end..].iter().collect();
                                let reads = al.text == format!("{prefix}{replacement}{suffix}");
                                let old_first = layout.glyphs.iter().find(|g| g.range[0] == start);
                                let new_first = al.glyphs.iter().find(|g| g.range[0] == start);
                                let next_old = layout.glyphs.iter().find(|g| g.range[0] >= end && !g.text.trim().is_empty());
                                let last_old = layout.glyphs.iter().rev().find(|g| g.range[1] <= end && !g.text.trim().is_empty());
                                let new_end = start + replacement.chars().count();
                                let next_new = al.glyphs.iter().find(|g| g.range[0] >= new_end && !g.text.trim().is_empty());
                                let last_new = al.glyphs.iter().rev().find(|g| g.range[1] <= new_end && !g.text.trim().is_empty());
                                let place = match (old_first, new_first) {
                                    (Some(a), Some(b)) => {
                                        (a.baseline[0][0] - b.baseline[0][0]).abs() < 0.6
                                            && (a.baseline[0][1] - b.baseline[0][1]).abs() < 0.6
                                            && (a.font_size - b.font_size).abs() < 0.05 * a.font_size
                                    }
                                    _ => false,
                                };
                                let gap = match (last_old, next_old, last_new, next_new) {
                                    (Some(lo), Some(no), Some(ln), Some(nn)) if lo.line == no.line => {
                                        let old_gap = no.baseline[0][0] - lo.baseline[1][0];
                                        let new_gap = nn.baseline[0][0] - ln.baseline[1][0];
                                        // The gap is kept, or the next word stays where it was
                                        // (absolutely placed glyphs).
                                        (old_gap - new_gap).abs() < 0.6 || ((no.baseline[0][0] - nn.baseline[0][0]).abs() < 0.3 && (no.baseline[0][1] - nn.baseline[0][1]).abs() < 0.3 && new_gap > -0.3)
                                    }
                                    _ => true,
                                };
                                if !reads {
                                    // Where the read-back text first differs.
                                    let want: Vec<char> = format!("{prefix}{replacement}{suffix}").chars().collect();
                                    let got: Vec<char> = al.text.chars().collect();
                                    let at = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(want.len().min(got.len()));
                                    let near = |t: &[char]| t[at.saturating_sub(12)..(at + 12).min(t.len())].iter().collect::<String>();
                                    notes.push(format!("reads back differently at {at}: want {:?} got {:?}", near(&want), near(&got)));
                                }
                                if !place {
                                    notes.push("moved or resized".into());
                                }
                                if !gap {
                                    notes.push("spacing changed".into());
                                }
                                kept = Some(reads && place && gap);
                            }
                            if let (Some(a), Some(b)) = (render(&bytes), render(&after)) {
                                if a.0 == b.0 && a.1 == b.1 {
                                    let scale = f64::from(DPI) / 72.0;
                                    let height = f64::from(a.1);
                                    let inside = |x: usize, y: usize| {
                                        let (px, py) = (x as f64 / scale, (height - y as f64) / scale);
                                        boxes.iter().any(|b| px >= b[0] - 1.5 && px <= b[2] + 1.5 && py >= b[1] - 1.5 && py <= b[3] + 1.5)
                                    };
                                    let mut count = 0;
                                    for y in 0..a.1 as usize {
                                        for x in 0..a.0 as usize {
                                            let i = (y * a.0 as usize + x) * a.3;
                                            if a.2[i..i + a.3] != b.2[i..i + a.3] && !inside(x, y) {
                                                count += 1;
                                            }
                                        }
                                    }
                                    outside = Some(count);
                                }
                            }
                        }
                    }
                }
            }
        }
        println!(
            "{:<28} {:>6.1} {:>6.1} {:>6.1} {:>9} {:>8}  {}",
            file.trim_end_matches(".pdf"),
            read,
            precision,
            words,
            outside.map_or("-".to_owned(), |c| c.to_string()),
            kept.map_or("-".to_owned(), |k| if k { "yes".into() } else { "no".into() }),
            notes.join("; ")
        );
        rows.push(json!({ "file": file, "read": read, "precision": precision, "words": words, "outside": outside, "kept": kept, "notes": notes, "text": layout.as_ref().map(|l| l.text.clone()) }));
    }
    if let Some(path) = json_out {
        std::fs::write(path, serde_json::to_string_pretty(&rows).unwrap()).unwrap();
    }
}

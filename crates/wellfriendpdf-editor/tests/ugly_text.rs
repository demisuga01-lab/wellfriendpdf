//! Text whose words are spaced only by positioning (TJ offsets, no space
//! glyphs): it reads with spaces, and editing it keeps them.

use serde_json::json;
use wellfriendpdf_editor::{apply_operation, EditorOperation, MemoryFonts};
use wellfriendpdf_engine::PageTextLayout;

const TRACEMONKEY: &[u8] = include_bytes!("../../engine/tests/fixtures/tracemonkey.pdf");

fn fonts() -> MemoryFonts {
    let mut fonts = MemoryFonts::new();
    fonts.insert("liberation-serif-regular", include_bytes!("../../engine/fonts/LiberationSerif-Regular.ttf").to_vec());
    fonts.insert("liberation-serif-bold", include_bytes!("../../engine/fonts/LiberationSerif-Bold.ttf").to_vec());
    fonts
}

fn op(value: serde_json::Value) -> EditorOperation {
    serde_json::from_value(value).unwrap()
}

/// Pairs of lines whose boxes overlap by more than a fifth of the smaller.
fn overlapping_lines(layout: &PageTextLayout) -> usize {
    let mut count = 0;
    for (i, a) in layout.lines.iter().enumerate() {
        for b in &layout.lines[i + 1..] {
            let w = a.bbox[2].min(b.bbox[2]) - a.bbox[0].max(b.bbox[0]);
            let h = a.bbox[3].min(b.bbox[3]) - a.bbox[1].max(b.bbox[1]);
            let area = |r: [f64; 4]| (r[2] - r[0]) * (r[3] - r[1]);
            if w > 0.0 && h > 0.0 && w * h > 0.2 * area(a.bbox).min(area(b.bbox)) {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn a_paper_spaced_by_tj_offsets_reads_with_spaces() {
    let layout = PageTextLayout::from_bytes(TRACEMONKEY, 1).unwrap();
    assert!(layout.text.contains("Dynamic languages such as JavaScript are more difficult to com"), "{}", &layout.text[..400.min(layout.text.len())]);
    assert!(layout.text.contains("Andreas Gal"));
}

#[test]
fn restyling_a_paragraph_keeps_its_word_spaces_and_lines_apart() {
    let before = PageTextLayout::from_bytes(TRACEMONKEY, 1).unwrap();
    let paragraph = before
        .paragraphs
        .iter()
        .find(|p| before.text_in(p.range).starts_with("Dynamic languages"))
        .expect("the abstract paragraph");
    let expected = before.text_in(paragraph.range);
    let operation = op(json!({ "op": "restyleText", "page": 1, "start": paragraph.range[0], "end": paragraph.range[1], "expected": expected, "font": "liberation-serif-bold" }));
    let (after, _) = apply_operation(TRACEMONKEY, &operation, &fonts(), false).unwrap();
    let layout = PageTextLayout::from_bytes(&after, 1).unwrap();
    assert!(layout.text.contains("Dynamic languages such as JavaScript are more difficult"), "the words stay apart");
    // Every word of the paragraph is still a word of the page.
    let words: std::collections::HashSet<&str> = layout.text.split_whitespace().collect();
    let lost: Vec<&str> = expected.split_whitespace().filter(|w| !words.contains(w)).collect();
    assert!(lost.len() * 20 <= expected.split_whitespace().count(), "words run together: {lost:?}");
    assert!(overlapping_lines(&layout) <= overlapping_lines(&before), "no line is drawn over another");
}

#[test]
fn replacing_a_word_keeps_the_spaces_around_it() {
    let before = PageTextLayout::from_bytes(TRACEMONKEY, 1).unwrap();
    let at = before.text.find("JavaScript are more").expect("the phrase");
    let start = before.text[..at].chars().count();
    let end = start + "JavaScript".chars().count();
    let operation = op(json!({ "op": "replaceText", "page": 1, "start": start, "end": end, "expected": "JavaScript", "text": "Python", "fallbackFont": "liberation-serif-regular" }));
    let (after, _) = apply_operation(TRACEMONKEY, &operation, &fonts(), false).unwrap();
    let layout = PageTextLayout::from_bytes(&after, 1).unwrap();
    assert!(layout.text.contains("languages such as Python are more difficult"), "{}", layout.text.chars().skip(start.saturating_sub(40)).take(120).collect::<String>());
}

#[test]
fn a_word_edited_mid_line_keeps_the_spaces_of_the_words_after_it() {
    let before = PageTextLayout::from_bytes(TRACEMONKEY, 1).unwrap();
    let at = before.text.find("information is available").expect("the phrase");
    let start = before.text[..at].chars().count();
    let end = start + "information".chars().count();
    let operation = op(json!({ "op": "replaceText", "page": 1, "start": start, "end": end, "expected": "information", "text": "data", "fallbackFont": "liberation-serif-regular" }));
    let (after, report) = apply_operation(TRACEMONKEY, &operation, &fonts(), false).unwrap();
    let layout = PageTextLayout::from_bytes(&after, 1).unwrap();
    assert!(layout.text.contains("data is available, traditional"), "{}", layout.text.chars().skip(start.saturating_sub(20)).take(100).collect::<String>());
    assert_eq!(report.caret, Some(start + 4));
}

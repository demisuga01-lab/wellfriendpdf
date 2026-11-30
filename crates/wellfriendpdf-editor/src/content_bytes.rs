//! Byte spans of a content stream's operations, so an edit can replace a
//! few operators and leave every other byte of the stream as it was.
//!
//! Decoding a stream and encoding it again is not exact: numbers pass
//! through 32-bit floats and are written in their shortest form, which can
//! move an edge by a fraction of a pixel anywhere on the page. Splicing the
//! original bytes keeps everything outside the edit identical.

use lopdf::content::{Content, Operation};

fn is_white(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | b'\0')
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

/// `[start, end)` of every operation (its first operand to the end of its
/// operator; an inline image runs to its `EI`) and the operator's name.
/// `None` when the bytes do not tokenize cleanly.
pub(crate) fn operation_spans(data: &[u8]) -> Option<Vec<(usize, usize, String)>> {
    let mut spans = Vec::new();
    let mut at = 0;
    let mut operands_start: Option<usize> = None;
    let mut depth = 0usize;
    while at < data.len() {
        let b = data[at];
        if is_white(b) {
            at += 1;
            continue;
        }
        if b == b'%' {
            while at < data.len() && data[at] != b'\n' && data[at] != b'\r' {
                at += 1;
            }
            continue;
        }
        let token_start = at;
        match b {
            b'(' => {
                let mut nesting = 0usize;
                while at < data.len() {
                    match data[at] {
                        b'\\' => at += 1,
                        b'(' => nesting += 1,
                        b')' => {
                            nesting -= 1;
                            if nesting == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    at += 1;
                }
                if at >= data.len() {
                    return None;
                }
                at += 1;
            }
            b'<' if data.get(at + 1) == Some(&b'<') => {
                depth += 1;
                at += 2;
            }
            b'>' if data.get(at + 1) == Some(&b'>') => {
                depth = depth.checked_sub(1)?;
                at += 2;
            }
            b'<' => {
                while at < data.len() && data[at] != b'>' {
                    at += 1;
                }
                if at >= data.len() {
                    return None;
                }
                at += 1;
            }
            b'[' | b'{' => {
                depth += 1;
                at += 1;
            }
            b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                at += 1;
            }
            b')' | b'>' => return None,
            b'/' => {
                at += 1;
                while at < data.len() && !is_white(data[at]) && !is_delimiter(data[at]) {
                    at += 1;
                }
            }
            _ => {
                while at < data.len() && !is_white(data[at]) && !is_delimiter(data[at]) {
                    at += 1;
                }
                let word = &data[token_start..at];
                let numeric = word.iter().all(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.'));
                let keyword = matches!(word, b"true" | b"false" | b"null");
                if !numeric && !keyword && depth == 0 {
                    let start = operands_start.take().unwrap_or(token_start);
                    let name = String::from_utf8_lossy(word).into_owned();
                    if name == "BI" {
                        // The image dictionary, `ID`, one white-space byte, the
                        // samples and `EI` after white space.
                        let id = find_word(data, at, b"ID")?;
                        let mut end = id + 3;
                        loop {
                            let ei = find_word(data, end, b"EI")?;
                            if ei > id + 2 && is_white(data[ei - 1]) {
                                end = ei + 2;
                                break;
                            }
                            end = ei + 2;
                        }
                        at = end;
                    }
                    spans.push((start, at, name));
                    continue;
                }
            }
        }
        if operands_start.is_none() {
            operands_start = Some(token_start);
        }
    }
    Some(spans)
}

/// The next `word` at or after `from` that stands alone (white space or a
/// delimiter or the data's end on both sides).
fn find_word(data: &[u8], from: usize, word: &[u8]) -> Option<usize> {
    let mut at = from;
    while at + word.len() <= data.len() {
        if &data[at..at + word.len()] == word
            && (at == 0 || is_white(data[at - 1]) || is_delimiter(data[at - 1]))
            && data.get(at + word.len()).is_none_or(|c| is_white(*c) || is_delimiter(*c))
        {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// `data` with the operations at the given indexes replaced (each by the
/// encoded operators given for it). `operations` is what the data decodes
/// to; `None` when the spans do not line up with it.
pub(crate) fn splice(data: &[u8], operations: &[Operation], replacements: &[(usize, Vec<Operation>)]) -> Option<Vec<u8>> {
    let spans = operation_spans(data)?;
    if spans.len() != operations.len() || spans.iter().zip(operations).any(|(s, o)| s.2 != o.operator) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() + 256);
    let mut at = 0;
    let mut sorted: Vec<&(usize, Vec<Operation>)> = replacements.iter().collect();
    sorted.sort_by_key(|(index, _)| *index);
    for (index, ops) in sorted {
        let (start, end, _) = spans.get(*index)?;
        if *start < at {
            return None;
        }
        out.extend_from_slice(&data[at..*start]);
        let encoded = Content { operations: ops.clone() }.encode().ok()?;
        // Separated from the neighbouring tokens whatever they are.
        out.push(b' ');
        out.extend_from_slice(&encoded);
        at = *end;
    }
    out.extend_from_slice(&data[at..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_cover_operands_strings_arrays_and_inline_images() {
        let data = b"q .24 0 0 -.24 0 792 cm BT /F1 12 Tf [(a\\)b) -120 <00410042>] TJ ET\nBI /W 2 /H 1 /CS /G /BPC 8 ID \x01EI\nEI Q % done\n/P <</MCID 3>> BDC EMC";
        let spans = operation_spans(data).unwrap();
        let names: Vec<&str> = spans.iter().map(|s| s.2.as_str()).collect();
        assert_eq!(names, ["q", "cm", "BT", "Tf", "TJ", "ET", "BI", "Q", "BDC", "EMC"]);
        assert_eq!(&data[spans[1].0..spans[1].1], b".24 0 0 -.24 0 792 cm");
        assert_eq!(&data[spans[4].0..spans[4].1], b"[(a\\)b) -120 <00410042>] TJ");
        assert!(data[spans[6].0..spans[6].1].ends_with(b"\nEI"));
        let ops = Content::decode(data).unwrap().operations;
        let out = splice(data, &ops, &[(4, vec![Operation::new("Tj", vec![lopdf::Object::string_literal("x")])])]).unwrap();
        assert!(out.starts_with(&data[..spans[4].0]) && out.ends_with(&data[spans[4].1..]), "every other byte is kept");
        let names: Vec<String> = Content::decode(&out).unwrap().operations.into_iter().map(|o| o.operator).collect();
        assert_eq!(names, ["q", "cm", "BT", "Tf", "Tj", "ET", "BI", "Q", "BDC", "EMC"]);
    }
}

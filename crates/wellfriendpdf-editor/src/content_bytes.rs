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
pub fn operation_spans(data: &[u8]) -> Option<Vec<(usize, usize, String)>> {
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
    let edits: Vec<(usize, usize, Vec<Operation>)> = replacements.iter().map(|(i, ops)| (*i, *i + 1, ops.clone())).collect();
    splice_ranges(data, operations, &edits)
}

/// `data` with the operations `[start, end)` of each edit replaced by its
/// operators (an insertion when `start == end`); edits do not overlap.
pub(crate) fn splice_ranges(data: &[u8], operations: &[Operation], edits: &[(usize, usize, Vec<Operation>)]) -> Option<Vec<u8>> {
    let spans = operation_spans(data)?;
    if spans.len() != operations.len() || spans.iter().zip(operations).any(|(s, o)| s.2 != o.operator) {
        return None;
    }
    // An inserted operator equal to one already in the stream (a moved
    // object, the state it is drawn in) is written with that operator's own
    // bytes: its numbers keep their original digits.
    let mut originals: std::collections::HashMap<String, &[u8]> = std::collections::HashMap::new();
    for (operation, span) in operations.iter().zip(&spans) {
        if !operation.operands.iter().any(|o| matches!(o, lopdf::Object::Stream(_))) {
            originals.entry(format!("{operation:?}")).or_insert(&data[span.0..span.1]);
        }
    }
    let encode = |ops: &[Operation]| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for operation in ops {
            match originals.get(&format!("{operation:?}")) {
                Some(bytes) => out.extend_from_slice(bytes),
                None => {
                    let encoded = Content { operations: vec![operation.clone()] }.encode().ok()?;
                    out.extend_from_slice(encoded.strip_suffix(b"\n").unwrap_or(&encoded));
                }
            }
            out.push(b'\n');
        }
        Some(out)
    };
    let mut out = Vec::with_capacity(data.len() + 256);
    let mut at = 0;
    let mut sorted: Vec<&(usize, usize, Vec<Operation>)> = edits.iter().collect();
    sorted.sort_by_key(|(start, _, _)| *start);
    for (first, last, ops) in sorted {
        let (start, end) = if first < last {
            (spans.get(*first)?.0, spans.get(*last - 1)?.1)
        } else {
            let position = spans.get(*first).map_or(data.len(), |s| s.0);
            (position, position)
        };
        if start < at {
            return None;
        }
        out.extend_from_slice(&data[at..start]);
        if !ops.is_empty() {
            let encoded = encode(ops)?;
            // Separated from the neighbouring tokens whatever they are.
            out.push(b' ');
            out.extend_from_slice(&encoded);
            if !encoded.last().is_some_and(|b| is_white(*b)) {
                out.push(b'\n');
            }
        }
        at = end;
    }
    out.extend_from_slice(&data[at..]);
    Some(out)
}

/// Two operations draw the same (an inline image compares by its
/// dictionary and samples, not where it was read).
fn same_operation(a: &Operation, b: &Operation, tolerance: f64) -> bool {
    if a.operator == b.operator {
        return a.operands.len() == b.operands.len() && a.operands.iter().zip(&b.operands).all(|(x, y)| same_object(x, y, tolerance));
    }
    // A rewriting writer shows every string with `TJ`: `(s) Tj` and
    // `[(s)] TJ` draw the same.
    let shown = |op: &Operation| -> Option<lopdf::Object> {
        match (op.operator.as_str(), op.operands.as_slice()) {
            ("Tj", [s @ lopdf::Object::String(..)]) => Some(s.clone()),
            ("TJ", [lopdf::Object::Array(items)]) if items.len() == 1 && matches!(items[0], lopdf::Object::String(..)) => Some(items[0].clone()),
            _ => None,
        }
    };
    tolerance > 0.0 && matches!((shown(a), shown(b)), (Some(x), Some(y)) if x == y)
}

fn number(object: &lopdf::Object) -> Option<f64> {
    match object {
        lopdf::Object::Integer(v) => Some(*v as f64),
        lopdf::Object::Real(v) => Some(f64::from(*v)),
        _ => None,
    }
}

/// Equal objects; numbers within `tolerance` (a writer that rounds every
/// number writes the same value less precisely).
fn same_object(x: &lopdf::Object, y: &lopdf::Object, tolerance: f64) -> bool {
    match (x, y) {
        (lopdf::Object::Stream(s), lopdf::Object::Stream(t)) => s.dict == t.dict && s.content == t.content,
        (lopdf::Object::Array(a), lopdf::Object::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(p, q)| same_object(p, q, tolerance)),
        _ => match (number(x), number(y)) {
            (Some(p), Some(q)) if tolerance > 0.0 => (p - q).abs() <= tolerance,
            _ => x == y,
        },
    }
}

/// The runs that differ between two operator sequences: `(a range, b
/// range)` pairs, from the longest common subsequence (after the common
/// head and tail; a very long middle is one run).
fn hunks(a: &[Operation], b: &[Operation], tolerance: f64) -> Vec<(usize, usize, usize, usize)> {
    let mut head = 0;
    while head < a.len() && head < b.len() && same_operation(&a[head], &b[head], tolerance) {
        head += 1;
    }
    let mut tail = 0;
    while tail < a.len() - head && tail < b.len() - head && same_operation(&a[a.len() - 1 - tail], &b[b.len() - 1 - tail], tolerance) {
        tail += 1;
    }
    let (a_end, b_end) = (a.len() - tail, b.len() - tail);
    let (n, m) = (a_end - head, b_end - head);
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n == 0 || m == 0 {
        return vec![(head, a_end, head, b_end)];
    }
    let (x, y) = (&a[head..a_end], &b[head..b_end]);
    // A shortest script matches equal operators greedily from the front; an
    // object moved to the start of its container (with copies of the state
    // it was drawn in) matches better from the back. The script with fewer
    // runs keeps the original operators' bytes together.
    let runs = |matched: Vec<(usize, usize)>| {
        let mut out = Vec::new();
        let (mut i, mut j) = (0, 0);
        for (mi, mj) in matched.into_iter().chain(std::iter::once((n, m))) {
            if i < mi || j < mj {
                out.push((head + i, head + mi, head + j, head + mj));
            }
            i = mi + 1;
            j = mj + 1;
        }
        out
    };
    let forward = myers(x, y, MAX_EDITS, tolerance).map(runs);
    let backward = {
        let (rx, ry): (Vec<Operation>, Vec<Operation>) = (x.iter().rev().cloned().collect(), y.iter().rev().cloned().collect());
        myers(&rx, &ry, MAX_EDITS, tolerance).map(|matched| runs(matched.into_iter().rev().map(|(i, j)| (n - 1 - i, m - 1 - j)).collect()))
    };
    match (forward, backward) {
        (Some(f), Some(b)) => if b.len() < f.len() { b } else { f },
        (Some(f), None) => f,
        (None, Some(b)) => b,
        (None, None) => vec![(head, a_end, head, b_end)],
    }
}

/// Operators inserted plus removed beyond which an edit is one run.
const MAX_EDITS: usize = 1_000;

/// The matched `(x, y)` index pairs of a shortest edit script (Myers'
/// O(ND) diff), in order; `None` when more than `limit` edits are needed.
fn myers(x: &[Operation], y: &[Operation], limit: usize, tolerance: f64) -> Option<Vec<(usize, usize)>> {
    let (n, m) = (x.len() as isize, y.len() as isize);
    let max = (n + m) as usize;
    let offset = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    // `trace[d]` holds `v` for k in [-d, d] before round d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=limit.min(max) as isize {
        trace.push(v[(offset - d) as usize..=(offset + d) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let mut px = if k == -d || (k != d && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize]) {
                v[(offset + k + 1) as usize]
            } else {
                v[(offset + k - 1) as usize] + 1
            };
            let mut py = px - k;
            while px < n && py < m && same_operation(&x[px as usize], &y[py as usize], tolerance) {
                px += 1;
                py += 1;
            }
            v[(offset + k) as usize] = px;
            if px >= n && py >= m {
                // Walk back through the rounds.
                let mut pairs = Vec::new();
                let (mut cx, mut cy) = (n, m);
                for round in (1..=d).rev() {
                    let snapshot = &trace[round as usize];
                    let at = |k: isize| snapshot[(k + round) as usize];
                    let k = cx - cy;
                    let previous = if k == -round || (k != round && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
                    let prev_x = at(previous);
                    let prev_y = prev_x - previous;
                    while cx > prev_x && cy > prev_y {
                        cx -= 1;
                        cy -= 1;
                        pairs.push((cx as usize, cy as usize));
                    }
                    cx = prev_x;
                    cy = prev_y;
                }
                while cx > 0 && cy > 0 {
                    cx -= 1;
                    cy -= 1;
                    pairs.push((cx as usize, cy as usize));
                }
                pairs.reverse();
                return Some(pairs);
            }
            k += 2;
        }
    }
    None
}

/// Content bytes that decode to `new` while keeping every byte of `data`
/// (which decodes to `old`) outside the operators that changed. `None` when
/// the bytes do not tokenize as lopdf read them.
pub fn rewrite(data: &[u8], old: &[Operation], new: &[Operation], tolerance: f64) -> Option<Vec<u8>> {
    let edits: Vec<(usize, usize, Vec<Operation>)> = hunks(old, new, tolerance).into_iter().map(|(a0, a1, b0, b1)| (a0, a1, new[b0..b1].to_vec())).collect();
    if edits.is_empty() {
        return Some(data.to_vec());
    }
    splice_ranges(data, old, &edits)
}

fn plain(stream: &lopdf::Stream) -> Option<Vec<u8>> {
    if stream.dict.has(b"Filter") {
        stream.decompressed_content().ok()
    } else {
        Some(stream.content.clone())
    }
}

/// A Form XObject (its stream is content).
fn is_form(document: &lopdf::Document, id: lopdf::ObjectId) -> bool {
    document
        .get_object(id)
        .ok()
        .and_then(|o| o.as_stream().ok())
        .is_some_and(|s| s.dict.get(b"Subtype").ok().and_then(|o| o.as_name().ok()) == Some(b"Form".as_slice()))
}

/// After an edit: every content stream (page contents, Form XObjects) whose
/// operators the edit left as they were gets its original bytes back, and
/// a stream it changed keeps its original bytes outside the operators that
/// changed. Pixels outside an edit then stay exactly as they were (QF-9004).
/// The output decodes to the same operators either way.
pub fn preserve(input: &[u8], output: Vec<u8>) -> Vec<u8> {
    preserve_within(input, output, 0.0)
}

/// [`preserve`] for an output whose writer rounded every number (a full
/// rewrite): an operator whose numbers are within `tolerance` of the
/// original's keeps the original (more precise) bytes.
pub fn preserve_within(input: &[u8], output: Vec<u8>, tolerance: f64) -> Vec<u8> {
    // Read through the shared parsed documents; the output is copied only
    // when a stream gets its bytes back.
    let (Ok(before), Ok(after_shared)) = (crate::overlay::shared(input), crate::overlay::shared(&output)) else {
        return output;
    };
    let after: &lopdf::Document = &after_shared;
    if before.is_encrypted() || after.is_encrypted() {
        return output;
    }
    // Pairs of (input stream, output stream): page contents in order, and
    // forms kept under their number.
    let mut pairs: Vec<(lopdf::ObjectId, lopdf::ObjectId)> = Vec::new();
    let (pages_before, pages_after) = (before.get_pages(), after.get_pages());
    for (number, page_after) in &pages_after {
        let Some(page_before) = pages_before.get(number) else { continue };
        let (old, new) = (before.get_page_contents(*page_before), after.get_page_contents(*page_after));
        if old.len() == new.len() {
            pairs.extend(old.into_iter().zip(new));
        } else {
            // Streams added around the content (an overlay's q … Q) or
            // replaced by a new object: each kept stream, then each new one
            // paired with the old stream it shares most operators with.
            pairs.extend(old.iter().copied().filter(|id| new.contains(id)).map(|id| (id, id)));
            let decode = |document: &lopdf::Document, id: lopdf::ObjectId| -> Option<Vec<Operation>> {
                let stream = document.get_object(id).ok()?.as_stream().ok()?;
                Content::decode(&plain(stream)?).ok().map(|c| c.operations)
            };
            let unpaired_old: Vec<(lopdf::ObjectId, Vec<Operation>)> =
                old.iter().filter(|id| !new.contains(id)).filter_map(|id| decode(&before, *id).map(|ops| (*id, ops))).collect();
            let mut used = std::collections::BTreeSet::new();
            for id in new.iter().filter(|id| !old.contains(id)) {
                let Some(ops) = decode(&after, *id) else { continue };
                let shared = |other: &[Operation]| {
                    let head = other.iter().zip(&ops).take_while(|(a, b)| same_operation(a, b, tolerance)).count();
                    let tail = other.iter().rev().zip(ops.iter().rev()).take_while(|(a, b)| same_operation(a, b, tolerance)).count();
                    (head + tail).min(other.len())
                };
                let best = unpaired_old
                    .iter()
                    .filter(|(old_id, _)| !used.contains(old_id))
                    .map(|(old_id, other)| (shared(other), *old_id, other.len()))
                    .max_by_key(|(n, _, _)| *n);
                if let Some((n, old_id, len)) = best {
                    if n > 0 && n * 4 >= len {
                        used.insert(old_id);
                        pairs.push((old_id, *id));
                    }
                }
            }
        }
    }
    for id in after.objects.keys() {
        if is_form(&after, *id) && is_form(&before, *id) {
            pairs.push((*id, *id));
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    // (output stream, its original filters and bytes back | spliced bytes)
    enum Kept {
        Original(Option<lopdf::Object>, Option<lopdf::Object>, Vec<u8>),
        Spliced(Vec<u8>),
    }
    let mut kept: Vec<(lopdf::ObjectId, Kept)> = Vec::new();
    for (old_id, new_id) in pairs {
        let (Ok(old), Ok(new)) = (before.get_object(old_id).and_then(lopdf::Object::as_stream), after.get_object(new_id).and_then(lopdf::Object::as_stream)) else {
            continue;
        };
        let filters_same = old.dict.get(b"Filter").ok() == new.dict.get(b"Filter").ok() && old.dict.get(b"DecodeParms").ok() == new.dict.get(b"DecodeParms").ok();
        if filters_same && old.content == new.content {
            continue;
        }
        let (Some(old_plain), Some(new_plain)) = (plain(old), plain(new)) else { continue };
        let (Ok(old_ops), Ok(new_ops)) = (Content::decode(&old_plain), Content::decode(&new_plain)) else { continue };
        let Some(bytes) = rewrite(&old_plain, &old_ops.operations, &new_ops.operations, tolerance) else { continue };
        // The spliced bytes must read as exactly the edited operators.
        let reads_back = Content::decode(&bytes).is_ok_and(|c| {
            c.operations.len() == new_ops.operations.len()
                && c.operations.iter().zip(&new_ops.operations).all(|(x, y)| same_operation(x, y, tolerance))
                // Every operator stands alone (a stricter reader than lopdf's).
                && operation_spans(&bytes).is_some_and(|spans| {
                    spans.len() == c.operations.len() && spans.iter().zip(&c.operations).all(|(s, o)| s.2 == o.operator)
                })
        });
        if !reads_back {
            continue;
        }
        let unchanged = bytes == old_plain;
        if !unchanged && bytes == new_plain {
            continue;
        }
        kept.push((
            new_id,
            if unchanged {
                Kept::Original(old.dict.get(b"Filter").ok().cloned(), old.dict.get(b"DecodeParms").ok().cloned(), old.content.clone())
            } else {
                Kept::Spliced(bytes)
            },
        ));
    }
    if kept.is_empty() {
        return output;
    }
    let mut after = after.clone();
    drop(after_shared);
    for (new_id, how) in kept {
        let Ok(stream) = after.get_object_mut(new_id).and_then(lopdf::Object::as_stream_mut) else { continue };
        stream.dict.remove(b"Filter");
        stream.dict.remove(b"DecodeParms");
        match how {
            // The stream as it was, filters and all.
            Kept::Original(filter, parms, content) => {
                if let Some(filter) = filter {
                    stream.dict.set("Filter", filter);
                }
                if let Some(parms) = parms {
                    stream.dict.set("DecodeParms", parms);
                }
                stream.set_content(content);
            }
            Kept::Spliced(bytes) => {
                stream.set_plain_content(bytes);
                let _ = stream.compress();
            }
        }
    }
    let mut out = Vec::with_capacity(output.len());
    match after.save_to(&mut out) {
        Ok(_) => out,
        Err(_) => output,
    }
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

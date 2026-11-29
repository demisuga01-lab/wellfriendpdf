//! `batch`: several operations applied in order as one operation (one
//! history step, one delta).
//!
//! Every selector and text range inside a batch names the page as it was
//! before the batch. Each earlier operation moves operator ranges (a moved
//! object is wrapped, a deleted one is gone) and text offsets (a replaced
//! word is longer), so each later operation is carried through them first:
//!
//! - **Object selectors** (`editObject`, `editObjectText`,
//!   `replaceObjectWithText`) are found in the page's object listing before
//!   the batch. After every operation on that page the listing is read again
//!   and aligned with the previous one (objects whose operators did not
//!   change keep their identity, in order); the object an operation edited
//!   is the new object in its place. A selector whose object was removed is
//!   refused as stale.
//! - **Text ranges** (`replaceText`, `restyleText`, `restyleTextRange`) are
//!   mapped through the change each earlier operation made to the page's
//!   layout text; a range that overlaps text an earlier operation replaced
//!   is refused as stale.
//! - Annotation references are object numbers and need no carrying.

use std::collections::{BTreeMap, HashMap};

use wellfriendpdf_engine::PageTextLayout;

use crate::apply::{apply_operation, OperationReport};
use crate::content_objects::{page_content_objects, ContentObjectSelector};
use crate::error::EditorError;
use crate::fonts::FontSource;
use crate::ops::EditorOperation;

fn stale_object() -> EditorError {
    EditorError::new(
        "EDITOR_OBJECT_STALE",
        "the object changed since it was selected; select it again",
    )
}

fn stale_text() -> EditorError {
    EditorError::new(
        "EDITOR_TEXT_STALE",
        "an earlier edit in the batch replaced this text; select it again",
    )
}

#[derive(Debug, Clone)]
struct Item {
    key: (String, String, usize),
    selector: ContentObjectSelector,
    area: f64,
}

fn listing(bytes: &[u8], page: u32) -> Result<Vec<Item>, EditorError> {
    let document = crate::overlay::load(bytes)?;
    let listed = page_content_objects(&document, page)?;
    Ok(listed
        .objects
        .into_iter()
        .map(|o| Item {
            key: (format!("{:?}", o.selector.kind), o.selector.expected_sha256.clone(), o.selector.forms.len()),
            area: ((o.bounds[2] - o.bounds[0]) * (o.bounds[3] - o.bounds[1])).abs(),
            selector: o.selector,
        })
        .collect())
}

/// Matched `(old, new)` index pairs of two listings, in order: the longest
/// common subsequence of their keys (after the common head and tail).
fn align(old: &[Item], new: &[Item]) -> Vec<(usize, usize)> {
    let mut head = 0;
    while head < old.len() && head < new.len() && old[head].key == new[head].key {
        head += 1;
    }
    let mut tail = 0;
    while tail < old.len() - head && tail < new.len() - head && old[old.len() - 1 - tail].key == new[new.len() - 1 - tail].key {
        tail += 1;
    }
    let mut pairs: Vec<(usize, usize)> = (0..head).map(|i| (i, i)).collect();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    if !a.is_empty() && !b.is_empty() {
        if a.len() * b.len() <= 4_000_000 {
            // Dynamic programming on the middle.
            let (n, m) = (a.len(), b.len());
            let mut table = vec![0u16; (n + 1) * (m + 1)];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    table[i * (m + 1) + j] = if a[i].key == b[j].key {
                        table[(i + 1) * (m + 1) + j + 1] + 1
                    } else {
                        table[(i + 1) * (m + 1) + j].max(table[i * (m + 1) + j + 1])
                    };
                }
            }
            let (mut i, mut j) = (0, 0);
            while i < n && j < m {
                if a[i].key == b[j].key {
                    pairs.push((head + i, head + j));
                    i += 1;
                    j += 1;
                } else if table[(i + 1) * (m + 1) + j] >= table[i * (m + 1) + j + 1] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        } else {
            // Very long middles: keys matched in order, earliest first.
            let mut positions: HashMap<&(String, String, usize), Vec<usize>> = HashMap::new();
            for (j, item) in b.iter().enumerate().rev() {
                positions.entry(&item.key).or_default().push(j);
            }
            let mut at = 0;
            for (i, item) in a.iter().enumerate() {
                if let Some(list) = positions.get_mut(&item.key) {
                    while list.last().is_some_and(|j| *j < at) {
                        list.pop();
                    }
                    if let Some(j) = list.pop() {
                        pairs.push((head + i, head + j));
                        at = j + 1;
                    }
                }
            }
        }
    }
    pairs.extend((0..tail).map(|k| (old.len() - tail + k, new.len() - tail + k)));
    pairs
}

/// One page's objects: the listing before the batch and where each of its
/// objects is in the current listing.
struct Objects {
    original: Vec<Item>,
    current: Vec<Item>,
    /// Index in `current` of each original object (`None`: removed).
    position: Vec<Option<usize>>,
}

impl Objects {
    fn original_index(&self, selector: &ContentObjectSelector) -> Option<usize> {
        self.original.iter().position(|item| item.selector == *selector)
    }

    /// Carry the identities to a new listing; `edited` is the original
    /// object the operation changed.
    fn update(&mut self, next: Vec<Item>, edited: Option<usize>) {
        let pairs = align(&self.current, &next);
        let mut forward: BTreeMap<usize, usize> = BTreeMap::new();
        for (o, n) in &pairs {
            forward.insert(*o, *n);
        }
        let matched_new: std::collections::BTreeSet<usize> = pairs.iter().map(|(_, n)| *n).collect();
        let mut position: Vec<Option<usize>> = self.position.iter().map(|p| p.and_then(|o| forward.get(&o).copied())).collect();
        if let Some(index) = edited {
            if position[index].is_none() {
                if let Some(old) = self.position[index] {
                    // The new objects in the gap the edited object was in.
                    let before = pairs.iter().filter(|(o, _)| *o < old).map(|(_, n)| *n).max().map_or(0, |n| n + 1);
                    let after = pairs.iter().filter(|(o, _)| *o > old).map(|(_, n)| *n).min().unwrap_or(next.len());
                    let kind = &self.current[old].key.0;
                    position[index] = (before..after.max(before))
                        .filter(|n| !matched_new.contains(n))
                        .max_by(|x, y| {
                            let same = |i: &usize| u8::from(next[*i].key.0 == *kind);
                            same(x).cmp(&same(y)).then(next[*x].area.total_cmp(&next[*y].area)).then(y.cmp(x))
                        });
                }
            }
        }
        self.position = position;
        self.current = next;
    }
}

/// A page's text changes, each `(start, old end, new end)` in the offsets
/// in force when it was made.
#[derive(Default)]
struct Text {
    current: String,
    changes: Vec<(usize, usize, usize)>,
}

impl Text {
    fn map(&self, start: usize, end: usize) -> Result<(usize, usize), EditorError> {
        let (mut s, mut e) = (start, end);
        for &(at, old_end, new_end) in &self.changes {
            if e <= at {
                continue;
            }
            if s >= old_end {
                s = s + new_end - old_end;
                e = e + new_end - old_end;
                continue;
            }
            return Err(stale_text());
        }
        Ok((s, e))
    }

    /// Record the change from the current text to `next`; `known` is the
    /// range the operation edited (the change is placed over it when
    /// repeated characters make its position ambiguous).
    fn record(&mut self, next: String, known: Option<(usize, usize)>) {
        let a: Vec<char> = self.current.chars().collect();
        let b: Vec<char> = next.chars().collect();
        let mut head = 0;
        while head < a.len() && head < b.len() && a[head] == b[head] {
            head += 1;
        }
        let mut tail = 0;
        while tail < a.len() - head && tail < b.len() - head && a[a.len() - 1 - tail] == b[b.len() - 1 - tail] {
            tail += 1;
        }
        if head == a.len() && head == b.len() {
            self.current = next;
            return;
        }
        if let Some((start, _)) = known {
            if head > start {
                // Slide the change back to the edited range while the
                // characters it passes are the same on both sides.
                let shift = head - start;
                let (h, t) = (start, (tail + shift).min(a.len() - start).min(b.len() - start));
                if a[..h] == b[..h] && a[a.len() - t..] == b[b.len() - t..] && a.len() - t >= h && b.len() - t >= h {
                    head = h;
                    tail = t;
                }
            }
        }
        self.changes.push((head, a.len() - tail, b.len() - tail));
        self.current = next;
    }
}

fn text_range(operation: &EditorOperation) -> Option<(u32, usize, usize)> {
    match operation {
        EditorOperation::ReplaceText { page, start, end, .. }
        | EditorOperation::RestyleText { page, start, end, .. }
        | EditorOperation::RestyleTextRange { page, start, end, .. } => Some((*page, *start, *end)),
        _ => None,
    }
}

fn selector_of(operation: &EditorOperation) -> Option<&ContentObjectSelector> {
    match operation {
        EditorOperation::EditObject { selector, .. }
        | EditorOperation::EditObjectText { selector, .. }
        | EditorOperation::ReplaceObjectWithText { selector, .. } => Some(selector),
        _ => None,
    }
}

/// `operation` with its selector or text range carried to the current page.
fn carried(operation: &EditorOperation, selector: Option<ContentObjectSelector>, range: Option<(usize, usize)>) -> EditorOperation {
    let mut out = operation.clone();
    if let Some(new) = selector {
        match &mut out {
            EditorOperation::EditObject { selector, .. }
            | EditorOperation::EditObjectText { selector, .. }
            | EditorOperation::ReplaceObjectWithText { selector, .. } => *selector = new,
            _ => {}
        }
    }
    if let Some((s, e)) = range {
        match &mut out {
            EditorOperation::ReplaceText { start, end, .. }
            | EditorOperation::RestyleText { start, end, .. }
            | EditorOperation::RestyleTextRange { start, end, .. } => {
                *start = s;
                *end = e;
            }
            _ => {}
        }
    }
    out
}

fn layout_text(bytes: &[u8], page: u32) -> Result<String, EditorError> {
    Ok(PageTextLayout::from_bytes(bytes, page as usize)?.text)
}

/// Apply a batch; the sub-reports go into `report.reports`.
pub fn apply_batch(
    input: &[u8],
    operations: &[EditorOperation],
    fonts: &dyn FontSource,
    allow_signature_invalidation: bool,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    // Which pages need their objects and text carried, and until when.
    let mut last_selector: HashMap<u32, usize> = HashMap::new();
    let mut last_text: HashMap<u32, usize> = HashMap::new();
    for (index, operation) in operations.iter().enumerate() {
        if let Some(selector) = selector_of(operation) {
            last_selector.insert(selector.page_number, index);
        }
        if let Some((page, _, _)) = text_range(operation) {
            last_text.insert(page, index);
        }
    }
    let mut objects: HashMap<u32, Objects> = HashMap::new();
    for &page in last_selector.keys() {
        let original = listing(input, page)?;
        objects.insert(page, Objects { position: (0..original.len()).map(Some).collect(), current: original.clone(), original });
    }
    let mut texts: HashMap<u32, Text> = HashMap::new();
    for &page in last_text.keys() {
        texts.insert(page, Text { current: layout_text(input, page)?, changes: Vec::new() });
    }
    // Every selector names an object of the page before the batch.
    let mut targets: Vec<Option<usize>> = Vec::with_capacity(operations.len());
    for (index, operation) in operations.iter().enumerate() {
        targets.push(match selector_of(operation) {
            Some(selector) => Some(
                objects
                    .get(&selector.page_number)
                    .and_then(|o| o.original_index(selector))
                    .ok_or_else(|| stale_object().at(index))?,
            ),
            None => None,
        });
    }

    let mut bytes = input.to_vec();
    let mut region: Option<[f64; 4]> = None;
    for (index, operation) in operations.iter().enumerate() {
        let selector = match (selector_of(operation), targets[index]) {
            (Some(selector), Some(original)) => {
                let page = &objects[&selector.page_number];
                let at = page.position[original].ok_or_else(|| stale_object().at(index))?;
                Some(page.current[at].selector.clone())
            }
            _ => None,
        };
        let range = match text_range(operation) {
            Some((page, start, end)) => Some(texts[&page].map(start, end).map_err(|e| e.at(index))?),
            None => None,
        };
        let resolved = carried(operation, selector, range);
        let (next, mut sub) = apply_operation(&bytes, &resolved, fonts, allow_signature_invalidation).map_err(|e| e.at(index))?;
        sub.index = index;
        if let Some(changed) = sub.changed_region {
            region = Some(match region {
                None => changed,
                Some(r) => [r[0].min(changed[0]), r[1].min(changed[1]), r[2].max(changed[2]), r[3].max(changed[3])],
            });
        }
        // Carry the pages that later operations still address. An
        // operation edits its own page (text continued overleaf: the next).
        let page = operation.page();
        for touched in [page, page + 1] {
            if last_selector.get(&touched).is_some_and(|last| *last > index) {
                let next_listing = listing(&next, touched)?;
                let edited = targets[index].filter(|_| selector_of(operation).is_some_and(|s| s.page_number == touched));
                if let Some(entry) = objects.get_mut(&touched) {
                    entry.update(next_listing, edited);
                }
            }
            if last_text.get(&touched).is_some_and(|last| *last > index) {
                let known = text_range(&resolved).filter(|(p, _, _)| *p == touched).map(|(_, s, e)| (s, e));
                let next_text = layout_text(&next, touched)?;
                if let Some(entry) = texts.get_mut(&touched) {
                    entry.record(next_text, known);
                }
            }
        }
        report.notes.extend(sub.notes.iter().cloned());
        report.fonts_added.extend(sub.fonts_added.iter().cloned());
        report.reports.push(sub);
        bytes = next;
    }
    report.changed_region = region;
    report.fonts_added.sort();
    report.fonts_added.dedup();
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::Text;

    #[test]
    fn later_ranges_shift_past_a_replacement_and_overlaps_are_stale() {
        let mut text = Text { current: "alpha beta gamma".into(), changes: Vec::new() };
        text.record("alpha BETAS gamma".into(), Some((6, 10)));
        assert_eq!(text.map(0, 5).unwrap(), (0, 5));
        assert_eq!(text.map(11, 16).unwrap(), (12, 17));
        assert!(text.map(8, 12).is_err());
    }

    #[test]
    fn repeated_letters_place_the_change_on_the_edited_range() {
        let mut text = Text { current: "aaaa bbbb".into(), changes: Vec::new() };
        // The first "a" was deleted; a plain diff would blame the last one.
        text.record("aaa bbbb".into(), Some((0, 1)));
        assert_eq!(text.map(1, 4).unwrap(), (0, 3));
    }
}

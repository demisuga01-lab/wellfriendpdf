//! A valid document may declare as many cross-reference entries as the
//! intake policy admits (1,000,000 objects): Repair and Split used to refuse
//! files with more than 200,000 objects mid-run ("xref subsection declares N
//! entries beyond the remaining limit").

use wellfriendpdf_engine::ContentEngine;

/// A one-page PDF whose classic xref table declares `entries` entries; every
/// entry after the page's objects is free.
fn pdf_with_xref_entries(entries: usize) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>",
    ];
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {entries}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    for _ in objects.len() + 1..entries {
        out.extend_from_slice(b"0000000000 00000 f \n");
    }
    out.extend_from_slice(format!("trailer\n<< /Size {entries} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
    out
}

#[test]
fn a_document_declaring_more_than_200000_objects_opens() {
    let engine = ContentEngine::open_bytes(pdf_with_xref_entries(250_001)).expect("a 250,001-entry xref opens");
    assert_eq!(engine.page_count().expect("page count"), 1);
}

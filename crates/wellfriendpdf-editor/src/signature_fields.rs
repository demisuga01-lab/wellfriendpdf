//! The signature fields drawn on a PDF's pages: each widget's field name (the
//! full `/T` chain), page, rectangle and whether the field holds a signature
//! (`/V`). The editor puts a status badge on signed fields and offers empty
//! ones for signing; `page_objects` lists only fillable form fields.
use lopdf::{Dictionary, Document, Object};
use serde::Serialize;

use crate::EditorError;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureFieldWidget {
    /// The field's full name (`parent.child`), as signature reports name it.
    pub name: String,
    /// 1-based page number.
    pub page: u32,
    /// `[x0, y0, x1, y1]` in the page's user space (normalised: x0 <= x1, y0 <= y1).
    pub rect: [f64; 4],
    /// Whether the field holds a signature dictionary.
    pub signed: bool,
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    match object {
        Object::Reference(id) => document.get_object(*id).unwrap_or(object),
        _ => object,
    }
}

fn text(object: &Object) -> Option<String> {
    let Object::String(bytes, _) = object else { return None };
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..].chunks(2).filter(|pair| pair.len() == 2).map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
        return Some(String::from_utf16_lossy(&units));
    }
    Some(bytes.iter().map(|&byte| byte as char).collect())
}

/// The field a widget belongs to: its type, full name and value, read up the
/// `/Parent` chain (a widget merged with its field is its own field).
fn field_of(document: &Document, widget: &Dictionary) -> (bool, String, bool) {
    let mut parts = Vec::new();
    let mut signature = false;
    let mut value = false;
    let mut type_found = false;
    let mut current = Some(widget);
    for _ in 0..16 {
        let Some(dict) = current else { break };
        if let Some(name) = dict.get(b"T").ok().and_then(|object| text(resolve(document, object))) {
            parts.push(name);
        }
        if !type_found {
            if let Ok(kind) = dict.get(b"FT").map(|object| resolve(document, object)).and_then(Object::as_name) {
                type_found = true;
                signature = kind == b"Sig";
            }
        }
        if !value && dict.get(b"V").is_ok_and(|object| !matches!(resolve(document, object), Object::Null)) {
            value = true;
        }
        current = dict.get(b"Parent").ok().and_then(|object| resolve(document, object).as_dict().ok());
    }
    parts.reverse();
    (signature, parts.join("."), value)
}

/// Every signature-field widget of the document, page by page.
pub fn signature_fields(bytes: &[u8]) -> Result<Vec<SignatureFieldWidget>, EditorError> {
    let document = crate::overlay::load(bytes)?;
    let mut fields = Vec::new();
    for (page, page_id) in document.get_pages() {
        let Ok(page_dict) = document.get_dictionary(page_id) else { continue };
        let Ok(annots) = page_dict.get(b"Annots").map(|object| resolve(&document, object)).and_then(Object::as_array) else { continue };
        for annot in annots {
            let Ok(dict) = resolve(&document, annot).as_dict() else { continue };
            let (signature, name, signed) = field_of(&document, dict);
            if !signature {
                continue;
            }
            let Ok(rect) = dict.get(b"Rect").map(|object| resolve(&document, object)).and_then(Object::as_array) else { continue };
            let values: Vec<f64> = rect.iter().filter_map(|value| resolve(&document, value).as_float().ok().map(f64::from)).collect();
            if values.len() != 4 {
                continue;
            }
            fields.push(SignatureFieldWidget {
                name,
                page,
                rect: [values[0].min(values[2]), values[1].min(values[3]), values[0].max(values[2]), values[1].max(values[3])],
                signed,
            });
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures").join(name)).unwrap()
    }

    #[test]
    fn lists_signed_signature_fields_with_their_names() {
        let fields = signature_fields(&fixture("sig_two.pdf")).unwrap();
        let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(names, ["Sig1", "Sig2"]);
        assert!(fields.iter().all(|field| field.signed && field.page == 1));
    }

    #[test]
    fn a_pdf_without_signatures_has_no_signature_fields() {
        assert!(signature_fields(&fixture("tracemonkey.pdf")).unwrap().is_empty());
    }
}

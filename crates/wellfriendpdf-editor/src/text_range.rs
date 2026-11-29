//! `restyleTextRange`: style only the characters `[start, end)` of a page's
//! layout text, leaving everything outside the range exactly in place.

use crate::apply::OperationReport;
use crate::error::EditorError;
use crate::fonts::FontSource;
use crate::ops::Rgb;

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

pub fn restyle_range(
    _input: &[u8],
    _style: &RangeStyle<'_>,
    _fonts: &dyn FontSource,
    _report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    Err(EditorError::new("EDITOR_OPERATION_UNAVAILABLE", "range restyling is not available in this build yet"))
}

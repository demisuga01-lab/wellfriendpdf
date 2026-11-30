//! Applying operations. Every function maps input bytes to output bytes and
//! a report; the browser and the server call the same functions in the same
//! order, so the preview the user approved is the version the server saves.

use serde::Serialize;
use serde_json::json;
use wellfriend_pdf_edit as edit;
use wellfriendpdf_engine::{
    text_reflow::{apply_reflow_region, GeometricReflowRequest},
    ApprovedFontAsset, AuthorPageSize, Color, EditMode, FontFace, GraphicsStyle, ImageRect,
    PageTextLayout, ParagraphStyle, PdfBuilder, PdfEditor, RedactionOptions, TextAlign, TextStyle,
};

use crate::error::EditorError;
use crate::fonts::{ascent_ratio, covers, FontSource};
use crate::ops::{
    decode_image, decode_pdf, Align, EditorOperation, FieldValueKind, OperationList, Rect, Rgb, ShapeKind, SpotColor,
};
use crate::content_objects::ObjectAction;
use crate::{overlay, scratch};

/// What one applied operation did, for the UI and the version record.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OperationReport {
    pub index: usize,
    pub op: String,
    pub page: u32,
    /// User-space rectangle that changed, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_region: Option<[f64; 4]>,
    /// Caret offset after a text edit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caret: Option<usize>,
    /// Font resources the edit added (a substitute or library font).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fonts_added: Vec<String>,
    /// Plain-language notes for the editor UI (substitutions, removals).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Text removed by a redaction (glyph count only, never the text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted_glyphs: Option<usize>,
    /// How text that did not fit was placed (`shrink`, `continue`, `nextPage`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow: Option<crate::overflow::OverflowOutcome>,
    /// The two parts of text continued on the next page, for the text check.
    #[serde(skip)]
    pub continued: Option<crate::overflow::Continued>,
    /// The annotation an `addAnnotation` created or an `editAnnotation`
    /// edited (`{number, generation}`; `null` when the edit deleted it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotation: Option<serde_json::Value>,
    /// A batch's reports, one per operation in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<OperationReport>,
    /// The object an operation created (`liftRegion`): its selector, or
    /// `null` when the operation's own edit deleted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<Option<crate::content_objects::ContentObjectSelector>>,
}

#[derive(Debug, Clone)]
pub struct ApplyOutcome {
    pub bytes: Vec<u8>,
    pub reports: Vec<OperationReport>,
}

/// Validate and apply a whole list, in order.
pub fn apply_operations(
    input: &[u8],
    list: &OperationList,
    fonts: &dyn FontSource,
    allow_signature_invalidation: bool,
) -> Result<ApplyOutcome, EditorError> {
    list.validate()?;
    host_independent();
    let mut bytes = input.to_vec();
    let mut reports = Vec::with_capacity(list.operations.len());
    for (index, operation) in list.operations.iter().enumerate() {
        let (next, mut report) =
            apply_operation(&bytes, operation, fonts, allow_signature_invalidation)
                .map_err(|error| error.at(index))?;
        report.index = index;
        bytes = next;
        reports.push(report);
    }
    Ok(ApplyOutcome { bytes, reports })
}

/// Host-installed fonts would make the server's output differ from the
/// browser's (which has none): only the document's own fonts and the caller's
/// library are ever used.
pub fn host_independent() {
    wellfriendpdf_engine::fonts::set_installed_fonts_enabled(false);
}

/// Apply one already-validated operation.
pub fn apply_operation(
    input: &[u8],
    operation: &EditorOperation,
    fonts: &dyn FontSource,
    allow_signature_invalidation: bool,
) -> Result<(Vec<u8>, OperationReport), EditorError> {
    let mut report = OperationReport {
        op: operation.name().to_owned(),
        page: operation.page(),
        ..OperationReport::default()
    };
    let allow = allow_signature_invalidation;
    host_independent();
    let bytes = match operation {
        EditorOperation::ReplaceText {
            page,
            start,
            end,
            expected,
            text,
            fallback_font,
            overflow,
        } => {
            let (out, resolved) = crate::overflow::resolve(
                *overflow,
                || crate::restyle::text_size(input, *page, *start, *end),
                |fit| {
                    let mut attempt = report.clone();
                    let out = replace_text(
                        input,
                        *page,
                        *start,
                        *end,
                        expected,
                        text,
                        fallback_font.as_deref(),
                        fonts,
                        fit,
                        &mut attempt,
                    )?;
                    Ok((out, attempt))
                },
            )?;
            report = resolved;
            out
        }
        EditorOperation::TransformImage { selector, matrix } => {
            let (_, out) = scratch::run(input, None, |p| {
                edit::transform_image(&edit::TransformImageRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    selector: selector.clone(),
                    destination_matrix: *matrix,
                    allow_signature_invalidation: allow,
                })
            })?;
            report.changed_region = Some(union(
                matrix_bounds(&selector.expected_matrix),
                matrix_bounds(matrix),
            ));
            out
        }
        EditorOperation::DeleteImage { selector } => {
            let (_, out) = scratch::run(input, None, |p| {
                edit::delete_image(&edit::DeleteImageRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    selector: selector.clone(),
                    allow_signature_invalidation: allow,
                })
            })?;
            report.changed_region = Some(matrix_bounds(&selector.expected_matrix));
            out
        }
        EditorOperation::ReplaceImage { selector, image } if image.mime_type == "image/png" => {
            crate::images::replace_image_png(input, selector, &decode_image(image)?)?
        }
        EditorOperation::ReplaceImage { selector, image } => {
            let jpeg = decode_image(image)?;
            let (_, out) = scratch::run(input, Some(&jpeg), |p| {
                edit::replace_image(&edit::ReplaceImageRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    replacement_image_path: p.extra.expect("extra file").to_path_buf(),
                    selector: selector.clone(),
                    allow_signature_invalidation: allow,
                })
            })?;
            out
        }
        EditorOperation::EditObject { selector, edit } => {
            object_outcome(input, selector, &ObjectAction::Edit(edit), fonts, &mut report)?
        }
        EditorOperation::EditObjectText {
            selector,
            text,
            expected,
            font,
            fallback_font,
        } => {
            let action = ObjectAction::SetText {
                text,
                expected: expected.as_deref(),
                font: font.as_deref(),
                fallback: fallback_font.as_deref(),
            };
            object_outcome(input, selector, &action, fonts, &mut report)?
        }
        EditorOperation::ReplaceObjectWithText {
            selector,
            text,
            font,
            size,
            color,
        } => {
            let action = ObjectAction::ReplaceWithText {
                text,
                font,
                size: *size,
                color: color.as_ref(),
            };
            object_outcome(input, selector, &action, fonts, &mut report)?
        }
        EditorOperation::EditVector { selector, mutation } => {
            let (_, out) = scratch::run(input, None, |p| {
                edit::edit_vector_path(&edit::EditVectorPathRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    selector: selector.clone(),
                    mutation: mutation.clone(),
                    allow_signature_invalidation: allow,
                })
            })?;
            out
        }
        EditorOperation::AddText {
            page,
            rect,
            text,
            font,
            size,
            color,
            align,
            line_height,
            overflow,
        } => {
            let item = crate::overflow::TextBox {
                page: *page,
                rect: *rect,
                text,
                font,
                size: *size,
                color,
                align: *align,
                line_height: *line_height,
            };
            let (out, resolved) = crate::overflow::resolve(
                *overflow,
                || Ok(*size),
                |fit| {
                    let mut attempt = report.clone();
                    let out = crate::overflow::add_text(input, &item, fit, fonts, &mut attempt)?;
                    Ok((out, attempt))
                },
            )?;
            report = resolved;
            out
        }
        EditorOperation::AddImage { page, rect, image } => {
            let data = decode_image(image)?;
            let png = image.mime_type == "image/png";
            report.changed_region = Some(bounds(rect));
            author_onto(input, *page, &[], |builder, origin| {
                let handle = if png {
                    builder.add_png_image(&data)?
                } else {
                    builder.add_jpeg_image(data.clone())?
                };
                let r = *rect;
                Ok(Box::new(
                    move |page: &mut wellfriendpdf_engine::PdfPageBuilder| {
                        page.draw_image(
                            handle,
                            r.x - origin[0],
                            r.y - origin[1],
                            r.width,
                            r.height,
                        );
                        Ok(())
                    },
                ))
            })?
        }
        EditorOperation::AddShape {
            page,
            shape,
            rect,
            stroke,
            fill,
            line_width,
        } => {
            report.changed_region = Some(bounds(rect));
            let style = GraphicsStyle {
                stroke: stroke.as_ref().map(rgb),
                fill: fill.as_ref().map(rgb),
                line_width: *line_width,
                ..GraphicsStyle::default()
            };
            let (shape, r) = (*shape, *rect);
            author_onto(input, *page, &spots([stroke.as_ref(), fill.as_ref()]), |_, origin| {
                Ok(Box::new(
                    move |page: &mut wellfriendpdf_engine::PdfPageBuilder| {
                        let (x, y) = (r.x - origin[0], r.y - origin[1]);
                        match shape {
                            ShapeKind::Rectangle => page.draw_rect(x, y, r.width, r.height, &style),
                            ShapeKind::Ellipse => page.draw_ellipse(
                                x + r.width / 2.0,
                                y + r.height / 2.0,
                                r.width / 2.0,
                                r.height / 2.0,
                                &style,
                            ),
                        };
                        Ok(())
                    },
                ))
            })?
        }
        EditorOperation::AddLine {
            page,
            from,
            to,
            color,
            line_width,
        } => {
            report.changed_region = Some([
                from[0].min(to[0]),
                from[1].min(to[1]),
                from[0].max(to[0]),
                from[1].max(to[1]),
            ]);
            let style = GraphicsStyle::stroke(rgb(color), *line_width);
            let (from, to) = (*from, *to);
            author_onto(input, *page, &spots([Some(color)]), |_, origin| {
                Ok(Box::new(
                    move |page: &mut wellfriendpdf_engine::PdfPageBuilder| {
                        page.draw_line(
                            from[0] - origin[0],
                            from[1] - origin[1],
                            to[0] - origin[0],
                            to[1] - origin[1],
                            &style,
                        );
                        Ok(())
                    },
                ))
            })?
        }
        EditorOperation::AddWhiteout { page, rect, color } => {
            report.changed_region = Some(bounds(rect));
            report
                .notes
                .push("Whiteout covers content; use Redact to remove it.".into());
            let style = GraphicsStyle {
                stroke: None,
                fill: Some(rgb(color)),
                ..GraphicsStyle::default()
            };
            let r = *rect;
            author_onto(input, *page, &spots([Some(color)]), |_, origin| {
                Ok(Box::new(
                    move |page: &mut wellfriendpdf_engine::PdfPageBuilder| {
                        page.draw_rect(r.x - origin[0], r.y - origin[1], r.width, r.height, &style);
                        Ok(())
                    },
                ))
            })?
        }
        EditorOperation::AddLink {
            page,
            rect,
            url,
            target_page,
        } => {
            report.changed_region = Some(bounds(rect));
            overlay::add_link(input, *page, bounds(rect), url.as_deref(), *target_page)?
        }
        EditorOperation::Redact { page, rect, fill } => {
            redact(input, *page, rect, fill.clone(), &mut report)?
        }
        EditorOperation::RestyleText {
            page,
            start,
            end,
            expected,
            font,
            size,
            color,
            align,
            line_height,
            overflow,
        } => {
            let (out, resolved) = crate::overflow::resolve(
                *overflow,
                || match size {
                    Some(size) => Ok(*size),
                    None => crate::restyle::text_size(input, *page, *start, *end),
                },
                |fit| {
                    let mut attempt = report.clone();
                    let restyle = crate::restyle::Restyle {
                        page: *page,
                        start: *start,
                        end: *end,
                        expected,
                        font,
                        size: *size,
                        color: color.clone(),
                        align: *align,
                        line_height: *line_height,
                        replacement: None,
                        fit,
                    };
                    let out = crate::restyle::restyle_text(input, &restyle, fonts, &mut attempt)?;
                    Ok((out, attempt))
                },
            )?;
            report = resolved;
            out
        }
        EditorOperation::CropImage { selector, crop } => {
            let (_, out) = scratch::run(input, None, |p| {
                edit::crop_image(&edit::CropImageRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    selector: selector.clone(),
                    destination_crop: edit::PdfNormalizedCrop {
                        left: crop.left,
                        bottom: crop.bottom,
                        right: crop.right,
                        top: crop.top,
                    },
                    allow_signature_invalidation: allow,
                })
            })?;
            report.changed_region = Some(matrix_bounds(&selector.expected_matrix));
            out
        }
        EditorOperation::SetImageOpacity { selector, opacity } => {
            let (_, out) = scratch::run(input, None, |p| {
                edit::set_image_opacity(&edit::SetImageOpacityRequest {
                    input_path: p.input.to_path_buf(),
                    output_path: p.output.to_path_buf(),
                    selector: selector.clone(),
                    destination_opacity: *opacity,
                    allow_signature_invalidation: allow,
                })
            })?;
            report.changed_region = Some(matrix_bounds(&selector.expected_matrix));
            out
        }
        EditorOperation::RotatePage { page, rotation } => crate::pages::rotate_page(input, *page, *rotation)?,
        EditorOperation::DeletePage { page } => crate::pages::delete_page(input, *page)?,
        EditorOperation::MovePage { page, to } => crate::pages::move_page(input, *page, *to)?,
        EditorOperation::InsertBlankPage { after, width, height } => {
            crate::pages::insert_blank_page(input, *after, *width, *height)?
        }
        EditorOperation::InsertPages { after, pdf, pages } => {
            crate::pages::insert_pages(input, *after, &decode_pdf(pdf)?, pages)?
        }
        EditorOperation::AddAnnotation {
            page,
            kind,
            rect,
            quads,
            ink,
            contents,
            label,
            color,
            author,
            opacity,
            line_width,
            blend,
        } => {
            report.changed_region = Some(bounds(rect));
            let (out, id) = crate::annotations::add_annotation(
                input,
                *page,
                *kind,
                rect,
                quads,
                ink,
                contents.as_deref(),
                label.as_deref(),
                color,
                author.as_deref(),
                *opacity,
                *line_width,
                *blend,
            )?;
            report.annotation = Some(json!({ "number": id.0, "generation": id.1 }));
            out
        }
        EditorOperation::EditAnnotation { page, annotation, edit } => {
            let (out, kept, region) = crate::annotations::edit_annotation(input, *page, *annotation, edit, allow, &mut report.notes)?;
            report.annotation = Some(match kept {
                Some(id) => json!({ "number": id.0, "generation": id.1 }),
                None => serde_json::Value::Null,
            });
            report.changed_region = Some(region);
            out
        }
        EditorOperation::Batch { operations } => {
            crate::batch::apply_batch(input, operations, fonts, allow, &mut report)?
        }
        EditorOperation::RestyleTextRange {
            page,
            start,
            end,
            expected,
            font,
            size,
            color,
            bold,
            italic,
            underline,
        } => {
            let restyle = crate::text_range::RangeStyle {
                page: *page,
                start: *start,
                end: *end,
                expected,
                font: font.as_deref(),
                size: *size,
                color: color.clone(),
                bold: *bold,
                italic: *italic,
                underline: underline.unwrap_or(false),
            };
            crate::text_range::restyle_range(input, &restyle, fonts, &mut report)?
        }
        EditorOperation::AddTextLayer { page, lines, font } => {
            crate::text_layer::add_text_layer(input, *page, lines, font.as_deref(), fonts, &mut report)?
        }
        EditorOperation::ConvertOcrText { page, lines, font } => {
            // The invisible OCR text under the converted lines goes in the
            // same operation, so the page does not hold the text twice.
            let (cleaned, removed) = crate::text_layer::without_invisible_text(input, *page, lines)?;
            if removed > 0 {
                report.notes.push(format!("{removed} invisible text runs under the converted lines were removed."));
            }
            crate::text_layer::convert_ocr_text(&cleaned, *page, lines, font.as_deref(), fonts, &mut report)?
        }
        EditorOperation::LiftRegion { page, rect, fill, edit } => {
            crate::lift::lift_region(input, *page, rect, fill, edit.as_ref(), fonts, &mut report)?
        }
        EditorOperation::SetFormField { name, value, kind, .. } => {
            let mut editor = PdfEditor::open_bytes(input.to_vec())?;
            match kind {
                FieldValueKind::Text => editor.set_form_text(name.clone(), value.clone()),
                FieldValueKind::Choice => editor.set_form_choice(name.clone(), value.clone()),
                FieldValueKind::Checkbox => editor.set_form_checkbox(name.clone(), value == "true"),
            };
            editor.save_to_bytes(EditMode::FullRewrite)?
        }
    };
    // Every content stream keeps its original bytes outside the operators
    // the edit changed (QF-9004); what an edit removed (a redaction's glyphs)
    // is in those operators, so it stays removed. A batch's operations were
    // each kept already.
    let bytes = match operation {
        EditorOperation::Batch { .. } => bytes,
        // A redaction keeps the spliced bytes only when they read back with
        // nothing under the area, like the rewrite it came from.
        EditorOperation::Redact { page, rect, .. } => {
            // The rewrite writes every number to four decimals.
            let kept = crate::content_bytes::preserve_within(input, bytes.clone(), 1e-4);
            let area = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
            let clear = crate::overlay::layout(&kept, *page as usize).is_ok_and(|layout| {
                !layout.glyphs.iter().any(|g| {
                    !g.text.trim().is_empty() && g.bbox[0] < area[2] && g.bbox[2] > area[0] && g.bbox[1] < area[3] && g.bbox[3] > area[1]
                })
            });
            if clear { kept } else { bytes }
        }
        // Page structure renumbers pages and rewrites no content.
        other if other.restructures_pages() => bytes,
        // Annotations and links are not content, and added content
        // is merged as new streams beside the page's own: no existing
        // content stream is written again.
        EditorOperation::AddAnnotation { .. }
        | EditorOperation::EditAnnotation { .. }
        | EditorOperation::AddLink { .. }
        | EditorOperation::AddText { .. }
        | EditorOperation::AddImage { .. }
        | EditorOperation::AddShape { .. }
        | EditorOperation::AddLine { .. }
        | EditorOperation::AddWhiteout { .. }
        | EditorOperation::RotatePage { .. } => bytes,
        _ => crate::content_bytes::preserve(input, bytes),
    };
    // Annotations and links are not page text: the pages read as before.
    if matches!(operation, EditorOperation::AddAnnotation { .. } | EditorOperation::EditAnnotation { .. } | EditorOperation::AddLink { .. }) {
        crate::overlay::carry_layouts(input, &bytes);
    }
    // No text operation may lose the words it was asked to show.
    crate::overflow::ensure_kept(input, &bytes, operation, fonts, &report)?;
    Ok((bytes, report))
}

/// Apply an object action and record what it did in the report.
fn object_outcome(
    input: &[u8],
    selector: &crate::content_objects::ContentObjectSelector,
    action: &ObjectAction<'_>,
    fonts: &dyn FontSource,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let outcome = crate::content_objects::edit_object_with(input, selector, action, fonts)?;
    report.changed_region = Some(outcome.changed);
    report.notes.extend(outcome.notes);
    report.fonts_added.extend(outcome.fonts_added);
    Ok(outcome.bytes)
}

/// QF-5213: a one-line text edit the paragraph transaction refuses (a logo
/// under a clip, a page whose other fonts do not decode, a subset font
/// without the typed letters) is made on the text run that draws the line:
/// the run is set again at its text matrix, with its size, colour, render
/// mode and spacing, in its own font or the closest library face.
#[allow(clippy::too_many_arguments)]
fn replace_in_text_object(
    input: &[u8],
    page: u32,
    before: &PageTextLayout,
    start: usize,
    end: usize,
    expected: &str,
    text: &str,
    fallback_font: Option<&str>,
    fonts: &dyn FontSource,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let unavailable = || EditorError::new("EDITOR_TEXT_NOT_EDITABLE", "this text could not be edited in place");
    let line = before
        .lines
        .iter()
        .find(|line| line.range[0] <= start && end <= line.range[1] && (start < line.range[1] || start == end))
        .ok_or_else(unavailable)?;
    // The edited glyphs' box, and the run of text drawn there.
    let mut target: Option<[f64; 4]> = None;
    for glyph in &before.glyphs {
        let inside = if start < end {
            glyph.range[0] >= start && glyph.range[1] <= end
        } else {
            glyph.range[1] == start || glyph.range[0] == start
        };
        if inside && !glyph.text.trim().is_empty() {
            target = Some(match target {
                None => glyph.bbox,
                Some(t) => union(t, glyph.bbox),
            });
        }
    }
    let target = target.unwrap_or(line.bbox);
    let document = overlay::load(input)?;
    let listed = crate::content_objects::page_content_objects(&document, page)?;
    drop(document);
    let overlap = |a: [f64; 4], b: [f64; 4]| {
        let w = a[2].min(b[2]) - a[0].max(b[0]);
        let h = a[3].min(b[3]) - a[1].max(b[1]);
        if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
    };
    let candidate = listed
        .objects
        .iter()
        .filter(|o| o.selector.kind == crate::content_objects::ContentObjectKind::Text && o.text.is_some() && !o.has("textClip"))
        .map(|o| (overlap(o.bounds, target), o))
        .filter(|(area, _)| *area > 0.0)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, o)| o)
        .ok_or_else(unavailable)?;
    let current = candidate.text.clone().unwrap_or_default();
    let chars: Vec<char> = current.chars().collect();
    let line_text: Vec<char> = before.text_in(line.range).chars().collect();
    let offset = start - line.range[0];
    let needle: Vec<char> = expected.chars().collect();
    // Where the edit falls in the run's text: by the run's place in the
    // line, else the only occurrence of the replaced text.
    let found = |hay: &[char], pat: &[char]| -> Vec<usize> {
        if pat.is_empty() || pat.len() > hay.len() {
            return Vec::new();
        }
        (0..=hay.len() - pat.len()).filter(|&i| hay[i..i + pat.len()] == pat[..]).collect()
    };
    let local = found(&line_text, &chars)
        .into_iter()
        .map(|at| offset as isize - at as isize)
        .find(|local| {
            *local >= 0
                && (*local as usize) + needle.len() <= chars.len()
                && chars[*local as usize..*local as usize + needle.len()] == needle[..]
        })
        .map(|local| local as usize)
        .or_else(|| {
            let hits = found(&chars, &needle);
            (hits.len() == 1).then(|| hits[0])
        })
        .ok_or_else(unavailable)?;
    let typed: Vec<char> = text.chars().collect();
    let replaced: String = chars[..local].iter().chain(typed.iter()).chain(chars[local + needle.len()..].iter()).collect();
    let action = ObjectAction::SetText {
        text: &replaced,
        expected: Some(&current),
        font: None,
        fallback: fallback_font,
    };
    let outcome = crate::content_objects::edit_object_with(input, &candidate.selector, &action, fonts)?;
    report.changed_region = Some(outcome.changed);
    report.notes.extend(outcome.notes);
    report.notes.push("The line was edited in place as a text object (this paragraph cannot be re-flowed).".into());
    report.fonts_added.extend(outcome.fonts_added);
    report.caret = Some(start + text.chars().count());
    Ok(outcome.bytes)
}

/// Draw an `addText` box (its overflow policy is `crate::overflow::add_text`).
pub(crate) fn add_text(
    input: &[u8],
    item: &crate::overflow::TextBox<'_>,
    fonts: &dyn FontSource,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let crate::overflow::TextBox { page, rect, text, font, size, color, align, line_height } = *item;
    let font_bytes = fonts.font_bytes(font).ok_or_else(|| {
        EditorError::new(
            "EDITOR_FONT_UNAVAILABLE",
            format!("font {font} is not in the font library"),
        )
    })?;
    let fallback = if covers(&font_bytes, text) {
        None
    } else {
        ["noto-sans-regular", "dejavu-sans-regular"]
            .iter()
            .find_map(|id| {
                fonts
                    .font_bytes(id)
                    .filter(|b| covers(b, text))
                    .map(|b| (*id, b))
            })
    };
    if let Some((id, _)) = &fallback {
        report
            .notes
            .push(format!("Characters missing from {font} are set in {id}."));
    } else if !covers(&font_bytes, text) {
        report.notes.push(format!(
            "Some characters are missing from {font} and every fallback font."
        ));
    }
    report.changed_region = Some([rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]);
    report.fonts_added.push(font.to_owned());
    author_onto(input, page, &spots([Some(color)]), |builder, origin| {
        let face = builder
            .register_font_bytes(postscript_name(&font_bytes, font), font_bytes.clone())?;
        let face = match &fallback {
            Some((id, bytes)) => {
                let extra = builder
                    .register_font_bytes(postscript_name(bytes, id), bytes.clone())?;
                builder.register_font_stack(&[face, extra])?
            }
            None => face,
        };
        Ok(Box::new(
            move |page: &mut wellfriendpdf_engine::PdfPageBuilder| {
                draw_text_box(
                    page,
                    origin,
                    &rect,
                    text,
                    face,
                    size,
                    color,
                    align,
                    line_height,
                    ascent_ratio(&font_bytes),
                )
            },
        ))
    })
}

/// The font's PostScript name (so the PDF names the real typeface), else the id.
fn postscript_name(bytes: &[u8], id: &str) -> String {
    ttf_parser::Face::parse(bytes, 0)
        .ok()
        .and_then(|face| {
            face.names()
                .into_iter()
                .filter(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                .find_map(|n| n.to_string())
        })
        .filter(|name| !name.is_empty() && name.is_ascii())
        .unwrap_or_else(|| id.to_owned())
}

fn rgb(color: &Rgb) -> Color {
    color.engine()
}

/// Spot colours an operation paints with (rewritten to separations on merge).
fn spots<'a>(colors: impl IntoIterator<Item = Option<&'a Rgb>>) -> Vec<SpotColor> {
    colors.into_iter().flatten().filter_map(Rgb::spot).collect()
}

fn bounds(rect: &Rect) -> [f64; 4] {
    [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]
}

fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// The unit square under an image matrix.
pub fn matrix_bounds(m: &edit::PdfMatrix) -> [f64; 4] {
    let points = [
        (m.e, m.f),
        (m.a + m.e, m.b + m.f),
        (m.c + m.e, m.d + m.f),
        (m.a + m.c + m.e, m.b + m.d + m.f),
    ];
    let xs = points.iter().map(|p| p.0);
    let ys = points.iter().map(|p| p.1);
    [
        xs.clone().fold(f64::INFINITY, f64::min),
        ys.clone().fold(f64::INFINITY, f64::min),
        xs.fold(f64::NEG_INFINITY, f64::max),
        ys.fold(f64::NEG_INFINITY, f64::max),
    ]
}

type DrawFn<'a> = Box<
    dyn FnOnce(
            &mut wellfriendpdf_engine::PdfPageBuilder,
        ) -> Result<(), wellfriendpdf_engine::WellfriendError>
        + 'a,
>;

/// Author a one-page overlay the size of the target page's MediaBox and
/// merge it onto `page`. `prepare` registers fonts/images and returns the
/// drawing closure; drawing coordinates are relative to the MediaBox origin.
fn author_onto<'a>(
    input: &[u8],
    page: u32,
    spot_colors: &[SpotColor],
    prepare: impl FnOnce(
        &mut PdfBuilder,
        [f64; 2],
    ) -> Result<DrawFn<'a>, wellfriendpdf_engine::WellfriendError>,
) -> Result<Vec<u8>, EditorError> {
    let document = overlay::load(input)?;
    let page_object = overlay::page_id(&document, page)?;
    let [x0, y0, x1, y1] = overlay::media_box(&document, page_object)?;
    drop(document);
    let mut builder = PdfBuilder::new();
    builder.set_compress_content(true);
    let draw = prepare(&mut builder, [x0, y0])?;
    let page_builder = builder.add_page(AuthorPageSize::custom(x1 - x0, y1 - y0));
    draw(page_builder)?;
    let authored = builder.to_bytes()?;
    // Plain-script text is editable afterwards only without ActualText spans (QF-2590).
    let authored = crate::text_layer::authored_without_plain_actual_text(authored)?;
    overlay::merge(input, page, &authored, spot_colors)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_box(
    page: &mut wellfriendpdf_engine::PdfPageBuilder,
    origin: [f64; 2],
    rect: &Rect,
    text: &str,
    face: FontFace,
    size: f64,
    color: &Rgb,
    align: Align,
    line_height: f64,
    ascent: f64,
) -> Result<(), wellfriendpdf_engine::WellfriendError> {
    let style = TextStyle::new(face, size).fill(rgb(color));
    let paragraph = ParagraphStyle::new()
        .align(match align {
            Align::Left => TextAlign::Left,
            Align::Center => TextAlign::Center,
            Align::Right => TextAlign::Right,
        })
        .line_height(line_height);
    let pitch = size * line_height;
    let x = rect.x - origin[0];
    let mut baseline = rect.y + rect.height - origin[1] - size * ascent;
    for block in text.split('\n') {
        if block.trim().is_empty() {
            baseline -= pitch;
            continue;
        }
        let lines = page.draw_paragraph(block, x, baseline, rect.width, &style, &paragraph)?;
        baseline -= pitch * lines.len().max(1) as f64;
    }
    Ok(())
}

/// In-place text replacement through the engine's style-preserving reflow
/// transaction (the same request [`wellfriendpdf_engine::TextEditSession`]
/// builds), with the library font as the approved substitute when the
/// embedded font cannot draw the new text.
#[allow(clippy::too_many_arguments)]
fn replace_text(
    input: &[u8],
    page: u32,
    start: usize,
    end: usize,
    expected: &str,
    text: &str,
    fallback_font: Option<&str>,
    fonts: &dyn FontSource,
    fit: crate::overflow::Fit,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let page = page as usize;
    let before = crate::overlay::layout(input, page)?;
    if end > before.len() || start > end || before.text_in([start, end]) != expected {
        return Err(EditorError::new(
            "EDITOR_TEXT_STALE",
            "the selected text no longer matches the page; reopen the current version",
        ));
    }
    // Text inside a placed form is edited in the form's own content.
    if let Some(form) = crate::forms::target(&before, start, end)? {
        let base = form.range[0];
        let fit = fit.without_next_page();
        return crate::forms::edit_in_form(input, page as u32, &form, report, |bytes, scratch, report| {
            replace_text(bytes, scratch, start - base, end - base, expected, text, fallback_font, fonts, fit, report)
        });
    }
    if !before.editable {
        // Another font on the page does not decode: the line's own text run
        // may still be edited (QF-5213).
        return replace_in_text_object(input, page as u32, &before, start, end, expected, text, fallback_font, fonts, report).map_err(|_| {
            EditorError::new(
                "EDITOR_TEXT_NOT_EDITABLE",
                "this page's text cannot be edited in place (its fonts do not decode to exact text)",
            )
        });
    }
    // Words after the edit on its line that are spaced by positioning only
    // would lose their gaps when the line is set again: the rest of the
    // line is replaced too, with its spaces as real spaces.
    if start < end {
        if let Some(line) = before.lines.iter().find(|l| l.range[0] <= start && end <= l.range[1]) {
            let line_end = line.range[1];
            if end < line_end && before.has_virtual_space_in([end, line_end]) {
                let rest = before.text_in([end, line_end]);
                let widened = replace_text(
                    input,
                    page as u32,
                    start,
                    line_end,
                    &before.text_in([start, line_end]),
                    &format!("{text}{rest}"),
                    fallback_font,
                    fonts,
                    fit,
                    report,
                )?;
                report.caret = Some(start + text.chars().count());
                return Ok(widened);
            }
        }
    }
    // A smaller size re-sets the whole paragraph (the in-place transaction
    // keeps the source size).
    if fit.size.is_some() {
        return crate::restyle::reset_replacement(
            input, &before, page as u32, start, end, text, fallback_font, fonts, fit, report,
        );
    }
    // A pure insertion or deletion is widened by one neighbouring scalar that
    // is written back unchanged (the reflow transaction rewrites a non-empty
    // source selection).
    let (selection, replacement, caret) = if start < end && !text.is_empty() {
        ([start, end], text.to_string(), start + text.chars().count())
    } else if start > 0 {
        let kept = before.text_in([start - 1, start]);
        (
            [start - 1, end],
            format!("{kept}{text}"),
            start + text.chars().count(),
        )
    } else if end < before.len() {
        let kept = before.text_in([end, end + 1]);
        (
            [start, end + 1],
            format!("{text}{kept}"),
            start + text.chars().count(),
        )
    } else {
        return Err(EditorError::new(
            "EDITOR_TEXT_STALE",
            "a text edit needs page text to anchor the change",
        ));
    };
    let request: GeometricReflowRequest = serde_json::from_value(json!({
        "page": page,
        "source_text": before.text_in(selection),
        "replacement_text": replacement,
        "target_logical_scalar_range": selection,
    }))
    .map_err(|e| EditorError::new("EDITOR_OPERATION_INVALID", e.to_string()))?;

    let source_fonts = font_resources(input, page as u32);
    let library = fallback_font.and_then(|id| fonts.font_bytes(id).map(|bytes| (id, bytes)));
    let library_font = library.as_ref().map(|(id, _)| id.to_string());

    // 1. Keep the source font (the engine's per-run serializer, or its
    //    generated substitute when the source cannot encode the text).
    let first = attempt(input, &request, selection, page, &before, &source_fonts);
    let accepted = match first {
        Ok(result) if result.fonts_added.is_empty() => Ok((result, None)),
        // 2. A substitute was needed (or the source-font result failed the
        //    layout check): use the library font matching the source family,
        //    so the browser preview and the server replay pick the same face.
        first => match &library {
            Some((id, bytes)) => {
                let mut approved = request.clone();
                approved.font_policy = format!("approved_substitute:{id}");
                approved.approved_font_asset = Some(ApprovedFontAsset {
                    lookup_name: (*id).to_owned(),
                    bytes: bytes.clone(),
                });
                match attempt(input, &approved, selection, page, &before, &source_fonts) {
                    Ok(result) => Ok((result, library_font.clone())),
                    Err(library_error) => first
                        .map(|result| (result, None))
                        .map_err(|_| library_error),
                }
            }
            None => first.map(|result| (result, None)),
        },
    };
    let (result, used_library) = match accepted {
        Ok(accepted) => accepted,
        // A paragraph that grows more than the transaction can reflow in
        // place is re-set as new text; whether it then fits is the overflow
        // policy's to decide (the transaction's refusal stands otherwise).
        Err(error) => {
            if text.chars().count() > expected.chars().count() {
                match crate::restyle::reset_replacement(input, &before, page as u32, start, end, text, fallback_font, fonts, fit, report) {
                    Ok(bytes) => return Ok(bytes),
                    Err(reset) if reset.code == crate::overflow::OVERFLOW => return Err(reset),
                    Err(_) => {}
                }
            }
            // Shaped text (Bengali, Devanagari, Arabic …) is often written
            // as one `/ActualText` span per line: a word inside it has no
            // glyphs of its own, so the whole line is set again with the word
            // replaced (and shaped again).
            if error.message.contains("actual_text") || error.message.contains("ActualText") {
                if let Some(line) = before.lines.iter().find(|l| l.range[0] <= start && end <= l.range[1]) {
                    let [line_start, line_end] = line.range;
                    if [line_start, line_end] != [start, end] {
                        let line_text = before.text_in(line.range);
                        let chars: Vec<char> = line_text.chars().collect();
                        let (head, tail): (String, String) = (
                            chars[..start - line_start].iter().collect(),
                            chars[end - line_start..].iter().collect(),
                        );
                        let whole = format!("{head}{text}{tail}");
                        if let Ok(bytes) = replace_text(input, page as u32, line_start, line_end, &line_text, &whole, fallback_font, fonts, fit, report) {
                            report.caret = Some(start + text.chars().count());
                            return Ok(bytes);
                        }
                    }
                }
            }
            // QF-5213: the line's text run is edited in place instead.
            return replace_in_text_object(input, page as u32, &before, start, end, expected, text, fallback_font, fonts, report).map_err(|_| error);
        }
    };
    if !result.fonts_added.is_empty() {
        report.notes.push(match &used_library {
            Some(id) => format!(
                "The embedded font cannot draw every typed character (it is a subset); the edited text uses {id} from the font library."
            ),
            None => "The embedded font cannot draw every typed character; the engine's substitute font was used.".to_string(),
        });
    }
    report.fonts_added = result.fonts_added;
    report.changed_region = changed_region(&before, &result.layout);
    report.caret = Some(caret);
    // A paragraph that grew moves the text below it in its column down.
    let paragraphs: Vec<usize> = before
        .paragraphs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.range[0] < selection[1].max(selection[0] + 1) && p.range[1] > selection[0])
        .map(|(i, _)| i)
        .collect();
    let placed = crate::restyle::make_room(input, result.bytes, &before, &paragraphs, None, fit.without_next_page(), report);
    match placed {
        // The paragraph is re-set so the words that fit stay and the rest
        // continues on the next page.
        Err(error) if error.code == crate::overflow::OVERFLOW && fit.mode == crate::ops::TextOverflow::NextPage => {
            crate::restyle::reset_replacement(
                input, &before, page as u32, start, end, text, fallback_font, fonts, fit, report,
            )
        }
        other => other,
    }
}

struct Attempt {
    bytes: Vec<u8>,
    layout: PageTextLayout,
    fonts_added: Vec<String>,
}

/// One reflow attempt, accepted only when the edited text reads back exactly
/// and no glyphs on the edited lines overlap (a substitute run that was not
/// re-spaced draws on top of its neighbours). `selection` is in the layout's
/// text; text drawn over itself (fake bold) is edited in every copy, last
/// first, so each copy's offsets hold.
fn attempt(
    input: &[u8],
    request: &GeometricReflowRequest,
    selection: [usize; 2],
    page: usize,
    before: &PageTextLayout,
    source_fonts: &[String],
) -> Result<Attempt, EditorError> {
    let mut ranges = before.model_ranges(selection);
    ranges.sort_by(|a, b| b[0].cmp(&a[0]));
    let mut bytes = input.to_vec();
    for range in ranges {
        let mut copy = request.clone();
        copy.target_logical_scalar_range = Some(range);
        // The model text of the range (virtual spaces are not in it).
        copy.source_text = before.model_text_in(range);
        bytes = apply_reflow_region(&bytes, &copy)?.0;
    }
    let layout = crate::overlay::layout(&bytes, page)?;
    let [start, end] = selection;
    let prefix = before.text_in([0, start]);
    let suffix = before.text_in([end, before.len()]);
    let expected = format!("{prefix}{}{suffix}", request.replacement_text);
    if layout.text != expected {
        return Err(EditorError::new(
            "EDITOR_TEXT_LAYOUT_FAILED",
            "the edited page does not read back as the requested text",
        ));
    }
    if let Some(region) = changed_region(before, &layout) {
        if overlapping_pairs(&layout, region) > overlapping_pairs(before, region) {
            return Err(EditorError::new(
                "EDITOR_TEXT_LAYOUT_FAILED",
                "the edited line would draw glyphs on top of each other",
            ));
        }
    }
    let fonts_added = font_resources(&bytes, page as u32)
        .into_iter()
        .filter(|name| !source_fonts.contains(name))
        .collect();
    Ok(Attempt {
        bytes,
        layout,
        fonts_added,
    })
}

/// Page font resource names (the source fonts before an edit).
fn font_resources(bytes: &[u8], page: u32) -> Vec<String> {
    crate::overlay::parse(bytes)
        .map(|document| {
            crate::fonts::page_fonts(&document, page)
                .into_iter()
                .map(|f| f.resource)
                .collect()
        })
        .unwrap_or_default()
}

/// Consecutive visible glyphs, on the lines crossing `region`, that overlap
/// by more than a third of the narrower one. Compared before and after an
/// edit: kerning and italics overlap a little in the source already.
fn overlapping_pairs(layout: &PageTextLayout, region: [f64; 4]) -> usize {
    let mut count = 0;
    for line in &layout.lines {
        if line.bbox[1] > region[3] || line.bbox[3] < region[1] {
            continue;
        }
        let glyphs: Vec<_> = layout.glyphs[line.glyphs[0]..line.glyphs[1]]
            .iter()
            .filter(|g| !g.text.trim().is_empty() && !g.invisible && !g.vertical)
            .collect();
        for pair in glyphs.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let narrower = (a.bbox[2] - a.bbox[0]).min(b.bbox[2] - b.bbox[0]).max(0.01);
            let overlap = a.bbox[2].min(b.bbox[2]) - a.bbox[0].max(b.bbox[0]);
            if overlap > narrower / 3.0 {
                count += 1;
            }
        }
    }
    count
}

fn changed_region(before: &PageTextLayout, after: &PageTextLayout) -> Option<[f64; 4]> {
    let same = |a: &wellfriendpdf_engine::EditorGlyph, b: &wellfriendpdf_engine::EditorGlyph| {
        a.text == b.text
            && a.bbox
                .iter()
                .zip(b.bbox.iter())
                .all(|(x, y)| (x - y).abs() < 0.01)
    };
    let (a, b) = (&before.glyphs, &after.glyphs);
    let mut head = 0;
    while head < a.len() && head < b.len() && same(&a[head], &b[head]) {
        head += 1;
    }
    let mut tail = 0;
    while tail < a.len() - head
        && tail < b.len() - head
        && same(&a[a.len() - 1 - tail], &b[b.len() - 1 - tail])
    {
        tail += 1;
    }
    let changed = a[head..a.len() - tail]
        .iter()
        .chain(b[head..b.len() - tail].iter());
    let mut region: Option<[f64; 4]> = None;
    for glyph in changed {
        region = Some(match region {
            None => glyph.bbox,
            Some(r) => union(r, glyph.bbox),
        });
    }
    region
}

/// A redaction is saved only when the rewritten page's text can be read back
/// and nothing remains under the area. A page that cannot be read back is
/// refused rather than trusted: the check must fail closed.
fn verify_redaction(remaining: Result<usize, String>) -> Result<(), EditorError> {
    match remaining {
        Ok(0) => Ok(()),
        Ok(remaining) => Err(EditorError::new(
            "EDITOR_REDACTION_INCOMPLETE",
            format!("{remaining} glyphs remain under the redaction area; nothing was saved"),
        )),
        Err(_) => Err(EditorError::new(
            "EDITOR_REDACTION_UNVERIFIED",
            "the redacted page could not be read back to confirm its text is gone; nothing was saved",
        )),
    }
}

fn redact(
    input: &[u8],
    page: u32,
    rect: &Rect,
    fill: Rgb,
    report: &mut OperationReport,
) -> Result<Vec<u8>, EditorError> {
    let area = bounds(rect);
    let inside = |layout: &PageTextLayout| {
        layout
            .glyphs
            .iter()
            .filter(|g| !g.text.trim().is_empty())
            .filter(|g| {
                g.bbox[0] < area[2]
                    && g.bbox[2] > area[0]
                    && g.bbox[1] < area[3]
                    && g.bbox[3] > area[1]
            })
            .count()
    };
    let before = crate::overlay::layout(input, page as usize)
        .ok()
        .map(|l| inside(&l));
    let mut editor = PdfEditor::open_bytes(input.to_vec())?;
    editor.redact(
        page as usize,
        ImageRect::new(rect.x, rect.y, rect.width, rect.height),
        RedactionOptions {
            fill: rgb(&fill),
            ..RedactionOptions::default()
        },
    )?;
    let out = editor.save_to_bytes(EditMode::FullRewrite)?;
    verify_redaction(
        crate::overlay::layout(&out, page as usize)
            .map(|l| inside(&l))
            .map_err(|e| e.to_string()),
    )?;
    report.redacted_glyphs = before;
    report.changed_region = Some(area);
    report
        .notes
        .push("Content under the area was removed from the page, not covered.".into());
    Ok(out)
}

#[cfg(test)]
mod redaction_verification_tests {
    use super::verify_redaction;

    #[test]
    fn a_page_with_no_text_left_under_the_area_is_accepted() {
        assert!(verify_redaction(Ok(0)).is_ok());
    }

    #[test]
    fn remaining_glyphs_refuse_the_save() {
        assert_eq!(verify_redaction(Ok(3)).unwrap_err().code, "EDITOR_REDACTION_INCOMPLETE");
    }

    #[test]
    fn a_page_that_cannot_be_read_back_is_refused_not_trusted() {
        let error = verify_redaction(Err("content stream could not be parsed".into())).unwrap_err();
        assert_eq!(error.code, "EDITOR_REDACTION_UNVERIFIED");
    }
}

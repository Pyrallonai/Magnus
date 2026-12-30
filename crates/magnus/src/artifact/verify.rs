//! Phase 1C: Deterministic runtime verification facts for produced artifacts.
//!
//! Computes factual structural and calculation checks directly from the
//! artifact bytes/parts (Excel formula errors via `ironcalc`, OOXML structure,
//! PDF header, text integrity) without invoking any LLM judge.

use super::ooxml::xlsx;
use super::{Body, Format};
use serde::{Deserialize, Serialize};

const MAX_REPORTED_ERROR_CELLS: usize = 20;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactVerification {
    pub ok: bool,
    pub format: String,
    pub byte_len: usize,
    pub item_count: usize,
    pub formula_errors: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formula_error_cells: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_render_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_readback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
}

fn col_letters(mut col: usize) -> String {
    let mut out = String::new();
    loop {
        out.insert(0, (b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out
}

/// Inspect a freshly written [`Body`] and return objective runtime verification facts.
pub fn verify_body(body: &Body) -> ArtifactVerification {
    let format = body.format();
    let bytes = body.bytes();
    let byte_len = bytes.len();
    let mut checks = Vec::new();
    let mut formula_errors = 0usize;
    let mut formula_error_cells = Vec::new();
    let mut item_count = 0usize;
    let mut page_render_ok: Option<bool> = None;
    let mut ok = byte_len > 0;

    if byte_len == 0 {
        checks.push("empty_file".into());
    }

    match format {
        Format::Xlsx => {
            if let Some(book) = xlsx::read(bytes) {
                item_count = book.sheets.len();
                checks.push(format!("sheets:{item_count}"));
                let non_empty_cells = book.sheets.iter().any(|s| s.rows.iter().any(|r| r.iter().any(|c| !c.v.is_empty() || !c.shown.is_empty())));
                page_render_ok = Some(item_count > 0 && non_empty_cells);
                if page_render_ok == Some(false) {
                    ok = false;
                    checks.push("empty_workbook".into());
                }
                match xlsx::computed(&book) {
                    Ok(eval) => {
                        for sheet in &eval.sheets {
                            for (r, row) in sheet.rows.iter().enumerate() {
                                for (c, cell) in row.iter().enumerate() {
                                    if cell.kind == super::ooxml::sheet::Kind::Error {
                                        formula_errors += 1;
                                        if formula_error_cells.len() < MAX_REPORTED_ERROR_CELLS {
                                            formula_error_cells.push(format!("{}!{}{}: {}", sheet.name, col_letters(c), r + 1, cell.shown));
                                        }
                                    }
                                }
                            }
                        }
                        if formula_errors > 0 {
                            ok = false;
                            checks.push(format!("formula_errors:{formula_errors}"));
                        } else {
                            checks.push("formulas_ok".into());
                        }
                    }
                    Err(e) => {
                        ok = false;
                        checks.push(format!("formula_engine_error:{e}"));
                    }
                }
            } else {
                ok = false;
                page_render_ok = Some(false);
                checks.push("xlsx_parse_failed".into());
            }
        }
        Format::Docx => {
            if bytes.starts_with(b"PK") {
                checks.push("ooxml_zip_ok".into());
                if let Some(doc) = super::ooxml::word::read(bytes) {
                    item_count = doc.blocks.len();
                    checks.push(format!("blocks:{item_count}"));
                    let renderable = item_count > 0;
                    page_render_ok = Some(renderable);
                    if !renderable {
                        ok = false;
                        checks.push("empty_docx_blocks".into());
                    } else {
                        checks.push("page_render_ok".into());
                    }
                } else {
                    ok = false;
                    page_render_ok = Some(false);
                    checks.push("docx_parse_failed".into());
                }
            } else {
                ok = false;
                page_render_ok = Some(false);
                checks.push("invalid_docx_zip".into());
            }
        }
        Format::Pptx => {
            if bytes.starts_with(b"PK") {
                checks.push("ooxml_zip_ok".into());
                if let Some(deck) = super::ooxml::pptx_read::read(bytes) {
                    item_count = deck.slides.len();
                    checks.push(format!("slides:{item_count}"));
                    let renderable = item_count > 0;
                    page_render_ok = Some(renderable);
                    if !renderable {
                        ok = false;
                        checks.push("empty_pptx_slides".into());
                    } else {
                        checks.push("page_render_ok".into());
                    }
                } else {
                    ok = false;
                    page_render_ok = Some(false);
                    checks.push("pptx_parse_failed".into());
                }
            } else {
                ok = false;
                page_render_ok = Some(false);
                checks.push("invalid_pptx_zip".into());
            }
        }
        Format::Pdf => {
            if bytes.starts_with(b"%PDF-") {
                checks.push("pdf_header_ok".into());
                let page_tags = bytes.windows(6).filter(|w| *w == b"/Page\n" || *w == b"/Page " || *w == b"/Page/" || *w == b"/Page>").count();
                let has_eof = bytes.windows(5).any(|w| w == b"%%EOF");
                let structured_ok = super::pdf::read(bytes).is_some_and(|d| !d.blocks.is_empty());
                let renderable = structured_ok || (page_tags > 0 && has_eof);
                item_count = if renderable { page_tags.max(1) } else { 0 };
                page_render_ok = Some(renderable);
                if renderable {
                    checks.push(format!("pages:{item_count}"));
                    checks.push("page_render_ok".into());
                } else {
                    ok = false;
                    checks.push("unrenderable_pdf_pages".into());
                }
            } else {
                ok = false;
                page_render_ok = Some(false);
                checks.push("invalid_pdf_header".into());
            }
        }
        _ => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                item_count = text.lines().count();
                checks.push("utf8_ok".into());
                page_render_ok = Some(!text.trim().is_empty());
            } else if format.is_text() {
                ok = false;
                page_render_ok = Some(false);
                checks.push("invalid_utf8".into());
            }
        }
    }

    ArtifactVerification { ok, format: format.ext().to_string(), byte_len, item_count, formula_errors, formula_error_cells, page_render_ok, provider_readback_id: None, checks }
}

impl ArtifactVerification {
    pub fn summary_note(&self) -> String {
        if self.ok {
            format!(" Verified ({}, {} bytes).", self.checks.join(", "), self.byte_len)
        } else if self.formula_errors > 0 {
            format!(" Verification flagged {} formula error(s): {}.", self.formula_errors, self.formula_error_cells.join("; "))
        } else {
            format!(" Verification flagged issues: {}.", self.checks.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::tool::written;
    use serde_json::json;

    #[test]
    fn verify_body_flags_xlsx_formula_errors_and_passes_clean_sheet() {
        let clean = written(Format::Xlsx, "Clean", &json!({ "sheets": [{ "name": "S1", "rows": [["A", "B"], [10, "=A2*2"]] }] })).expect("clean xlsx");
        let vc = verify_body(&clean);
        assert!(vc.ok, "{vc:?}");
        assert_eq!(vc.formula_errors, 0);
        assert_eq!(vc.item_count, 1);
        assert_eq!(vc.page_render_ok, Some(true));

        let broken = written(Format::Xlsx, "Broken", &json!({ "sheets": [{ "name": "S1", "rows": [["Val"], ["=1/0"]] }] })).expect("broken xlsx");
        let vb = verify_body(&broken);
        assert!(!vb.ok, "{vb:?}");
        assert_eq!(vb.formula_errors, 1);
        assert!(!vb.formula_error_cells.is_empty());

        let pdf = written(Format::Pdf, "Report", &json!({ "blocks": [{ "type": "para", "runs": [{ "text": "Hello" }] }] })).expect("clean pdf");
        let vp = verify_body(&pdf);
        assert!(vp.ok && vp.page_render_ok == Some(true), "{vp:?}");

        let stub_pdf = Body::of_file(Format::Pdf, b"%PDF-1.4\nbinary-body".to_vec());
        let vs = verify_body(&stub_pdf);
        assert!(!vs.ok && vs.page_render_ok == Some(false), "{vs:?}");
    }
}

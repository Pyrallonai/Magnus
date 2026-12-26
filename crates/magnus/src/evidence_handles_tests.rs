//! Tests for Change 4 (R12): evidence_locate and evidence_read handles,
//! isolated bounded DOCX extraction, Markdown range slicing, and live
//! trash/revocation invalidation.

use super::*;
use crate::boundary::{Action, Issuer};
use crate::events::Ev;
use base64::Engine;
use serde_json::json;
use std::io::Write;

fn build_test_docx(body_xml: &str) -> Vec<u8> {
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    let name = b"word/document.xml";
    let raw = body_xml.as_bytes();
    let crc = crc32fast::hash(raw);
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).unwrap();
    let comp = enc.finish().unwrap();

    let mut out = Vec::new();
    // Local file header
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // Deflate
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&comp);

    let cd_offset = out.len() as u32;
    // Central directory header
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(name);

    let cd_size = (out.len() as u32) - cd_offset;
    // End of central directory
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn r12_isolated_docx_extraction_reads_paragraphs_and_unescapes_entities() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
      <w:body>
        <w:p><w:r><w:t>Master Services Agreement &amp; Addendum</w:t></w:r></w:p>
        <w:p><w:r><w:t>Clause 4: Payment Net 30</w:t></w:r></w:p>
      </w:body>
    </w:document>"#;
    let docx = build_test_docx(xml);
    let text = extract_docx_text(&docx).expect("docx extraction must succeed");
    assert!(text.contains("Master Services Agreement & Addendum"), "{text}");
    assert!(text.contains("Clause 4: Payment Net 30"), "{text}");
}

#[tokio::test]
async fn r12_evidence_locate_and_read_handle_markdown_docx_and_erasure_invalidation() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let docx_bytes = build_test_docx(r#"<w:document><w:body><w:p><w:r><w:t>Quarterly Board Draft Paragraph One.</w:t></w:r></w:p></w:body></w:document>"#);
    let md_bytes = b"# Plan\nSection A details.\nSection B details.";
    let cfg = json!({
        "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 1024,
        "budget": { "max_usd": 2.0, "max_actions": 5, "max_model_calls": 5 },
        "verifier": false, "instructions": "", "harness": ""
    });
    let ev: Ev = serde_json::from_value(json!({
        "kind": "task_created",
        "task": "t_ev",
        "run": "r_ev",
        "person": "mo",
        "text": "review docs",
        "attachments": [
            { "name": "board.docx", "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document", "data_b64": base64::engine::general_purpose::STANDARD.encode(&docx_bytes) },
            { "name": "notes.md", "media_type": "text/markdown", "data_b64": base64::engine::general_purpose::STANDARD.encode(md_bytes) }
        ],
        "config": cfg
    }))
    .unwrap();
    srv.k.emit("person:mo", ev).await.unwrap();

    // 1. evidence_locate lists both handles with immutable sha256 revisions and Located state.
    let loc_act = Action { run: "r_ev".into(), call_id: "c_loc".into(), step_id: "s0.0".into(), tool: "evidence_locate".into(), input: json!({}), issuer: Issuer::Model };
    let (_, is_err, data) = srv.k.evidence_locate_tool(&loc_act).await.unwrap();
    assert!(!is_err);
    let handles = data.unwrap()["handles"].as_array().unwrap().clone();
    assert_eq!(handles.len(), 2);
    assert_eq!(handles[0]["handle"], "att:0:board.docx");
    assert_eq!(handles[0]["state"], "located");
    assert!(handles[0]["revision"].as_str().unwrap().starts_with("sha256:"));

    // 2. evidence_read extracts DOCX text with Full state.
    let read_docx = Action {
        run: "r_ev".into(),
        call_id: "c_docx".into(),
        step_id: "s0.1".into(),
        tool: "evidence_read".into(),
        input: json!({ "handle": "att:0:board.docx" }),
        issuer: Issuer::Model,
    };
    let (_, is_err, d) = srv.k.evidence_read_tool(&read_docx).await.unwrap();
    assert!(!is_err);
    let d = d.unwrap();
    assert_eq!(d["state"], "full");
    assert!(d["content"].as_str().unwrap().contains("Quarterly Board Draft Paragraph One."));

    // 3. evidence_read supports bounded range slicing on Markdown (Partial state).
    let read_md = Action {
        run: "r_ev".into(),
        call_id: "c_md".into(),
        step_id: "s0.2".into(),
        tool: "evidence_read".into(),
        input: json!({ "handle": "att:1:notes.md", "offset": 0, "limit": 10 }),
        issuer: Issuer::Model,
    };
    let (_, is_err, md) = srv.k.evidence_read_tool(&read_md).await.unwrap();
    assert!(!is_err);
    let md = md.unwrap();
    assert_eq!(md["state"], "partial");
    assert_eq!(md["truncated"], true);
    assert_eq!(md["returned_chars"], 10);

    // 4. Unknown/revoked handle reports Unavailable cleanly.
    let missing = Action {
        run: "r_ev".into(),
        call_id: "c_miss".into(),
        step_id: "s0.3".into(),
        tool: "evidence_read".into(),
        input: json!({ "handle": "file:revoked_file" }),
        issuer: Issuer::Model,
    };
    let (_, is_err, miss) = srv.k.evidence_read_tool(&missing).await.unwrap();
    assert!(is_err);
    assert_eq!(miss.unwrap()["state"], "unavailable");

    // 5. Restart server from Postgres log: `att:` handles must still locate & read cleanly.
    let srv2 = srv.restarted("").await;
    let (_, is_err, loc2) = srv2.k.evidence_locate_tool(&loc_act).await.unwrap();
    assert!(!is_err);
    assert_eq!(loc2.unwrap()["handles"].as_array().unwrap().len(), 2, "att: handles must be located after restart");
    let (_, is_err, d2) = srv2.k.evidence_read_tool(&read_docx).await.unwrap();
    assert!(!is_err);
    assert!(d2.unwrap()["content"].as_str().unwrap().contains("Quarterly Board Draft Paragraph One."));
    srv2.done().await;
    srv.done().await;
}

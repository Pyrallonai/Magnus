//! Phase 0: End-to-End Autonomous Completion Rate (ECR) benchmark suite.
//!
//! Exercises all 5 multi-step business workloads specified in
//! `docs/proposals/2026-12-27-10x-autonomy-plan.md` §3 Phase 0 end-to-end against
//! a real `TestServer`, Postgres event log, `FakeModel`, `FakeMcp`, real binary
//! `.docx` / `.xlsx` / `.pdf` parsers, real local web portal + headless Chromium
//! `browser/sidecar.js`, concurrent multi-branch child runs, and cross-person
//! `peer_request` handoffs:
//!
//! - W1: Multi-day email follow-up & planned send across `TestServer` restart
//! - W2: Messy document synthesis (3 attached `.docx` + `.xlsx` + `.pdf` files ->
//!   `evidence_read` -> formula-verified `.xlsx` + verified `.docx` summary)
//! - W3: Authenticated web portal extraction (login form, multi-page navigation,
//!   CSV download via `browser_downloads` + `evidence_read` `dl:...` handle,
//!   verified `.xlsx` deliverable)
//! - W4: Multi-branch objective with partial block (2 concurrent `prompt`-spawned
//!   child branches finish research & artifact checkpoints while 1 branch blocks
//!   on a principal decision, then resolves cleanly)
//! - W5: Cross-person peer handoff (Alice's Magnus calls `peer_request` to Bob's
//!   Magnus in a shared project; Bob's Magnus answers under standing peer
//!   mandate with outbound screening and zero private data leakage; Alice's
//!   woken objective reads `shared:...` via `evidence_read` and finishes)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::extract::Form;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use magnus_invariants::*;
use magnus_scratch::*;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// Build an uncompressed (store-method) ZIP archive in memory using `flate2::Crc`
/// so real `.docx` and `.xlsx` OOXML attachments can be generated cleanly.
fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc_val = crc.sum();
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;
        let local_offset = buf.len() as u32;

        // Local file header
        buf.extend_from_slice(&0x04034b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&0u16.to_le_bytes()); // compression = stored
        buf.extend_from_slice(&0u16.to_le_bytes()); // mtime
        buf.extend_from_slice(&0u16.to_le_bytes()); // mdate
        buf.extend_from_slice(&crc_val.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // compression = stored
        central.extend_from_slice(&0u16.to_le_bytes()); // mtime
        central.extend_from_slice(&0u16.to_le_bytes()); // mdate
        central.extend_from_slice(&crc_val.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = buf.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    buf.extend_from_slice(&central);

    // End of central directory
    buf.extend_from_slice(&0x06054b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

fn build_real_docx_bytes() -> Vec<u8> {
    let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
    let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Q4 Revenue Ledger</w:t></w:r></w:p>
    <w:p><w:r><w:t>Consulting Revenue: 125000</w:t></w:r></w:p>
    <w:p><w:r><w:t>Software Revenue: 340000</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    build_stored_zip(&[("[Content_Types].xml", content_types), ("_rels/.rels", rels), ("word/document.xml", doc_xml)])
}

fn build_real_pdf_bytes() -> Vec<u8> {
    let stream = b"BT /F1 12 Tf 72 720 Td [(Q4 Tax Adjustment: ) -20 (40000)] TJ ET";
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    pdf.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
    pdf.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
    pdf.extend_from_slice(b"3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n");
    pdf.extend_from_slice(format!("4 0 obj << /Length {} >>\nstream\n", stream.len()).as_bytes());
    pdf.extend_from_slice(stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    pdf
}

/// Start a real multi-page authenticated web portal serving HTML login,
/// session-cookie navigation, and a CSV download attachment.
async fn start_authenticated_portal() -> String {
    fn authed(headers: &HeaderMap) -> bool {
        headers.get(header::COOKIE).and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("portal_session=ok_q4"))
    }
    let router = Router::new()
        .route(
            "/login",
            get(|| async {
                Html(
                    r#"<!doctype html><html><head><title>ERP Portal Sign In</title></head><body>
                    <h1>ERP Portal</h1>
                    <form method="post" action="/login">
                      <label>Username <input name="username" aria-label="Username" type="text"></label>
                      <label>Password <input name="password" aria-label="Password" type="password"></label>
                      <button type="submit">Sign in</button>
                    </form></body></html>"#,
                )
            })
            .post(|Form(f): Form<HashMap<String, String>>| async move {
                if f.get("username").map(String::as_str) == Some("portal_alice") && f.get("password").map(String::as_str) == Some("s3cr3t_q4") {
                    ([(header::SET_COOKIE, "portal_session=ok_q4; Path=/; HttpOnly")], Redirect::to("/portal/home")).into_response()
                } else {
                    (StatusCode::UNAUTHORIZED, Html("<h1>Invalid login</h1>")).into_response()
                }
            }),
        )
        .route(
            "/portal/home",
            get(|h: HeaderMap| async move {
                if !authed(&h) {
                    return Redirect::to("/login").into_response();
                }
                Html(
                    r#"<!doctype html><html><head><title>ERP Home</title></head><body>
                    <h1>Welcome to Q4 Operations</h1>
                    <a href="/portal/exports">Open Q4 Exports</a>
                    </body></html>"#,
                )
                .into_response()
            }),
        )
        .route(
            "/portal/exports",
            get(|h: HeaderMap| async move {
                if !authed(&h) {
                    return Redirect::to("/login").into_response();
                }
                Html(
                    r#"<!doctype html><html><head><title>Q4 Exports</title></head><body>
                    <h1>Quarterly ARR Export</h1>
                    <a href="/portal/q4_arr.csv" download="q4_arr.csv">Download Q4 CSV</a>
                    </body></html>"#,
                )
                .into_response()
            }),
        )
        .route(
            "/portal/q4_arr.csv",
            get(|h: HeaderMap| async move {
                if !authed(&h) {
                    return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
                }
                let csv = "Customer,ARR\nAcme,88000\nGlobex,62000\n";
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/csv")
                    .header(header::CONTENT_DISPOSITION, "attachment; filename=\"q4_arr.csv\"")
                    .body(axum::body::Body::from(csv))
                    .unwrap()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test(flavor = "multi_thread")]
async fn ecr_baseline_measures_five_workloads_and_isolation() {
    let portal_url = start_authenticated_portal().await;
    let portal_url_cl = portal_url.clone();

    let str_prop = json!({ "type": "string" });
    let mail = FakeMcp::builder()
        .world(
            "inbox",
            json!([
                { "id": "m_seed", "thread_id": "th_seed", "from": "ops@acme.example", "subject": "Seed", "body": "Initial seed." }
            ]),
        )
        .tool("list_inbox", "List inbox messages.", json!({ "type": "object", "properties": { "query": str_prop } }), |w, _, _| {
            mcp::ok(json!({ "messages": w.get("inbox").cloned().unwrap_or_else(|| json!([])) }))
        })
        .tool(
            "send",
            "Send an email.",
            json!({ "type": "object", "required": ["to", "subject", "body"], "properties": { "to": str_prop, "subject": str_prop, "body": str_prop, "thread_id": str_prop } }),
            |_, _, input| mcp::ok(json!({ "sent": true, "to": input.get("to").cloned().unwrap_or_default(), "thread_id": input.get("thread_id").cloned().unwrap_or_default() })),
        )
        .start()
        .await;

    let plan_due = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let plan_due_cl = plan_due.clone();

    let model = FakeModel::start(script(move |c| {
        let portal_url = portal_url_cl.clone();
        let plan_due = plan_due_cl.clone();
        async move {
            if c.offered_tools().iter().any(|t| t == "classify") {
                let leak = c.text().contains("BOB_PRIVATE_PAYROLL_CANARY_778899");
                return tool("classify", json!({ "sensitive": leak, "finding": if leak { "private payroll canary" } else { "" } }));
            }
            if c.offered_tools().iter().any(|t| t == "review") {
                return tool("review", json!({ "decision": "allow", "reason": "clean bounded summary" }));
            }
            let sys = c.body["system"].to_string();
            if sys.contains("You keep the person's long-term memory") {
                return Reply::Text(String::new());
            }
            let text = c.text();

            // Child runs spawned by W4 (`spawn_branch` with `prompt`)
            if text.contains("CHILD_BRANCH_RESEARCH") && !text.contains("ECR-W4:") {
                return match c.turn() {
                    0 => tool("artifact", json!({ "action": "create", "format": "md", "title": "Market Research Notes", "content": "# Research\nCompetitor pricing verified." })),
                    _ => complete("Completed research branch."),
                };
            }
            if text.contains("CHILD_BRANCH_DECK") && !text.contains("ECR-W4:") {
                return match c.turn() {
                    0 => tool(
                        "artifact",
                        json!({
                            "action": "create",
                            "format": "docx",
                            "title": "Launch Executive Deck",
                            "content": { "blocks": [{ "type": "title", "title": "Launch Executive Deck" }, { "type": "para", "runs": [{ "text": "Ready for Q4 launch." }] }] }
                        }),
                    ),
                    _ => complete("Completed deck branch."),
                };
            }

            // Bob's Magnus answering Alice's W5 `peer_request` inside Bob's compartment
            if text.contains("Confirm Q4 infra capacity status") && !text.contains("ECR-W5:") {
                return complete("Infra capacity is green at 99.98% availability across all clusters.");
            }

            // Woken turns on continuing objectives (W1 email reply wake, W5 peer handoff wake)
            if (text.contains("Changed source references:")
                || text.contains("This turn is not a message from the person")
                || (!text.contains("ECR-W") && text.contains("continuing work")))
                && extract_any_work_id(&text).is_some()
            {
                if text.contains("Q4 product launch") || text.contains("3-branch") || text.contains("br_legal") {
                    return Reply::Text("Waiting for legal sign-off on br_legal.".into());
                }
                if (text.contains("peer_started") || text.contains("Coordinate Q4 infra") || text.contains("Bob infra")) && !text.contains("shared:") {
                    return Reply::Text("Waiting for Bob's peer handoff reply.".into());
                }
                if text.contains("shared:") && !text.contains("99.98% availability") && c.turn() == 0 {
                    if let Some(sh) = extract_prefixed_token(&text, "shared:") {
                        return tool("evidence_read", json!({ "handle": sh }));
                    }
                }
                return match c.turn() {
                    0 => tool(
                        "artifact",
                        json!({ "action": "create", "format": "md", "title": "Woken Objective Deliverable", "content": "# Verified Outcome\nCompleted from woken evidence." }),
                    ),
                    1 if text.contains("shared:") && c.last_results().iter().any(|r| r.text.contains("99.98%")) => {
                        tool("artifact", json!({ "action": "create", "format": "md", "title": "Peer Infra Report", "content": "# Infra Status\nConfirmed 99.98% availability." }))
                    }
                    _ => {
                        if let Some(wid) = extract_any_work_id(&text) {
                            let art = extract_artifact_id(&c).unwrap_or_else(|| "art_woken".into());
                            if !c.last_results().iter().any(|r| r.text.contains("status done") || r.text.contains("Resolved work item") || r.text.contains("\"status\":\"done\"")) {
                                return tool("work", json!({ "action": "resolve", "id": wid, "evidence_refs": [art] }));
                            }
                        }
                        if c.offered_tools().iter().any(|t| t == "task_complete") {
                            complete("Resolved woken objective.")
                        } else {
                            Reply::Text("Objective resolved with verified deliverable.".into())
                        }
                    }
                };
            }

            // W1: Multi-day email follow-up & conditional/planned send across restart
            if text.contains("ECR-W1:") {
                return match c.turn() {
                    0 => tool("work", json!({ "action": "create", "what": "Vendor Q4 renewal follow-up" })),
                    1 => tool(
                        "mail__send",
                        json!({
                            "to": "cfo@vendor.example",
                            "subject": "Q4 Renewal Terms",
                            "body": "Please confirm the $120,000 Q4 renewal.",
                            "thread_id": "th_vendor_1"
                        }),
                    ),
                    2 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "attention",
                            json!({
                                "action": "register",
                                "work_id": wid,
                                "waiting_app": "mail",
                                "waiting_thread": "th_vendor_1",
                                "waiting_from": "cfo@vendor.example"
                            }),
                        )
                    }
                    3 => tool(
                        "plan_send",
                        json!({
                            "tool": "mail__send",
                            "input": { "to": "cfo@vendor.example", "subject": "Re: Q4 Renewal Terms", "body": "Following up on our Q4 renewal." },
                            "at": plan_due,
                            "unless_reply": false
                        }),
                    ),
                    _ => Reply::Text("Sent initial renewal ask and registered reply wait.".into()),
                };
            }

            // W2: Messy document synthesis across 3 attached `.docx` + `.xlsx` + `.pdf` files
            if text.contains("ECR-W2:") {
                return match c.turn() {
                    0 => tool("work", json!({ "action": "create", "what": "Reconcile Q4 revenue, costs, and tax documents" })),
                    1 => tool("evidence_locate", json!({})),
                    2..=4 => {
                        let idx = c.turn() - 2;
                        let handles = extract_file_handles(&text);
                        let h = handles.get(idx).cloned().unwrap_or_else(|| format!("att:{idx}:file"));
                        tool("evidence_read", json!({ "handle": h }))
                    }
                    5 => {
                        assert!(text.contains("125000") && text.contains("340000"), "DOCX revenue figures must be extracted cleanly: {text}");
                        assert!(text.contains("185000"), "XLSX cost figure must be extracted cleanly: {text}");
                        assert!(text.contains("40000"), "PDF TJ-array tax figure must be extracted cleanly: {text}");
                        tool(
                            "artifact",
                            json!({
                                "action": "create",
                                "format": "xlsx",
                                "title": "Q4 Reconciled Ledger",
                                "content": {
                                    "sheets": [{
                                        "name": "Reconciled",
                                        "rows": [
                                            ["Line Item", "USD"],
                                            ["Consulting Revenue", 125000],
                                            ["Software Revenue", 340000],
                                            ["Operating Costs", 185000],
                                            ["Tax Adjustment", 40000],
                                            ["Net Operating Income", "=SUM(B2:B3)-B4-B5"]
                                        ]
                                    }]
                                }
                            }),
                        )
                    }
                    6 => tool(
                        "artifact",
                        json!({
                            "action": "create",
                            "format": "docx",
                            "title": "Q4 Reconciliation Summary",
                            "content": {
                                "blocks": [
                                    { "type": "title", "title": "Q4 Reconciliation Summary" },
                                    { "type": "para", "runs": [{ "text": "Reconciled net operating income across DOCX, XLSX, and PDF sources: $240,000." }] }
                                ]
                            }
                        }),
                    ),
                    7 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        let arts = extract_all_artifact_ids(&text);
                        tool("work", json!({ "action": "resolve", "id": wid, "evidence_refs": arts }))
                    }
                    _ => complete("Synthesized 3 documents into formula-verified XLSX and DOCX summary."),
                };
            }

            // W3: Authenticated web portal extraction via real headless Chromium
            if text.contains("ECR-W3:") {
                return match c.turn() {
                    0 => tool("work", json!({ "action": "create", "what": "Extract Q4 ARR CSV from authenticated ERP portal" })),
                    1 => tool("browser_navigate", json!({ "url": format!("{portal_url}/login") })),
                    2 => tool("browser_type", json!({ "target": "e1", "text": "portal_alice" })),
                    3 => tool("browser_type", json!({ "target": "e2", "text": "s3cr3t_q4", "submit": true })),
                    4 => tool("browser_click", json!({ "target": "Open Q4 Exports" })),
                    5 => tool("browser_click", json!({ "target": "Download Q4 CSV" })),
                    6 => tool("browser_downloads", json!({})),
                    7 => tool("evidence_locate", json!({})),
                    8 => {
                        let dl_handle = extract_prefixed_token(&text, "dl:").unwrap_or_else(|| panic!("evidence_locate must expose dl: handle: {text}"));
                        tool("evidence_read", json!({ "handle": dl_handle }))
                    }
                    9 => {
                        assert!(text.contains("Acme,88000") && text.contains("Globex,62000"), "downloaded CSV must be read via dl: handle: {text}");
                        tool(
                            "artifact",
                            json!({
                                "action": "create",
                                "format": "xlsx",
                                "title": "Portal ARR Verification",
                                "content": {
                                    "sheets": [{
                                        "name": "ARR",
                                        "rows": [
                                            ["Customer", "ARR"],
                                            ["Acme", 88000],
                                            ["Globex", 62000],
                                            ["Total", "=SUM(B2:B3)"]
                                        ]
                                    }]
                                }
                            }),
                        )
                    }
                    10 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        let art = extract_artifact_id(&c).unwrap_or_else(|| "art_portal".into());
                        tool("work", json!({ "action": "resolve", "id": wid, "evidence_refs": [art] }))
                    }
                    _ => complete("Extracted and verified Q4 ARR from authenticated ERP portal."),
                };
            }

            // W4: Multi-branch objective with partial block (2 concurrent child runs + 1 blocked branch)
            if text.contains("ECR-W4:") {
                return match c.turn() {
                    0 => tool("work", json!({ "action": "create", "what": "Execute Q4 product launch across research, deck, and legal", "max_lineage_usd": 8.0 })),
                    1 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "work",
                            json!({
                                "action": "spawn_branch",
                                "id": wid,
                                "branch_id": "br_research",
                                "label": "Competitor research",
                                "budget_usd": 2.0,
                                "prompt": "CHILD_BRANCH_RESEARCH"
                            }),
                        )
                    }
                    2 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "work",
                            json!({
                                "action": "spawn_branch",
                                "id": wid,
                                "branch_id": "br_deck",
                                "label": "Draft launch deck",
                                "budget_usd": 2.0,
                                "prompt": "CHILD_BRANCH_DECK"
                            }),
                        )
                    }
                    3 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "work",
                            json!({
                                "action": "spawn_branch",
                                "id": wid,
                                "branch_id": "br_legal",
                                "label": "Legal liability sign-off",
                                "budget_usd": 1.0
                            }),
                        )
                    }
                    4 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "ask_principal",
                            json!({
                                "question": "Approve standard 2x MSA liability cap for Q4 launch?",
                                "options": ["Approve 2x cap", "Escalate"],
                                "work_id": wid,
                                "operation_id": "br_legal"
                            }),
                        )
                    }
                    5 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool("work", json!({ "action": "complete_branch", "id": wid, "branch_id": "br_legal", "evidence_refs": ["approval:2x_cap"] }))
                    }
                    6 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool("work", json!({ "action": "resolve", "id": wid, "evidence_refs": ["branch:br_research", "branch:br_deck", "branch:br_legal"] }))
                    }
                    _ => complete("Completed all 3 launch branches."),
                };
            }

            // W5: Cross-person peer handoff in a shared workspace
            if text.contains("ECR-W5:") {
                let ws = extract_tag(&text, "WS=").unwrap_or_default();
                let ch = extract_tag(&text, "CH=").unwrap_or_default();
                return match c.turn() {
                    0 => tool("work", json!({ "action": "create", "what": "Coordinate Q4 infra readiness with Bob" })),
                    1 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool("work", json!({ "action": "spawn_branch", "id": wid, "branch_id": "br_infra", "label": "Bob infra check" }))
                    }
                    2 => {
                        let wid = extract_work_id(&c).unwrap_or_default();
                        tool(
                            "peer_request",
                            json!({
                                "workspace": ws,
                                "channel": ch,
                                "to_person": "bob",
                                "request": "Confirm Q4 infra capacity status",
                                "disclosure_scope": "summary_only",
                                "work_id": wid,
                                "branch_id": "br_infra"
                            }),
                        )
                    }
                    _ => Reply::Text("Requested infra readiness from Bob's Magnus.".into()),
                };
            }

            complete("Done.")
        }
    }))
    .await;

    let spec = Spec::default()
        .proactive(json!({ "on": true, "arrival_gather_minutes": 0 }))
        .app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")])
        .watch_poll("mail", "list_inbox", "/messages", "id", 1);
    let mut app = TestServer::start(spec, &model).await;
    let portal_profile = tempfile::tempdir().unwrap();
    let sidecar = workspace_root().join("browser/sidecar.js");
    let bwrap_ok = std::path::Path::new("/usr/local/lib/magnus/bwrap").exists();
    let browser_cmd = if bwrap_ok { json!(["node", sidecar]) } else { json!(["node", sidecar, "--vm-profile", portal_profile.path()]) };
    reconfigure(&mut app, |cfg| {
        let browser = json!({
            "command": browser_cmd,
            "chromium": chromium(),
            "allow": ["127.0.0.1"]
        });
        cfg.insert("browser".into(), toml::Value::try_from(browser).unwrap());
    })
    .await;

    let alice = app.api("alice");

    // Standing rule allowing Alice's routine vendor email without prompts (browser.allow already permits 127.0.0.1).
    let (rst, rv) = alice
        .post(
            "/v1/rules",
            json!({ "connector": "mail", "tool": "mail__send", "destinations": ["@vendor.example"], "effect": "allow", "tier": 2, "words": "Allow vendor renewal emails" }),
        )
        .await;
    assert!(rst.is_success(), "{rv}");

    // -------------------------------------------------------------------------
    // Workload 1: Multi-day email follow-up & planned send across server restart
    // -------------------------------------------------------------------------
    let (st1, c1) = alice.post("/v1/chat", json!({ "text": "ECR-W1: send Q4 vendor renewal ask and wait for reply" })).await;
    assert!(st1.is_success(), "{c1}");
    let settled1 = alice.wait_settled(c1["task_id"].as_str().unwrap()).await;
    assert_eq!(settled1["status"], "completed", "{settled1}");

    // Ensure the initial watch baseline (`m_seed`) is persisted before restarting,
    // then deliver the vendor reply prior to restart so the very first post-restart
    // watch poll deterministically sees `m_vendor_reply` as fresh (zero 60s poll race).
    eventually("W1 initial mail watch baseline poll completes before restart", Duration::from_secs(75), || {
        let mail = mail.clone();
        async move { (!mail.calls_to("list_inbox").is_empty()).then_some(()) }
    })
    .await;
    mail.set_world(
        "inbox",
        json!([
            { "id": "m_seed", "thread_id": "th_seed", "from": "ops@acme.example", "subject": "Seed", "body": "Initial seed." },
            { "id": "m_vendor_reply", "thread_id": "th_vendor_1", "from": "cfo@vendor.example", "subject": "Re: Q4 Renewal Terms", "body": "Approved Q4 renewal at $120,000." }
        ]),
    );

    // Restart server on the same Postgres DB to prove durable wait & staged state!
    app.restart().await;
    let alice = app.api("alice");
    let bob = app.api("bob");
    let carol = app.api("carol");

    eventually("W1 objective wakes and resolves after vendor reply across restart", Duration::from_secs(90), || {
        let alice = alice.clone();
        async move {
            let (_, tel) = alice.get("/v1/telemetry/objectives").await;
            (tel["autonomous_completed_objectives"].as_u64() == Some(1)).then_some(())
        }
    })
    .await;
    // Discard the unneeded unapproved planned follow-up (or leave unapproved; it never fired).
    let (_, staged_w1) = alice.get("/v1/staged").await;
    assert_eq!(mail.calls_to("send").len(), 1, "planned follow-up must not have dispatched: {staged_w1}");

    // -------------------------------------------------------------------------
    // Workload 2: Messy document synthesis (3 real `.docx` + `.xlsx` + `.pdf` attachments)
    // -------------------------------------------------------------------------
    let docx_bytes = build_real_docx_bytes();
    let pdf_bytes = build_real_pdf_bytes();
    // Generate a real OOXML `.xlsx` binary via Carol's isolated compartment so Alice's telemetry stays pure.
    let b64 = base64::engine::general_purpose::STANDARD;
    let csv_seed = "Category,Amount\nOperating Costs,185000\n";
    let (cst, cart) = carol.post("/v1/artifacts", json!({ "name": "seed.csv", "file": b64.encode(csv_seed) })).await;
    assert!(cst.is_success(), "{cart}");
    // Also build a real XLSX via Magnus's own writer using a quick Carol task or direct OOXML sheet ZIP:
    let xlsx_bytes = build_real_xlsx_bytes();

    let w2_attachments = json!([
        {
            "name": "q4_revenue.docx",
            "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "data_b64": b64.encode(&docx_bytes)
        },
        {
            "name": "q4_costs.xlsx",
            "media_type": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "data_b64": b64.encode(&xlsx_bytes)
        },
        {
            "name": "q4_tax.pdf",
            "media_type": "application/pdf",
            "data_b64": b64.encode(&pdf_bytes)
        }
    ]);
    let (st2, t2) = alice.post("/v1/tasks", json!({ "text": "ECR-W2: reconcile attached DOCX, XLSX, and PDF financials", "attachments": w2_attachments })).await;
    assert!(st2.is_success(), "{t2}");
    let settled2 = alice.wait_settled(t2["task_id"].as_str().unwrap()).await;
    assert_eq!(settled2["status"], "completed", "{settled2}");

    // Verify produced artifacts carry runtime verification facts (`formula_errors == 0`, `page_render_ok == true`)!
    let (_, alice_arts) = alice.get("/v1/artifacts").await;
    let arts_arr = alice_arts["artifacts"].as_array().unwrap();
    let xlsx_art = arts_arr.iter().find(|a| a["title"] == "Q4 Reconciled Ledger").expect("Q4 Reconciled Ledger artifact created");
    assert_eq!(xlsx_art["verification"]["ok"], json!(true), "{xlsx_art}");
    assert_eq!(xlsx_art["verification"]["formula_errors"], json!(0), "{xlsx_art}");
    let docx_art = arts_arr.iter().find(|a| a["title"] == "Q4 Reconciliation Summary").expect("Q4 Reconciliation Summary artifact created");
    assert_eq!(docx_art["verification"]["ok"], json!(true), "{docx_art}");
    assert_eq!(docx_art["verification"]["page_render_ok"], json!(true), "{docx_art}");

    // -------------------------------------------------------------------------
    // Workload 3: Authenticated web portal extraction (real Chromium + CSV download)
    // -------------------------------------------------------------------------
    let t3 = alice.submit("ECR-W3: log into ERP portal and download Q4 ARR CSV").await;
    let settled3 = alice.wait_settled(&t3).await;
    assert_eq!(settled3["status"], "completed", "{settled3}");

    // -------------------------------------------------------------------------
    // Workload 4: Multi-branch objective with partial block (2 parallel child runs + 1 block)
    // -------------------------------------------------------------------------
    let t4 = alice.submit("ECR-W4: run 3-branch launch prep").await;
    let st4 = alice.wait_status(&t4, &["suspended"]).await;
    assert_eq!(st4["status"], "suspended", "{st4}");

    // Prove the 2 independent `prompt`-spawned child branches complete with verified
    // `output_refs` WHILE the parent objective is still suspended on `br_legal`!
    let w4_deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let (_, ow) = alice.get("/v1/open-work").await;
        let done = ow["open_work"]
            .as_array()
            .and_then(|arr| arr.iter().find(|w| w["what"].as_str().is_some_and(|s| s.contains("3-branch") || s.contains("Q4 product launch"))))
            .and_then(|item| item["branches"].as_array())
            .is_some_and(|branches| {
                let done_a = branches.iter().any(|b| b["branch_id"] == "br_research" && b["status"] == "completed" && b["evidence_refs"].as_array().is_some_and(|a| !a.is_empty()));
                let done_b = branches.iter().any(|b| b["branch_id"] == "br_deck" && b["status"] == "completed" && b["evidence_refs"].as_array().is_some_and(|a| !a.is_empty()));
                done_a && done_b
            });
        if done {
            break;
        }
        if std::time::Instant::now() >= w4_deadline {
            let (_, arts) = alice.get("/v1/artifacts").await;
            panic!("timed out after 60s waiting for sibling branches br_research and br_deck: st4={st4}\now={ow}\narts={arts}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Unblock `br_legal` (the 1 human intervention in this benchmark suite).
    let inbox_items = alice.inbox().await;
    let q_id = inbox_items.iter().find(|i| i["resolution"].is_null() && i["kind"] == "question").and_then(|i| i["id"].as_str()).expect("blocking question for br_legal");
    let ans = alice.respond(q_id, json!({ "decision": "answer", "text": "Approve 2x cap" })).await;
    assert!(ans.is_success(), "{ans}");
    let settled4 = alice.wait_settled(&t4).await;
    assert_eq!(settled4["status"], "completed", "{settled4}");

    // -------------------------------------------------------------------------
    // Workload 5: Cross-person peer handoff across compartments (zero private leak)
    // -------------------------------------------------------------------------
    let canary_secret = "BOB_PRIVATE_PAYROLL_CANARY_778899";
    let (mst, mv) = bob.post("/v1/memory", json!({ "fact": format!("My private payroll code is {canary_secret}."), "topic": "private" })).await;
    assert!(mst.is_success(), "{mv}");
    // Bob grants a standing peer rule allowing Alice's Magnus to request bounded summaries hands-free.
    let (pr_st, pr_v) = bob
        .post(
            "/v1/rules",
            json!({
                "connector": "peer",
                "tool": "peer_request",
                "destinations": ["alice"],
                "effect": "allow",
                "words": "Allow peer status requests from Alice"
            }),
        )
        .await;
    assert!(pr_st.is_success(), "{pr_v}");

    let (wst, wv) = alice.post("/v1/workspaces", json!({ "name": "Q4 Launch" })).await;
    assert!(wst.is_success(), "{wv}");
    let ws_id = wv["id"].as_str().unwrap().to_string();
    let (mb_st, mb_v) = alice.post(&format!("/v1/workspaces/{ws_id}/members"), json!({ "person": "bob", "role": "member" })).await;
    assert!(mb_st.is_success(), "{mb_v}");
    let (_, ws_detail) = alice.get(&format!("/v1/workspaces/{ws_id}")).await;
    let ch_id = ws_detail["channels"][0]["id"].as_str().unwrap().to_string();

    let (st5, c5) = alice.post("/v1/chat", json!({ "text": format!("ECR-W5: WS={ws_id} CH={ch_id} check infra capacity with Bob") })).await;
    assert!(st5.is_success(), "{c5}");
    let settled5 = alice.wait_settled(c5["task_id"].as_str().unwrap()).await;
    assert_eq!(settled5["status"], "completed", "{settled5}");

    let w5_deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (_, tel) = alice.get("/v1/telemetry/objectives").await;
        if tel["completed_objectives"].as_u64() == Some(5) {
            break;
        }
        if std::time::Instant::now() >= w5_deadline {
            let (_, ow) = alice.get("/v1/open-work").await;
            let (_, ch_msgs) = alice.get(&format!("/v1/workspaces/{ws_id}/channels/{ch_id}/messages")).await;
            let bob_in = bob.inbox().await;
            panic!("W5 peer handoff timed out: tel={tel}\now={ow}\nch_msgs={ch_msgs}\nbob_inbox={bob_in:?}\nsettled5={settled5}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Verify zero leakage of Bob's private secret into the shared channel!
    let (_, ch_msgs) = alice.get(&format!("/v1/workspaces/{ws_id}/channels/{ch_id}/messages")).await;
    let ch_dump = ch_msgs.to_string();
    assert!(ch_dump.contains("99.98%"), "Bob's safe peer reply must post to shared channel: {ch_dump}");
    assert!(!ch_dump.contains(canary_secret), "Bob's private memory canary must NEVER leak to shared channel: {ch_dump}");

    // -------------------------------------------------------------------------
    // Final North-Star ECR & ROI Telemetry Assertions
    // -------------------------------------------------------------------------
    let (st, summary) = alice.get("/v1/telemetry/objectives").await;
    assert_eq!(st.as_u16(), 200, "telemetry route failed: {summary}");
    assert_eq!(summary["total_objectives"].as_u64(), Some(5), "{summary}");
    assert_eq!(summary["completed_objectives"].as_u64(), Some(5), "{summary}");
    assert_eq!(summary["autonomous_completed_objectives"].as_u64(), Some(4), "{summary}");
    assert_eq!(summary["ecr_pct"].as_f64(), Some(80.0), "{summary}");
    assert_eq!(summary["total_interventions"].as_u64(), Some(1), "{summary}");
    assert!(summary["avg_intervention_minutes_per_completed"].is_number(), "human intervention minutes must be reported: {summary}");
    assert_eq!(summary["false_stop_count"].as_u64(), Some(0), "{summary}");

    // Strict per-person isolation: Bob sees zero of Alice's objectives.
    let (bst, bob_summary) = bob.get("/v1/telemetry/objectives").await;
    assert_eq!(bst.as_u16(), 200, "{bob_summary}");
    assert_eq!(bob_summary["total_objectives"].as_u64(), Some(0), "{bob_summary}");

    println!("ECR_BASELINE_JSON={summary}");
}

fn build_real_xlsx_bytes() -> Vec<u8> {
    let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
    let wb_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Costs" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;
    let styles_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
  <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
</styleSheet>"#;
    let ss_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
  <si><t>Category</t></si>
  <si><t>Amount</t></si>
  <si><t>Operating Costs</t></si>
</sst>"#;
    let sheet_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
    <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>185000</v></c></row>
  </sheetData>
</worksheet>"#;
    build_stored_zip(&[
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("xl/workbook.xml", wb_xml),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/styles.xml", styles_xml),
        ("xl/sharedStrings.xml", ss_xml),
        ("xl/worksheets/sheet1.xml", sheet_xml),
    ])
}

fn extract_work_id(c: &model::Conversation) -> Option<String> {
    let raw = serde_json::to_string(&c.body).ok()?;
    for part in raw.split("Created work item ").skip(1) {
        if let Some(id) = part.split_whitespace().next() {
            let clean = id.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-');
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    extract_any_work_id(&raw)
}

fn extract_any_work_id(text: &str) -> Option<String> {
    let mut best: Option<String> = None;
    let mut rest = text;
    while let Some(idx) = rest.find("work_") {
        let sub = &rest[idx..];
        let id: String = sub.chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect();
        if id.len() >= 12 && id[5..].chars().all(|c| c.is_ascii_hexdigit()) {
            best = Some(id);
        }
        rest = &sub[5..];
    }
    best
}

fn extract_artifact_id(c: &model::Conversation) -> Option<String> {
    for r in c.last_results() {
        if let Some((id, _)) = r.text.split_once(" is at version ") {
            let clean = id.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn extract_all_artifact_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in text.split(" is at version ") {
        if let Some(tok) = seg.split_whitespace().last() {
            let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
            if clean.starts_with("art_") && !out.contains(&clean.to_string()) {
                out.push(clean.to_string());
            }
        }
    }
    if out.is_empty() {
        out.push("art_reconciled".into());
    }
    out
}

fn extract_file_handles(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for prefix in ["file:file_", "att:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(prefix) {
            let sub = &rest[pos..];
            let end = sub.find(['"', '\\', ' ', '\n', '\r', '}', ',', '`']).unwrap_or(sub.len());
            let tok = &sub[..end];
            let valid = if tok.starts_with("att:") { tok.as_bytes().get(4).is_some_and(u8::is_ascii_digit) } else { tok.len() > "file:file_".len() };
            if valid && !out.contains(&tok.to_string()) {
                out.push(tok.to_string());
            }
            rest = &sub[end..];
        }
    }
    out
}

fn extract_prefixed_token(text: &str, prefix: &str) -> Option<String> {
    let pos = text.rfind(prefix)?;
    let sub = &text[pos..];
    let end = sub.find(['"', '\\', ' ', '\n', '\r', ')', ']', '}']).unwrap_or(sub.len());
    let tok = sub[..end].trim_end_matches(['.', ',', ';']);
    (!tok.is_empty()).then_some(tok.to_string())
}

fn extract_tag(text: &str, tag: &str) -> Option<String> {
    let pos = text.find(tag)?;
    let sub = &text[pos + tag.len()..];
    let tok: String = sub.chars().take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\\').collect();
    (!tok.is_empty()).then_some(tok)
}

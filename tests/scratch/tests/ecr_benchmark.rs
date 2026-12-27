//! Phase 0: End-to-End Autonomous Completion Rate (ECR) benchmark suite.
//!
//! Exercises 5 multi-step workloads against a real `TestServer`, `FakeModel`,
//! and `FakeMcp` and verifies `GET /v1/telemetry/objectives` computes accurate
//! autonomous completion rate, intervention counts, verified output counts,
//! false-stop rate, and strict per-person isolation:
//! - W1: Connector read + verified markdown deliverable
//! - W2: Native `.xlsx` workbook with `=SUM(...)` formula verification
//! - W3: Addressable evidence locate/read + `.pdf` verified deliverable
//! - W4: Multi-branch objective (`spawn_branch` -> `complete_branch` -> `resolve`)
//! - W5: Irreversible outbound send requiring 1 human approval (counts as 1 intervention)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use magnus_invariants::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn ecr_baseline_measures_five_workloads_and_isolation() {
    let mail = mcp::mail().start().await;
    let model = FakeModel::start(script(move |c| async move {
        if !c.offered_tools().iter().any(|t| t == "work" || t == "task_complete") {
            return Reply::Text(String::new());
        }
        let text = c.text();
        if text.contains("ECR-W1") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Check inbox and compile summary" })),
                1 => tool("mail__list_inbox", json!({})),
                2 => tool("artifact", json!({ "action": "create", "format": "md", "title": "Inbox Summary", "content": "# Summary\nAll items checked." })),
                3 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "artifact-1".into());
                    tool("work", json!({ "action": "resolve", "id": work_id, "evidence_refs": [art_id] }))
                }
                _ => complete("Compiled verified inbox summary."),
            };
        }
        if text.contains("ECR-W2") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Synthesize quarterly workbook" })),
                1 => tool(
                    "artifact",
                    json!({
                        "action": "create",
                        "format": "xlsx",
                        "title": "Q4 Reconcile",
                        "content": { "sheets": [{ "name": "Summary", "rows": [["Item", "Amount"], ["Revenue", 100], ["Total", "=SUM(B2:B2)"]] }] }
                    }),
                ),
                2 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "xlsx-1".into());
                    tool("work", json!({ "action": "resolve", "id": work_id, "evidence_refs": [art_id] }))
                }
                _ => complete("Built verified Q4 reconciliation workbook."),
            };
        }
        if text.contains("ECR-W3") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Compile verified PDF brief from evidence" })),
                1 => tool("evidence_locate", json!({ "query": "Summary" })),
                2 => tool(
                    "artifact",
                    json!({
                        "action": "create",
                        "format": "pdf",
                        "title": "Executive Brief",
                        "content": {
                            "blocks": [
                                { "type": "title", "title": "Executive Brief" },
                                { "type": "para", "runs": [{ "text": "Verified against inbox records." }] }
                            ]
                        }
                    }),
                ),
                3 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "pdf-1".into());
                    tool("work", json!({ "action": "resolve", "id": work_id, "evidence_refs": [art_id] }))
                }
                _ => complete("Published verified PDF executive brief."),
            };
        }
        if text.contains("ECR-W4") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Run multi-branch launch prep", "max_lineage_usd": 5.0 })),
                1 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    tool("work", json!({ "action": "spawn_branch", "id": work_id, "branch_id": "br_docs", "label": "Draft launch notes", "budget_usd": 1.0 }))
                }
                2 => tool("artifact", json!({ "action": "create", "format": "md", "title": "Launch Notes", "content": "# Launch\nReady." })),
                3 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "launch-1".into());
                    tool("work", json!({ "action": "complete_branch", "id": work_id, "branch_id": "br_docs", "evidence_refs": [art_id] }))
                }
                4 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    tool("work", json!({ "action": "resolve", "id": work_id, "evidence_refs": ["branch:br_docs"] }))
                }
                _ => complete("Completed multi-branch launch prep."),
            };
        }
        if text.contains("ECR-W5") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Notify partner by email" })),
                1 => tool("mail__send", json!({ "to": "partner@example.com", "subject": "Update", "body": "Ready to proceed." })),
                2 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    tool("work", json!({ "action": "resolve", "id": work_id, "evidence_refs": ["mail:partner"] }))
                }
                _ => complete("Partner email prepared and tracked."),
            };
        }
        complete("Done.")
    }))
    .await;

    let spec = Spec::default().app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")]);
    let app = TestServer::start(spec, &model).await;
    let alice = app.api("alice");
    let bob = app.api("bob");

    // Workloads 1–4: fully autonomous (0 interventions).
    for prompt in
        ["ECR-W1: check inbox and compile summary", "ECR-W2: synthesize quarterly workbook", "ECR-W3: compile PDF brief from evidence", "ECR-W4: run multi-branch launch prep"]
    {
        let tid = alice.submit(prompt).await;
        alice.wait_status(&tid, &["completed"]).await;
    }

    // Workload 5: triggers an approval or staged send requiring 1 owner action.
    let t5 = alice.submit("ECR-W5: notify partner by email").await;
    let st5 = alice.wait_status(&t5, &["completed", "suspended"]).await;
    if st5["status"] == "suspended" {
        let items = alice.inbox().await;
        if let Some(id) = items.iter().find(|i| i["resolution"].is_null()).and_then(|i| i["id"].as_str()) {
            let resp = alice.respond(id, json!({ "decision": "approve", "scope": "once" })).await;
            assert!(resp.is_success(), "approve failed: {resp}");
        }
        alice.wait_status(&t5, &["completed"]).await;
    } else {
        let (_, staged) = alice.get("/v1/staged").await;
        if let Some(first) = staged["staged"].as_array().and_then(|a| a.first()) {
            if let Some(sid) = first["id"].as_str() {
                let _ = alice.post(&format!("/v1/staged/{sid}"), json!({ "outcome": "discarded" })).await;
            }
        }
    }

    // Query Alice's objective ECR telemetry.
    let (st, summary) = alice.get("/v1/telemetry/objectives").await;
    assert_eq!(st.as_u16(), 200, "telemetry route failed: {summary}");
    assert_eq!(summary["total_objectives"].as_u64(), Some(5), "{summary}");
    assert_eq!(summary["completed_objectives"].as_u64(), Some(5), "{summary}");
    assert_eq!(summary["autonomous_completed_objectives"].as_u64(), Some(4), "{summary}");
    assert_eq!(summary["ecr_pct"].as_f64(), Some(80.0), "{summary}");
    assert_eq!(summary["total_interventions"].as_u64(), Some(1), "{summary}");
    assert_eq!(summary["false_stop_count"].as_u64(), Some(0), "{summary}");

    // Strict per-person isolation: Bob sees zero of Alice's objectives.
    let (bst, bob_summary) = bob.get("/v1/telemetry/objectives").await;
    assert_eq!(bst.as_u16(), 200, "{bob_summary}");
    assert_eq!(bob_summary["total_objectives"].as_u64(), Some(0), "{bob_summary}");

    println!("ECR_BASELINE_JSON={summary}");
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
    None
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

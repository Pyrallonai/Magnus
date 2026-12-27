//! Phase 0: End-to-End Autonomous Completion Rate (ECR) benchmark suite.
//!
//! Exercises multi-step autonomous workloads against a real `TestServer`,
//! `FakeModel`, and `FakeMcp` and verifies `GET /v1/telemetry/objectives`
//! computes accurate autonomous completion rate, intervention counts,
//! verified output counts, false-stop rate, and strict per-person isolation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use magnus_invariants::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn ecr_baseline_measures_autonomous_objectives_and_interventions() {
    let mail = mcp::mail().start().await;
    let model = FakeModel::start(script(move |c| async move {
        if !c.offered_tools().iter().any(|t| t == "work" || t == "task_complete") {
            return Reply::Text(String::new());
        }
        let text = c.text();
        if text.contains("ECR-W1") {
            return match c.turn() {
                0 => tool("work", json!({ "op": "create", "goal": "Check inbox and compile summary" })),
                1 => tool("mail__list_inbox", json!({})),
                2 => tool("artifact_create", json!({ "format": "md", "title": "Inbox Summary", "content": "# Summary\nAll items checked." })),
                3 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "artifact-1".into());
                    tool("work", json!({ "op": "resolve", "id": work_id, "evidence_refs": [art_id] }))
                }
                _ => complete("Compiled verified inbox summary."),
            };
        }
        if text.contains("ECR-W2") {
            return match c.turn() {
                0 => tool("work", json!({ "op": "create", "goal": "Synthesize quarterly workbook" })),
                1 => tool(
                    "artifact_create",
                    json!({
                        "format": "xlsx",
                        "title": "Q4 Reconcile",
                        "content": { "sheets": [{ "name": "Summary", "rows": [["Item", "Amount"], ["Revenue", 100], ["Total", "=SUM(B2:B2)"]] }] }
                    }),
                ),
                2 => {
                    let work_id = extract_work_id(&c).unwrap_or_default();
                    let art_id = extract_artifact_id(&c).unwrap_or_else(|| "xlsx-1".into());
                    tool("work", json!({ "op": "resolve", "id": work_id, "evidence_refs": [art_id] }))
                }
                _ => complete("Built verified Q4 reconciliation workbook."),
            };
        }
        complete("Done.")
    }))
    .await;

    let spec = Spec::default().app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")]);
    let app = TestServer::start(spec, &model).await;
    let alice = app.api("alice");
    let bob = app.api("bob");

    // Workload 1: multi-step connector read + artifact creation + durable objective resolution.
    let t1 = alice.submit("ECR-W1: check inbox and compile summary").await;
    alice.wait_status(&t1, &["completed"]).await;

    // Workload 2: native Excel workbook generation with formula + objective resolution.
    let t2 = alice.submit("ECR-W2: synthesize quarterly workbook").await;
    alice.wait_status(&t2, &["completed"]).await;

    // Query Alice's objective ECR telemetry.
    let (st, summary) = alice.get("/v1/telemetry/objectives").await;
    assert_eq!(st.as_u16(), 200, "telemetry route failed: {summary}");
    assert_eq!(summary["total_objectives"].as_u64(), Some(2), "{summary}");
    assert_eq!(summary["completed_objectives"].as_u64(), Some(2), "{summary}");
    assert_eq!(summary["autonomous_completed_objectives"].as_u64(), Some(2), "{summary}");
    assert_eq!(summary["ecr_pct"].as_f64(), Some(100.0), "{summary}");
    assert_eq!(summary["total_interventions"].as_u64(), Some(0), "{summary}");
    assert_eq!(summary["false_stop_count"].as_u64(), Some(0), "{summary}");

    // Strict per-person isolation: Bob sees zero of Alice's objectives.
    let (bst, bob_summary) = bob.get("/v1/telemetry/objectives").await;
    assert_eq!(bst.as_u16(), 200, "{bob_summary}");
    assert_eq!(bob_summary["total_objectives"].as_u64(), Some(0), "{bob_summary}");

    println!("ECR_BASELINE_JSON={summary}");
}

fn extract_work_id(c: &model::Conversation) -> Option<String> {
    let raw = serde_json::to_string(&c.body).ok()?;
    for marker in ["\"id\":\"", "\"id\": \""] {
        for part in raw.split(marker).skip(1) {
            if let Some(id) = part.split('"').next() {
                if id.len() >= 16 && id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') && !id.starts_with("art") {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn extract_artifact_id(c: &model::Conversation) -> Option<String> {
    for r in c.last_results() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&r.text) {
            if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                return Some(id.to_string());
            }
        }
    }
    None
}

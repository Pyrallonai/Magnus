//! Nova's screens in the real app, framed as its mockup draws them
//! (`desktop/tests/nova-screens.mjs`).
use magnus_invariants::*;
use magnus_scratch::*;
use serde_json::json;
fn workspace_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn nova_pages_have_the_mockups_top_bar() {
    let model = FakeModel::start(script(|_| async move { Reply::Text("Recorded.".into()) })).await;
    let app = TestServer::start(Spec::default(), &model).await;
    let alice = app.api("alice");
    for text in ["**Plan** the offsite", "Draft the budget note", "Check the venue list"] {
        let (status, chat) = alice.post("/v1/chat", json!({ "text": text })).await;
        assert!(status.is_success(), "{chat}");
    }
    assert!(set_password(&app, "alice", PASSWORD));
    let out = tokio::process::Command::new("node")
        .arg(workspace_root().join("desktop/tests/nova-screens.mjs"))
        .env("MAGNUS_URL", &app.base)
        .env("MAGNUS_PASSWORD", PASSWORD)
        .env("MAGNUS_CHROMIUM", chromium())
        .envs(shots())
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("{}", String::from_utf8_lossy(&out.stdout));
}

#[tokio::test(flavor = "multi_thread")]
async fn outcome_cockpit_renders_all_sections_and_resolves_decisions() {
    let mail = mcp::mail().start().await;
    let wake_by = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let wake_by_cl = wake_by.clone();
    let model = FakeModel::start(script(move |c| {
        let wake_by = wake_by_cl.clone();
        async move {
            let sys = c.body["system"].to_string();
            if sys.contains("You keep the person's long-term memory") {
                return Reply::Text(String::new());
            }
            if c.offered_tools().iter().any(|t| t == "observe") {
                return Reply::Text("Reviewed quietly.".into());
            }
            let first =
                c.messages().first().cloned().unwrap_or_default()["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
            if first.contains("Seed cockpit state") {
                return match c.turn() {
                    0 => tool(
                        "artifact",
                        json!({
                            "action": "create",
                            "title": "Q4 Vendor Brief",
                            "format": "md",
                            "content": "# Q4 Vendor Brief\n\nVerified vendor analysis."
                        }),
                    ),
                    1 => tool("work", json!({ "action": "create", "what": "Close Q4 vendor contracts", "max_lineage_usd": 5.0 })),
                    2 => {
                        let all = c.text();
                        let wid = all.find("work_").map(|idx| all[idx..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect::<String>()).unwrap_or_default();
                        let art = all
                            .find("art_")
                            .map(|idx| all[idx..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect::<String>())
                            .unwrap_or_else(|| "art_seeded".into());
                        tool(
                            "work",
                            json!({
                                "action": "spawn_branch",
                                "id": wid,
                                "label": "Audit SOC2",
                                "budget_usd": 1.5,
                                "evidence_refs": [art]
                            }),
                        )
                    }
                    3 => {
                        let all = c.text();
                        let wid = all.find("work_").map(|idx| all[idx..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect::<String>()).unwrap_or_default();
                        let art = all
                            .find("art_")
                            .map(|idx| all[idx..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect::<String>())
                            .unwrap_or_else(|| "art_seeded".into());
                        tool("work", json!({ "action": "link_evidence", "id": wid, "evidence_refs": [art] }))
                    }
                    4 => {
                        let all = c.text();
                        let wid = all.find("work_").map(|idx| all[idx..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect::<String>()).unwrap_or_default();
                        tool("attention", json!({ "action": "register", "work_id": wid, "by": wake_by }))
                    }
                    5 => tool(
                        "mail__send",
                        json!({
                            "to": "vendor@acme.com",
                            "subject": "Q4 Renewal Notice",
                            "body": "Sending renewal notice under standing rule."
                        }),
                    ),
                    _ => Reply::Text("Prepared vendor brief and scheduled renewal.".into()),
                };
            }
            if first.contains("Ask contract term") {
                return match c.turn() {
                    0 => tool(
                        "ask_principal",
                        json!({
                            "question": "Which contract term should we accept?",
                            "options": ["Net 30", "Net 45"]
                        }),
                    ),
                    _ => tool("task_complete", json!({ "summary": "Accepted selected contract term." })),
                };
            }
            Reply::Text("Recorded.".into())
        }
    }))
    .await;

    let spec = Spec::default().app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")]);
    let app = TestServer::start(spec, &model).await;
    let alice = app.api("alice");
    assert!(set_password(&app, "alice", PASSWORD));

    // Create a standing rule with a 5-minute grace window so `mail__send` enters an active undo window.
    let (rst, rv) = alice
        .post(
            "/v1/rules",
            json!({
                "connector": "mail",
                "tool": "mail__send",
                "destinations": ["vendor@acme.com"],
                "effect": "allow",
                "grace_window_secs": 300,
                "tier": 2,
                "words": "Allow mail to vendor@acme.com with 5m undo"
            }),
        )
        .await;
    assert!(rst.is_success(), "{rv}");

    let (cst, chat_res) = alice.post("/v1/chat", json!({ "text": "Seed cockpit state" })).await;
    assert!(cst.is_success(), "{chat_res}");
    let settled_chat = alice.wait_settled(chat_res["task_id"].as_str().unwrap()).await;
    assert_eq!(settled_chat["status"], "completed", "{settled_chat}");

    // Start a task that blocks on a multiple-choice question.
    let (tst, task_res) = alice.post("/v1/tasks", json!({ "text": "Ask contract term" })).await;
    assert!(tst.is_success(), "{task_res}");
    let blocked_task_id = task_res["task_id"].as_str().unwrap().to_string();
    let suspended = alice.wait_settled(&blocked_task_id).await;
    assert_eq!(suspended["status"], "suspended", "{suspended}");

    let out = tokio::process::Command::new("node")
        .arg(workspace_root().join("desktop/tests/briefing-cockpit.mjs"))
        .env("MAGNUS_URL", &app.base)
        .env("MAGNUS_PASSWORD", PASSWORD)
        .env("MAGNUS_CHROMIUM", chromium())
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    // Verify server-side: grace-window staged send was cancelled (zero provider sends) and blocked task completed!
    let (_, staged_after) = alice.get("/v1/staged").await;
    assert_eq!(staged_after["items"].as_array().map(Vec::len), Some(0), "grace send must be cancelled: {staged_after}");
    assert!(mail.calls_to("send").is_empty(), "cancelled grace send must never call mail provider");

    let finished = alice.wait_settled(&blocked_task_id).await;
    assert_eq!(finished["status"], "completed", "1-click option button on #/briefing must resume and complete task: {finished}");
}

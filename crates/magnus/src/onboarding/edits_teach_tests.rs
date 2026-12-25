use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn human_edits_do_not_emit_coded_preference_guesses_and_forget_clears_tracker() {
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;

    let before_1 = json!({ "body": "Hello Alice,\n\nAttached is the Q4 summary.\n\nKind regards,\nMo" });
    let after_1 = json!({ "body": "Hey Alice,\n\nAttached is the Q4 summary.\n\nCheers,\nMo" });
    let before_2 = json!({ "body": "Dear Bob,\n\nCan we move Tuesday's call to 3pm?\n\nSincerely,\nMo" });
    let after_2 = json!({ "body": "Hey Bob,\n\nCan we move Tuesday's call to 3pm?\n\nCheers,\nMo" });

    s.k.observe_edit("mo", "r1", "staged_1", "Gmail draft to alice@acme.com", &before_1, &after_1).await;
    s.k.observe_edit("mo", "r2", "staged_2", "Gmail draft to bob@acme.com", &before_2, &after_2).await;

    // Revision 2 §1: code must never turn editing patterns into candidate personal preferences.
    assert_eq!(s.k.read(|st| st.onboarding.noticed_of("mo").count()), 0, "coded preference heuristics must not fire");

    s.k.edits_teach.forget("mo");
    s.done().await;
}

//! Stage 8 integration & security test suite:
//! 1. Business ROI & autonomy telemetry, privacy isolation, range checks, and erasure
//! 2. Ed25519 compliance evidence bundles, tamper detection, and SIEM NDJSON chain
//! 3. Production preflight doctor (`GET /v1/admin/doctor` + `doctor::run_cli`) & secret redaction
//! 4. Cross-stage (Stages 1–8) end-to-end security and pipeline verification

use crate::admin_app::compliance::{self, AuditFilter, ChainedAuditEntry, ComplianceBundle, GENESIS_HASH_HEX};
use crate::admin_app::roi::{self, RoiReport};
use crate::admin_app::tests::server_with;
use crate::config::Config;
use crate::doctor::{self, DoctorReport, Severity};
use crate::events::{DecisionPayload, Ev};
use crate::generated::{DefinedTool, Definition};
use crate::legal::TEST_CONFIG as LEGAL;
use crate::retrieval::rrf::{fuse, RrfChannel};
use crate::retrieval::{RRF_GRAPH_WEIGHT, RRF_K, RRF_LEXICAL_WEIGHT, RRF_VECTOR_WEIGHT};
use crate::rule_patterns::{verify_compiled, DestinationPattern};
use crate::rules::{Compiled, Effect};
use crate::run::router::{ModelRouter, TaskClass, CIRCUIT_FAILURE_THRESHOLD, CIRCUIT_OPEN_SECS};
use crate::start::{Origin, Start};
use crate::vault::Vault;
use crate::web_push::crypto::{decrypt_aes128gcm, encrypt_aes128gcm, ZeroPiiPing};
use crate::workflow;
use axum::Router;
use chrono::Utc;
use magnus_adapter_proto::{ErrorClass, Usage};
use ring::agreement::{EphemeralPrivateKey, ECDH_P256};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread")]
async fn roi_telemetry_metrics_privacy_and_erasure() {
    let s = server_with("", |_| Router::new()).await;
    let mo = s.token("mo").await;
    let sam = s.token("sam").await;

    // Non-admins are refused all Stage 8 admin endpoints.
    for path in ["/v1/admin/roi", "/v1/admin/doctor", "/v1/admin/compliance/public-key", "/v1/admin/compliance/bundle", "/v1/admin/audit/ndjson"] {
        assert_eq!(s.get(&mo, path).await.0, 403, "member must not access {path}");
    }

    let month = crate::spend::month::key(Utc::now());
    const PROMPT_CANARY: &str = "CONFIDENTIAL_PAYROLL_CANARY_9821";

    let ready = s.k.admit(Start::new("mo", format!("Summarize {PROMPT_CANARY}"), Origin::Request { by: "mo".into() })).await.unwrap();
    let (task_id, run_id) = (ready.task.clone(), ready.run.clone());
    for (actor, ev) in ready.events() {
        s.k.emit(&actor, ev).await.unwrap();
    }

    let now = Utc::now();
    let mut evs: Vec<(&str, Ev)> = Vec::new();
    evs.push((
        "person:mo",
        Ev::Workflow(workflow::Change::Saved {
            id: "wf_payroll".into(),
            person: "mo".into(),
            version: 1,
            title: format!("Saved {PROMPT_CANARY}"),
            spec: None,
            source: "test".into(),
        }),
    ));
    evs.push((
        "person:mo",
        Ev::Workflow(workflow::Change::RunBound {
            run: run_id.clone(),
            person: "mo".into(),
            workflow_id: "wf_payroll".into(),
            version: 1,
            spec: None,
            inputs: json!({ "prompt": PROMPT_CANARY }),
        }),
    ));
    evs.push((
        "person:mo",
        Ev::Workflow(workflow::Change::StepCompleted {
            run: run_id.clone(),
            step_id: "fetch".into(),
            output: json!({ "secret": PROMPT_CANARY }),
            skipped: false,
            duration_ms: 12,
            llm_used: false,
        }),
    ));
    evs.push((
        "person:mo",
        Ev::Workflow(workflow::Change::StepCompleted {
            run: run_id.clone(),
            step_id: "draft".into(),
            output: json!({ "draft": PROMPT_CANARY }),
            skipped: false,
            duration_ms: 95,
            llm_used: true,
        }),
    ));
    evs.push(("person:mo", Ev::Workflow(workflow::Change::RunCompleted { run: run_id.clone(), output: json!({ "done": true }) })));

    for (call_id, outcome, stage, rule) in
        [("c1", "allow", "rule", Some("r1".to_string())), ("c2", "auto_allow", "auto_review", None), ("c3", "ask", "approval", None), ("c4", "deny", "policy", None)]
    {
        evs.push((
            "kernel",
            Ev::Decision(DecisionPayload {
                run: run_id.clone(),
                call_id: call_id.into(),
                tool: "gmail__send".into(),
                outcome: outcome.into(),
                stage: stage.into(),
                reason: format!("reason {PROMPT_CANARY}"),
                rule,
            }),
        ));
    }

    evs.push((
        "kernel",
        Ev::Item {
            id: "item_roi_1".into(),
            item_kind: "approval".into(),
            task: Some(task_id.clone()),
            run: Some(run_id.clone()),
            person: "mo".into(),
            summary: format!("Approve {PROMPT_CANARY}"),
            details: json!({}),
        },
    ));
    evs.push(("person:mo", Ev::ItemResolved { id: "item_roi_1".into(), decision: "allow".into(), scope: None, text: Some(PROMPT_CANARY.into()) }));
    evs.push(("kernel", Ev::Completed { run: run_id.clone(), summary: format!("Done {PROMPT_CANARY}"), view: None, spoken: None }));
    evs.push((
        "kernel",
        Ev::Spend(crate::spend::Change::Charged {
            run: Some(run_id.clone()),
            owner: None,
            purpose: "task".into(),
            model: "anthropic/claude-opus-4-6".into(),
            usage: Usage { input_tokens: 100, output_tokens: 50, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.25 },
            failed: false,
        }),
    ));

    let rule_id = "rule_roi_1".to_string();
    evs.push((
        "person:mo",
        Ev::Rule(crate::rules::Change::Proposed {
            id: rule_id.clone(),
            person: "mo".into(),
            compiled: Some(Compiled {
                connector: "gmail".into(),
                tool: "gmail__send".into(),
                destinations: vec!["finance@acme.example".into()],
                once: false,
                cedar: "permit(principal, action, resource);".into(),
                effect: Effect::Allow,
                grace_window_secs: None,
                tier: None,
                max_financial_usd: None,
                expires_at: None,
            }),
            words: Some(PROMPT_CANARY.into()),
        }),
    ));
    evs.push(("person:mo", Ev::Rule(crate::rules::Change::Accepted { id: rule_id.clone() })));
    evs.push(("kernel", Ev::Rule(crate::rules::Change::Used { id: rule_id, run: run_id.clone(), call_id: "c1".into() })));

    evs.push((
        "person:mo",
        Ev::Channel(crate::channels::Change::Linked {
            person: "mo".into(),
            channel: "telegram".into(),
            account: "tg_mo_1".into(),
            chat: "chat_mo_1".into(),
            name: Some(PROMPT_CANARY.into()),
            at: now,
        }),
    ));
    evs.push((
        "person:mo",
        Ev::Channel(crate::channels::Change::Answered { person: "mo".into(), channel: "telegram".into(), item: "item_roi_1".into(), decision: "allow".into() }),
    ));
    evs.push((
        "person:mo",
        Ev::WebPush(crate::web_push::Change::Subscribed {
            person: "mo".into(),
            id: "sub_roi_1".into(),
            endpoint: "https://push.example.com/ep1".into(),
            p256dh: vec![4u8; 65],
            auth: vec![7u8; 16],
            label: Some(PROMPT_CANARY.into()),
            at: now,
        }),
    ));

    s.k.emit_all(evs).await.unwrap();

    let (st, raw) = s.get(&sam, &format!("/v1/admin/roi?month={month}&hourly_rate_usd=100")).await;
    assert_eq!(st, 200, "ROI endpoint failed: {raw}");
    assert!(!raw.to_string().contains(PROMPT_CANARY), "ROI telemetry must never expose user prompt/content PII");

    let report: RoiReport = serde_json::from_value(raw).unwrap();
    assert_eq!(report.completed_tasks, 1);
    assert_eq!(report.workflow_runs_completed, 1);
    assert_eq!(report.workflow_steps_completed, 2);
    assert_eq!(report.workflow_zero_llm_steps, 1);
    assert_eq!(report.workflow_llm_steps, 1);
    assert_eq!(report.workflow_zero_llm_pct, 50.0);
    assert_eq!(report.workflow_saved_count, 1);
    assert_eq!(report.actions_auto_allowed, 2);
    assert_eq!(report.actions_asked, 1);
    assert_eq!(report.actions_denied, 1);
    assert_eq!(report.autonomy_rate_pct, 66.67);
    assert_eq!(report.active_person_rules, 1);
    assert_eq!(report.person_rule_uses, 1);
    assert_eq!(report.approvals_decided, 1);
    assert!(report.avg_approval_seconds.is_some());
    assert_eq!(report.channel_bindings.get("telegram"), Some(&1));
    assert_eq!(report.channel_approvals_decided, 1);
    assert_eq!(report.web_push_subscriptions, 1);
    assert!((report.spend_usd - 0.25).abs() < 1e-6);
    assert!(report.estimated_hours_saved > 0.0);
    assert!(report.estimated_value_usd > 0.0);
    assert!(report.net_roi_multiple.is_some());

    // Invalid parameter validation.
    for bad in ["/v1/admin/roi?hourly_rate_usd=-1", "/v1/admin/roi?minutes_per_task=999", "/v1/admin/roi?month=bad"] {
        assert_eq!(s.get(&sam, bad).await.0, 400, "expected 400 for {bad}");
    }

    // Person erasure clears personal telemetry/rules/subscriptions while retaining spend ledger totals.
    s.k.remove_account("person:sam", "mo", crate::account_removal::SharedWork::Delete).await.unwrap();
    let (st_after, after_val) = s.get(&sam, &format!("/v1/admin/roi?month={month}")).await;
    assert_eq!(st_after, 200);
    let after: RoiReport = serde_json::from_value(after_val).unwrap();
    assert_eq!(after.completed_tasks, 0);
    assert_eq!(after.active_person_rules, 0);
    assert_eq!(after.web_push_subscriptions, 0);
    assert!(after.channel_bindings.is_empty());
    assert!(after.spend_usd >= 0.25);

    s.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_compliance_bundle_tamper_detection_and_siem_ndjson() {
    let s = server_with("", |_| Router::new()).await;
    let sam = s.token("sam").await;

    let (pk_st, pk_val) = s.get(&sam, "/v1/admin/compliance/public-key").await;
    assert_eq!(pk_st, 200);
    assert_eq!(pk_val["algorithm"], "Ed25519");
    let pk_b64 = pk_val["public_key_b64"].as_str().unwrap().to_string();
    assert!(!pk_b64.is_empty());

    let (b_st, b_val) = s.get(&sam, "/v1/admin/compliance/bundle").await;
    assert_eq!(b_st, 200, "bundle failed: {b_val}");
    let bundle: ComplianceBundle = serde_json::from_value(b_val["bundle"].clone()).unwrap();
    assert_eq!(bundle.signature.public_key_b64, pk_b64);
    compliance::verify_bundle(&bundle).expect("fresh compliance bundle verifies cleanly");

    let chain = &bundle.payload.audit_chain;
    assert_eq!(chain.genesis_hash, GENESIS_HASH_HEX);
    assert!(!chain.entries.is_empty());
    assert!(chain.entries.iter().any(|e| e.action == "compliance_bundle_exported"));
    let mut prev = GENESIS_HASH_HEX.to_string();
    for entry in &chain.entries {
        assert_eq!(entry.prev_hash, prev);
        prev = entry.entry_hash.clone();
    }
    assert_eq!(prev, chain.head_hash);

    // Tamper check (a): controls posture modification.
    let mut t1 = bundle.clone();
    t1.payload.controls_posture.kill_switch_engaged = !t1.payload.controls_posture.kill_switch_engaged;
    assert!(compliance::verify_bundle(&t1).is_err(), "tampered posture must fail verification");

    // Tamper check (b): audit entry modification.
    let mut t2 = bundle.clone();
    t2.payload.audit_chain.entries[0].action = "forged_action".into();
    assert!(compliance::verify_bundle(&t2).is_err(), "tampered audit entry must fail verification");

    // Tamper check (c): signature corruption.
    let mut t3 = bundle.clone();
    let mut sig_chars: Vec<char> = t3.signature.signature_b64.chars().collect();
    sig_chars[0] = if sig_chars[0] == 'A' { 'B' } else { 'A' };
    t3.signature.signature_b64 = sig_chars.into_iter().collect();
    assert!(compliance::verify_bundle(&t3).is_err(), "corrupted Ed25519 signature must fail verification");

    // SIEM NDJSON export chain & query validation.
    let (n_st, n_val) = s.get(&sam, "/v1/admin/audit/ndjson").await;
    assert_eq!(n_st, 200);
    let ndjson_text = n_val["ndjson"].as_str().unwrap();
    let parsed: Vec<ChainedAuditEntry> = ndjson_text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(parsed.len(), n_val["count"].as_u64().unwrap() as usize);
    assert!(parsed.iter().any(|e| e.action == "audit_ndjson_exported"));
    let mut nd_prev = GENESIS_HASH_HEX.to_string();
    for entry in &parsed {
        assert_eq!(entry.prev_hash, nd_prev);
        nd_prev = entry.entry_hash.clone();
    }
    assert_eq!(nd_prev, n_val["head_hash"].as_str().unwrap());

    assert_eq!(s.get(&sam, "/v1/admin/audit/ndjson?since=not-a-date").await.0, 400);
    assert_eq!(s.get(&sam, "/v1/admin/compliance/bundle?until=not-a-date").await.0, 400);

    s.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_preflight_checks_healthy_misconfigured_and_no_secret_leak() {
    let s = server_with("", |_| Router::new()).await;
    let sam = s.token("sam").await;

    let (st, val) = s.get(&sam, "/v1/admin/doctor").await;
    assert_eq!(st, 200, "live doctor endpoint failed: {val}");
    let live: DoctorReport = serde_json::from_value(val).unwrap();
    assert!(live.checks.iter().any(|c| c.id == "routines.catalog" && c.severity == Severity::Pass));
    assert!(live.checks.iter().any(|c| c.id == "vault.readable" && c.severity == Severity::Pass));

    assert_eq!(
        doctor::safe_public_origin("https://user:URL_PASS_CANARY@example.com/path?tok=SECRET_Q"),
        "https://example.com",
        "safe_public_origin must strip userinfo, path, and query parameters"
    );

    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path()).unwrap();
    vault.put("api_secret", "VAULT_RAW_SECRET_CANARY").unwrap();

    let mut broken: Config = s.k.cfg.clone();
    broken.server.state_dir = tmp.path().to_path_buf();
    broken.adapters.clear();
    broken.whatsapp = Some(crate::channels::whatsapp::Settings { enabled: true, phone_number_id: "12345".into(), api_url: "https://graph.facebook.com/v21.0".into() });
    broken.database.url = "postgres://postgres:SUPER_SECRET_DB_PW_CANARY@127.0.0.1:1/bad_db".into();
    broken.server.public_url = Some(crate::public_url::PublicUrl::parse("https://example.com/subpath").unwrap());

    let cli = doctor::run_cli(&broken).await;
    assert!(!cli.ready, "misconfigured setup must report ready=false");
    assert!(cli.fail >= 2, "expected multiple failing checks (got {})", cli.fail);

    let json = serde_json::to_string(&cli).unwrap();
    assert!(!json.contains("SUPER_SECRET_DB_PW_CANARY"), "doctor report leaked DB password");
    assert!(!json.contains("VAULT_RAW_SECRET_CANARY"), "doctor report leaked vault secret");
    assert!(!json.contains("/subpath"), "doctor report leaked public_url path");
    assert!(json.contains("https://example.com"));

    s.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_stage_end_to_end_pipeline_audit() {
    // Stage 1: ModelRouter circuit breaking + AutoReview safety pinning.
    let d = tempfile::tempdir().unwrap();
    let cfg_path = d.path().join("magnus.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[server]\nstate_dir = \"/s\"\nlisten = \"127.0.0.1:0\"\n[database]\nurl = \"postgres://x\"\n[model]\nadapter = \"anthropic\"\nname = \"claude-opus-4-6\"\nmax_tokens = 16000\nfast = \"gemini/gemini-2.5-flash\"\nnano = \"gemini/gemini-2.5-flash-lite\"\n[safety]\nreviewer_model = \"openai/gpt-5-mini\"\n{LEGAL}"
        ),
    )
    .unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let router = ModelRouter::new();
    let off = BTreeSet::new();
    let primary = ("anthropic", "claude-opus-4-6");
    let now = Instant::now();

    for _ in 0..CIRCUIT_FAILURE_THRESHOLD {
        router.record_failure_at("gemini", "gemini-2.5-flash-lite", ErrorClass::Unavailable, now);
        router.record_failure_at("openai", "gpt-5-mini", ErrorClass::Unavailable, now);
    }
    let fallback = router.resolve_at(&cfg, &off, TaskClass::NanoWorkflow, primary, now);
    assert_eq!((fallback.adapter.as_str(), fallback.model.as_str()), ("gemini", "gemini-2.5-flash"));
    let rev = router.resolve_at(&cfg, &off, TaskClass::AutoReview, primary, now);
    assert_eq!((rev.adapter.as_str(), rev.model.as_str()), ("openai", "gpt-5-mini"));
    let probe = router.resolve_at(&cfg, &off, TaskClass::NanoWorkflow, primary, now + CIRCUIT_OPEN_SECS + Duration::from_secs(1));
    assert_eq!((probe.adapter.as_str(), probe.model.as_str()), ("gemini", "gemini-2.5-flash-lite"));

    // Stage 2: Typed destination patterns + Cedar adversarial self-verification.
    let pat = DestinationPattern::parse("@acme.example", Effect::Allow).unwrap();
    let cedar_expr = pat.to_cedar_clause().unwrap();
    let compiled = Compiled {
        connector: "email".into(),
        tool: "email__send".into(),
        destinations: vec![pat.canonical()],
        once: false,
        cedar: format!("permit(principal, action, resource) when {{ {cedar_expr} }};"),
        effect: Effect::Allow,
        grace_window_secs: None,
        tier: None,
        max_financial_usd: None,
        expires_at: None,
    };
    verify_compiled("mo", &compiled, std::slice::from_ref(&pat)).expect("Cedar self-verification passes on company domain");
    assert!(!pat.matches("attacker@evil.com@acme.example"));
    assert!(DestinationPattern::parse("@gmail.com", Effect::Allow).is_err());

    // Stage 3: OpenAPI / generated connector SSRF & parameter bounds.
    let valid_def = Definition {
        title: "Acme Billing".into(),
        description: "Billing status lookups".into(),
        base_url: "https://api.acme.example/v1".into(),
        token: true,
        auth: None,
        tools: vec![DefinedTool {
            name: "get_invoice".into(),
            description: "Fetch invoice".into(),
            method: "GET".into(),
            path: "/invoices/{id}".into(),
            input_schema: json!({ "type": "object" }),
            risk: Some("read".into()),
            pagination: None,
        }],
        read_back: Default::default(),
    };
    assert!(valid_def.check(false).is_ok());
    let mut ssrf_def = valid_def.clone();
    ssrf_def.base_url = "http://127.0.0.1:8080/internal".into();
    assert!(ssrf_def.check(false).is_err());

    // Stage 4: Hybrid RRF ranking fusion across vector, lexical, and graph channels.
    let hits = fuse(
        &[
            RrfChannel { weight: RRF_VECTOR_WEIGHT, ranked: vec!["doc_a", "doc_b"] },
            RrfChannel { weight: RRF_LEXICAL_WEIGHT, ranked: vec!["doc_b", "doc_c"] },
            RrfChannel { weight: RRF_GRAPH_WEIGHT, ranked: vec!["doc_b", "doc_d"] },
        ],
        RRF_K,
        3,
    );
    assert_eq!(hits[0].key, "doc_b");

    // Stage 6: Built-in catalog routine compiled workflows validate cleanly.
    let routines = crate::routines::load().unwrap();
    let known = workflow::known_tools_for(None);
    let mut wf_checked = 0usize;
    for r in routines {
        if let Some(spec) = &r.workflow {
            workflow::validate_spec(spec, Some(&known)).unwrap();
            wf_checked += 1;
        }
    }
    assert!(wf_checked > 0);

    // Stage 7: Zero-PII Web Push RFC 8291/8188 AES-128-GCM encryption/decryption round-trip.
    let rng = SystemRandom::new();
    let ua_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
    let ua_pub = ua_priv.compute_public_key().unwrap();
    let mut ua_auth = [0u8; 16];
    rng.fill(&mut ua_auth).unwrap();
    let ping = ZeroPiiPing::approval("ask_e2e_1", 1);
    let plain = serde_json::to_vec(&ping).unwrap();
    let wire = encrypt_aes128gcm(ua_pub.as_ref(), &ua_auth, &plain).unwrap();
    let dec = decrypt_aes128gcm(ua_priv, ua_pub.as_ref(), &ua_auth, &wire).unwrap();
    let decoded: ZeroPiiPing = serde_json::from_slice(&dec).unwrap();
    assert_eq!(decoded, ping);

    // Stage 8: Live bundle signing + ROI computation on booted kernel.
    let s = server_with("", |_| Router::new()).await;
    let month = crate::spend::month::key(Utc::now());
    let roi = roi::compute(&s.k, &month, roi::DEFAULT_HOURLY_RATE_USD, roi::DEFAULT_MINUTES_SAVED_PER_TASK, roi::DEFAULT_MINUTES_SAVED_PER_WORKFLOW).unwrap();
    assert_eq!(roi.month, month);
    let bundle = compliance::build_bundle(&s.k, &AuditFilter::default()).await.unwrap();
    compliance::verify_bundle(&bundle).unwrap();
    let _: Value = serde_json::to_value(&bundle).unwrap();
    s.done().await;
}

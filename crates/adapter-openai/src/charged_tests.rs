//! A turn that fails after the provider counted what it used still says
//! what it cost, so the kernel books the failed call ("charged, then
//! failed"): a reply whose tool arguments are not JSON, on either API.

use super::*;
use magnus_adapter_proto::testing::{one_turn, provider_once};

const SSE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream";

async fn turn(api: &str, body: &str) -> Vec<Event> {
    let addr = provider_once(SSE, body.to_string(), false).await.unwrap();
    let settings = json!({
        "api": api,
        "base_url": format!("http://{addr}/v1"),
        "auth": { "kind": "api_key" },
        "prices": { "gpt-test": { "input": 2.0, "output": 10.0 } },
    });
    let p = CompleteParams {
        model: "gpt-test".into(),
        settings,
        credential: Some("key".into()),
        system: String::new(),
        messages: vec![],
        tools: vec![],
        max_tokens: 10,
        conversation: None,
    };
    one_turn(move |req, sink| handle(reqwest::Client::new(), req, sink), p).await.unwrap()
}

fn assert_charged(events: &[Event]) {
    assert!(matches!(events.last(), Some(Event::Error { class: ErrorClass::Malformed, .. })), "{events:?}");
    let usage = events.iter().find_map(|e| match e {
        Event::Usage(u) => Some(u.clone()),
        _ => None,
    });
    let Some(u) = usage else { panic!("the failed turn said nothing of what it cost: {events:?}") };
    assert_eq!((u.input_tokens, u.output_tokens), (1000, 20));
    // 1000 input tokens and 20 output at $2 and $10 a million.
    assert!((u.cost_usd - 0.0022).abs() < 1e-9, "{}", u.cost_usd);
}

#[tokio::test]
async fn a_chat_reply_with_arguments_that_are_not_json_says_what_it_cost() {
    let body = "data: {\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"x\",\"arguments\":\"{not json\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
                data: {\"model\":\"gpt-test\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":20}}\n\n\
                data: [DONE]\n\n";
    assert_charged(&turn("chat", body).await);
}

#[tokio::test]
async fn a_responses_reply_with_arguments_that_are_not_json_says_what_it_cost() {
    let body = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"x\",\"arguments\":\"{not json\"}}\n\n\
                data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-test\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":20}}}\n\n";
    assert_charged(&turn("responses", body).await);
}

#[tokio::test]
async fn http_client_refuses_redirects_and_sse_preserves_split_utf8() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let target_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_l.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let target_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = target_l.accept().await {
            hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
        }
    });
    let hop_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hop_addr = hop_l.local_addr().unwrap();
    let hop_srv = tokio::spawn(async move {
        let (mut s, _) = hop_l.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        let resp = format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{target_addr}/steal\r\ncontent-length: 0\r\n\r\n");
        let _ = s.write_all(resp.as_bytes()).await;
    });
    let events = one_turn(
        move |req, sink| handle(build_http_client().unwrap(), req, sink),
        CompleteParams {
            model: "gpt-test".into(),
            settings: json!({ "api": "chat", "base_url": format!("http://{hop_addr}"), "auth": { "kind": "api_key" } }),
            credential: Some("secret-token".into()),
            system: String::new(),
            messages: vec![],
            tools: vec![],
            max_tokens: 10,
            conversation: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(events.last(), Some(Event::Error { .. })), "{events:?}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    hop_srv.abort();
    target_srv.abort();

    let sse_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sse_addr = sse_l.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = sse_l.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).await;
        let party = "🎉".as_bytes();
        let p1 = [
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\""
                .as_slice(),
            &party[..2],
        ]
        .concat();
        let p2 = [&party[2..], b"\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\r\n\r\ndata: [DONE]\r\n\r\n"].concat();
        let _ = s.write_all(&p1).await;
        let _ = s.flush().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _ = s.write_all(&p2).await;
        let _ = s.shutdown().await;
    });
    let events = one_turn(
        move |req, sink| handle(build_http_client().unwrap(), req, sink),
        CompleteParams {
            model: "gpt-test".into(),
            settings: json!({ "api": "chat", "base_url": format!("http://{sse_addr}"), "auth": { "kind": "api_key" }, "prices": { "gpt-test": { "input": 1.0, "output": 1.0 } } }),
            credential: Some("key".into()),
            system: String::new(),
            messages: vec![],
            tools: vec![],
            max_tokens: 10,
            conversation: None,
        },
    )
    .await
    .unwrap();
    let text = events.iter().find_map(|e| match e {
        Event::Text { text } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(text, Some("🎉"));
}

#[tokio::test]
async fn excessive_tool_call_index_is_rejected_without_oom() {
    let body = "data: {\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":10000000,\"id\":\"c1\",\"function\":{\"name\":\"x\",\"arguments\":\"{}\"}}]}}]}\n\n";
    let events = turn("chat", body).await;
    assert!(matches!(events.last(), Some(Event::Error { class: ErrorClass::Malformed, .. })), "{events:?}");
}

#[test]
fn auth_validation_and_poll_bounds_hold() {
    let (interval, _deadline) = auth::bounded_poll_schedule(&json!({ "wait_s": u64::MAX, "interval": u64::MAX }));
    assert!((1..=60).contains(&interval));
    let (zero_int, _) = auth::bounded_poll_schedule(&json!({ "wait_s": 1, "interval": 0 }));
    assert_eq!(zero_int, 1);

    assert!(auth::valid_auth_url("https://auth.example/revoke", false).is_ok());
    assert!(auth::valid_auth_url("http://127.0.0.1:8080/r", true).is_ok());
    for bad in
        ["javascript:alert(1)", "file:///etc/passwd", "http://169.254.169.254/latest", "http://127.0.0.1:8080/r", "https://user:pass@auth.example/a", "https://auth.example/a#frag"]
    {
        assert!(auth::valid_auth_url(bad, false).is_err(), "{bad}");
    }

    assert!(valid_client_version("1.2.3"));
    assert!(!valid_client_version("1.2.3\r\nX-Inject: 1"));
    assert!(!valid_client_version("../1.2.3"));
    assert!(!valid_client_version(&"1.2.".repeat(30)));
}

#[tokio::test]
async fn rejects_ssrf_provider_and_version_urls() {
    for settings in [
        json!({ "api": "chat", "base_url": "http://169.254.169.254/latest", "auth": { "kind": "api_key" } }),
        json!({ "api": "chat", "base_url": "http://10.0.0.1:8000/v1", "auth": { "kind": "api_key" } }),
        json!({ "api": "chat", "base_url": "https://api.openai.com/v1", "client_version_url": "http://169.254.169.254/v", "client_version_refresh_s": 60 }),
    ] {
        let events = one_turn(
            move |req, sink| handle(build_http_client().unwrap(), req, sink),
            CompleteParams {
                model: "gpt-test".into(),
                settings,
                credential: Some("k".into()),
                system: String::new(),
                messages: vec![],
                tools: vec![],
                max_tokens: 10,
                conversation: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(events.last(), Some(Event::Error { class: ErrorClass::InvalidRequest, .. })), "{events:?}");
    }
}

#[tokio::test]
async fn catalog_refreshes_oauth_token_on_401_and_returns_grok_5() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if req.starts_with("POST /token ") {
                ("200 OK", r#"{"access_token":"fresh-tok","refresh_token":"ref-2","expires_in":3600}"#)
            } else if req.contains("authorization: Bearer fresh-tok") || req.contains("Authorization: Bearer fresh-tok") {
                ("200 OK", r#"{"data":[{"id":"grok-5-beta"},{"id":"grok-4.7"}]}"#)
            } else {
                ("401 Unauthorized", r#"{"error":{"message":"token expired"}}"#)
            };
            let resp = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            s.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let sock = std::env::temp_dir().join(format!("magnus-catalog-401-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let sock_srv = sock.clone();
    let srv = tokio::spawn(async move {
        let _ = proto::serve(&sock_srv, move |req, sink| handle(build_http_client().unwrap(), req, sink)).await;
    });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let settings = json!({
        "api": "chat",
        "base_url": format!("http://{addr}"),
        "models_path": "/models-v2",
        "auth": {
            "kind": "oauth_device",
            "token_url": format!("http://{addr}/token"),
            "client_id": "test-client"
        }
    });
    let future_exp = chrono::Utc::now().timestamp() + 3600;
    let cred = json!({ "access_token": "stale-tok", "refresh_token": "ref-1", "expires_at": future_exp }).to_string();
    let mut call = proto::Call::open(&sock, Request::Catalog { settings, credential: Some(cred) }).await.unwrap();
    let mut events = vec![];
    while let Some(ev) = call.next().await.unwrap() {
        events.push(ev);
    }
    srv.abort();
    server.abort();
    let _ = std::fs::remove_file(&sock);

    assert!(events.iter().any(|e| matches!(e, Event::Credential { value } if value.contains("fresh-tok"))), "expected refreshed credential event: {events:?}");
    let models = events
        .iter()
        .find_map(|e| match e {
            Event::Catalog { models } => Some(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>()),
            _ => None,
        })
        .expect("expected Catalog event after 401 refresh retry");
    assert_eq!(models, vec!["grok-5-beta", "grok-4.7"]);
}

#[test]
fn grok_5_pricing_and_max_reasoning_effort_work() {
    let settings = json!({
        "reasoning_effort": "max",
        "prices": {
            "grok-4": { "input": 2.0, "output": 6.0, "cache_read": 0.5 },
            "grok-5": { "input": 2.0, "output": 6.0, "cache_read": 0.2 },
        }
    });
    let u = Usage { input_tokens: 1_000_000, output_tokens: 1_000_000, cache_read_tokens: 500_000, ..zero_usage() };
    let c = cost(&settings, "grok-5-beta", &u).expect("grok-5-beta should be priced");
    assert!((c - 7.1).abs() < 1e-6, "got {c}");

    let p =
        CompleteParams { model: "grok-5-beta".into(), settings, credential: None, system: String::new(), messages: vec![], tools: vec![], max_tokens: 1024, conversation: None };
    assert_eq!(chat::request_body(&p)["reasoning_effort"], json!("max"));
    assert_eq!(responses::request_body(&p)["reasoning"]["effort"], json!("max"));
}

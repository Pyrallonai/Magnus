//! Artifacts through the app's routes and the store: versions, merges on a
//! stale base, conflicts, privacy, and what a restart reads back.
use super::{Change, Kind, Ledger, Write, Wrote};
use crate::admin_app::tests::{server_with, Server};
use crate::tools::Label;
use axum::Router;
use chrono::Utc;
use reqwest::Method;
use serde_json::{json, Value};

const DOC: &str = "# Plan\n\nScope: the east wing.\n\nPrice: 40,000.\n\nStart: March.\n";

async fn server() -> Server {
    server_with("", |_| Router::new()).await
}

async fn call(s: &Server, who: &str, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let t = s.token(who).await;
    s.call(&t, method, path, body).await
}

/// A Word document's parts as the app sends them, from the markup Magnus writes.
fn word(markup: &str) -> Value {
    serde_json::to_value(super::ooxml::markup::word_of(markup)).unwrap()
}

/// The words of a version the routes gave, as markup.
fn words(v: &Value) -> String {
    super::ooxml::markup::markup_of(&serde_json::from_value(v["word"].clone()).unwrap())
}

/// A Word document made from markup, as the store keeps it.
fn docx(markup: &str) -> super::Body {
    super::Body::word_from_markup("Plan", markup)
}

/// A file as the app adds it: its name and its bytes in base64.
fn file(name: &str, bytes: &[u8]) -> Value {
    use base64::Engine;
    json!({ "name": name, "file": base64::engine::general_purpose::STANDARD.encode(bytes) })
}

/// A Word document made from `text`, added as Plan.docx.
async fn made(s: &Server, who: &str, text: &str) -> String {
    let (st, v) = call(s, who, Method::POST, "/v1/artifacts", Some(file("Plan.docx", docx(text).bytes()))).await;
    assert_eq!(st, 200, "{v}");
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn two_changes_on_the_same_version_merge_by_paragraph() {
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let path = format!("/v1/artifacts/{id}");
    let mine = DOC.replace("40,000", "42,000");
    let theirs = DOC.replace("March", "April");
    let (st, v) = call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "word": word(&mine) }))).await;
    assert_eq!((st, v["version"].as_u64(), v["merged"].as_bool()), (200, Some(2), Some(false)), "{v}");
    let (st, v) = call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "word": word(&theirs) }))).await;
    assert_eq!((st, v["version"].as_u64(), v["merged"].as_bool()), (200, Some(3), Some(true)), "made on version 1, it merges: {v}");
    let (_, v) = call(&s, "sam", Method::GET, &path, None).await;
    let text = words(&v);
    assert!(text.contains("42,000") && text.contains("April"), "both changes are in it: {text}");
    let (_, v) = call(&s, "sam", Method::GET, &format!("{path}/versions/1"), None).await;
    assert_eq!(words(&v), DOC.trim_end(), "the first version is still read back whole");
    s.done().await;
}

#[tokio::test]
async fn a_change_to_a_part_changed_since_conflicts_and_lands_nowhere() {
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let path = format!("/v1/artifacts/{id}");
    assert_eq!(call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "word": word(&DOC.replace("40,000", "42,000")) }))).await.0, 200);
    let (st, v) = call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "word": word(&DOC.replace("40,000", "39,000")) }))).await;
    assert_eq!((st, v["head"].as_u64()), (409, Some(2)), "{v}");
    assert_eq!(v["conflicts"].as_array().map(Vec::len), Some(1), "{v}");
    let (_, v) = call(&s, "sam", Method::GET, &path, None).await;
    assert!(words(&v).contains("42,000"), "the conflicting change did not land");
    assert_eq!(v["artifact"]["version"], 2);
    s.done().await;
}

#[tokio::test]
async fn nobody_reaches_anyone_elses_artifact() {
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let path = format!("/v1/artifacts/{id}");
    assert_eq!(call(&s, "mo", Method::GET, &path, None).await.0, 404);
    assert_eq!(call(&s, "mo", Method::PUT, &path, Some(json!({ "base": 1, "word": word("# Mine") }))).await.0, 404);
    assert_eq!(call(&s, "mo", Method::DELETE, &path, None).await.0, 404);
    assert_eq!(call(&s, "mo", Method::GET, "/v1/artifacts", None).await.1["artifacts"], json!([]));
    assert_eq!(call(&s, "sam", Method::GET, "/v1/artifacts", None).await.1["artifacts"][0]["title"], "Plan", "titled by its file's name");
    s.done().await;
}

#[tokio::test]
async fn what_cannot_be_drawn_or_kept_is_refused() {
    let s = server().await;
    let post = |name: &'static str, bytes: Vec<u8>| {
        let s = &s;
        async move { call(s, "sam", Method::POST, "/v1/artifacts", Some(file(name, &bytes))).await }
    };
    let (st, v) = post("a.md", b"```magnus-ui\nmarquee hi\n```\n".to_vec()).await;
    assert_eq!(st, 400, "an unknown element does not draw: {v}");
    assert_eq!(post("a.md", b"```magnus-html\n<p>x</p>\n```\n".to_vec()).await.0, 400, "HTML stays in answers");
    assert_eq!(post("a.md", vec![b'a'; super::MAX_ARTIFACT_BYTES + 1]).await.0, 400);
    for (name, bytes) in [("a.docx", b"Dear Jillian".to_vec()), ("a.pdf", b"# A PDF".to_vec()), ("a.png", b"GIF89a".to_vec()), ("a.svg", b"<p>no</p>".to_vec())] {
        let (st, v) = post(name, bytes).await;
        assert_eq!(st, 400, "{name} is not the file its name says: {v}");
    }
    assert_eq!(post("a.exe", b"MZ".to_vec()).await.0, 400, "not a kind of file an artifact is");
    s.done().await;
}

#[tokio::test]
async fn a_restart_reads_every_version_back_from_the_log() {
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let w = Write { person: "sam", run: None, title: Some("Fit-out plan"), body: docx(&DOC.replace("March", "May")) };
    assert_eq!(s.k.artifact_edit(&id, 1, w).await.unwrap(), Wrote::Version { id: id.clone(), version: 2, merged: false });
    let again = s.restarted("").await;
    let a = again.k.read(|st| st.artifact("sam", &id).cloned()).expect("kept");
    assert_eq!((a.version, a.title.as_str(), a.body.markup().contains("May")), (2, "Fit-out plan", true));
    again.done().await;
    s.done().await;
}

/// An artifact's own fields never take the log's: its event stays an artifact's.
#[test]
fn an_artifact_event_is_read_back_as_one() {
    let made = crate::events::Ev::Artifact(Change::Made {
        id: "a".into(),
        person: "p".into(),
        kind: Kind::Doc,
        title: "T".into(),
        text: "x".into(),
        format: None,
        file: String::new(),
        run: None,
        label: Label::PRINCIPAL,
        sources: vec![],
        verification: None,
        at: Utc::now(),
    });
    let body = serde_json::to_value(&made).unwrap();
    assert_eq!(body["kind"], "artifact", "{body}");
    assert!(matches!(crate::log::parse_event(&body), Ok(Some(crate::events::Ev::Artifact(Change::Made { .. })))));
    let mut erased = body;
    for f in ["title", "text", "file"] {
        erased.as_object_mut().unwrap().remove(f);
    }
    assert!(matches!(crate::log::parse_event(&erased), Ok(Some(crate::events::Ev::Artifact(Change::Made { .. })))), "its content erased, it still reads");
}

#[test]
fn a_run_s_cards_show_the_version_it_left_each_artifact_at() {
    let mut l = Ledger::default();
    let at = Utc::now();
    let text = String::new();
    l.apply(
        &Change::Made {
            id: "a".into(),
            person: "p".into(),
            kind: Kind::Doc,
            title: "A".into(),
            text: text.clone(),
            format: None,
            file: String::new(),
            run: Some("r1".into()),
            label: Label::PRINCIPAL,
            sources: vec![],
            verification: None,
            at,
        },
        1,
    );
    l.apply(
        &Change::Edited {
            id: "a".into(),
            person: "p".into(),
            version: 2,
            base: 1,
            title: None,
            text: text.clone(),
            format: None,
            file: String::new(),
            run: Some("r1".into()),
            label: Label::PRINCIPAL,
            sources: vec![],
            verification: None,
            at,
        },
        2,
    );
    l.apply(
        &Change::Edited {
            id: "a".into(),
            person: "p".into(),
            version: 3,
            base: 2,
            title: None,
            text,
            format: None,
            file: String::new(),
            run: None,
            label: Label::PRINCIPAL,
            sources: vec![],
            verification: None,
            at,
        },
        3,
    );
    assert_eq!(l.cards("r1"), vec![json!({ "id": "a", "title": "A", "version": 2 })]);
    assert!(l.cards("r2").is_empty());
}

/// Magnus writes each file itself, from content in the file's own
/// structure (owner, 2026-12-06: "No programs outside of magnus are used to
/// create the artifacts" and "They are not authored in markdown"): a Word
/// document, spreadsheet, presentation and PDF from their parts, a web page
/// from its own text. Read gives the structure back, update takes it
/// changed, and export gives the file.
#[tokio::test(flavor = "multi_thread")]
async fn magnus_writes_each_file_from_its_own_structure() {
    let s = server().await;
    let run = crate::tools_core::tests::idle_run(&s).await;
    let r = s.k.read(|st| st.runs[&run].clone());
    let said = |call: &str| s.k.read(|st| st.runs[&run].results.get(call).map(|r| (r.text.clone(), r.is_error))).expect("the call has a result");
    let made = |call: &str| said(call).0.split(' ').next().unwrap_or_default().to_string();
    let doc = json!({ "blocks": [
        { "type": "heading", "level": 1, "runs": [{ "text": "Pilot plan" }] },
        { "type": "para", "runs": [{ "text": "Start " }, { "text": "Monday", "bold": true }, { "text": "." }] },
    ] });
    let calls = [
        ("c1", json!({ "title": "Pilot plan", "format": "docx", "content": doc })),
        (
            "c2",
            json!({ "title": "Budget", "format": "xlsx", "content": { "sheets": [{ "name": "Costs", "rows": [["Item", "Cost"], ["Trucks", "1200"], ["Sum", "=SUM(B2:B2)"]] }] } }),
        ),
        (
            "c3",
            json!({ "title": "Pitch", "format": "pptx", "content": { "slides": [{ "title": "Pilot", "subtitle": "Two weeks" }, { "title": "Steps", "body": [{ "runs": [{ "text": "Book trucks" }], "bullet": true }] }] } }),
        ),
        ("c4", json!({ "title": "Route sheet", "format": "pdf", "content": doc })),
        ("c5", json!({ "title": "Launch", "format": "html", "content": "<!doctype html><h1>Launch</h1>" })),
    ];
    for (call, input) in &calls {
        s.k.record_call(&r, call, "s1", super::CREATE, input).await.unwrap();
        assert!(!said(call).1, "{call}: {}", said(call).0);
    }
    let body = |id: &str| s.k.read(|st| st.artifact("mo", id).map(|a| a.body.clone())).unwrap();
    let (docx, sheet, deck, pdf, page) = (body(&made("c1")), body(&made("c2")), body(&made("c3")), body(&made("c4")), body(&made("c5")));
    assert!(docx.bytes().starts_with(b"PK") && docx.markup().contains("Start **Monday**."), "{}", docx.markup());
    assert!(sheet.bytes().starts_with(b"PK") && sheet.markup().contains("| Sum | $1,200.00 (=SUM(B2:B2)) |"), "{}", sheet.markup());
    assert_eq!(deck.parts().map(|p| p.units().len()), Some(3), "its theme and two slides");
    assert!(deck.markup().contains("- Book trucks"), "a slide with items is a bulleted slide: {}", deck.markup());
    assert!(pdf.bytes().starts_with(b"%PDF-") && pdf.format() == super::Format::Pdf);
    assert_eq!(page.bytes(), b"<!doctype html><h1>Launch</h1>");

    // Read gives the structure; update takes it changed, as the next version.
    let pdf_id = made("c4");
    s.k.record_call(&r, "r1", "s1", super::READ, &json!({ "id": pdf_id })).await.unwrap();
    assert!(said("r1").0.contains(r#""bold":true,"text":"Monday""#) || said("r1").0.contains(r#""text":"Monday","bold":true"#), "{}", said("r1").0);
    let changed = json!({ "blocks": [{ "type": "heading", "level": 1, "runs": [{ "text": "Route sheet" }] }] });
    s.k.record_call(&r, "u1", "s1", super::UPDATE, &json!({ "id": pdf_id, "version": 1, "content": changed })).await.unwrap();
    assert_eq!(said("u1"), (format!("{pdf_id} is at version 2."), false));
    assert!(body(&pdf_id).markup().starts_with("# Route sheet"));

    // What is not the file's structure is refused, and says what is wrong.
    s.k.record_call(&r, "b1", "s1", super::CREATE, &json!({ "title": "x", "format": "docx", "content": "# Not blocks" })).await.unwrap();
    assert!(said("b1").1 && said("b1").0.contains("not a Word document's content"), "{}", said("b1").0);
    s.k.record_call(&r, "b2", "s1", super::CREATE, &json!({ "title": "x", "format": "png", "content": "" })).await.unwrap();
    assert!(said("b2").1, "Magnus does not write images: {}", said("b2").0);

    s.k.record_call(&r, "e1", "s1", super::EXPORT, &json!({ "id": made("c2") })).await.unwrap();
    assert!(said("e1").0.starts_with("Delivered budget.xlsx"), "{}", said("e1").0);
    s.done().await;
}

/// An artifact a run wrote after reading a page and the person's mail was
/// read back by a clean run as the person's own words: its taint was lost,
/// so the page's instructions had the person's authority and the mail could
/// be posted where others read. A read now carries what its writers read,
/// and an edit by the person does not clean it.
#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_carries_what_its_writer_had_read() {
    let s = server().await;
    let writer = crate::tools_core::tests::idle_run(&s).await;
    let mut w = s.k.read(|st| st.runs[&writer].clone());
    (w.untrusted, w.private) = (true, true);
    w.private_from.insert("gmail".into());
    let Wrote::Version { id, .. } = s.k.artifact_make(Write { person: "mo", run: Some(&w), title: None, body: docx(DOC) }, Kind::Doc).await.unwrap() else { panic!("not made") };
    let by_person = Write { person: "mo", run: None, title: None, body: docx(&DOC.replace("March", "May")) };
    assert!(matches!(s.k.artifact_edit(&id, 1, by_person).await.unwrap(), Wrote::Version { version: 2, .. }));
    let reader = crate::tools_core::tests::idle_run(&s).await;
    let r = s.k.read(|st| st.runs[&reader].clone());
    assert!(!r.untrusted && !r.private, "the reader starts clean");
    s.k.record_call(&r, "c1", "s1", super::READ, &json!({ "id": id })).await.unwrap();
    let r = s.k.read(|st| st.runs[&reader].clone());
    assert!(r.untrusted && r.private && r.read_private && r.private_from.contains("gmail"), "the read did not carry the artifact's taint: {r:?}");
    let lister = crate::tools_core::tests::idle_run(&s).await;
    let l = s.k.read(|st| st.runs[&lister].clone());
    s.k.record_call(&l, "c1", "s1", super::LIST, &json!({})).await.unwrap();
    assert!(s.k.read(|st| st.runs[&lister].untrusted), "a title it lists carries its taint too");
    s.done().await;
}

/// Deleting an artifact kept every version's title and text in the content
/// store for good. They go with it now.
#[tokio::test]
async fn a_deleted_artifact_s_versions_are_gone() {
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let path = format!("/v1/artifacts/{id}");
    assert_eq!(call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "word": word(&DOC.replace("March", "May")) }))).await.0, 200);
    let seqs: Vec<i64> = s.k.read(|st| st.artifact("sam", &id).map(|a| a.versions.iter().map(|m| m.seq).collect()).unwrap_or_default());
    assert_eq!(seqs.len(), 2);
    assert_eq!(s.k.log.contents(&seqs).await.unwrap().len(), 2, "kept until deleted");
    assert_eq!(call(&s, "sam", Method::DELETE, &path, None).await.0, 200);
    assert!(
        s.k.log.contents(&seqs).await.unwrap().values().all(|b| b.get("file").is_none() && b.get("text").is_none() && b.get("title").is_none()),
        "a version's words outlived its artifact"
    );
    s.done().await;
}

/// Two changes on an old version, each within the limit, merged into an
/// artifact past it: the merge was never checked.
#[tokio::test]
async fn what_a_merge_makes_is_checked_too() {
    let s = server().await;
    let (st, v) = call(&s, "sam", Method::POST, "/v1/artifacts", Some(file("Plan.md", DOC.as_bytes()))).await;
    assert_eq!(st, 200, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let path = format!("/v1/artifacts/{id}");
    let half = "w ".repeat(super::MAX_ARTIFACT_BYTES / 4);
    let first = DOC.replace("Scope: the east wing.", &format!("Scope: {half}"));
    let second = DOC.replace("Start: March.", &format!("Start: {half}"));
    assert_eq!(call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "text": first }))).await.0, 200);
    let (st, v) = call(&s, "sam", Method::PUT, &path, Some(json!({ "base": 1, "text": second }))).await;
    assert_eq!(st, 400, "a merge past the limit landed: {v}");
    assert_eq!(s.k.read(|st| st.artifact("sam", &id).map(|a| a.version)), Some(2));
    s.done().await;
}

/// A document holding `<!--<script` kept the page's own `</script>` from
/// ending the data script, and the PDF export failed.
#[test]
fn a_document_s_text_never_opens_markup_in_its_page() {
    let page = super::page::html("Note: <!--<script> and </script> stay text.");
    let data = page.rsplit("<script>const d = ").next().unwrap_or_default();
    let data = data.split("; UiSpec.setCatalog").next().unwrap_or_default();
    assert!(!data.contains('<'), "a `<` reached the page's script: {}", &data[..data.len().min(200)]);
    let v: Value = serde_json::from_str(data).unwrap();
    assert_eq!(v["source"], "Note: <!--<script> and </script> stay text.");
}

/// Deleting an artifact answered only once every backup was rewritten
/// without it: minutes on a server with weeks of backups, while the page
/// sat on the deleted artifact. It answers now, and the backups follow.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_answers_without_waiting_on_the_backups() {
    const WAIT_SECS: u64 = 10;
    let s = server().await;
    let id = made(&s, "sam", DOC).await;
    let path = format!("/v1/artifacts/{id}");
    // A backup or scrub under way holds the backups until it ends.
    let busy = crate::backup::backing_up().lock().await;
    let answered = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), call(&s, "sam", Method::DELETE, &path, None)).await;
    drop(busy);
    assert_eq!(answered.expect("the delete waited on the backups").0, 200);
    assert!(s.k.read(|st| st.artifact("sam", &id).is_none()), "the artifact was not deleted");
    s.done().await;
}

/// Every artifact is the file it was made as (owner, 2026-12-06: "They are
/// not authored in markdown"): a spreadsheet or presentation added as its
/// file is drawn as its parts, saved from edited parts, and kept as the
/// .xlsx or .pptx it is; a PDF is kept and drawn as its file.
#[tokio::test]
async fn every_artifact_is_its_file() {
    use super::ooxml::{sheet, slides};
    let s = server().await;
    let row = |r: &[&str]| r.iter().map(|c| c.to_string()).collect::<Vec<_>>();
    let wb = sheet::Workbook::of_rows("Costs", &[row(&["Item", "Cost"]), row(&["Trucks", "1200"]), row(&["Sum", "=SUM(B2:B2)"])]);
    let (st, v) = call(&s, "sam", Method::POST, "/v1/artifacts", Some(file("Pilot budget.xlsx", &super::ooxml::xlsx::write(&wb)))).await;
    assert_eq!(st, 200, "{v}");
    let sheet = v["id"].as_str().unwrap().to_string();
    let (_, v) = call(&s, "sam", Method::GET, &format!("/v1/artifacts/{sheet}"), None).await;
    assert_eq!((v["artifact"]["format"].as_str(), v["artifact"]["title"].as_str()), (Some("xlsx"), Some("Pilot budget")), "{v}");
    let sum = &v["sheet"]["sheets"][0]["rows"][2][1];
    assert_eq!((sum["v"].as_str(), sum["shown"].as_str(), sum["kind"].as_str()), (Some("=SUM(B2:B2)"), Some("1200"), Some("number")), "a formula comes with its result: {v}");
    let mut edited = v["sheet"].clone();
    edited["sheets"][0]["rows"][1][1] = json!("1300");
    let (st, v) = call(&s, "sam", Method::PUT, &format!("/v1/artifacts/{sheet}"), Some(json!({ "base": 1, "sheet": edited }))).await;
    assert_eq!(st, 200, "{v}");
    let kept = s.k.read(|st| st.artifact("sam", &sheet).map(|a| a.body.clone())).unwrap();
    assert_eq!(kept.format(), super::Format::Xlsx);
    assert!(kept.bytes().starts_with(b"PK"), "kept as the .xlsx file");
    assert!(kept.markup().contains("| Trucks | 1300 |") && kept.markup().contains("| Sum | 1300 (=SUM(B2:B2)) |"), "worked out again when saved: {}", kept.markup());

    let deck = slides::Deck {
        slides: vec![slides::Slide {
            layout: "bullets".into(),
            title: "Steps".into(),
            body: vec![slides::Para { runs: vec![crate::artifact::ooxml::word::Run { text: "Book trucks".into(), ..Default::default() }], bullet: true, ..Default::default() }],
            ..slides::Slide::default()
        }],
        ..Default::default()
    };
    let (st, v) = call(&s, "sam", Method::POST, "/v1/artifacts", Some(file("talk.pptx", &slides::pptx(&deck)))).await;
    assert_eq!(st, 200, "{v}");
    let talk = v["id"].as_str().unwrap().to_string();
    let (_, v) = call(&s, "sam", Method::GET, &format!("/v1/artifacts/{talk}"), None).await;
    assert_eq!(v["slides"]["slides"][0]["body"], json!([{ "runs": [{ "text": "Book trucks" }], "bullet": true }]), "{v}");
    assert_eq!(
        call(&s, "sam", Method::PUT, &format!("/v1/artifacts/{talk}"), Some(json!({ "base": 1, "sheet": edited }))).await.0,
        400,
        "a presentation is not saved as a spreadsheet"
    );

    let pdf = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n";
    let (st, v) = call(&s, "sam", Method::POST, "/v1/artifacts", Some(file("Route map.pdf", pdf))).await;
    assert_eq!(st, 200, "{v}");
    let map = v["id"].as_str().unwrap().to_string();
    let (_, v) = call(&s, "sam", Method::GET, &format!("/v1/artifacts/{map}"), None).await;
    assert_eq!((v["artifact"]["format"].as_str(), v["media_type"].as_str()), (Some("pdf"), Some("application/pdf")), "{v}");
    use base64::Engine;
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(v["file"].as_str().unwrap_or_default()).unwrap(), pdf, "drawn from its file");
    s.done().await;
}

/// A PDF, image, page or drawing changed after the version a change was
/// made on is not merged: the change is refused and names the head.
#[tokio::test]
async fn a_file_that_does_not_merge_is_not_merged() {
    let s = server().await;
    let page = |words: &str| super::Body::of_file(super::Format::Html, format!("<h1>{words}</h1>").into_bytes());
    let Wrote::Version { id, .. } = s.k.artifact_make(Write { person: "sam", run: None, title: Some("Page"), body: page("One") }, Kind::Doc).await.unwrap() else {
        panic!("not made")
    };
    assert!(matches!(s.k.artifact_edit(&id, 1, Write { person: "sam", run: None, title: None, body: page("Two") }).await.unwrap(), Wrote::Version { version: 2, .. }));
    let late = s.k.artifact_edit(&id, 1, Write { person: "sam", run: None, title: None, body: page("Three") }).await.unwrap();
    assert!(matches!(&late, Wrote::Refused(why) if why.contains("is at 2 now")), "{late:?}");
    assert_eq!(s.k.read(|st| st.artifact("sam", &id).map(|a| a.body.markup())), Some("<h1>Two</h1>".into()));
    s.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_shared_artifacts_does_not_nest_kernel_reads() {
    let s = server().await;
    let sam = s.token("sam").await;
    let (st, v) = s.post(&sam, "/v1/workspaces", json!({ "name": "Shared" })).await;
    assert_eq!(st, 200, "{v}");
    let ws = v["id"].as_str().unwrap().to_string();
    assert_eq!(s.post(&sam, &format!("/v1/workspaces/{ws}/members"), json!({ "person": "mo", "role": "member" })).await.0, 200);

    let id = made(&s, "sam", DOC).await;
    s.k.emit("person:sam", crate::events::Ev::Artifact(Change::Shared { id: id.clone(), workspace: ws, person: "sam".into(), at: Utc::now() })).await.unwrap();

    let _ = crate::kernel::read_nesting::take_nested();
    let (st, sam_list) = call(&s, "sam", Method::GET, "/v1/artifacts", None).await;
    assert_eq!(st, 200, "{sam_list}");
    let (st, mo_list) = call(&s, "mo", Method::GET, "/v1/artifacts", None).await;
    assert_eq!(st, 200, "{mo_list}");
    assert_eq!(crate::kernel::read_nesting::take_nested(), 0);

    let found = mo_list["artifacts"].as_array().unwrap().iter().find(|a| a["id"] == id).expect("shared artifact missing from mo list");
    assert_eq!(found["owner"].as_str(), Some("Sam"), "{found}");
    assert_eq!(found["shared"].as_bool(), Some(true), "{found}");
    s.done().await;
}

#[tokio::test]
async fn deleted_version_has_no_body_and_empty_edit_keeps_binary_body() {
    assert!(super::Body::from_content(&json!({ "id": "gone", "person": "sam", "at": Utc::now() }), "Gone").is_none());

    let s = server().await;
    let pdf_bytes = b"%PDF-1.4\nbinary-body".to_vec();
    let Wrote::Version { id, .. } =
        s.k.artifact_make(Write { person: "sam", run: None, title: Some("Bin"), body: super::Body::of_file(super::Format::Pdf, pdf_bytes.clone()) }, Kind::Doc).await.unwrap()
    else {
        panic!("not made");
    };
    s.k.emit(
        "person:sam",
        crate::events::Ev::Artifact(Change::Edited {
            id: id.clone(),
            person: "sam".into(),
            version: 2,
            base: 1,
            title: Some("Renamed".into()),
            text: String::new(),
            format: Some(super::Format::Pdf),
            file: String::new(),
            run: None,
            label: crate::tools::Label::default(),
            sources: vec![],
            verification: None,
            at: Utc::now(),
        }),
    )
    .await
    .unwrap();
    let got = s.k.read(|st| st.artifact("sam", &id).map(|a| (a.title.clone(), a.body.bytes().to_vec()))).unwrap();
    assert_eq!(got, ("Renamed".into(), pdf_bytes));
    s.done().await;
}

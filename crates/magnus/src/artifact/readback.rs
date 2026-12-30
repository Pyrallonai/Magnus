//! Provider read-back of a produced artifact (10x plan, Phase 1C): when an
//! irreversible connector action that carried one of the person's artifacts
//! is read back from the provider and matches, the id the provider holds it
//! under becomes the artifact's `provider_readback_id` verification fact.
//!
//! An action carried an artifact when its input names the artifact's id, or
//! when an attachment the gate showed has the artifact's export file name and
//! exact byte size. Nothing here asks a model: the match is on the bytes the
//! gate saw and the read the provider answered.
use super::Change;
use crate::boundary::{Action, Shown};
use crate::events::Ev;
use crate::kernel::Kernel;
use anyhow::Result;
use chrono::Utc;
use serde_json::Value;

/// The fields a provider names the thing it stored by, in the order tried:
/// first in what the read found, then in what the action returned.
const PROVIDER_ID_FIELDS: [&str; 6] = ["id", "message_id", "internet_message_id", "file_id", "ts", "url"];

/// The id the provider holds the delivered thing under, if it named one.
pub(crate) fn provider_id(found: &Value, result: Option<&Value>) -> Option<String> {
    [Some(found), result].into_iter().flatten().find_map(|v| {
        PROVIDER_ID_FIELDS.iter().find_map(|k| match &v[*k] {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    })
}

/// Every string anywhere in `v`.
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(xs) => xs.iter().for_each(|x| strings(x, out)),
        Value::Object(m) => m.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

/// The (file name, byte size) of each attachment the gate showed.
fn shown_attachments(shown: Option<&Shown>) -> Vec<(String, u64)> {
    let Some(list) = shown.and_then(|s| s.content.get("attachments")).and_then(Value::as_array) else { return Vec::new() };
    list.iter()
        .filter_map(|a| {
            let name = a["filename"].as_str().or_else(|| a["name"].as_str())?;
            Some((name.to_string(), a["size"].as_u64()?))
        })
        .collect()
}

impl Kernel {
    /// Record `provider_readback_id` on each artifact the confirmed action
    /// carried. Returns the artifact ids it was recorded on.
    pub(crate) async fn confirm_artifacts_read_back(&self, a: &Action, shown: Option<&Shown>, result: Option<&Value>, found: &Value) -> Result<Vec<String>> {
        let Some(person) = self.read(|s| s.runs.get(&a.run).map(|r| r.person.clone())) else { return Ok(Vec::new()) };
        let Some(provider) = provider_id(found, result).or_else(|| Some(a.call_id.clone()).filter(|c| !c.is_empty())) else { return Ok(Vec::new()) };
        let mut named = Vec::new();
        strings(&a.input, &mut named);
        let attached = shown_attachments(shown);
        let carried: Vec<String> = self.read(|s| {
            s.artifacts_of(&person)
                .iter()
                .filter(|art| {
                    let by_id = named.iter().any(|n| n == &art.id);
                    let export = super::tool::file_name(&art.title, art.format.ext());
                    let size = art.body.bytes().len() as u64;
                    let by_bytes = attached.iter().any(|(name, bytes)| name == &export && *bytes == size);
                    (by_id || by_bytes) && art.verification.as_ref().is_none_or(|v| v.provider_readback_id.as_deref() != Some(provider.as_str()))
                })
                .map(|art| art.id.clone())
                .collect()
        });
        for id in &carried {
            let ev = Ev::Artifact(Change::ProviderConfirmed { id: id.clone(), person: person.clone(), provider_readback_id: provider.clone(), at: Utc::now() });
            self.emit("kernel", ev).await?;
        }
        Ok(carried)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_provider_id_comes_from_the_read_then_the_result() {
        assert_eq!(provider_id(&json!({ "id": "m-1" }), Some(&json!({ "id": "r-1" }))).as_deref(), Some("m-1"));
        assert_eq!(provider_id(&json!({ "subject": "x" }), Some(&json!({ "internet_message_id": "<a@b>" }))).as_deref(), Some("<a@b>"));
        assert_eq!(provider_id(&json!({ "ts": "1.2" }), None).as_deref(), Some("1.2"));
        assert_eq!(provider_id(&json!({ "id": " " }), None), None);
    }

    #[test]
    fn shown_attachments_are_read_by_name_and_size() {
        let shown = Shown {
            recipients: Default::default(),
            content: [("attachments".to_string(), json!([{ "filename": "q4-brief.pdf", "size": 12 }, { "filename": "nosize.txt" }]))].into_iter().collect(),
            bound: Default::default(),
            sent: None,
        };
        assert_eq!(shown_attachments(Some(&shown)), vec![("q4-brief.pdf".to_string(), 12)]);
        assert!(shown_attachments(None).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirm_artifacts_read_back_records_provider_id_by_id_and_attachment_and_survives_replay() {
        let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
        let run_id = crate::tools_core::tests::idle_run(&s).await;
        let run = s.k.read(|st| st.runs[&run_id].clone());
        let body = super::super::Body::of_file(super::super::Format::Md, b"# Q4 Vendor Brief\nConfirmed.".to_vec());
        let byte_len = body.bytes().len() as u64;
        let wrote = s.k.artifact_make(super::super::Write { person: "mo", run: Some(&run), title: Some("Q4 Vendor Brief"), body }, super::super::Kind::Doc).await.unwrap();
        let art_id = match wrote {
            super::super::Wrote::Version { id, .. } => id,
            other => panic!("expected saved artifact, got {other:?}"),
        };
        assert_eq!(s.k.read(|st| st.artifacts.written_by_run(&run_id)), vec![art_id.clone()]);
        assert!(s.k.read(|st| st.artifacts.written_by_run("run_other")).is_empty());

        // 1. Match by artifact id in action input.
        let a_by_id = Action {
            run: run_id.clone(),
            call_id: "c_send_1".into(),
            step_id: "s0.0".into(),
            tool: "mail__send".into(),
            input: json!({ "artifact_id": art_id }),
            issuer: crate::boundary::Issuer::Model,
        };
        let confirmed = s.k.confirm_artifacts_read_back(&a_by_id, None, Some(&json!({ "id": "msg_from_result" })), &json!({ "message_id": "gmail_msg_42" })).await.unwrap();
        assert_eq!(confirmed, vec![art_id.clone()]);
        let art = s.k.read(|st| st.artifact("mo", &art_id).cloned()).unwrap();
        assert_eq!(art.verification.as_ref().and_then(|v| v.provider_readback_id.as_deref()), Some("gmail_msg_42"));
        assert_eq!(art.versions.last().and_then(|m| m.verification.as_ref()).and_then(|v| v.provider_readback_id.as_deref()), Some("gmail_msg_42"));

        // 2. Match by attachment export filename + exact byte size on a second send.
        let shown = Shown {
            recipients: Default::default(),
            content: [("attachments".to_string(), json!([{ "filename": "q4-vendor-brief.md", "size": byte_len }]))].into_iter().collect(),
            bound: Default::default(),
            sent: None,
        };
        let a_by_att = Action {
            run: run_id.clone(),
            call_id: "c_send_2".into(),
            step_id: "s0.1".into(),
            tool: "mail__send".into(),
            input: json!({ "to": ["vendor@example.com"] }),
            issuer: crate::boundary::Issuer::Model,
        };
        let confirmed2 = s.k.confirm_artifacts_read_back(&a_by_att, Some(&shown), Some(&json!({ "internet_message_id": "<rb@outlook.example>" })), &json!({})).await.unwrap();
        assert_eq!(confirmed2, vec![art_id.clone()]);
        let art2 = s.k.read(|st| st.artifact("mo", &art_id).cloned()).unwrap();
        assert_eq!(art2.verification.as_ref().and_then(|v| v.provider_readback_id.as_deref()), Some("<rb@outlook.example>"));

        // 3. Restart replays ProviderConfirmed from the event log.
        let again = s.restarted("").await;
        let replayed_art = again.k.read(|st| st.artifact("mo", &art_id).cloned()).unwrap();
        assert_eq!(replayed_art.verification.as_ref().and_then(|v| v.provider_readback_id.as_deref()), Some("<rb@outlook.example>"));
        again.done().await;
        s.done().await;
    }
}

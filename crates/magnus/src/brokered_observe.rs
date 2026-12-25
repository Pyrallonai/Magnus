//! Internal `io.magnus/observe` RPC on [`super::Brokered`], split out of
//! `brokered.rs` to keep both files well under the 800-line limit.
//!
//! Runs inside the same per-person Firecracker microVM and egress proxy as
//! `Brokered::call`, enforces the same generation fence and token scrubbing,
//! and never consults `tools/list` or agent tool schemas.

use super::{hosts_for, Brokered, BusyGuard, Fence, Session, CALL_WAIT_SECS};
use crate::apps::{CallError, Mcp};
use crate::config::Connector;
use crate::connectors::AccountRef;
use magnus_brokered_kit::observe::{ObservationPageV1, ObserveV1, OBSERVE_METHOD};
use magnus_brokered_kit::{HOST_META, OUTCOME_META, SCOPES_META, TOKEN_META};
use serde_json::{json, Value};

impl Brokered {
    /// Invoke the internal `io.magnus/observe` RPC on the person's isolated
    /// microVM for `c` and decode the validated [`ObservationPageV1`].
    pub async fn observe(
        &self,
        c: &Connector,
        account: &AccountRef,
        bearer: Option<&str>,
        host: Option<&str>,
        request: &ObserveV1,
        fence: &Fence<'_>,
    ) -> Result<ObservationPageV1, CallError> {
        let Some(token) = bearer else {
            return Err(CallError::NotSent(format!("{} has no sign-in of the person's to observe with", c.name)));
        };
        let hosts = hosts_for(c, host).map_err(CallError::NotSent)?;
        let inst = self.instance(c, account, hosts, fence).await.map_err(|e| CallError::NotSent(format!("{e:#}")))?;
        let req_val = request.to_value();
        let out = {
            let _busy = BusyGuard::enter(inst.clone());
            tokio::time::timeout(CALL_WAIT_SECS, async {
                let mut s = Session::open(&inst.vsock).await?;
                fence().map_err(CallError::NotSent)?;
                let mut meta = json!({ TOKEN_META: token });
                if let Some(h) = host.filter(|_| c.store_domain.is_some()) {
                    meta[HOST_META] = json!(h);
                }
                s.rpc(OBSERVE_METHOD, json!({ "request": req_val, "_meta": meta })).await
            })
            .await
            .unwrap_or_else(|_| Err(CallError::Unknown(format!("{} did not answer observe within {}s", c.name, CALL_WAIT_SECS.as_secs()))))
        };
        let r = out.map_err(|e| Mcp::clean_err(e, Some(token)))?;
        let is_error = r["isError"].as_bool().unwrap_or(false);
        if is_error {
            let text = r["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
            match r["_meta"][OUTCOME_META].as_str() {
                Some("unknown") => return Err(CallError::Unknown(Mcp::clean(&text, Some(token)))),
                Some("needs_scope") => {
                    let wanted: Vec<String> =
                        r["_meta"][SCOPES_META].as_array().into_iter().flatten().filter_map(|s| s.as_str()).filter(|s| c.scopes.iter().any(|x| x == s)).map(String::from).collect();
                    if !wanted.is_empty() {
                        return Err(CallError::NeedsScope(wanted));
                    }
                }
                _ => {}
            }
            return Err(CallError::NotSent(Mcp::clean(&text, Some(token))));
        }
        let structured: Value =
            r.get("structuredContent").cloned().filter(|v| !v.is_null()).ok_or_else(|| CallError::BadAnswer(format!("{}: observe returned no page", c.name)))?;
        let cleaned = Mcp::clean_value(structured, Some(token));
        ObservationPageV1::from_value(&cleaned).map_err(|e| CallError::BadAnswer(format!("{}: invalid observation page: {e}", c.name)))
    }
}

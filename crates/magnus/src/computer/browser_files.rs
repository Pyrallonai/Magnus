//! Cross-VM and host-sandbox `/workspace` file bridge for browser uploads,
//! downloads, and task-attachment `/workspace/inputs/` staging (Phase 1B & 1C).
//!
//! Ensures:
//! 1. Browser uploads (`browser_upload`, `browser_as_upload`) read strictly from
//!    the run's own `/workspace` (the person's `Role::Computer` VM, per-run code
//!    sandbox, or attached task/library inputs) — never from an Identity Browser
//!    VM's `/workspace/profile` volume.
//! 2. Browser downloads (`browser_downloads`, `browser_as_downloads`) pull raw
//!    download bytes from the browser sidecar and write them into
//!    `/workspace/downloads/<name>` on the person's `Role::Computer` VM and
//!    run sandbox, while persisting erasable `content_b64` metadata in
//!    `ToolResult.data` so `evidence_locate` / `evidence_read` can inspect them.
//! 3. Attached task & library input files are staged into `/workspace/inputs/`
//!    on the person's `Role::Computer` VM whenever `computer_exec` or desktop
//!    tools wake that computer.

use super::client::GuestRequest;
use super::Owner;
use crate::kernel::Kernel;
use anyhow::{anyhow, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::Mutex;

const WORKSPACE_PREFIX: &str = "/workspace";
const FORBIDDEN_PROFILE_PREFIX: &str = "/workspace/profile";
const MAX_BROWSER_FILE_BYTES: usize = 25 * 1024 * 1024;
const MAX_PREVIEW_TEXT_CHARS: usize = 4000;

static STAGED_COMPUTER_INPUTS: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);

/// Normalize and validate an agent-requested `/workspace/...` path, refusing
/// any traversal (`..`) or overlap with `/workspace/profile`.
pub(crate) fn normalize_workspace_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path is required".into());
    }
    let p = Path::new(trimmed);
    if !p.is_absolute() {
        return Err("Uploads must use an absolute /workspace/... path.".into());
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| "invalid UTF-8 in path".to_string())?;
                parts.push(s);
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err("Path traversal ('..') is not permitted.".into());
            }
        }
    }
    let normalized = format!("/{}", parts.join("/"));
    if normalized != WORKSPACE_PREFIX && !normalized.starts_with("/workspace/") {
        return Err("Uploads must come from /workspace.".into());
    }
    if normalized == FORBIDDEN_PROFILE_PREFIX || normalized.starts_with("/workspace/profile/") {
        return Err("Browser profile files may never be accessed or uploaded.".into());
    }
    if normalized == WORKSPACE_PREFIX {
        return Err("Upload path must name a file inside /workspace.".into());
    }
    Ok(normalized)
}

pub(crate) fn sanitize_file_name(raw: &str) -> String {
    let base = Path::new(raw).file_name().and_then(|s| s.to_str()).unwrap_or("file.bin");
    let cleaned: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).take(120).collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        format!("file_{cleaned}")
    } else {
        cleaned
    }
}

impl Kernel {
    /// Stage a run's non-outside attachments and given library files into
    /// `/workspace/inputs/<name>` on the person's `Role::Computer` VM (once per
    /// `(computer_id, task_id)`).
    pub(crate) async fn sync_inputs_to_computer(&self, run: &str, computer_id: &str) {
        let Some((task, person)) = self.read(|s| s.runs.get(run).filter(|r| !r.status.terminal()).map(|r| (r.task.clone(), r.person.clone()))) else {
            return;
        };
        {
            let mut slot = STAGED_COMPUTER_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
            let set = slot.get_or_insert_with(HashSet::new);
            if set.contains(&(computer_id.to_string(), task.clone())) {
                return;
            }
        }
        let Ok(files) = self.collect_run_input_files(&task).await else {
            return;
        };
        if files.is_empty() {
            return;
        }
        let Some(comp) = self.read(|s| s.computers.get(computer_id).cloned()) else {
            return;
        };
        if comp.owner != Owner::Person(person) {
            return;
        }
        let wrote = self
            .with_files(&comp, false, |f| async move {
                for (name, bytes) in files {
                    let safe = sanitize_file_name(&name);
                    let dest = format!("/workspace/inputs/{safe}");
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    f.ask(GuestRequest::write(dest, b64)).await?;
                }
                Ok(())
            })
            .await;
        if wrote.is_ok() {
            let mut slot = STAGED_COMPUTER_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
            slot.get_or_insert_with(HashSet::new).insert((computer_id.to_string(), task));
        }
    }

    pub(crate) async fn collect_run_input_files(&self, task: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let mut files: Vec<Value> = self.read(|s| s.attachments.get(task).cloned().unwrap_or_default()).into_iter().filter(|a| !crate::attachment::is_outside(a)).collect();
        files.extend(self.given_files(task).await?);
        let decoded = files
            .iter()
            .filter_map(|a| {
                let data = base64::engine::general_purpose::STANDARD.decode(a["data_b64"].as_str()?).ok()?;
                Some((a["name"].as_str()?.to_string(), data))
            })
            .collect();
        Ok(decoded)
    }

    /// Read `/workspace/...` bytes for a browser `upload` operation across
    /// `Role::Computer`, the per-run sandbox, or `/workspace/inputs/<name>` attachments.
    pub(crate) async fn read_workspace_upload_bytes(&self, run: &str, person: &str, raw_path: &str) -> Result<(String, String, Vec<u8>), String> {
        let norm = normalize_workspace_path(raw_path)?;
        let file_name = sanitize_file_name(&norm);

        // 1. Person's `Role::Computer` VM when computers are configured and present.
        if self.cfg.computer.is_some() {
            let owner = Owner::Person(person.to_string());
            if let Some(comp) = self.read(|s| s.computers.one_of(&owner).cloned()) {
                let p_clone = norm.clone();
                if let Ok(bytes) = self.with_files(&comp, true, |f| async move { f.read_whole(&p_clone, MAX_BROWSER_FILE_BYTES).await }).await {
                    return Ok((norm, file_name, bytes));
                }
            }
        }

        // 2. Per-run code sandbox when already booted.
        if self.sandboxes.kept(run) {
            if let Ok(bytes) = self.sandboxes.read(run, &norm).await {
                if bytes.len() <= MAX_BROWSER_FILE_BYTES {
                    return Ok((norm, file_name, bytes));
                }
                return Err(format!("{norm} exceeds {MAX_BROWSER_FILE_BYTES} bytes"));
            }
        }

        // 3. Direct `/workspace/inputs/<name>` lookup from task attachments / library files.
        if let Some(input_name) = norm.strip_prefix("/workspace/inputs/") {
            if let Some(task) = self.read(|s| s.runs.get(run).map(|r| r.task.clone())) {
                if let Ok(inputs) = self.collect_run_input_files(&task).await {
                    for (name, bytes) in inputs {
                        if name == input_name || sanitize_file_name(&name) == input_name {
                            if bytes.len() > MAX_BROWSER_FILE_BYTES {
                                return Err(format!("{norm} exceeds {MAX_BROWSER_FILE_BYTES} bytes"));
                            }
                            return Ok((norm, file_name, bytes));
                        }
                    }
                }
            }
        }

        // 4. Owner artifacts exported by filename under `/workspace/<name>`.
        let target_base = Path::new(&norm).file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if !target_base.is_empty() {
            if let Some(art_bytes) = self.read(|s| {
                s.artifacts_of(person).into_iter().find_map(|a| {
                    let candidate = format!("{}.{}", a.title, a.body.format().ext());
                    (a.id == target_base || sanitize_file_name(&candidate) == target_base || candidate == target_base).then(|| a.body.bytes().to_vec())
                })
            }) {
                if art_bytes.len() <= MAX_BROWSER_FILE_BYTES {
                    return Ok((norm, file_name, art_bytes));
                }
            }
        }

        Err(format!("No file at {norm} in your workspace."))
    }

    /// Pull downloaded file bytes from the browser (`fetch_fn`) and materialize
    /// them into `/workspace/downloads/<name>` on the person's computer & run
    /// sandbox, returning enriched `(text, data)` with erasable `downloads` metadata.
    pub(crate) async fn materialize_browser_downloads<F, Fut>(&self, run: &str, person: &str, raw_reply: &Value, mut fetch_fn: F) -> Result<(String, Option<Value>)>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<Value>>,
    {
        let items = raw_reply["downloads"].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            return Ok(("[]".into(), Some(json!({ "downloads": [] }))));
        }
        let mut public_items = Vec::with_capacity(items.len());
        let mut stored_items = Vec::with_capacity(items.len());

        for mut item in items {
            let Some(dl_id) = item["id"].as_str().map(String::from) else {
                public_items.push(item.clone());
                stored_items.push(item);
                continue;
            };
            let raw_name = item["name"].as_str().unwrap_or("download.bin");
            let safe_name = sanitize_file_name(raw_name);
            let ws_path = format!("/workspace/downloads/{safe_name}");
            item["path"] = json!(ws_path);

            if let Ok(fetched) = fetch_fn(dl_id).await {
                if let Some(b64) = fetched["content_b64"].as_str() {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                        if bytes.len() <= MAX_BROWSER_FILE_BYTES {
                            self.write_download_to_workspaces(run, person, &ws_path, &bytes).await;
                            if let Ok(utf8) = std::str::from_utf8(&bytes) {
                                let preview: String = utf8.chars().take(MAX_PREVIEW_TEXT_CHARS).collect();
                                item["text_preview"] = json!(preview);
                            }
                            let mut with_bytes = item.clone();
                            with_bytes["content_b64"] = json!(b64);
                            public_items.push(item);
                            stored_items.push(with_bytes);
                            continue;
                        }
                    }
                }
            }
            public_items.push(item.clone());
            stored_items.push(item);
        }

        let text = serde_json::to_string(&public_items).map_err(|e| anyhow!("{e}"))?;
        Ok((text, Some(json!({ "downloads": stored_items }))))
    }

    async fn write_download_to_workspaces(&self, run: &str, person: &str, ws_path: &str, bytes: &[u8]) {
        if self.cfg.computer.is_some() {
            let owner = Owner::Person(person.to_string());
            if let Some(comp) = self.read(|s| s.computers.one_of(&owner).cloned()) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                let target = ws_path.to_string();
                let _ = self.with_files(&comp, false, |f| async move { f.ask(GuestRequest::write(target, b64)).await }).await;
            }
        }
        if self.sandboxes.kept(run) {
            let _ = self.sandboxes.write(run, ws_path, bytes).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_workspace_path_blocks_profile_and_traversal() {
        assert_eq!(normalize_workspace_path("/workspace/report.csv").unwrap(), "/workspace/report.csv");
        assert_eq!(normalize_workspace_path("/workspace/inputs/q4.xlsx").unwrap(), "/workspace/inputs/q4.xlsx");
        assert!(normalize_workspace_path("/workspace/profile").is_err());
        assert!(normalize_workspace_path("/workspace/profile/Default/Cookies").is_err());
        assert!(normalize_workspace_path("/workspace/sub/../profile/Default/Cookies").is_err());
        assert!(normalize_workspace_path("/etc/passwd").is_err());
        assert!(normalize_workspace_path("relative/file.txt").is_err());
        assert!(normalize_workspace_path("/workspace").is_err());
    }
}

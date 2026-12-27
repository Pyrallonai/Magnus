//! Phase 1D: Owner-scoped `/workspace/skills/` inspection & deletion routes.
//!
//! Consistent with the Prime Directive, Magnus may author, test, version, and
//! reuse deterministic scripts under `/workspace/skills/<name>/` on its own
//! computer. No developer-prescribed default skills are shipped; the owner can
//! inspect and remove any skill on their computer at any time.

use super::client::GuestRequest;
use crate::api_error::ApiResult;
use crate::config::Person;
use crate::controls::Refused;
use crate::extract::Caller;
use crate::grants::answered;
use crate::kernel::Kernel;
use axum::extract::{Path, State};
use axum::routing::{delete, get};
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

pub const SKILLS_DIR: &str = "/workspace/skills";
const MAX_SKILL_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SKILL_NAME_CHARS: usize = 80;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalSkill {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_command: Option<String>,
}

pub(super) fn router() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/computers/{id}/skills", get(list_skills)).route("/v1/computers/{id}/skills/{name}", delete(delete_skill))
}

/// Validate a skill directory name under `/workspace/skills/<name>`.
pub fn valid_skill_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SKILL_NAME_CHARS && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

async fn list_skills(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>) -> ApiResult {
    Ok(answered(k.list_computer_skills(&p, &id).await.map(|skills| json!({ "skills": skills }))))
}

async fn delete_skill(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path((id, name)): Path<(String, String)>) -> ApiResult {
    Ok(answered(k.remove_computer_skill(&p, &id, &name).await.map(|()| json!({ "deleted": name }))))
}

impl Kernel {
    /// List owner-visible skills authored under `/workspace/skills/` on computer `id`.
    pub async fn list_computer_skills(&self, who: &Person, id: &str) -> Result<Vec<LocalSkill>, Refused> {
        let c = self.opened_computer(who, id)?;
        self.with_files(&c, true, |files| async move {
            let listing = match files.ask(GuestRequest::List { path: SKILLS_DIR.into() }).await {
                Ok(v) => v,
                Err(_) => return Ok(Vec::new()),
            };
            let entries = listing["entries"].as_array().cloned().unwrap_or_default();
            let mut skills = Vec::new();
            for entry in entries {
                let Some(name) = entry["name"].as_str() else { continue };
                if !valid_skill_name(name) {
                    continue;
                }
                let dir = format!("{SKILLS_DIR}/{name}");
                let manifest_path = format!("{dir}/skill.json");
                let meta: Value = files.read_whole(&manifest_path, MAX_SKILL_MANIFEST_BYTES).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
                skills.push(LocalSkill {
                    name: name.to_string(),
                    path: dir,
                    version: meta["version"].as_str().map(String::from),
                    description: meta["description"].as_str().map(String::from),
                    entrypoint: meta["entrypoint"].as_str().map(String::from),
                    test_command: meta["test_command"].as_str().map(String::from),
                });
            }
            skills.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(skills)
        })
        .await
    }

    /// Delete one skill directory `/workspace/skills/<name>` from computer `id`.
    pub async fn remove_computer_skill(&self, who: &Person, id: &str, name: &str) -> Result<(), Refused> {
        if !valid_skill_name(name) {
            return Err(Refused::Invalid("invalid skill name".into()));
        }
        let target = format!("{SKILLS_DIR}/{name}");
        self.delete_computer_file(who, id, &target).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_skill_name_rejects_traversal_and_accepts_clean_names() {
        assert!(valid_skill_name("reconcile-stripe"));
        assert!(valid_skill_name("export_v1.2"));
        assert!(!valid_skill_name(""));
        assert!(!valid_skill_name(".."));
        assert!(!valid_skill_name(".hidden"));
        assert!(!valid_skill_name("../etc"));
        assert!(!valid_skill_name("a/b"));
        assert!(!valid_skill_name("has space"));
    }
}

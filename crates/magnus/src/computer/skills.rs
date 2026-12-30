//! Phase 1D: Agent-authored `/workspace/skills/` tooling, discovery, self-test gate,
//! and owner inspection/deletion routes.
//!
//! Consistent with the Prime Directive, Magnus may author, test, version, and
//! reuse deterministic scripts under `/workspace/skills/<name>/` on its own
//! computer (or task sandbox when no computer VM is configured). No
//! developer-prescribed default skills are shipped; a skill with a configured
//! `test_command` must pass its self-test (`tests_passed == Some(true)`) before
//! `action: "run"` executes it, and the owner can inspect and remove any skill.

use super::client::GuestRequest;
use super::{client, Owner};
use crate::api_error::ApiResult;
use crate::config::Person;
use crate::controls::Refused;
use crate::extract::Caller;
use crate::grants::answered;
use crate::kernel::Kernel;
use crate::tools::obj;
use anyhow::{anyhow, Result};
use axum::extract::{Path, State};
use axum::routing::{delete, get};
use axum::Router;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const SKILLS_DIR: &str = "/workspace/skills";
pub(crate) const SKILL_TOOL: &str = "computer_skill";
const MAX_SKILL_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SKILL_SCRIPT_BYTES: usize = 512 * 1024;
const MAX_SKILL_NAME_CHARS: usize = 80;
const DEFAULT_SKILL_TIMEOUT_SECS: u64 = 120;
const MAX_SKILL_TIMEOUT_SECS: u64 = 600;
const SKILL_REPLY_MARGIN_SECS: u64 = 15;
const SECONDS_PER_MINUTE: u64 = 60;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<bool>,
}

type CacheKey = (PathBuf, String);
static SKILL_CACHE: Mutex<Option<HashMap<CacheKey, Vec<LocalSkill>>>> = Mutex::new(None);

fn cache_set(state_dir: &std::path::Path, person: &str, mut skills: Vec<LocalSkill>) {
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let mut guard = SKILL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(HashMap::new).insert((state_dir.to_path_buf(), person.to_string()), skills);
}

fn cache_upsert(state_dir: &std::path::Path, person: &str, skill: LocalSkill) {
    let mut guard = SKILL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let list = guard.get_or_insert_with(HashMap::new).entry((state_dir.to_path_buf(), person.to_string())).or_default();
    list.retain(|s| s.name != skill.name);
    list.push(skill);
    list.sort_by(|a, b| a.name.cmp(&b.name));
}

fn cache_remove(state_dir: &std::path::Path, person: &str, name: &str) {
    let mut guard = SKILL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(list) = guard.get_or_insert_with(HashMap::new).get_mut(&(state_dir.to_path_buf(), person.to_string())) {
        list.retain(|s| s.name != name);
    }
}

pub(crate) fn cached_skills_for(state_dir: &std::path::Path, person: &str) -> Vec<LocalSkill> {
    let guard = SKILL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(&(state_dir.to_path_buf(), person.to_string()))).cloned().unwrap_or_default()
}

pub(super) fn router() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/computers/{id}/skills", get(list_skills)).route("/v1/computers/{id}/skills/{name}", delete(delete_skill))
}

/// Validate a skill directory name under `/workspace/skills/<name>`.
pub fn valid_skill_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SKILL_NAME_CHARS && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Validate a relative entrypoint filename inside `/workspace/skills/<name>/`.
pub fn valid_entrypoint_name(entry: &str) -> bool {
    !entry.is_empty()
        && entry.len() <= MAX_SKILL_NAME_CHARS
        && !entry.starts_with('.')
        && !entry.contains('/')
        && !entry.contains('\\')
        && entry.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub(crate) fn skill_schema(_: &dyn Fn(&str) -> String) -> Value {
    obj(
        json!({
            "action": { "type": "string", "enum": ["list", "save", "test", "run", "delete"] },
            "name": { "type": "string" },
            "version": { "type": "string" },
            "description": { "type": "string" },
            "entrypoint": { "type": "string" },
            "script": { "type": "string" },
            "test_command": { "type": "string" },
            "args": { "type": "array", "items": { "type": "string" } },
            "timeout_s": { "type": "integer", "minimum": 1, "maximum": MAX_SKILL_TIMEOUT_SECS }
        }),
        &["action"],
    )
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn skill_from_meta(name: &str, meta: &Value) -> LocalSkill {
    LocalSkill {
        name: name.to_string(),
        path: format!("{SKILLS_DIR}/{name}"),
        version: meta["version"].as_str().map(String::from),
        description: meta["description"].as_str().map(String::from),
        entrypoint: meta["entrypoint"].as_str().map(String::from),
        test_command: meta["test_command"].as_str().map(String::from),
        tests_passed: meta["tests_passed"].as_bool(),
    }
}

async fn list_skills(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>) -> ApiResult {
    Ok(answered(k.list_computer_skills(&p, &id).await.map(|skills| json!({ "skills": skills }))))
}

async fn delete_skill(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path((id, name)): Path<(String, String)>) -> ApiResult {
    Ok(answered(k.remove_computer_skill(&p, &id, &name).await.map(|()| json!({ "deleted": name }))))
}

enum SkillBackend {
    Computer { socket: PathBuf, id: String },
    Sandbox { run_id: String },
}

impl Kernel {
    /// List owner-visible skills authored under `/workspace/skills/` on computer `id`.
    pub async fn list_computer_skills(&self, who: &Person, id: &str) -> Result<Vec<LocalSkill>, Refused> {
        let c = self.opened_computer(who, id)?;
        let skills = self
            .with_files(&c, true, |files| async move {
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
                    let manifest_path = format!("{SKILLS_DIR}/{name}/skill.json");
                    let meta: Value = files.read_whole(&manifest_path, MAX_SKILL_MANIFEST_BYTES).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
                    skills.push(skill_from_meta(name, &meta));
                }
                skills.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(skills)
            })
            .await?;
        cache_set(&self.cfg.server.state_dir, &who.id, skills.clone());
        Ok(skills)
    }

    /// Delete one skill directory `/workspace/skills/<name>` from computer `id`.
    pub async fn remove_computer_skill(&self, who: &Person, id: &str, name: &str) -> Result<(), Refused> {
        if !valid_skill_name(name) {
            return Err(Refused::Invalid("invalid skill name".into()));
        }
        let target = format!("{SKILLS_DIR}/{name}");
        self.delete_computer_file(who, id, &target).await.map(|_| ())?;
        cache_remove(&self.cfg.server.state_dir, &who.id, name);
        Ok(())
    }

    async fn resolve_skill_backend(&self, run_id: &str) -> std::result::Result<(String, SkillBackend), String> {
        let Some(run) = self.read(|s| s.runs.get(run_id).cloned()) else {
            return Err("run not found".into());
        };
        let owner = self.owner_of_run(&run);
        if let Ok(Some(cid)) = self.computer_for(&owner).await {
            if self.read(|s| s.computers.get(&cid).is_some_and(|c| c.controller.is_some())) {
                return Err("A person currently holds control of this computer.".into());
            }
            let room = Duration::from_secs(super::wake::ROOM_WAIT_MINUTES * SECONDS_PER_MINUTE);
            self.wake_in_turn(&cid, &format!("run:{run_id}"), room).await.map_err(|e| format!("computer could not wake: {e}"))?;
            super::idle::touch(&cid);
            self.sync_inputs_to_computer(run_id, &cid).await;
            let socket = self.computer_socket().map_err(|e| format!("{e}"))?;
            let person = match owner {
                Owner::Person(p) => p,
                Owner::Workspace(_) => run.person.clone(),
            };
            return Ok((person, SkillBackend::Computer { socket, id: cid }));
        }
        if self.sandboxes.available() {
            return Ok((run.person, SkillBackend::Sandbox { run_id: run_id.to_string() }));
        }
        Err("neither a computer VM nor a task sandbox is available".into())
    }

    async fn backend_write(&self, backend: &SkillBackend, path: &str, bytes: &[u8]) -> Result<()> {
        match backend {
            SkillBackend::Computer { socket, id } => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                let reply = client::guest(socket, id, GuestRequest::write(path, b64)).await?;
                if let Some(err) = reply["error"].as_str() {
                    anyhow::bail!("{err}");
                }
                Ok(())
            }
            SkillBackend::Sandbox { run_id } => {
                let reply = self.sandboxes.write(run_id, path, bytes).await?;
                if let Some(err) = reply["error"].as_str() {
                    anyhow::bail!("{err}");
                }
                Ok(())
            }
        }
    }

    async fn backend_read(&self, backend: &SkillBackend, path: &str) -> Result<Vec<u8>> {
        match backend {
            SkillBackend::Computer { socket, id } => {
                let reply = client::guest(socket, id, GuestRequest::read(path)).await?;
                if let Some(err) = reply["error"].as_str() {
                    anyhow::bail!("{err}");
                }
                let b64 = reply["data_b64"].as_str().ok_or_else(|| anyhow!("guest read missing data_b64"))?;
                Ok(base64::engine::general_purpose::STANDARD.decode(b64)?)
            }
            SkillBackend::Sandbox { run_id } => self.sandboxes.read(run_id, path).await,
        }
    }

    async fn backend_exec(&self, backend: &SkillBackend, command: &str, timeout_s: u64) -> Result<Value> {
        let secs = timeout_s.clamp(1, MAX_SKILL_TIMEOUT_SECS);
        match backend {
            SkillBackend::Computer { socket, id } => client::guest_for(socket, id, GuestRequest::exec(command, secs), Duration::from_secs(secs + SKILL_REPLY_MARGIN_SECS)).await,
            SkillBackend::Sandbox { run_id } => self.sandboxes.exec(run_id, command, secs).await,
        }
    }

    /// Model tool `computer_skill`: list, save, test, run, or delete reusable scripts
    /// under `/workspace/skills/<name>/` with mandatory self-test gating when `test_command` is set.
    pub(crate) async fn computer_skill_tool(&self, run_id: &str, input: &Value) -> Result<(String, bool, Option<Value>)> {
        let action = input["action"].as_str().unwrap_or_default().trim();
        let timeout_s = input["timeout_s"].as_u64().unwrap_or(DEFAULT_SKILL_TIMEOUT_SECS).clamp(1, MAX_SKILL_TIMEOUT_SECS);
        let (person, backend) = match self.resolve_skill_backend(run_id).await {
            Ok(pair) => pair,
            Err(why) => return Ok((why, true, None)),
        };

        match action {
            "list" => {
                let cmd = format!(
                    "mkdir -p {SKILLS_DIR} && for f in {SKILLS_DIR}/*/skill.json; do [ -f \"$f\" ] && printf '===%s===\\n' \"$(basename \"$(dirname \"$f\")\")\" && cat \"$f\" && printf '\\n'; done"
                );
                let out = self.backend_exec(&backend, &cmd, 30).await?;
                let stdout = out["stdout"].as_str().unwrap_or_default();
                let mut skills = Vec::new();
                let mut current_name: Option<String> = None;
                let mut buf = String::new();
                for line in stdout.lines() {
                    if let Some(rest) = line.strip_prefix("===").and_then(|s| s.strip_suffix("===")) {
                        if let Some(prev) = current_name.take() {
                            if valid_skill_name(&prev) {
                                let meta: Value = serde_json::from_str(&buf).unwrap_or(Value::Null);
                                skills.push(skill_from_meta(&prev, &meta));
                            }
                        }
                        current_name = Some(rest.to_string());
                        buf.clear();
                    } else {
                        buf.push_str(line);
                        buf.push('\n');
                    }
                }
                if let Some(prev) = current_name {
                    if valid_skill_name(&prev) {
                        let meta: Value = serde_json::from_str(&buf).unwrap_or(Value::Null);
                        skills.push(skill_from_meta(&prev, &meta));
                    }
                }
                skills.sort_by(|a, b| a.name.cmp(&b.name));
                cache_set(&self.cfg.server.state_dir, &person, skills.clone());
                let data = json!({ "skills": skills });
                Ok((serde_json::to_string_pretty(&data)?, false, Some(data)))
            }
            "save" => {
                let name = input["name"].as_str().unwrap_or_default().trim();
                if !valid_skill_name(name) {
                    return Ok(("Invalid skill name: use 1..80 alphanumeric, '-', '_', or '.' characters (not starting with '.').".into(), true, None));
                }
                let entrypoint = input["entrypoint"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("run.sh");
                if !valid_entrypoint_name(entrypoint) {
                    return Ok(("Invalid entrypoint: must be a relative filename inside the skill folder (e.g. 'run.py' or 'run.sh').".into(), true, None));
                }
                let Some(script) = input["script"].as_str() else {
                    return Ok(("action='save' requires 'script' content.".into(), true, None));
                };
                if script.len() > MAX_SKILL_SCRIPT_BYTES {
                    return Ok((format!("script exceeds {MAX_SKILL_SCRIPT_BYTES} byte limit."), true, None));
                }
                let version = input["version"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("1.0.0").to_string();
                let description = input["description"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let test_command = input["test_command"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);

                let dir = format!("{SKILLS_DIR}/{name}");
                let _ = self.backend_exec(&backend, &format!("mkdir -p {}", shell_quote(&dir)), 15).await?;
                let script_path = format!("{dir}/{entrypoint}");
                self.backend_write(&backend, &script_path, script.as_bytes()).await?;
                let _ = self.backend_exec(&backend, &format!("chmod +x {}", shell_quote(&script_path)), 15).await?;

                let mut tests_passed = if test_command.is_some() { Some(false) } else { None };
                let mut test_output: Option<Value> = None;
                if let Some(ref tcmd) = test_command {
                    let res = self.backend_exec(&backend, &format!("cd {} && ({tcmd})", shell_quote(&dir)), timeout_s).await?;
                    let passed = res["exit_code"] == json!(0);
                    tests_passed = Some(passed);
                    test_output = Some(res);
                }

                let manifest = json!({
                    "name": name,
                    "version": version,
                    "description": description,
                    "entrypoint": entrypoint,
                    "test_command": test_command,
                    "tests_passed": tests_passed,
                });
                let manifest_path = format!("{dir}/skill.json");
                self.backend_write(&backend, &manifest_path, serde_json::to_string_pretty(&manifest)?.as_bytes()).await?;
                let local = skill_from_meta(name, &manifest);
                cache_upsert(&self.cfg.server.state_dir, &person, local.clone());

                let is_err = tests_passed == Some(false);
                let data = json!({ "skill": local, "test_result": test_output });
                let msg = match tests_passed {
                    Some(true) => format!("Saved skill '{name}' (v{version}) at {dir} and passed self-test."),
                    Some(false) => {
                        format!("Saved skill '{name}' at {dir}, but its self-test failed: {}", test_output.as_ref().and_then(|v| v["stderr"].as_str()).unwrap_or_default())
                    }
                    None => format!("Saved skill '{name}' (v{version}) at {dir}."),
                };
                Ok((msg, is_err, Some(data)))
            }
            "test" => {
                let name = input["name"].as_str().unwrap_or_default().trim();
                if !valid_skill_name(name) {
                    return Ok(("Invalid skill name.".into(), true, None));
                }
                let dir = format!("{SKILLS_DIR}/{name}");
                let manifest_path = format!("{dir}/skill.json");
                let Ok(raw) = self.backend_read(&backend, &manifest_path).await else {
                    return Ok((format!("Skill '{name}' not found at {manifest_path}."), true, None));
                };
                let mut meta: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                let Some(tcmd) =
                    input["test_command"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from).or_else(|| meta["test_command"].as_str().map(String::from))
                else {
                    return Ok((format!("Skill '{name}' has no test_command configured."), true, None));
                };
                let res = self.backend_exec(&backend, &format!("cd {} && ({tcmd})", shell_quote(&dir)), timeout_s).await?;
                let passed = res["exit_code"] == json!(0);
                meta["test_command"] = json!(tcmd);
                meta["tests_passed"] = json!(passed);
                self.backend_write(&backend, &manifest_path, serde_json::to_string_pretty(&meta)?.as_bytes()).await?;
                let local = skill_from_meta(name, &meta);
                cache_upsert(&self.cfg.server.state_dir, &person, local.clone());
                let text = format!(
                    "Skill '{name}' self-test {}: exit_code={}\nstdout:\n{}\nstderr:\n{}",
                    if passed { "PASSED" } else { "FAILED" },
                    res["exit_code"],
                    res["stdout"].as_str().unwrap_or_default(),
                    res["stderr"].as_str().unwrap_or_default()
                );
                Ok((text, !passed, Some(json!({ "skill": local, "test_result": res }))))
            }
            "run" => {
                let name = input["name"].as_str().unwrap_or_default().trim();
                if !valid_skill_name(name) {
                    return Ok(("Invalid skill name.".into(), true, None));
                }
                let dir = format!("{SKILLS_DIR}/{name}");
                let manifest_path = format!("{dir}/skill.json");
                let Ok(raw) = self.backend_read(&backend, &manifest_path).await else {
                    return Ok((format!("Skill '{name}' not found at {manifest_path}."), true, None));
                };
                let meta: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                let has_test = meta["test_command"].as_str().is_some_and(|s| !s.trim().is_empty());
                if has_test && meta["tests_passed"].as_bool() != Some(true) {
                    return Ok((
                        format!("Skill '{name}' has a test_command configured and has not passed its self-test yet; run computer_skill with action='test' first."),
                        true,
                        Some(json!({ "tests_passed": false })),
                    ));
                }
                let entrypoint = meta["entrypoint"].as_str().filter(|e| valid_entrypoint_name(e)).unwrap_or("run.sh");
                let args: Vec<String> = input["args"].as_array().map(|arr| arr.iter().filter_map(Value::as_str).map(shell_quote).collect()).unwrap_or_default();
                let joined_args = if args.is_empty() { String::new() } else { format!(" {}", args.join(" ")) };
                let cmd = format!("cd {} && ./{}{}", shell_quote(&dir), entrypoint, joined_args);
                let res = self.backend_exec(&backend, &cmd, timeout_s).await?;
                let failed = res["exit_code"] != json!(0);
                let text =
                    format!("exit code: {}\nstdout:\n{}\nstderr:\n{}", res["exit_code"], res["stdout"].as_str().unwrap_or_default(), res["stderr"].as_str().unwrap_or_default());
                Ok((text, failed, Some(res)))
            }
            "delete" => {
                let name = input["name"].as_str().unwrap_or_default().trim();
                if !valid_skill_name(name) {
                    return Ok(("Invalid skill name.".into(), true, None));
                }
                let dir = format!("{SKILLS_DIR}/{name}");
                let _ = self.backend_exec(&backend, &format!("rm -rf {}", shell_quote(&dir)), 15).await?;
                cache_remove(&self.cfg.server.state_dir, &person, name);
                Ok((format!("Deleted skill '{name}'."), false, Some(json!({ "deleted": name }))))
            }
            other => Ok((format!("Unknown computer_skill action '{other}'; expected list, save, test, run, or delete."), true, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_skill_name_and_entrypoint_reject_traversal() {
        assert!(valid_skill_name("reconcile-stripe"));
        assert!(valid_skill_name("export_v1.2"));
        assert!(!valid_skill_name(""));
        assert!(!valid_skill_name(".."));
        assert!(!valid_skill_name(".hidden"));
        assert!(!valid_skill_name("../etc"));
        assert!(!valid_skill_name("a/b"));
        assert!(!valid_skill_name("has space"));

        assert!(valid_entrypoint_name("run.py"));
        assert!(!valid_entrypoint_name("../run.py"));
        assert!(!valid_entrypoint_name("sub/run.py"));
        assert!(!valid_entrypoint_name(".env"));
    }
}

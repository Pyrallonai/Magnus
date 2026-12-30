//! Browser VMs: one per identity, and a throwaway per run for untrusted
//! reading. The agent reaches them only through the broker here, by commands
//! and an accessibility snapshot; the guest serves nothing else.
use super::client::{GuestRequest, Request};
use super::egress_surrogate as surrogate;
use super::service::{failed, new_id, wait_for_guest};
use super::{client, Change, Computer, KillMode, Owner, Role, Status};
use crate::config::Person;
use crate::controls::Refused;
use crate::events::Ev;
use crate::kernel::Kernel;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A page can take this long: a slow site after a cold browser start.
const BROKER_WAIT_SECS: Duration = Duration::from_secs(120);
const BROWSER_IDLE_SECS: Duration = Duration::from_secs(10 * 60);
const SEAL_KEY_BYTES: usize = 32;
const MAX_FORM_VALUE_BYTES: usize = 8 * 1024;
const SURROGATE_RANDOM_BYTES: usize = 32;
/// What a connected password manager answers to.
const PASSWORD_MANAGER_TOOL: &str = "get_login";
const THROWAWAY_PAGE_NOTE: &str = "(read in a throwaway browser with no login)";

/// One VM boot at a time: two tool calls must not start the same VM twice.
static BOOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn seal_key_name(id: &str) -> String {
    format!("browser-profile/{id}")
}
pub(crate) fn password_name(id: &str) -> String {
    format!("identity/{id}/password")
}
pub(crate) fn username_name(id: &str) -> String {
    format!("identity/{id}/username")
}
pub(crate) fn identity_secret_names(id: &str) -> [String; 5] {
    [seal_key_name(id), password_name(id), username_name(id), super::totp::totp_secret_name(id), super::totp::passkeys_secret_name(id)]
}

/// `Debug` is deliberately not derived: this holds the secret itself.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecureForm {
    target: String,
    value: String,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    save: bool,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    totp_secret: Option<String>,
    #[serde(default)]
    is_totp: bool,
}

impl Kernel {
    fn profile_key(&self, id: &str) -> Result<String> {
        self.vault.get(&seal_key_name(id))?.map(|s| s.expose().to_string()).ok_or_else(|| anyhow!("the profile's key is not in the vault"))
    }

    async fn new_browser(&self, actor: &str, person: &str, role: Role, extra: Vec<Change>) -> Result<String> {
        let id = new_id();
        let owner = Owner::Person(person.to_string());
        let mut changes = vec![Change::BrowserCreated { id: id.clone(), owner, role }];
        changes.extend(extra);
        self.make_computer(actor, &id, changes).await?;
        Ok(id)
    }

    /// One account at one site. Its VM reaches that site and what its pages
    /// load, and its profile lives only there.
    pub async fn create_identity(&self, who: &Person, site: &str) -> Result<Value, Refused> {
        let host = super::service::checked_host(site)?;
        if host.starts_with("*.") {
            return Err(Refused::Invalid("an identity is for one site".into()));
        }
        use rand::RngCore;
        let mut raw = [0u8; SEAL_KEY_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut raw);
        let id_key = base64::engine::general_purpose::STANDARD.encode(raw);
        let actor = format!("person:{}", who.id);
        // The key first: a browser with no key could never be sealed.
        let pending = new_id();
        self.vault.put(&seal_key_name(&pending), &id_key).map_err(failed)?;
        let id = self.new_browser(&actor, &who.id, Role::Identity { site: host.clone() }, vec![]).await.map_err(failed)?;
        self.vault.put(&seal_key_name(&id), &id_key).map_err(failed)?;
        let _ = self.vault.purge(&seal_key_name(&pending));
        let mut changes = vec![Change::DestinationAdded { id: id.clone(), host: host.clone() }];
        if crate::net_guard::may_grant_subdomains(&host) {
            changes.push(Change::DestinationAdded { id: id.clone(), host: format!("*.{host}") });
        }
        changes.push(Change::PageOpened { id: id.clone(), page: "site".into(), host: host.clone() });
        self.emit_all(changes.into_iter().map(|c| (actor.as_str(), Ev::Computer(c))).collect()).await.map_err(failed)?;
        Ok(json!({ "id": id, "site": host }))
    }

    pub fn identities_of(&self, who: &Person) -> Value {
        let mine = Owner::Person(who.id.clone());
        let shown = self.read(|s| {
            s.computers
                .all()
                .filter(|c| c.owner == mine)
                .filter_map(|c| match &c.role {
                    Role::Identity { site } => Some(json!({ "id": c.id, "site": site, "status": c.status })),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        json!({ "identities": shown })
    }

    /// What the model is told when it names a browser identity the person
    /// does not have: the ones they do (production, 2026-12-01: an app's
    /// name was given as one, and the answer was `NotFound("identity")`
    /// with "a retry may help").
    fn no_such_identity(&self, person: &str, id: &str) -> String {
        let mine = Owner::Person(person.to_string());
        let theirs: Vec<String> = self.read(|s| {
            s.computers
                .all()
                .filter(|c| c.owner == mine)
                .filter_map(|c| match &c.role {
                    Role::Identity { site } => Some(format!("{} ({site})", c.id)),
                    _ => None,
                })
                .collect()
        });
        if theirs.is_empty() {
            format!("{id:?} is not one of the person's signed-in browsers, and they have none: only they can add one.")
        } else {
            format!("{id:?} is not one of the person's signed-in browsers. Theirs, by id: {}. Give one of those ids.", theirs.join(", "))
        }
    }

    /// The person sees "no such identity" for one that is not theirs.
    fn own_identity(&self, person: &str, id: &str) -> Result<Computer, Refused> {
        self.read(|s| s.computers.get(id).cloned())
            .filter(|c| matches!(c.role, Role::Identity { .. }) && c.owner == Owner::Person(person.to_string()))
            .ok_or(Refused::NotFound("identity"))
    }

    pub(super) fn purge_identity_secrets(&self, id: &str) {
        for name in identity_secret_names(id) {
            let _ = self.vault.purge(&name);
        }
    }

    pub async fn delete_identity(&self, who: &Person, id: &str) -> Result<Value, Refused> {
        self.own_identity(&who.id, id)?;
        let actor = format!("person:{}", who.id);
        self.delete_computers(vec![(actor.as_str(), Ev::Computer(Change::Killed { id: id.into(), mode: KillMode::Destroy, delete_volume: true }))]).await?;
        self.purge_identity_secrets(id);
        Ok(json!({ "deleted": id }))
    }

    /// The VM, running: opens the profile and boots it if it is not.
    async fn running_browser(&self, c: &Computer) -> Result<()> {
        let socket = self.computer_socket().map_err(|e| anyhow!("{e:?}"))?;
        let _one_boot = BOOT.lock().await;
        super::idle::touch(&c.id);
        if client::ask(&socket, Request::Status { id: c.id.clone() }).await?["state"] == "running" {
            if c.status != Status::Running {
                self.emit("kernel", Ev::Computer(Change::Started { id: c.id.clone() })).await?;
            }
            return Ok(());
        }
        if matches!(c.role, Role::Identity { .. }) {
            client::ask(&socket, Request::UnsealVolume { id: c.id.clone(), key_b64: self.profile_key(&c.id)? }).await?;
        }
        client::ask(&socket, Request::StartBrowser { id: c.id.clone() }).await.context("start the browser VM")?;
        wait_for_guest(&socket, &c.id).await?;
        self.emit("kernel", Ev::Computer(Change::Started { id: c.id.clone() })).await?;
        if matches!(c.role, Role::Identity { .. }) {
            if let Ok(Some(pk)) = self.vault.get(&super::totp::passkeys_secret_name(&c.id)) {
                if let Ok(creds) = serde_json::from_str::<Value>(pk.expose()) {
                    let _ = client::guest_value_for(&socket, &c.id, &json!({ "op": "configure_passkeys", "credentials": creds }), BROKER_WAIT_SECS).await;
                }
            }
        }
        Ok(())
    }

    /// Stops a browser VM. An identity's profile and WebAuthn passkeys go back under its key.
    pub(super) async fn stop_browser(&self, socket: &Path, c: &Computer) -> Result<()> {
        if matches!(c.role, Role::Identity { .. }) {
            if let Ok(exported) = client::guest_value_for(socket, &c.id, &json!({ "op": "export_passkeys" }), BROKER_WAIT_SECS).await {
                if let Some(arr) = exported["credentials"].as_array().filter(|a| !a.is_empty()) {
                    if let Ok(raw) = serde_json::to_string(arr) {
                        let _ = self.vault.put(&super::totp::passkeys_secret_name(&c.id), &raw);
                    }
                }
            }
        }
        let _ = client::guest(socket, &c.id, GuestRequest::Sync).await;
        client::ask(socket, Request::Stop { id: c.id.clone() }).await?;
        self.emit("kernel", Ev::Computer(Change::BrowserStopped { id: c.id.clone() })).await?;
        self.seal_browser(socket, c).await
    }

    async fn seal_browser(&self, socket: &Path, c: &Computer) -> Result<()> {
        if matches!(c.role, Role::Identity { .. }) {
            client::ask(socket, Request::SealVolume { id: c.id.clone(), key_b64: self.profile_key(&c.id)? }).await?;
        }
        Ok(())
    }

    /// Stops unused browser VMs, and seals any profile a stop left open: a
    /// kill through computerd happens without Magnus.
    pub(super) async fn tend_browsers(&self, socket: &Path) {
        let browsers: Vec<Computer> = self.read(|s| s.computers.all().filter(|c| c.role != Role::Computer).cloned().collect());
        for c in browsers {
            let tended = async {
                // Not while a tool is opening this profile to boot it.
                let _no_boot = BOOT.lock().await;
                let live = client::ask(socket, Request::Status { id: c.id.clone() }).await?["state"] == "running";
                if live && super::idle::idle_browser(&c, BROWSER_IDLE_SECS) {
                    self.stop_browser(socket, &c).await?;
                } else if !live {
                    if c.status == Status::Running {
                        self.emit("kernel", Ev::Computer(Change::BrowserStopped { id: c.id.clone() })).await?;
                    }
                    self.seal_browser(socket, &c).await?;
                }
                Ok::<(), anyhow::Error>(())
            };
            if let Err(e) = tended.await {
                tracing::warn!("browser VM {}: {e:#}", c.id);
            }
        }
    }

    /// The run's own browser, made the first time it reads the web.
    async fn throwaway_for(&self, run: &str, person: &str) -> Result<Computer> {
        let found = |k: &Kernel| k.read(|s| s.computers.all().find(|c| matches!(&c.role, Role::Throwaway { run: r } if r == run)).cloned());
        if let Some(c) = found(self) {
            return Ok(c);
        }
        {
            let _one_boot = BOOT.lock().await;
            if found(self).is_none() {
                self.new_browser("kernel", person, Role::Throwaway { run: run.to_string() }, vec![]).await?;
            }
        }
        found(self).context("the throwaway browser was not recorded")
    }

    async fn broker(&self, id: &str, req: Value) -> Result<Value> {
        let socket = self.computer_socket().map_err(|e| anyhow!("{e:?}"))?;
        let reply = client::guest_value_for(&socket, id, &req, BROKER_WAIT_SECS).await?;
        match reply["error"].as_str() {
            Some(error) => Err(anyhow!("{error}")),
            None => Ok(reply),
        }
    }

    /// A document drawn offline in a browser with no login, and photographed
    /// (`image_b64`) or printed as a PDF (`pdf_b64`).
    pub(crate) async fn render_page(&self, run: &str, person: &str, html: &str, pdf: bool) -> Result<Value> {
        self.render_page_as(run, person, html, pdf, Value::Null).await
    }

    /// As `render_page`, with how to draw it: `own_paper` (print on the
    /// page's own paper size, edge to edge), `full_page` (photograph all of
    /// it) and `width` (draw it that many pixels wide).
    pub(crate) async fn render_page_as(&self, run: &str, person: &str, html: &str, pdf: bool, how: Value) -> Result<Value> {
        let mut request = json!({ "op": "render_html", "html": html, "pdf": pdf });
        if let (Some(r), Some(h)) = (request.as_object_mut(), how.as_object()) {
            for k in ["own_paper", "full_page", "width"] {
                if let Some(v) = h.get(k) {
                    r.insert(k.to_string(), v.clone());
                }
            }
        }
        if self.cfg.computer.is_some() {
            let c = self.throwaway_for(run, person).await?;
            self.running_browser(&c).await?;
            self.broker(&c.id, request).await
        } else {
            self.browser.request(run, request).await
        }
    }

    /// A document drawn offline and photographed.
    pub(crate) async fn render_html(&self, run: &str, person: &str, html: &str) -> Result<String> {
        let reply = self.render_page(run, person, html, false).await?;
        reply["image_b64"].as_str().map(String::from).context("the browser returned no picture")
    }

    /// A browser tool: in a VM here, or the host's jail with no computers.
    pub(crate) async fn browser_tool(&self, a: &crate::boundary::Action) -> Result<(String, bool, Option<Value>)> {
        if let Some(done) = self.browser_vm_tool(&a.run, &a.tool, &a.input).await? {
            return Ok(done);
        }
        let person = self.read(|s| s.runs.get(&a.run).map(|r| r.person.clone())).context("no such run")?;
        if a.tool == "browser_sign_in" {
            return self.sign_in_host(&a.run, &person, &a.input).await;
        }
        let op = a.tool.strip_prefix("browser_as_").unwrap_or_else(|| a.tool.trim_start_matches("browser_"));
        let mut req = a.input.clone();
        if let Some(fields) = req.as_object_mut() {
            fields.remove("identity");
        }
        if op == "upload" {
            let raw_path = a.input["path"].as_str().unwrap_or_default();
            let (norm, file_name, bytes) = match self.read_workspace_upload_bytes(&a.run, &person, raw_path).await {
                Ok(found) => found,
                Err(why) => return Ok((why, true, None)),
            };
            req = json!({
                "op": "upload",
                "target": a.input["target"],
                "path": norm,
                "file_name": file_name,
                "content_b64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            });
        } else {
            req["op"] = json!(op);
        }
        let v = self.browser.request(&a.run, req).await?;
        if op == "downloads" {
            let run_id = a.run.clone();
            let (text, data) = self
                .materialize_browser_downloads(&a.run, &person, &v, |dl_id| {
                    let run_c = run_id.clone();
                    async move { self.browser.request(&run_c, json!({ "op": "read_download", "download_id": dl_id })).await }
                })
                .await?;
            return Ok((text, false, data));
        }
        let text = v["text"].as_str().unwrap_or_default().to_string();
        let data = v["image_b64"].as_str().map(|i| json!({ "image_b64": i }));
        Ok((text, false, data))
    }

    /// `browser_*` in a throwaway VM, `browser_as_*` in the named identity's.
    /// `None` when this server has no computers: the host's jail is used.
    async fn browser_vm_tool(&self, run: &str, tool: &str, input: &Value) -> Result<Option<(String, bool, Option<Value>)>> {
        if self.cfg.computer.is_none() {
            return Ok(None);
        }
        let person = self.read(|s| s.runs.get(run).map(|r| r.person.clone())).context("no such run")?;
        if tool == "browser_sign_in" {
            return self.sign_in(run, &person, input).await.map(Some);
        }
        let (c, op, throwaway) = match tool.strip_prefix("browser_as_") {
            Some(op) => {
                let id = input["identity"].as_str().unwrap_or_default();
                match self.own_identity(&person, id) {
                    Ok(c) => (c, op, false),
                    Err(_) => return Ok(Some((self.no_such_identity(&person, id), true, None))),
                }
            }
            None => (self.throwaway_for(run, &person).await?, tool.trim_start_matches("browser_"), true),
        };
        self.running_browser(&c).await?;
        let mut req = input.clone();
        if let Some(fields) = req.as_object_mut() {
            fields.remove("identity");
        }
        if op == "upload" {
            let raw_path = input["path"].as_str().unwrap_or_default();
            let (norm, file_name, bytes) = match self.read_workspace_upload_bytes(run, &person, raw_path).await {
                Ok(found) => found,
                Err(why) => return Ok(Some((why, true, None))),
            };
            req = json!({
                "op": "upload",
                "target": input["target"],
                "path": norm,
                "file_name": file_name,
                "content_b64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            });
        } else {
            req["op"] = json!(op);
        }
        let v = self.broker(&c.id, req).await?;
        if op == "downloads" {
            let cid = c.id.clone();
            let (text, data) = self
                .materialize_browser_downloads(run, &person, &v, |dl_id| {
                    let cid_c = cid.clone();
                    async move { self.broker(&cid_c, json!({ "op": "read_download", "download_id": dl_id })).await }
                })
                .await?;
            return Ok(Some((text, false, data)));
        }
        let mut text = v["text"].as_str().unwrap_or_default().to_string();
        if throwaway && op == "navigate" {
            text = format!("{THROWAWAY_PAGE_NOTE}\n{text}");
        }
        let data = v["image_b64"].as_str().map(|i| json!({ "image_b64": i }));
        Ok(Some((text, false, data)))
    }

    /// The login a connected password manager holds for this site, read
    /// through the one authorised read (`authorised_read.rs`). Nothing from
    /// it is logged or returned: the kernel fills it into the page.
    async fn password_manager_login(&self, run: &str, person: &str, site: &str) -> Option<(Option<String>, String)> {
        let app = self.cfg.computer.as_ref()?.password_manager.clone()?;
        let v = match self.password_manager_read(run, person, &app, PASSWORD_MANAGER_TOOL, json!({ "site": site })).await {
            Ok(v) => v,
            Err(why) => {
                tracing::warn!("the password manager was not read for {site}: {}", why.kind());
                return None;
            }
        };
        let password = v["password"].as_str().filter(|p| !p.is_empty())?.to_string();
        Some((v["username"].as_str().map(String::from), password))
    }

    /// Fills a login (and optional RFC 6238 TOTP code) in and signs in. The values go only to the browser VM.
    #[allow(clippy::too_many_arguments)]
    async fn fill_login(
        &self,
        id: &str,
        username_field: Option<&str>,
        username: Option<&str>,
        password_field: &str,
        password: &str,
        totp_field: Option<&str>,
        totp_code: Option<&str>,
    ) -> Result<()> {
        if let (Some(field), Some(user)) = (username_field, username) {
            self.broker(id, json!({ "op": "fill_secret", "target": field, "value": user })).await?;
        }
        let submit_on_pw = totp_field.is_none() || totp_code.is_none();
        self.broker(id, json!({ "op": "fill_secret", "target": password_field, "value": password, "submit": submit_on_pw })).await?;
        if let (Some(tfield), Some(code)) = (totp_field, totp_code) {
            self.broker(id, json!({ "op": "fill_secret", "target": tfield, "value": code, "quiet": true, "submit": true })).await?;
        }
        Ok(())
    }

    fn current_totp_for(&self, id: &str) -> Option<String> {
        let secret = self.vault.get(&super::totp::totp_secret_name(id)).ok().flatten()?;
        super::totp::generate_totp_now(secret.expose()).ok()
    }

    /// Host-jail fallback for vault-backed `browser_sign_in` when `cfg.computer` is absent.
    async fn sign_in_host(&self, run: &str, person: &str, input: &Value) -> Result<(String, bool, Option<Value>)> {
        let raw_id = input["identity"].as_str().unwrap_or_default().trim();
        let scoped_key = format!("{person}:{raw_id}");
        let key_id = if self.vault.get(&password_name(&scoped_key))?.is_some() { scoped_key.as_str() } else { raw_id };
        let password_field = input["password_field"].as_str().unwrap_or_default();
        let totp_field = input["totp_field"].as_str().filter(|s| !s.trim().is_empty());
        let totp_code = self.current_totp_for(key_id);
        if password_field.is_empty() {
            if let (Some(tfield), Some(code)) = (totp_field, totp_code.as_deref()) {
                self.browser.request(run, json!({ "op": "fill_secret", "target": tfield, "value": code, "quiet": true, "submit": true })).await?;
                return Ok(("Filled one-time verification code from vault.".into(), false, None));
            }
            return Ok(("password_field (or totp_field with a saved TOTP secret) is required.".into(), true, None));
        }
        let Some(password) = self.vault.get(&password_name(key_id))? else {
            return Ok((format!("No saved login in vault for {raw_id:?}."), true, None));
        };
        let user = self.vault.get(&username_name(key_id))?;
        if let (Some(ufield), Some(uval)) = (input["username_field"].as_str(), user.as_ref()) {
            self.browser.request(run, json!({ "op": "fill_secret", "target": ufield, "value": uval.expose() })).await?;
        }
        let submit_on_pw = totp_field.is_none() || totp_code.is_none();
        self.browser.request(run, json!({ "op": "fill_secret", "target": password_field, "value": password.expose(), "submit": submit_on_pw })).await?;
        if let (Some(tfield), Some(code)) = (totp_field, totp_code.as_deref()) {
            self.browser.request(run, json!({ "op": "fill_secret", "target": tfield, "value": code, "quiet": true, "submit": true })).await?;
        }
        Ok(("Signed in with the saved login.".into(), false, None))
    }

    /// The vault first, then a connected password manager, then the person
    /// through a secure form, which the run waits for.
    async fn sign_in(&self, run: &str, person: &str, input: &Value) -> Result<(String, bool, Option<Value>)> {
        let id = input["identity"].as_str().unwrap_or_default();
        let Ok(c) = self.own_identity(person, id) else { return Ok((self.no_such_identity(person, id), true, None)) };
        let totp_field = input["totp_field"].as_str().filter(|s| !s.trim().is_empty());
        let totp_code = self.current_totp_for(id);
        let password_field = input["password_field"].as_str().unwrap_or_default();
        self.running_browser(&c).await?;
        if password_field.is_empty() {
            if let (Some(tfield), Some(code)) = (totp_field, totp_code.as_deref()) {
                self.broker(id, json!({ "op": "fill_secret", "target": tfield, "value": code, "quiet": true, "submit": true })).await?;
                return Ok(("Filled one-time verification code from vault.".into(), false, None));
            }
            return Err(anyhow!("password_field is required"));
        }
        if let Some(password) = self.vault.get(&password_name(id))? {
            let user = self.vault.get(&username_name(id))?;
            self.fill_login(id, input["username_field"].as_str(), user.as_ref().map(|u| u.expose()), password_field, password.expose(), totp_field, totp_code.as_deref()).await?;
            return Ok(("Signed in with the saved login.".to_string(), false, None));
        }
        if let Some((user, password)) = self.password_manager_login(run, person, site_of(&c)).await {
            self.fill_login(id, input["username_field"].as_str(), user.as_deref(), password_field, &password, totp_field, totp_code.as_deref()).await?;
            return Ok(("Signed in from the password manager.".to_string(), false, None));
        }
        if self.run_kind(run).is_background() {
            return Ok(("Signing in here needs a person, and this work has no one to ask.".to_string(), true, None));
        }
        let task = self.read(|s| s.runs.get(run).map(|r| r.task.clone())).unwrap_or_default();
        let item = crate::kernel::new_id("item");
        let summary = "Sign in through the secure form so the agent can continue.".to_string();
        let details = json!({ "identity": id, "site": site_of(&c), "password_field": password_field, "username_field": input["username_field"], "totp_field": totp_field });
        self.emit(
            "kernel",
            Ev::Item {
                id: item.clone(),
                item_kind: "secure_form".into(),
                task: Some(task),
                run: Some(run.to_string()),
                person: person.to_string(),
                summary: summary.clone(),
                details,
            },
        )
        .await?;
        self.bind_work_blockers_for_run(person, run, &item, Some("secure_form".into()), "secure_form", &summary, false).await;
        Ok((
            format!(
                "No saved login. The person has been asked to sign in through a secure form (item {item}), and this run waits for them. You never see the value. Check the page when you continue."
            ),
            false,
            None,
        ))
    }

    /// The address open in a person's own browser for this site.
    pub(crate) async fn checkout_page(&self, person: &str, identity: &str) -> Result<String> {
        let c = self.own_identity(person, identity).map_err(|e| anyhow!("{e:?}"))?;
        self.running_browser(&c).await?;
        let shot = self.broker(identity, json!({ "op": "snapshot" })).await?;
        crate::payments::page_address(shot["text"].as_str().unwrap_or_default()).context("the browser did not say where it is")
    }

    /// One card field. `quiet` leaves short values out of what is masked on
    /// every page, while the field itself still never shows in a snapshot.
    pub(crate) async fn fill_checkout_field(&self, identity: &str, target: &str, value: &str, quiet: bool, submit: bool) -> Result<()> {
        self.broker(identity, json!({ "op": "fill_secret", "target": target, "value": value, "quiet": quiet, "submit": submit })).await.map(|_| ())
    }

    /// From a person's own form: the value goes to the page, and to the
    /// vault if they say so, and is never logged or returned.
    pub async fn fill_secure_form(self: &Arc<Self>, who: &Person, id: &str, form: &SecureForm) -> Result<Value, Refused> {
        let SecureForm { target, value, submit, save, username, totp_secret, is_totp } = form;
        let (submit, save, is_totp) = (*submit, *save, *is_totp);
        if value.len() > MAX_FORM_VALUE_BYTES {
            return Err(Refused::Invalid("that value is too long".into()));
        }
        let totp_trimmed = totp_secret.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(totp_raw) = totp_trimmed {
            super::totp::validate_totp_secret(totp_raw).map_err(Refused::Invalid)?;
        }
        let fill_value = if value.is_empty() {
            match totp_trimmed {
                Some(totp_raw) => super::totp::generate_totp_now(totp_raw).map_err(Refused::Invalid)?,
                None => return Err(Refused::Invalid("enter a value or TOTP secret".into())),
            }
        } else {
            value.clone()
        };
        let c = self.own_identity(&who.id, id)?;
        self.running_browser(&c).await.map_err(failed)?;
        // Written before the fill, so a fill always has its record.
        self.record_computer(who, Change::SecureFormFilled { id: id.into(), by: who.id.clone(), saved: save, at: Utc::now() }).await?;
        self.broker(id, json!({ "op": "fill_secret", "target": target, "value": fill_value, "submit": submit }))
            .await
            .map_err(|_| Refused::Conflict("the page could not be filled".into()))?;
        if save {
            if !is_totp && !value.is_empty() {
                self.vault.put(&password_name(id), value).map_err(failed)?;
            }
            if let Some(u) = username.as_deref() {
                self.vault.put(&username_name(id), u).map_err(failed)?;
            }
            if let Some(totp_raw) = totp_trimmed {
                self.vault.put(&super::totp::totp_secret_name(id), totp_raw).map_err(failed)?;
            }
        }
        self.finish_forms(who, id).await?;
        Ok(json!({ "filled": true }))
    }

    /// Every run waiting on this sign-in carries on.
    async fn finish_forms(self: &Arc<Self>, who: &Person, id: &str) -> Result<(), Refused> {
        // Decided as any card is: under the person's lock, from what is still
        // open now, so a form answered or closed meanwhile is left as it is.
        let decide = self.decide.lock(&format!("person:{}", who.id)).await;
        let open: Vec<crate::state::Item> = self.read(|s| {
            s.inbox.items().values().filter(|i| i.kind == "secure_form" && i.resolution.is_none() && i.person == who.id && i.details["identity"] == json!(id)).cloned().collect()
        });
        let actor = format!("person:{}", who.id);
        let mut evs: Vec<(&str, Ev)> = vec![];
        let mut woken = vec![];
        let mut resolved_items: Vec<(String, String, bool)> = Vec::new();
        for item in open {
            evs.push((actor.as_str(), Ev::ItemResolved { id: item.id.clone(), decision: "filled".into(), scope: None, text: None }));
            let mut resumed_this = false;
            let run_id = item.run.clone().unwrap_or_default();
            if !run_id.is_empty() {
                let r_evs = self.resume_on(&run_id, &item);
                resumed_this = r_evs.is_some();
                evs.extend(r_evs);
                if resumed_this {
                    woken.push(run_id.clone());
                }
            }
            resolved_items.push((item.id, run_id, resumed_this));
        }
        if evs.is_empty() {
            return Ok(());
        }
        self.emit_all(evs).await.map_err(failed)?;
        drop(decide);
        for (item_id, run_id, resumed_this) in resolved_items {
            self.clear_work_blockers_and_wake(&who.id, &item_id, &run_id, resumed_this, "secure_form_filled").await;
        }
        for run in woken {
            self.wake(&run);
        }
        Ok(())
    }

    /// A credential for one host. The real value goes to the vault; the
    /// computer gets a token that means nothing anywhere else.
    pub async fn issue_surrogate(&self, who: &Person, id: &str, name: &str, value: &str, host: &str) -> Result<Value, Refused> {
        let c = self.controlled_computer(who, id)?;
        let host = super::service::checked_host(host)?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(Refused::Invalid("a credential's name is letters, digits, - and _".into()));
        }
        use rand::RngCore;
        let mut raw = [0u8; SURROGATE_RANDOM_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut raw);
        let token = format!("{}{}", surrogate::PREFIX, hex::encode(raw));
        let hash = surrogate::hash(&token);
        // A credential of the same name is this one's rotation: the old
        // surrogates stop working in the same write.
        let replaced: Vec<String> = c.surrogates.iter().filter(|s| s.name == name).map(|s| s.hash.clone()).collect();
        self.vault.put(&surrogate::vault_name(id, &hash), value).map_err(failed)?;
        let mut changes = vec![Change::SurrogateIssued { id: id.into(), hash, name: name.to_string(), host }];
        changes.extend(replaced.iter().map(|h| Change::SurrogateRevoked { id: id.into(), hash: h.clone() }));
        let actor = format!("person:{}", who.id);
        self.emit_all(changes.into_iter().map(|ch| (actor.as_str(), Ev::Computer(ch))).collect()).await.map_err(failed)?;
        for h in &replaced {
            let _ = self.vault.purge(&surrogate::vault_name(id, h));
        }
        if !replaced.is_empty() {
            let _ = self.vault.purge(&surrogate::vault_name_by_name(id, name));
        }
        Ok(json!({ "surrogate": token }))
    }
}

fn site_of(c: &Computer) -> &str {
    match &c.role {
        Role::Identity { site } => site,
        _ => "",
    }
}

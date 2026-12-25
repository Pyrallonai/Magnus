//! Brokered connectors (connectors spec, Brokered API connectors): MCP
//! servers Alpha Vector builds over a provider's public API, run here.
//!
//! - Packaging: a connector's `url` is its server image's digest
//!   (`sha256:<hex>`); the image is an initramfs whose `/init` is the server,
//!   checked against the digest before every boot and booted from the bytes
//!   checked.
//! - Isolation: one instance per person per connector, each its own
//!   Firecracker microVM with no network device and no disk, started at the
//!   person's first call and stopped once unused for `[brokered] idle_s`.
//! - Credentials: the person's current access token (the boundary's
//!   credential stage, refreshed there) goes with each call, never the
//!   refresh token; what comes back is cleaned of it.
//! - Network: the microVM's only way out is vsock to its own egress proxy
//!   here, which admits CONNECT to the hosts its manifest names and nothing
//!   else; for a per-store app, to the one store the person's sign-in is
//!   for, beside them (`store_host`).
//! - Tools: inputs are checked against the server's schemas before they are
//!   sent and answers after they come back, as the server checks both too.

use crate::apps::{AppTool, CallError, CallOutput, Mcp};
use crate::config::{Brokered as Cfg, Connector, Sandbox};
use crate::connectors::{AccountRef, SignInOwner};
use anyhow::{anyhow, Context, Result};
use magnus_brokered_kit::{schema, BAD_ANSWER, HOST_META, MCP_PORT, OUTCOME_META, PROTOCOL, PROXY_PORT, ROOTS_ENV, SCOPES_META, TOKEN_META};
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{unix, TcpStream, UnixListener, UnixStream};
/// As long as the sandbox waits for its guest: an instance boots in about a
/// second, so this only ends one that never will.
const BOOT_WAIT_SECS: Duration = Duration::from_secs(30);
/// How often a booting instance is looked at.
const BOOT_POLL_MS: Duration = Duration::from_millis(50);
/// As long as a remote app's call may take (`apps::Mcp`).
const CALL_WAIT_SECS: Duration = Duration::from_secs(120);
/// How long the proxy waits to reach a provider host.
const CONNECT_WAIT_SECS: Duration = Duration::from_secs(10);
/// The most a CONNECT request's head may be.
const HEAD_MAX: usize = 8192;
/// The most one line of a connector's answers may hold.
const MAX_ANSWER_LINE_BYTES: usize = 32 << 20;
const MAX_CONNECT_ACK_BYTES: u64 = 256;
const MAX_PROXY_CONNECTIONS: usize = 128;
const MAX_BROKERED_START_LOCKS: usize = 256;
const MAX_PROXY_REJECT_TASKS: usize = 64;
const PROXY_REJECT_WRITE_MS: Duration = Duration::from_millis(500);

/// One line of a connector's answers. A line that never ends would hold
/// the server's memory without bound: one past `max` is no answer.
async fn answer_line<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, max: usize) -> Result<String, CallError> {
    let mut line = String::new();
    let n = r.take(max as u64 + 1).read_line(&mut line).await.map_err(|e| CallError::Unknown(format!("the connector's answer was lost: {e}")))?;
    if n == 0 {
        return Err(CallError::Unknown("the connector closed the session before answering".into()));
    }
    if n > max {
        return Err(CallError::Unknown(format!("the connector's answer is over {max} bytes")));
    }
    Ok(line)
}

/// The image digest a brokered connector's endpoint names: its hex.
pub fn digest(endpoint: &str) -> Result<&str> {
    endpoint
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
        .ok_or_else(|| anyhow!("a brokered connector's endpoint is its server image's digest, sha256:<64 hex digits>, not {endpoint:?}"))
}

/// Whether the proxy lets a microVM reach `target` (`host:port`): one of
/// the hosts its manifest names, exactly, where a host alone is its HTTPS
/// port.
pub fn admits(hosts: &[String], target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    hosts.iter().map(|h| h.to_ascii_lowercase()).any(|h| if h.contains(':') { h == t } else { format!("{h}:443") == t })
}

/// The most one label of a store's host may be (RFC 1035).
pub(crate) const STORE_LABEL_MAX: usize = 63;

/// Whether `d` can be a per-store app's domain: lowercase labels of
/// letters, digits and hyphens, two at least, no wildcard.
pub fn store_domain_ok(d: &str) -> bool {
    let labels: Vec<&str> = d.split('.').collect();
    labels.len() >= 2 && labels.iter().all(|l| label_ok(l))
}

fn label_ok(l: &str) -> bool {
    !l.is_empty() && l.len() <= STORE_LABEL_MAX && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The host of a store under `domain` as a person names it: `acme`,
/// `acme.myshopify.com` or its address, in any case. One label directly
/// under the domain (`^[a-z0-9-]+\.myshopify\.com$` for Shopify), and
/// nothing else: no port, no path, no deeper name. None when it is not one.
pub fn store_host(domain: &str, named: &str) -> Option<String> {
    let n = named.trim().to_ascii_lowercase();
    let n = n.strip_prefix("https://").unwrap_or(&n);
    let n = n.strip_suffix('/').unwrap_or(n);
    let label = n.strip_suffix(&format!(".{domain}")).unwrap_or(n);
    (store_domain_ok(domain) && label_ok(label)).then(|| format!("{label}.{domain}"))
}

/// The hosts `c`'s microVM may reach for a person whose sign-in is for
/// `host`: its manifest's, and for a per-store app that store's, checked
/// again here as it came from the sign-in. An error when a per-store app
/// has no store to reach.
pub fn hosts_for(c: &Connector, host: Option<&str>) -> std::result::Result<Vec<String>, String> {
    let Some(domain) = &c.store_domain else { return Ok(c.hosts.clone()) };
    match host.filter(|h| store_host(domain, h).as_deref() == Some(*h)) {
        Some(h) => Ok(c.hosts.iter().cloned().chain([h.to_string()]).collect()),
        None => Err(format!("{} has no store of the person's to reach: they connect it again, naming their store", c.name)),
    }
}

/// The Firecracker configuration of an instance: the sandbox's kernel, the
/// image as its initramfs, no drives and no network device, and vsock.
pub fn vm_config(sb: &Sandbox, cfg: &Cfg, image: &Path, vsock: &Path) -> Value {
    json!({
        "boot-source": { "kernel_image_path": sb.kernel_image, "initrd_path": image, "boot_args": boot_args(cfg) },
        "drives": [],
        // One person's calls, each mostly waiting on the provider.
        "machine-config": { "vcpu_count": 1, "mem_size_mib": cfg.memory_mib },
        "vsock": { "guest_cid": 3, "uds_path": vsock }
    })
}

/// Where a release puts the server images of the catalog's brokered
/// connectors, beside its programs (`release/to-server.sh`).
pub const IMAGES: &str = "brokered-images";

/// Where the server images are: `[brokered] images`, or else those of the
/// release the server runs.
fn images(cfg: &Cfg, install: Option<&Path>) -> Option<PathBuf> {
    cfg.images.clone().or_else(|| install.map(|d| d.join(IMAGES)).filter(|d| d.is_dir()))
}

/// The kernel's command line, and the roots its server trusts beside the
/// public ones: the kernel hands `magnus_roots` to `/init` as its
/// environment (base64url DER, comma-separated; the kit's `ROOTS_ENV`).
fn boot_args(cfg: &Cfg) -> String {
    use base64::Engine;
    let roots: Vec<String> = cfg.roots.iter().filter_map(|p| std::fs::read(p).ok()).map(|d| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(d)).collect();
    let mut a = "console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3".to_string();
    if !roots.is_empty() {
        a.push_str(&format!(" {ROOTS_ENV}={}", roots.join(",")));
    }
    a
}

/// One person's instance of one connector (or, with no proxy, an instance
/// that only lists its tools).
struct Instance {
    /// What its proxy admits.
    hosts: Vec<String>,
    dir: PathBuf,
    vsock: PathBuf,
    child: Mutex<Option<Child>>,
    proxy: Option<tokio::task::JoinHandle<()>>,
    used: Mutex<Instant>,
    busy: AtomicUsize,
}

impl Instance {
    fn alive(&self) -> bool {
        self.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none())
    }

    /// The microVM, its proxy and its files go.
    fn stop(&self) {
        if let Some(mut c) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(p) = &self.proxy {
            p.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stop()
    }
}

/// (connector, the account it acts for)
type Key = (String, AccountRef);
type StopScope = (Option<String>, Covered);

/// Whose instances a `stop` covers: everyone's, every account of one
/// owner's (a person erased or halted), or one account's (a Disconnect).
#[derive(Clone, Copy)]
pub enum Whose<'a> {
    Everyone,
    Owner(&'a SignInOwner),
    Account(&'a AccountRef),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Covered {
    Everyone,
    Owner(SignInOwner),
    Account(AccountRef),
}

impl Whose<'_> {
    fn covers(self, a: &AccountRef) -> bool {
        match self {
            Whose::Everyone => true,
            Whose::Owner(o) => *o == a.owner,
            Whose::Account(x) => x == a,
        }
    }

    fn covered(self) -> Covered {
        match self {
            Whose::Everyone => Covered::Everyone,
            Whose::Owner(o) => Covered::Owner(o.clone()),
            Whose::Account(a) => Covered::Account(a.clone()),
        }
    }
}

/// Whether a call may still go ahead, and why not.
pub type Fence<'a> = dyn Fn() -> std::result::Result<(), String> + Send + Sync + 'a;

pub struct Brokered {
    sandbox: Option<Sandbox>,
    cfg: Cfg,
    root: PathBuf,
    instances: Arc<tokio::sync::Mutex<HashMap<Key, Arc<Instance>>>>,
    starting: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    /// How many times each scope of `stop` (connector, person, both or
    /// neither) has run: a call holding a token taken before a stop that
    /// covers it sends nothing with it.
    stops: std::sync::Mutex<HashMap<StopScope, u64>>,
    /// Each image's tools as its server lists them: an image is known by
    /// its digest, so what it lists is too.
    listed: tokio::sync::Mutex<HashMap<String, Vec<Value>>>,
}

impl Brokered {
    pub fn new(sandbox: Option<Sandbox>, cfg: Cfg, state_dir: &Path) -> Brokered {
        // Short, for the microVMs' socket paths. What a stopped server
        // left is no one's now.
        let root = state_dir.join("brk");
        let _ = std::fs::remove_dir_all(&root);
        Brokered {
            sandbox,
            cfg,
            root,
            instances: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            starting: Mutex::new(HashMap::new()),
            stops: Default::default(),
            listed: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    fn start_lock(&self, key: &Key) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_BROKERED_START_LOCKS {
            map.retain(|_, v| Arc::strong_count(v) > 1);
        }
        map.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    async fn launch(&self, c: &Connector, hosts: Option<Vec<String>>) -> Result<Instance> {
        let sb = self.sandbox.as_ref().ok_or_else(|| anyhow!("{} runs in a microVM, and this server has no [sandbox] to run it", c.name))?.clone();
        let images = images(&self.cfg, crate::update::install_dir().ok().as_deref())
            .ok_or_else(|| anyhow!("{}'s server image is not on this server (no {IMAGES} beside its programs, and no [brokered] images)", c.name))?;
        let hex = digest(&c.url)?.to_string();
        let (app_name, root, cfg, sb_for_prep) = (c.name.clone(), self.root.clone(), self.cfg.clone(), sb.clone());
        let (dir, vsock) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, PathBuf)> {
            let bytes = std::fs::read(images.join(format!("{hex}.cpio"))).with_context(|| format!("{app_name}'s server image {hex} is not on this server"))?;
            anyhow::ensure!(hex::encode(sha2::Sha256::digest(&bytes)) == hex, "{app_name}'s server image on this server is not the one its manifest names");
            let dir = root.join(&uuid::Uuid::new_v4().simple().to_string()[..12]);
            let setup = (|| -> Result<PathBuf> {
                std::fs::create_dir_all(&dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
                }
                let vsock = dir.join("v.sock");
                // Booted from the bytes checked, never from a file that could change after.
                let image = dir.join("image.cpio");
                std::fs::write(&image, &bytes)?;
                let config = vm_config(&sb_for_prep, &cfg, &image, &vsock);
                anyhow::ensure!(
                    config.get("network-interfaces").is_none() && config["drives"].as_array().is_some_and(|d| d.is_empty()),
                    "refusing a brokered microVM with a network device or a disk"
                );
                std::fs::write(dir.join("vm.json"), serde_json::to_vec(&config)?)?;
                Ok(vsock)
            })();
            match setup {
                Ok(vsock) => Ok((dir, vsock)),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    Err(e)
                }
            }
        })
        .await
        .map_err(|e| anyhow!("brokered image preparation task: {e}"))??;
        let admitted = hosts.clone().unwrap_or_default();
        let proxy = match hosts {
            // Where Firecracker sends the guest's connections to the host's port.
            Some(h) => {
                let proxy_sock = dir.join(format!("v.sock_{PROXY_PORT}"));
                let bind = (|| -> Result<UnixListener> {
                    let listener = UnixListener::bind(&proxy_sock)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&proxy_sock, std::fs::Permissions::from_mode(0o600))?;
                    }
                    Ok(listener)
                })();
                let listener = match bind {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(e);
                    }
                };
                Some(tokio::spawn(proxy(listener, h, c.name.clone(), Arc::new(self.cfg.resolve.clone()))))
            }
            None => None,
        };
        let inst =
            Instance { hosts: admitted, dir: dir.clone(), vsock: vsock.clone(), child: Mutex::new(None), proxy, used: Mutex::new(Instant::now()), busy: AtomicUsize::new(0) };
        let console = std::fs::File::create(dir.join("console.log"))?;
        let mut cmd = Command::new(&sb.firecracker);
        cmd.arg("--api-sock").arg(dir.join("api.sock")).arg("--config-file").arg(dir.join("vm.json")).arg("--level").arg("Error");
        cmd.env_clear().stdin(Stdio::null()).stdout(Stdio::from(console.try_clone()?)).stderr(Stdio::from(console));
        *inst.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::spawn::spawn(cmd).context("start firecracker")?);
        let start = Instant::now();
        loop {
            if connect(&vsock).await.is_ok() {
                return Ok(inst);
            }
            if !inst.alive() {
                let log = tokio::fs::read_to_string(dir.join("console.log")).await.unwrap_or_default();
                let tail: String = log.chars().rev().take(800).collect::<String>().chars().rev().collect();
                anyhow::bail!("{}'s microVM stopped as it booted: {tail}", c.name);
            }
            if start.elapsed() > BOOT_WAIT_SECS {
                anyhow::bail!("{}'s microVM did not come up within {}s", c.name, BOOT_WAIT_SECS.as_secs());
            }
            tokio::time::sleep(BOOT_POLL_MS).await;
        }
    }

    /// The image's tools as its server lists them, from an instance of its
    /// own with no way out and no one's token.
    async fn listing(&self, c: &Connector) -> Result<Vec<Value>> {
        let hex = digest(&c.url)?.to_string();
        if let Some(l) = self.listed.lock().await.get(&hex) {
            return Ok(l.clone());
        }
        let inst = self.launch(c, None).await?;
        let r = tokio::time::timeout(CALL_WAIT_SECS, async {
            let mut s = Session::open(&inst.vsock).await?;
            s.rpc("tools/list", json!({})).await
        })
        .await
        .map_err(|_| anyhow!("{} did not list its tools in time", c.name))?
        .map_err(|e| anyhow!("{} did not list its tools: {e:?}", c.name))?;
        inst.stop();
        let tools = r["tools"].as_array().cloned().unwrap_or_default();
        self.listed.lock().await.insert(hex, tools.clone());
        Ok(tools)
    }

    pub async fn list_tools(&self, c: &Connector) -> Result<Vec<AppTool>> {
        Ok(self
            .listing(c)
            .await?
            .into_iter()
            .map(|t| AppTool {
                name: t["name"].as_str().unwrap_or_default().into(),
                description: t["description"].as_str().unwrap_or_default().into(),
                input_schema: t.get("inputSchema").cloned().unwrap_or(json!({ "type": "object" })),
                annotations: t.get("annotations").cloned().unwrap_or(Value::Null),
            })
            .collect())
    }

    /// How many stops have covered this account's instance of `app`: a
    /// call takes it before its token, and sends nothing if it has changed.
    pub fn generation(&self, app: &str, account: &AccountRef) -> u64 {
        let s = self.stops.lock().unwrap_or_else(|e| e.into_inner());
        let whose = [Whose::Everyone, Whose::Owner(&account.owner), Whose::Account(account)];
        [None, Some(app.to_string())].into_iter().flat_map(|a| whose.iter().map(move |w| (a.clone(), w.covered()))).map(|k| s.get(&k).copied().unwrap_or(0)).sum()
    }

    /// The person's instance, running and reaching `hosts`: the one they
    /// have, or a new one, once `fence` says the call may still go ahead.
    /// One that reaches other hosts (the person connected another store)
    /// is stopped first.
    async fn instance(&self, c: &Connector, account: &AccountRef, hosts: Vec<String>, fence: &Fence<'_>) -> Result<Arc<Instance>> {
        let key = (c.name.clone(), account.clone());
        {
            let m = self.instances.lock().await;
            fence().map_err(|e| anyhow!(e))?;
            if let Some(i) = m.get(&key).filter(|i| i.alive() && i.hosts == hosts) {
                *i.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                return Ok(i.clone());
            }
        }
        let gate = self.start_lock(&key);
        let _start = gate.lock().await;
        {
            let mut m = self.instances.lock().await;
            // A stop that took the lock first has run by now.
            fence().map_err(|e| anyhow!(e))?;
            if let Some(i) = m.get(&key).filter(|i| i.alive()) {
                if i.hosts == hosts {
                    *i.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                    return Ok(i.clone());
                }
                if let Some(old) = m.remove(&key) {
                    old.stop();
                }
            }
        }
        let i = Arc::new(self.launch(c, Some(hosts)).await?);
        {
            let mut m = self.instances.lock().await;
            if let Err(e) = fence() {
                i.stop();
                return Err(anyhow!(e));
            }
            m.insert(key.clone(), i.clone());
        }
        tracing::info!("{}: started {}'s microVM", c.name, account.key());
        self.watch(key, Arc::downgrade(&i));
        Ok(i)
    }

    /// Stop an instance once it has gone unused for the idle time.
    fn watch(&self, key: Key, me: Weak<Instance>) {
        let (map, idle) = (self.instances.clone(), Duration::from_secs(self.cfg.idle_s));
        tokio::spawn(async move {
            loop {
                let wait = {
                    let mut m = map.lock().await;
                    let Some(i) = me.upgrade() else { return };
                    if !m.get(&key).is_some_and(|x| Arc::ptr_eq(x, &i)) {
                        return;
                    }
                    let left = idle.saturating_sub(i.used.lock().unwrap_or_else(|e| e.into_inner()).elapsed());
                    if left.is_zero() && i.busy.load(Ordering::SeqCst) == 0 {
                        m.remove(&key);
                        i.stop();
                        tracing::info!("{}: stopped {}'s microVM, unused for {}s", key.0, key.1.key(), idle.as_secs());
                        return;
                    }
                    if left.is_zero() {
                        idle
                    } else {
                        left
                    }
                };
                tokio::time::sleep(wait).await;
            }
        });
    }

    /// Call a tool for this account with its current access token, and for a
    /// per-store app the store their sign-in is for (`host`), unless
    /// `fence` says otherwise once the call has its microVM and again just
    /// before it sends.
    #[allow(clippy::too_many_arguments)]
    pub async fn call(
        &self,
        c: &Connector,
        account: &AccountRef,
        bearer: Option<&str>,
        host: Option<&str>,
        tool: &str,
        args: &Value,
        fence: &Fence<'_>,
    ) -> Result<CallOutput, CallError> {
        let Some(token) = bearer else { return Err(CallError::NotSent(format!("{} has no sign-in of the person's to call with", c.name))) };
        let hosts = hosts_for(c, host).map_err(CallError::NotSent)?;
        let listing = self.listing(c).await.map_err(|e| CallError::NotSent(format!("{e:#}")))?;
        let def = listing.iter().find(|t| t["name"] == tool).ok_or_else(|| CallError::NotSent(format!("{} offers no {tool}", c.name)))?;
        if let Err(e) = schema::check(def.get("inputSchema").unwrap_or(&json!({})), args) {
            return Err(CallError::NotSent(format!("{tool}: the input does not match its schema: {e}")));
        }
        let inst = self.instance(c, account, hosts, fence).await.map_err(|e| CallError::NotSent(format!("{e:#}")))?;
        let out = {
            let _busy = BusyGuard::enter(inst.clone());
            tokio::time::timeout(CALL_WAIT_SECS, async {
                let mut s = Session::open(&inst.vsock).await?;
                fence().map_err(CallError::NotSent)?;
                let mut meta = json!({ TOKEN_META: token });
                if let Some(h) = host.filter(|_| c.store_domain.is_some()) {
                    meta[HOST_META] = json!(h);
                }
                s.rpc("tools/call", json!({ "name": tool, "arguments": args, "_meta": meta })).await
            })
            .await
            .unwrap_or_else(|_| Err(CallError::Unknown(format!("{} did not answer within {}s", c.name, CALL_WAIT_SECS.as_secs()))))
        };
        let r = out.map_err(|e| Mcp::clean_err(e, Some(token)))?;
        let text = r["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        let structured = r.get("structuredContent").cloned().filter(|v| !v.is_null());
        let is_error = r["isError"].as_bool().unwrap_or(false);
        // What the server says happened at the provider, when it failed: a
        // write that may have gone through, a call made whose answer does
        // not match its schema, or a refusal for want of access the
        // connector's scopes name.
        if is_error {
            match r["_meta"][OUTCOME_META].as_str() {
                Some("unknown") => return Err(CallError::Unknown(Mcp::clean(&text, Some(token)))),
                Some(BAD_ANSWER) => return Err(CallError::BadAnswer(Mcp::clean(&text, Some(token)))),
                Some("needs_scope") => {
                    let wanted: Vec<String> =
                        r["_meta"][SCOPES_META].as_array().into_iter().flatten().filter_map(|s| s.as_str()).filter(|s| c.scopes.iter().any(|x| x == s)).map(String::from).collect();
                    if !wanted.is_empty() {
                        return Err(CallError::NeedsScope(wanted));
                    }
                }
                _ => {}
            }
        }
        // Its answer is checked here too: a server with an output schema
        // answers with content that matches it (MCP, Tools). The call was
        // made, so one that does not is a bad answer, never a failure that
        // says nothing happened (#193).
        if let (false, Some(out_schema)) = (is_error, def.get("outputSchema")) {
            let problem = match &structured {
                Some(v) => schema::check(out_schema, v).err(),
                None => Some("it gave no structured content".into()),
            };
            if let Some(e) = problem {
                return Err(CallError::BadAnswer(Mcp::clean(&format!("{tool}: the answer does not match its schema: {e}"), Some(token))));
            }
        }
        Ok(CallOutput { text: Mcp::clean(&text, Some(token)), structured: structured.map(|v| Mcp::clean_value(v, Some(token))), is_error })
    }

    /// Stop the instances of one connector (or every one) that `whose`
    /// covers. How many were stopped.
    pub async fn stop(&self, app: Option<&str>, whose: Whose<'_>) -> usize {
        let mut m = self.instances.lock().await;
        *self.stops.lock().unwrap_or_else(|e| e.into_inner()).entry((app.map(String::from), whose.covered())).or_default() += 1;
        let gone: Vec<Key> = m.keys().filter(|(a, acct)| app.is_none_or(|x| x == a) && whose.covers(acct)).cloned().collect();
        for k in &gone {
            if let Some(i) = m.remove(k) {
                i.stop();
                tracing::info!("{}: stopped {}'s microVM", k.0, k.1.key());
            }
        }
        gone.len()
    }

    /// The instances running now: (connector, account key).
    pub async fn running(&self) -> Vec<(String, String)> {
        self.instances.lock().await.iter().filter(|(_, i)| i.alive()).map(|((c, a), _)| (c.clone(), a.key())).collect()
    }
}

struct BusyGuard(Arc<Instance>);

impl BusyGuard {
    fn enter(inst: Arc<Instance>) -> Self {
        inst.busy.fetch_add(1, Ordering::SeqCst);
        Self(inst)
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An MCP session with a server in its microVM, over vsock.
struct Session {
    r: BufReader<unix::OwnedReadHalf>,
    w: unix::OwnedWriteHalf,
    n: u64,
}

async fn connect_stream(stream: UnixStream, timeout: Duration) -> std::io::Result<Session> {
    tokio::time::timeout(timeout, async move {
        let (r, mut w) = stream.into_split();
        // Firecracker's host side of vsock: answered OK once the guest listens.
        w.write_all(format!("CONNECT {MCP_PORT}\n").as_bytes()).await?;
        let mut r = BufReader::new(r);
        let mut ack = String::new();
        let n = (&mut r).take(MAX_CONNECT_ACK_BYTES + 1).read_line(&mut ack).await?;
        if n == 0 || (n as u64) > MAX_CONNECT_ACK_BYTES || !ack.ends_with('\n') || !ack.starts_with("OK") {
            return Err(std::io::Error::other("the server is not listening"));
        }
        Ok(Session { r, w, n: 0 })
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out waiting for microVM ack"))?
}

async fn connect(vsock: &Path) -> std::io::Result<Session> {
    let stream = tokio::time::timeout(CONNECT_WAIT_SECS, UnixStream::connect(vsock))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out connecting to microVM"))??;
    connect_stream(stream, CONNECT_WAIT_SECS).await
}

impl Session {
    async fn open(vsock: &Path) -> Result<Session, CallError> {
        let mut s = connect(vsock).await.map_err(|e| CallError::NotSent(format!("could not reach the connector: {e}")))?;
        s.rpc("initialize", json!({ "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": { "name": "magnus", "version": env!("CARGO_PKG_VERSION") } })).await?;
        s.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.map_err(|e| CallError::NotSent(e.to_string()))?;
        Ok(s)
    }

    async fn send(&mut self, msg: &Value) -> std::io::Result<()> {
        self.w.write_all(format!("{msg}\n").as_bytes()).await?;
        self.w.flush().await
    }

    /// A request and its answer. Nothing happened at the provider when the
    /// request was not sent; once sent, what happened is unknown until it
    /// answers, and a tool call answered with an error stays unknown
    /// (`error_answer`).
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        self.n += 1;
        let id = self.n;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
            .map_err(|e| CallError::NotSent(format!("could not send to the connector: {e}")))?;
        loop {
            let line = answer_line(&mut self.r, MAX_ANSWER_LINE_BYTES).await?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            if msg["id"] != json!(id) {
                continue;
            }
            if let Some(e) = msg.get("error") {
                return Err(error_answer(method, e));
            }
            return Ok(msg["result"].clone());
        }
    }
}

/// A server's error answer to `method`. A tool call it answers with an
/// error may have acted before it failed, so what happened at the provider
/// is unknown, never "not sent": a send is then reconciled, not tried again
/// as if nothing went out. Anything else (the handshake, the tool list)
/// changed nothing.
fn error_answer(method: &str, e: &Value) -> CallError {
    let m = format!("connector error: {}", e["message"].as_str().unwrap_or("unknown"));
    if method == "tools/call" {
        CallError::Unknown(m)
    } else {
        CallError::NotSent(m)
    }
}

fn parse_connect_target(head: &[u8]) -> Option<&str> {
    let line_end = head.windows(2).position(|w| w == b"\r\n")?;
    let line = std::str::from_utf8(&head[..line_end]).ok()?;
    if line.bytes().any(|b| b == b'\r' || b == b'\n') {
        return None;
    }
    let mut parts = line.split(' ');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("CONNECT"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) if !target.is_empty() => Some(target),
        _ => None,
    }
}

/// A microVM's egress proxy: each connection from it asks to CONNECT to a
/// host, and only the manifest's hosts are reached.
async fn proxy(l: UnixListener, hosts: Vec<String>, app: String, resolve: Arc<std::collections::BTreeMap<String, String>>) {
    let limit = Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_CONNECTIONS));
    let reject_limit = Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_REJECT_TASKS));
    while let Ok((mut s, _)) = l.accept().await {
        match limit.clone().try_acquire_owned() {
            Ok(permit) => {
                let (hosts, app, resolve) = (hosts.clone(), app.clone(), resolve.clone());
                tokio::spawn(async move {
                    let _permit = permit;
                    tunnel(s, hosts, app, resolve).await;
                });
            }
            Err(_) => {
                tracing::warn!("{app}: egress proxy connection limit ({MAX_PROXY_CONNECTIONS}) reached");
                if let Ok(rpermit) = reject_limit.clone().try_acquire_owned() {
                    tokio::spawn(async move {
                        let _rpermit = rpermit;
                        let _ =
                            tokio::time::timeout(PROXY_REJECT_WRITE_MS, s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
                    });
                }
            }
        }
    }
}

async fn tunnel(s: UnixStream, hosts: Vec<String>, app: String, resolve: Arc<std::collections::BTreeMap<String, String>>) {
    tunnel_with_timeout(s, hosts, app, resolve, CONNECT_WAIT_SECS).await;
}

async fn tunnel_with_timeout(mut s: UnixStream, hosts: Vec<String>, app: String, resolve: Arc<std::collections::BTreeMap<String, String>>, head_timeout: Duration) {
    let mut head = vec![];
    let read_head = tokio::time::timeout(head_timeout, async {
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match s.read(&mut b).await {
                Ok(1) if head.len() < HEAD_MAX => head.push(b[0]),
                _ => return Err(()),
            }
        }
        Ok(())
    })
    .await;
    if !matches!(read_head, Ok(Ok(()))) {
        return;
    }
    let target = match parse_connect_target(&head) {
        Some(t) if admits(&hosts, t) => t.to_string(),
        _ => {
            let line = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string();
            tracing::warn!("{app}: the egress proxy refused {line:?}: its manifest names only {}", hosts.join(", "));
            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return;
        }
    };
    let to = if target.contains(':') { target.to_ascii_lowercase() } else { format!("{}:443", target.to_ascii_lowercase()) };
    let mut up = match tokio::time::timeout(CONNECT_WAIT_SECS, dial(&to, &resolve)).await {
        Ok(Ok(u)) => u,
        failed => {
            if let Ok(Err(e)) = failed {
                tracing::warn!("{app}: the egress proxy could not reach {to}: {e:#}");
            }
            let _ = s.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return;
        }
    };
    if s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
    }
}

/// Connects to a manifest host (`host:port`): at the address configured for
/// it (`resolve`, an operator's pinned or internal address, or a test's
/// stand-in), or else at an address DNS gives once, refused when it is
/// private, loopback, link-local or unique-local (`egress_client::public_addrs`), so a
/// provider's name pointed inside the server's network reaches nothing
/// there, and the connection goes to the address that was checked.
async fn dial(to: &str, resolve: &std::collections::BTreeMap<String, String>) -> Result<TcpStream> {
    if let Some(addr) = resolve.get(to) {
        return Ok(TcpStream::connect(addr.as_str()).await?);
    }
    let (host, port) = to.rsplit_once(':').ok_or_else(|| anyhow!("{to} names no port"))?;
    let port: u16 = port.parse().map_err(|_| anyhow!("{to} names no port"))?;
    let addrs = crate::egress_client::public_addrs(host, port).await?;
    Ok(TcpStream::connect(&addrs[..]).await?)
}

#[path = "brokered_observe.rs"]
mod observe;

#[cfg(test)]
#[path = "brokered_tests.rs"]
mod tests;

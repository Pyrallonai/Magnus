//! One connection from a computer: HTTP/1.1, plain or inside a CONNECT whose
//! TLS the proxy ends itself. Keep-alive requests inside a CONNECT tunnel are
//! each decided, recorded, and sent on a fresh upstream connection pinned to
//! the validated address that answered.

use super::audit::Row;
use super::framing::{
    copy_chunked_request, header_has_token, header_value, is_websocket_upgrade, read_chunk_part, read_final_response_head, response_body_mode, rewrite_response_head, status_code,
    validate_request_body, BodyMode, ChunkState, RequestBody, COPY_BUFFER_BYTES, MAX_HEAD_BYTES,
};
use super::{connect_upstream, download, policy, surrogate, Proxy, CONNECT_WAIT_SECS};
use anyhow::{bail, Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const HEAD_WAIT_SECS: Duration = Duration::from_secs(30);
const UPSTREAM_WAIT_SECS: Duration = Duration::from_secs(300);
const MAX_PAGE_BYTES: usize = 2 << 20;
const MAX_PAGE_ASSETS_PER_PAGE: usize = 64;
const MAX_TRACKED_PAGES: usize = 1024;
const HOP_BY_HOP: [&str; 8] = ["connection", "proxy-connection", "proxy-authorization", "keep-alive", "te", "trailer", "transfer-encoding", "upgrade"];

pub(super) struct Head {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

async fn read_head(from: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Head>> {
    let mut raw = Vec::new();
    let read = async {
        loop {
            let before = raw.len();
            if from.read_until(b'\n', &mut raw).await? == 0 {
                return Ok::<bool, anyhow::Error>(!raw.is_empty());
            }
            anyhow::ensure!(raw.len() <= MAX_HEAD_BYTES, "a request head is too long");
            if raw[before..] == *b"\r\n" || raw[before..] == *b"\n" {
                return Ok(true);
            }
        }
    };
    if !tokio::time::timeout(HEAD_WAIT_SECS, read).await.context("a request head took too long")?? {
        return Ok(None);
    }
    let text = String::from_utf8(raw).context("a request head is not text")?;
    let mut lines = text.split("\r\n").flat_map(|l| l.split('\n'));
    let request_line = lines.next().unwrap_or_default();
    anyhow::ensure!(!request_line.contains('\r'), "a bare CR in a request head");
    let mut first = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (first.next(), first.next(), first.next(), first.next()) else { bail!("not an HTTP request") };
    anyhow::ensure!(!method.is_empty() && method.bytes().all(is_tchar), "a bad HTTP method");
    anyhow::ensure!(!target.is_empty() && target.bytes().all(|b| (0x21..=0x7e).contains(&b)), "a bad HTTP target");
    anyhow::ensure!(matches!(version, "HTTP/1.1" | "HTTP/1.0"), "an unsupported HTTP version");
    let mut headers = Vec::new();
    for line in lines {
        anyhow::ensure!(!line.contains('\r'), "a bare CR in a request head");
        if line.is_empty() {
            continue;
        }
        let Some((n, v)) = line.split_once(':') else { bail!("a malformed HTTP header") };
        anyhow::ensure!(!n.is_empty() && n.bytes().all(is_tchar), "a bad HTTP header name");
        let val = v.trim();
        anyhow::ensure!(!val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f), "a control character in an HTTP header");
        headers.push((n.to_string(), val.to_string()));
    }
    Ok(Some(Head { method: method.to_string(), target: target.to_string(), headers }))
}

fn host_header(host: &str, port: u16, tls: bool) -> String {
    let formatted = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    if (tls && port == 443) || (!tls && port == 80) {
        formatted
    } else {
        format!("{formatted}:{port}")
    }
}

async fn respond(to: &mut (impl AsyncWrite + Unpin), status: &str, extra: &str, body: &str) -> Result<()> {
    to.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}", body.len()).as_bytes()).await?;
    to.flush().await?;
    Ok(())
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = raw.parse().ok()?;
    (port >= 1).then_some(port)
}

fn host_and_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if default_port == 0 {
        return None;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let (host, rest) = after_open.split_once(']')?;
        host.parse::<std::net::Ipv6Addr>().ok()?;
        let port = if rest.is_empty() { default_port } else { parse_port(rest.strip_prefix(':')?)? };
        return Some((host.to_string(), port));
    }
    if authority.contains(['[', ']']) {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            if h.contains(':') {
                return None;
            }
            (h, parse_port(p)?)
        }
        None => (authority, default_port),
    };
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
        return None;
    }
    Some((host.to_string(), port))
}

pub(super) async fn serve_connection(proxy: Arc<Proxy>, computer: String, conn: UnixStream) -> Result<()> {
    let mut stream = BufReader::new(conn);
    let Some(first) = read_head(&mut stream).await? else { return Ok(()) };
    if first.method == "CONNECT" {
        let Some((host, port)) = host_and_port(&first.target, 443) else {
            return respond(&mut stream, "400 Bad Request", "", "a bad CONNECT target\n").await;
        };
        stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
        stream.flush().await?;
        // The CA is unavailable while the vault is sealed: nothing leaves then.
        let tls = proxy.leaves.server_config_async(proxy.kernel.vault.clone(), computer.clone(), host.clone()).await?;
        let accepted = tokio::time::timeout(HEAD_WAIT_SECS, tokio_rustls::TlsAcceptor::from(tls).accept(stream)).await.context("a TLS handshake took too long")??;
        let mut inner = BufReader::new(accepted);
        loop {
            let Some(head) = read_head(&mut inner).await? else { return Ok(()) };
            let keep_alive = request(&proxy, &computer, &mut inner, head, &host, port, true).await?;
            if !keep_alive {
                return Ok(());
            }
        }
    }
    let Ok(url) = url::Url::parse(&first.target) else {
        return respond(&mut stream, "400 Bad Request", "", "a forward proxy takes an absolute URL\n").await;
    };
    let (Some(host), "http") = (url.host_str().map(|h| h.trim_matches(['[', ']']).to_string()), url.scheme()) else {
        return respond(&mut stream, "400 Bad Request", "", "only http here; https goes through CONNECT\n").await;
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let _ = request(&proxy, &computer, &mut stream, Head { target: url[url::Position::BeforePath..].to_string(), ..first }, &host, port, false).await?;
    Ok(())
}

fn audited_path(k: &crate::kernel::Kernel, computer: &str, target: &str) -> String {
    let identity = k.read(|s| s.computers.get(computer).is_some_and(|c| matches!(c.role, crate::computer::Role::Identity { .. })));
    if identity {
        target.split('?').next().unwrap_or_default().to_string()
    } else {
        target.to_string()
    }
}

/// Handles one request inside a plain or `CONNECT` stream; returns whether the
/// client tunnel should stay open for another HTTP/1.1 keep-alive request.
async fn request<S: AsyncRead + AsyncWrite + Unpin>(proxy: &Arc<Proxy>, computer: &str, stream: &mut BufReader<S>, head: Head, host: &str, port: u16, tls: bool) -> Result<bool> {
    let audited = audited_path(&proxy.kernel, computer, &head.target);
    let row = |phase, address, detail| Row { computer, phase, host, port, method: &head.method, path: &audited, address, detail };
    let decided = proxy.kernel.read(|s| match s.computers.get(computer) {
        Some(c) => {
            let learned = proxy.learned.lock().unwrap_or_else(|e| e.into_inner());
            let registries = proxy.kernel.cfg.computer.as_ref().map(|c| c.registries.clone()).unwrap_or_default();
            let live = |task: &str| s.tasks.get(task).and_then(|t| s.runs.get(&t.run_id)).is_some_and(|r| !r.status.terminal());
            policy::classify(&registries, c, &learned, &live, host, port, &head.method).map(String::from)
        }
        None => Err("the computer is unknown".to_string()),
    });
    let why = match decided {
        Ok(why) => why,
        Err(reason) => {
            refuse(proxy, stream.get_mut(), row("refused", None, &reason), &reason).await?;
            return Ok(false);
        }
    };
    let (head, scrubber) = match surrogate::swapped(&proxy.kernel, computer, head, host).await {
        Ok(h) => h,
        Err((head, reason)) => {
            let row = Row { computer, phase: "refused", host, port, method: &head.method, path: &audited, address: None, detail: &reason };
            refuse(proxy, stream.get_mut(), row, &reason).await?;
            return Ok(false);
        }
    };
    let row = |phase, address, detail| Row { computer, phase, host, port, method: &head.method, path: &audited, address, detail };
    let addresses = match proxy.resolve(host, port).await {
        Ok(a) => a,
        Err(reason) => {
            refuse(proxy, stream.get_mut(), row("refused", None, &reason), &reason).await?;
            return Ok(false);
        }
    };
    let first_shown = addresses[0].to_string();
    // No row, no packet.
    if let Err(e) = proxy.audit.write(row("intent", Some(&first_shown), &why)).await {
        tracing::error!("egress of computer {computer} not sent, its record failed: {e:#}");
        respond(stream.get_mut(), "502 Bad Gateway", "", "the request could not be recorded, so it was not sent\n").await?;
        return Ok(false);
    }
    let client_keep_alive = tls && !header_has_token(&head.headers, "connection", "close");
    let mut head_sent = false;
    let result = forward(proxy, computer, stream, &head, Upstream { host, port, addresses: &addresses, tls }, scrubber, client_keep_alive, &mut head_sent).await;
    let (keep_alive, connected_addr, detail) = match &result {
        Ok(out) => (out.keep_alive, out.address.to_string(), out.status.clone()),
        Err(e) => (false, first_shown, format!("{e:#}")),
    };
    let (p_bg, comp_bg, host_bg, method_bg, path_bg) = (Arc::clone(proxy), computer.to_string(), host.to_string(), head.method.clone(), audited);
    tokio::spawn(async move {
        let r = Row { computer: &comp_bg, phase: "result", host: &host_bg, port, method: &method_bg, path: &path_bg, address: Some(&connected_addr), detail: &detail };
        if let Err(e) = p_bg.audit.write(r).await {
            tracing::warn!("computer {comp_bg}'s egress result was not recorded: {e:#}");
        }
    });
    if result.is_err() && !head_sent {
        respond(stream.get_mut(), "502 Bad Gateway", "", "the destination could not be reached\n").await?;
        return Ok(false);
    }
    Ok(keep_alive)
}

/// A refusal is sent at once, and carries the id of its row.
async fn refuse(proxy: &Proxy, to: &mut (impl AsyncWrite + Unpin), row: Row<'_>, reason: &str) -> Result<()> {
    match proxy.audit.write(row).await {
        Ok(id) => respond(to, "403 Forbidden", &format!("X-Magnus-Refused: {id}\r\n"), &format!("{reason}\n")).await,
        Err(e) => {
            tracing::error!("a refused egress could not be recorded: {e:#}");
            respond(to, "403 Forbidden", "", &format!("{reason}\n")).await
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

struct Upstream<'a> {
    host: &'a str,
    port: u16,
    addresses: &'a [SocketAddr],
    tls: bool,
}

struct ForwardOut {
    status: String,
    address: SocketAddr,
    keep_alive: bool,
}

fn record_learned_html(proxy: &Proxy, page: &str, full_url: &str, decoded: &[u8]) {
    let base = url::Url::parse(full_url).ok();
    let (hosts, assets) = policy::html_resources(&String::from_utf8_lossy(decoded), base.as_ref());
    prune_if_needed(proxy, page);
    let mut learned = proxy.learned.lock().unwrap_or_else(|e| e.into_inner());
    if can_track_page(&learned, page, MAX_TRACKED_PAGES) {
        let entry = learned.entry(page.to_string()).or_default();
        for h in hosts {
            if entry.len() >= policy::MAX_LEARNED_HOSTS_PER_PAGE {
                break;
            }
            entry.insert(h);
        }
    }
    drop(learned);
    let mut page_assets = proxy.page_assets.lock().unwrap_or_else(|e| e.into_inner());
    if can_track_page(&page_assets, page, MAX_TRACKED_PAGES) {
        let entry = page_assets.entry(page.to_string()).or_default();
        for url in assets {
            if entry.len() >= MAX_PAGE_ASSETS_PER_PAGE {
                break;
            }
            entry.insert(url);
        }
    }
}

fn record_learned_asset(proxy: &Proxy, pid: &str, decoded: &[u8]) {
    prune_if_needed(proxy, pid);
    let mut learned = proxy.learned.lock().unwrap_or_else(|e| e.into_inner());
    if can_track_page(&learned, pid, MAX_TRACKED_PAGES) {
        let entry = learned.entry(pid.to_string()).or_default();
        let remaining = policy::MAX_LEARNED_HOSTS_PER_PAGE.saturating_sub(entry.len());
        if remaining > 0 {
            entry.extend(policy::hosts_from_asset_body(&String::from_utf8_lossy(decoded), remaining));
        }
    }
}

/// Sends one request and streams back the answer with deterministic HTTP/1.1 framing.
#[allow(clippy::too_many_arguments)]
async fn forward<S: AsyncRead + AsyncWrite + Unpin>(
    proxy: &Proxy,
    computer: &str,
    stream: &mut BufReader<S>,
    head: &Head,
    to: Upstream<'_>,
    mut scrubber: surrogate::Scrubber,
    client_keep_alive: bool,
    head_sent: &mut bool,
) -> Result<ForwardOut> {
    let Upstream { host, port, addresses, tls } = to;
    let body_framing = validate_request_body(&head.headers)?;
    let ws_upgrade = is_websocket_upgrade(&head.headers) && !scrubber.active();
    let (tcp, address) = connect_upstream(addresses, CONNECT_WAIT_SECS).await?;
    let mut upstream: Box<dyn Stream> = if tls {
        let name = rustls::pki_types::ServerName::try_from(host.to_string()).context("a bad host name")?;
        Box::new(
            tokio::time::timeout(HEAD_WAIT_SECS, tokio_rustls::TlsConnector::from(proxy.client_tls.clone()).connect(name, tcp))
                .await
                .context("the destination's TLS took too long")?
                .context("the destination's TLS")?,
        )
    } else {
        Box::new(tcp)
    };
    let page = proxy.kernel.read(|s| s.computers.get(computer).and_then(|c| c.pages.iter().find(|p| policy::host_matches_page(&p.host, host)).map(|p| p.id.clone())));
    let full_url = {
        let scheme = if tls { "https" } else { "http" };
        if head.target.starts_with("http://") || head.target.starts_with("https://") {
            head.target.clone()
        } else {
            format!("{scheme}://{host}{}", head.target)
        }
    };
    let asset_page = if page.is_none() {
        let open_ids: Vec<String> = proxy.kernel.read(|s| s.computers.get(computer).map(|c| c.pages.iter().map(|p| p.id.clone()).collect()).unwrap_or_default());
        let assets = proxy.page_assets.lock().unwrap_or_else(|e| e.into_inner());
        open_ids.into_iter().find(|pid| assets.get(pid).is_some_and(|urls| urls.contains(&full_url)))
    } else {
        None
    };
    let host_value = host_header(host, port, tls);
    let conn_hdr = if ws_upgrade { "Upgrade" } else { "close" };
    let mut out = format!("{} {} HTTP/1.1\r\nHost: {host_value}\r\nConnection: {conn_hdr}\r\n", head.method, head.target);
    if ws_upgrade {
        out.push_str("Upgrade: websocket\r\n");
    }
    for (name, value) in &head.headers {
        let lower = name.to_ascii_lowercase();
        if lower == "host"
            || lower == "content-length"
            || HOP_BY_HOP.contains(&lower.as_str())
            || ((page.is_some() || asset_page.is_some() || scrubber.active()) && lower == "accept-encoding")
        {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    match body_framing {
        RequestBody::Fixed(length) if head.header("content-length").is_some() => out.push_str(&format!("Content-Length: {length}\r\n")),
        RequestBody::Chunked => out.push_str("Transfer-Encoding: chunked\r\n"),
        RequestBody::Fixed(_) => {}
    }
    out.push_str("\r\n");
    upstream.write_all(out.as_bytes()).await?;
    match body_framing {
        RequestBody::Fixed(length) if length > 0 => {
            let mut body = (&mut *stream).take(length);
            tokio::time::timeout(UPSTREAM_WAIT_SECS, tokio::io::copy(&mut body, &mut upstream)).await.context("sending the request body took too long")??;
        }
        RequestBody::Chunked => copy_chunked_request(stream, &mut upstream, UPSTREAM_WAIT_SECS).await?,
        RequestBody::Fixed(_) => {}
    }
    upstream.flush().await?;

    let mut from_upstream = BufReader::new(upstream);
    let response_head = read_final_response_head(&mut from_upstream, HEAD_WAIT_SECS, ws_upgrade).await?;
    let text = String::from_utf8_lossy(&response_head).into_owned();
    let status = text.lines().next().unwrap_or_default().to_string();
    let code = status_code(&text);

    if ws_upgrade && code == "101" {
        *head_sent = true;
        stream.get_mut().write_all(&response_head).await?;
        stream.get_mut().flush().await?;
        let _ = tokio::io::copy_bidirectional(stream, &mut from_upstream).await;
        return Ok(ForwardOut { status, address, keep_alive: false });
    }

    let ctype_line = text.lines().find(|l| l.to_ascii_lowercase().starts_with("content-type:")).map(|l| l.to_ascii_lowercase()).unwrap_or_default();
    let is_html = ctype_line.contains("html");
    let is_script_or_css = ctype_line.contains("javascript") || ctype_line.contains("ecmascript") || ctype_line.contains("text/css");
    let body_mode = response_body_mode(&head.method, code, &text);
    let mut keep_alive = client_keep_alive && body_mode != BodyMode::UntilEof && !scrubber.active();
    let conn_reply = if keep_alive { "keep-alive" } else { "close" };
    // Putting a surrogate back changes length and chunk boundaries; Connection: close ends it.
    let keep = |l: &&str| {
        let lower = l.to_ascii_lowercase();
        !lower.starts_with("connection:") && !(scrubber.active() && (lower.starts_with("content-length:") || lower.starts_with("transfer-encoding:")))
    };
    let without_connection: String = scrubber.text(&text.split_inclusive('\n').filter(keep).collect::<String>());
    let rewritten_head = rewrite_response_head(&without_connection, conn_reply);

    if matches!(code, "301" | "302" | "303" | "307" | "308") {
        if let Some(location) = header_value(&text, "location") {
            download::redirected(computer, &full_url, &location);
        }
    }
    let chunked = matches!(body_mode, BodyMode::Chunked);
    let mut download = (head.method == "GET" && code == "200").then(|| download::BodyHash::new(chunked));
    // Buffer HTML for an open page before flushing so Chromium's preload scanner
    // does not race ahead of subresource host learning and trigger 403s.
    let buffer_html_first = is_html && page.is_some() && !scrubber.active();
    if !buffer_html_first {
        *head_sent = true;
        stream.get_mut().write_all(rewritten_head.as_bytes()).await?;
    }
    let mut seen = Vec::new();
    let mut flushed_html = false;
    let mut pending_out = Vec::new();
    match body_mode {
        BodyMode::None => {}
        BodyMode::Fixed(length) => {
            let mut left = length;
            let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
            while left > 0 {
                let want = (left as usize).min(buffer.len());
                let n = tokio::time::timeout(UPSTREAM_WAIT_SECS, from_upstream.read(&mut buffer[..want])).await.context("the destination stopped answering")??;
                if n == 0 {
                    break;
                }
                left -= n as u64;
                if let Some(hash) = &mut download {
                    hash.push(&buffer[..n]);
                }
                if ((is_html && page.is_some()) || (is_script_or_css && asset_page.is_some())) && seen.len() < MAX_PAGE_BYTES {
                    seen.extend_from_slice(&buffer[..n]);
                }
                if buffer_html_first && !flushed_html {
                    pending_out.extend_from_slice(&buffer[..n]);
                    if seen.len() >= MAX_PAGE_BYTES {
                        if let Some(pid) = page.as_deref() {
                            record_learned_html(proxy, pid, &full_url, &seen);
                        }
                        *head_sent = true;
                        stream.get_mut().write_all(rewritten_head.as_bytes()).await?;
                        stream.get_mut().write_all(&pending_out).await?;
                        pending_out.clear();
                        flushed_html = true;
                    }
                } else {
                    let clean = scrubber.push(&buffer[..n]);
                    stream.get_mut().write_all(&clean).await?;
                }
            }
            if left > 0 {
                keep_alive = false;
            }
        }
        BodyMode::Chunked => {
            let mut state = ChunkState::default();
            let mut part = Vec::new();
            while let Some(is_payload) = read_chunk_part(&mut from_upstream, &mut state, UPSTREAM_WAIT_SECS, &mut part).await? {
                if let Some(hash) = &mut download {
                    hash.push(&part);
                }
                if is_payload && ((is_html && page.is_some()) || (is_script_or_css && asset_page.is_some())) && seen.len() < MAX_PAGE_BYTES {
                    seen.extend_from_slice(&part);
                }
                if scrubber.active() {
                    if is_payload {
                        let clean = scrubber.push(&part);
                        stream.get_mut().write_all(&clean).await?;
                    }
                } else if buffer_html_first && !flushed_html {
                    pending_out.extend_from_slice(&part);
                    if seen.len() >= MAX_PAGE_BYTES {
                        if let Some(pid) = page.as_deref() {
                            record_learned_html(proxy, pid, &full_url, &seen);
                        }
                        *head_sent = true;
                        stream.get_mut().write_all(rewritten_head.as_bytes()).await?;
                        stream.get_mut().write_all(&pending_out).await?;
                        pending_out.clear();
                        flushed_html = true;
                    }
                } else {
                    stream.get_mut().write_all(&part).await?;
                }
            }
        }
        BodyMode::UntilEof => {
            let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
            loop {
                let n = tokio::time::timeout(UPSTREAM_WAIT_SECS, from_upstream.read(&mut buffer)).await.context("the destination stopped answering")??;
                if n == 0 {
                    break;
                }
                if let Some(hash) = &mut download {
                    hash.push(&buffer[..n]);
                }
                if ((is_html && page.is_some()) || (is_script_or_css && asset_page.is_some())) && seen.len() < MAX_PAGE_BYTES {
                    seen.extend_from_slice(&buffer[..n]);
                }
                if buffer_html_first && !flushed_html {
                    pending_out.extend_from_slice(&buffer[..n]);
                    if seen.len() >= MAX_PAGE_BYTES {
                        if let Some(pid) = page.as_deref() {
                            record_learned_html(proxy, pid, &full_url, &seen);
                        }
                        *head_sent = true;
                        stream.get_mut().write_all(rewritten_head.as_bytes()).await?;
                        stream.get_mut().write_all(&pending_out).await?;
                        pending_out.clear();
                        flushed_html = true;
                    }
                } else {
                    let clean = scrubber.push(&buffer[..n]);
                    stream.get_mut().write_all(&clean).await?;
                }
            }
        }
    }
    if buffer_html_first && !flushed_html && !seen.is_empty() {
        if let Some(pid) = page.as_deref() {
            record_learned_html(proxy, pid, &full_url, &seen);
        }
        flushed_html = true;
    }
    if !*head_sent {
        *head_sent = true;
        stream.get_mut().write_all(rewritten_head.as_bytes()).await?;
    }
    if !pending_out.is_empty() {
        stream.get_mut().write_all(&pending_out).await?;
    }
    let rest = scrubber.finish();
    if !rest.is_empty() {
        stream.get_mut().write_all(&rest).await?;
    }
    stream.get_mut().flush().await?;
    if let Some(sha256) = download.and_then(download::BodyHash::finish) {
        let mut hosts = vec![host.to_string()];
        hosts.extend(download::origins(computer, &full_url));
        if let Err(e) = super::Carried::at(&proxy.kernel.cfg.server.state_dir).saw(computer, &hosts, &sha256) {
            tracing::warn!("computer {computer}: a download was not recorded, so it cannot be installed: {e:#}");
        }
    }
    if let Some(pid) = page.as_deref() {
        if is_html && !flushed_html && !seen.is_empty() {
            record_learned_html(proxy, pid, &full_url, &seen);
        }
    } else if let Some(pid) = asset_page.as_deref() {
        if is_script_or_css && !seen.is_empty() {
            record_learned_asset(proxy, pid, &seen);
        }
    }
    Ok(ForwardOut { status, address, keep_alive })
}

fn can_track_page<V>(map: &std::collections::HashMap<String, V>, page: &str, max_pages: usize) -> bool {
    map.contains_key(page) || map.len() < max_pages
}

fn prune_closed_pages(learned: &mut policy::Learned, page_assets: &mut policy::PageAssets, open_pages: &std::collections::HashSet<String>) {
    learned.retain(|pid, _| open_pages.contains(pid));
    page_assets.retain(|pid, _| open_pages.contains(pid));
}

fn prune_if_needed(proxy: &Proxy, page: &str) {
    let need_prune = {
        let learned = proxy.learned.lock().unwrap_or_else(|e| e.into_inner());
        let page_assets = proxy.page_assets.lock().unwrap_or_else(|e| e.into_inner());
        !learned.contains_key(page) || learned.len() >= MAX_TRACKED_PAGES || page_assets.len() >= MAX_TRACKED_PAGES
    };
    if !need_prune {
        return;
    }
    // Always acquire kernel.read OUTSIDE learned/page_assets locks (`request` locks kernel before learned).
    let open_pages: std::collections::HashSet<String> = proxy.kernel.read(|s| s.computers.all().flat_map(|c| c.pages.iter().map(|p| p.id.clone())).collect());
    let mut learned = proxy.learned.lock().unwrap_or_else(|e| e.into_inner());
    let mut page_assets = proxy.page_assets.lock().unwrap_or_else(|e| e.into_inner());
    prune_closed_pages(&mut learned, &mut page_assets, &open_pages);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_head_parses_and_a_bad_one_does_not() {
        let mut ok = BufReader::new(&b"GET http://a.test/x HTTP/1.1\r\nHost: a.test\r\nX-Y: z\r\n\r\nrest"[..]);
        let head = read_head(&mut ok).await.unwrap().unwrap();
        assert_eq!((head.method.as_str(), head.target.as_str(), head.header("x-y")), ("GET", "http://a.test/x", Some("z")));
        let mut bad = BufReader::new(&b"nonsense\r\n\r\n"[..]);
        assert!(read_head(&mut bad).await.is_err());
    }

    #[tokio::test]
    async fn bare_cr_in_request_head_is_rejected() {
        let mut bad_line = BufReader::new(&b"GET /a\rb HTTP/1.1\r\nHost: a.test\r\n\r\n"[..]);
        assert!(read_head(&mut bad_line).await.is_err());
        let mut bad_header = BufReader::new(&b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: one\rtwo\r\n\r\n"[..]);
        assert!(read_head(&mut bad_header).await.is_err());
    }

    #[test]
    fn duplicate_content_length_and_transfer_encoding_are_checked() {
        let dup = vec![("Content-Length".into(), "4".into()), ("content-length".into(), "8".into())];
        assert!(validate_request_body(&dup).is_err());

        let te = vec![("Transfer-Encoding".into(), "gzip".into())];
        assert!(validate_request_body(&te).is_err());

        let chunked = vec![("Transfer-Encoding".into(), "chunked".into())];
        assert_eq!(validate_request_body(&chunked).unwrap(), RequestBody::Chunked);

        let ok = vec![("Content-Length".into(), "12".into())];
        assert_eq!(validate_request_body(&ok).unwrap(), RequestBody::Fixed(12));
    }

    #[test]
    fn a_content_length_is_digits_only() {
        for bad in ["+12", "-0", "", " 12", "1_2", "١٢"] {
            let h = vec![("Content-Length".into(), bad.into())];
            assert!(validate_request_body(&h).is_err(), "{bad:?} was taken as a length");
        }
    }

    #[tokio::test]
    async fn a_response_head_ends_at_a_bare_blank_line_too() {
        for (raw, head) in [
            (&b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nbody"[..], &b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n"[..]),
            (&b"HTTP/1.1 200 OK\nContent-Type: text/plain\n\nbody"[..], &b"HTTP/1.1 200 OK\nContent-Type: text/plain\n\n"[..]),
        ] {
            let mut from = BufReader::new(raw);
            assert_eq!(super::super::framing::read_response_head(&mut from).await.unwrap(), head);
            let mut rest = String::new();
            from.read_to_string(&mut rest).await.unwrap();
            assert_eq!(rest, "body", "the head took the body");
        }
    }

    #[test]
    fn rewrite_response_head_handles_crlf_lf_and_utf8() {
        assert_eq!(
            rewrite_response_head("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n", "close"),
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(
            rewrite_response_head("HTTP/1.1 200 OK\nContent-Type: text/plain\n\n", "keep-alive"),
            "HTTP/1.1 200 OK\nContent-Type: text/plain\r\nConnection: keep-alive\r\n\r\n"
        );
        assert_eq!(rewrite_response_head("HTTP/1.1 200 OK\r\nX-Note: caf\u{00e9}", "close"), "HTTP/1.1 200 OK\r\nX-Note: caf\u{00e9}\r\nConnection: close\r\n\r\n");
    }

    #[test]
    fn host_header_keeps_non_default_ports() {
        assert_eq!(host_header("a.test", 80, false), "a.test");
        assert_eq!(host_header("a.test", 443, true), "a.test");
        assert_eq!(host_header("a.test", 8080, false), "a.test:8080");
        assert_eq!(host_header("a.test", 8443, true), "a.test:8443");
        assert_eq!(host_header("::1", 8080, false), "[::1]:8080");
        assert_eq!(host_header("::1", 443, true), "[::1]");
    }

    #[test]
    fn a_target_gives_its_host_and_port() {
        assert_eq!(host_and_port("a.test:8443", 443), Some(("a.test".to_string(), 8443)));
        assert_eq!(host_and_port("a.test", 443), Some(("a.test".to_string(), 443)));
        assert_eq!(host_and_port("[::1]:8080", 443), Some(("::1".to_string(), 8080)));
    }

    #[tokio::test]
    async fn read_head_rejects_smuggled_lines_and_bad_headers() {
        for bad in [
            &b"GET / HTTP/1.1 extra\r\nHost: a.test\r\n\r\n"[..],
            &b"GET / HTTP/2.0\r\nHost: a.test\r\n\r\n"[..],
            &b"BAD\x00METHOD / HTTP/1.1\r\nHost: a.test\r\n\r\n"[..],
            &b"GET /\x7fbad HTTP/1.1\r\nHost: a.test\r\n\r\n"[..],
            &b"GET / HTTP/1.1\r\nHost : a.test\r\n\r\n"[..],
            &b"GET / HTTP/1.1\r\nHost: a.test\r\nno-colon-here\r\n\r\n"[..],
            &b"GET / HTTP/1.1\r\nHost: a.test\r\nX-Ctrl: ok\x00bad\r\n\r\n"[..],
        ] {
            let mut reader = BufReader::new(bad);
            assert!(read_head(&mut reader).await.is_err(), "expected error for {:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn host_and_port_handles_ipv6_and_rejects_invalid_authorities() {
        assert_eq!(host_and_port("[::1]", 443), Some(("::1".to_string(), 443)));
        assert_eq!(host_and_port("[::1]:8080", 443), Some(("::1".to_string(), 8080)));
        for bad in ["", ":443", "a.test:0", "a.test:+443", "2001:db8::1", "[::1]:0", "[]", "a.test/evil:443", "a.test\r\n:443", "user@a.test:443", "[not-ip]:443"] {
            assert_eq!(host_and_port(bad, 443), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn prune_closed_pages_drops_stale_entries_and_respects_page_cap() {
        let mut learned = policy::Learned::new();
        let mut assets = policy::PageAssets::new();
        learned.insert("open".into(), ["cdn.test".into()].into());
        learned.insert("closed".into(), ["old.test".into()].into());
        assets.insert("open".into(), ["https://cdn.test/a.js".into()].into());
        assets.insert("closed".into(), ["https://old.test/b.js".into()].into());

        let open: std::collections::HashSet<String> = ["open".to_string()].into_iter().collect();
        prune_closed_pages(&mut learned, &mut assets, &open);
        assert!(learned.contains_key("open") && !learned.contains_key("closed"));
        assert!(assets.contains_key("open") && !assets.contains_key("closed"));
        assert!(can_track_page(&learned, "open", 1));
        assert!(!can_track_page(&learned, "new_page", 1));
    }
}

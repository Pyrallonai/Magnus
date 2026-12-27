// Browser sidecar for the Magnus kernel. It runs on the host, outside the code
// sandbox, and is reached only through the kernel's boundary. Chromium itself
// runs in the jail that jail.sh sets up.
// Protocol: one JSON request per connection on --socket, one JSON reply.
// Requests: { op, run, ... }. Each run gets its own isolated browser context.
'use strict';
const net = require('net');
const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright-core');
process.env.PLAYWRIGHT_CHROMIUM_USE_HEADLESS_NEW = '1';
const { policy } = require('./destinations');

const arg = n => { const i = process.argv.indexOf(n); return i > 0 ? process.argv[i + 1] : undefined; };
// A port on the jail's own loopback, where nothing else listens.
const JAIL_PROXY_PORT = 3128;
const MAX_REQ_BYTES = 32 * 1024 * 1024;

let browser; // a promise of the launched browser, while one is open
const runs = new Map(); // run -> { context, page, filled }
// Counts close_all: a context made for a request that was already under way
// when the browser closed is closed too, not kept.
let epoch = 0;
const MAX_TEXT = 40000;
// The widths a page may be drawn at, and the window's height, in pixels.
const RENDER_MIN_WIDTH = 320, RENDER_MAX_WIDTH = 2560, RENDER_HEIGHT = 860;
const DEFAULT_SCROLL_PX = 600, MAX_SCROLL_PX = 5000;
const MAX_ERROR_LINES = 3, MAX_ERROR_CHARS = 500;
const DEFAULT_USER_AGENT = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36';
const STEALTH_ARGS = ['--disable-blink-features=AutomationControlled'];
const STEALTH_INIT_SCRIPT = () => {
  Object.defineProperty(navigator, 'webdriver', { get: () => undefined });
};
// A click on a busy build box used the whole 10s and failed
// (browser_navigates_clicks_types_and_screenshots, runs 41930362272,
// 41902288030, 41929170386) while the same test passed when that box ran
// one suite. Navigation already waits 45s.
const ACTION_MS = 45000;
// A printed page's margins: an A4 document's usual.
const PDF_MARGIN = { top: '18mm', bottom: '18mm', left: '16mm', right: '16mm' };

let socket;
let executablePath;
let bwrap;
let vmProfile;
let vmProxy;
let destinations = null;
let egress = null;
let work;
let proxySocket;

// This browser reads websites. Host files, browser settings and executable
// URLs are not websites, even when Chromium knows how to open them.
function website(raw) {
  const url = new URL(raw);
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new Error('The browser can only open http and https websites.');
  }
}

function visiblePage(p) {
  if (p.url() !== 'about:blank') website(p.url());
}

// What a secure form or the vault filled for one run: a page may repeat it,
// in its URL or its text, and that run's snapshot then must not. Scoped per
// run so concurrent or sequential runs on a shared server never observe or
// perturb each other's filled values.
function hide(filled, text) {
  return [...filled].reduce((t, v) => (v ? t.split(v).join('(hidden)') : t), text);
}

function formatError(e) {
  return String((e && e.message) || e).split('\n').slice(0, MAX_ERROR_LINES).join('\n').slice(0, MAX_ERROR_CHARS);
}

function parseTarget(target) {
  const m = /^f(\d+)_(e\d+)$/.exec(target);
  if (m) return { frameIndex: Number(m[1]), ref: target };
  if (/^e\d+$/.test(target)) return { frameIndex: 0, ref: target };
  return null;
}

const MAX_NETWORK_ENTRIES = 50;
const MAX_NETWORK_BODY_BYTES = 16 * 1024;
const MAX_DOWNLOAD_BYTES = 25 * 1024 * 1024;
const WORKSPACE_ROOT = '/workspace';
const DOWNLOAD_DIR = '/workspace/downloads';

function attachObservers(entry, page) {
  if (!page || page.__magnusObserved) return;
  page.__magnusObserved = true;
  page.on('response', async res => {
    try {
      const url = res.url();
      if (!url.startsWith('http://') && !url.startsWith('https://')) return;
      const ct = (res.headers()['content-type'] || '').toLowerCase();
      const status = res.status();
      const method = res.request().method();
      let preview = '';
      if (ct.includes('json') || ct.includes('csv') || ct.includes('text/plain') || ct.includes('xml')) {
        const buf = await res.body().catch(() => null);
        if (buf && buf.length > 0) {
          preview = hide(entry.filled, buf.subarray(0, MAX_NETWORK_BODY_BYTES).toString('utf8'));
        }
      }
      entry.network.push({ url: hide(entry.filled, url), method, status, content_type: ct.slice(0, 80), preview });
      if (entry.network.length > MAX_NETWORK_ENTRIES) entry.network.shift();
    } catch {}
  });
  if (vmProfile) {
    page.on('download', async dl => {
      try {
        fs.mkdirSync(DOWNLOAD_DIR, { recursive: true });
        const rawName = path.basename(dl.suggestedFilename() || 'download.bin').replace(/[^A-Za-z0-9._-]/g, '_').slice(0, 120) || 'download.bin';
        const dest = path.join(DOWNLOAD_DIR, `${Date.now()}-${rawName}`);
        await dl.saveAs(dest);
        const st = fs.statSync(dest);
        if (st.size > MAX_DOWNLOAD_BYTES) {
          fs.unlinkSync(dest);
          entry.downloads.push({ name: rawName, error: `download exceeded ${MAX_DOWNLOAD_BYTES} bytes` });
        } else {
          entry.downloads.push({ name: rawName, path: dest, bytes: st.size, url: hide(entry.filled, dl.url()) });
        }
        if (entry.downloads.length > MAX_NETWORK_ENTRIES) entry.downloads.shift();
      } catch {}
    });
  }
}

function trackPages(entry) {
  attachObservers(entry, entry.page);
  entry.context.on('page', newPage => {
    attachObservers(entry, newPage);
    if (!entry.rendering) {
      entry.page = newPage;
      entry.frames = [];
    }
  });
}

function activePage(entry) {
  if (entry.page && !entry.page.isClosed()) return entry.page;
  const pages = entry.context.pages().filter(pg => !pg.isClosed());
  if (pages.length) {
    entry.page = pages[pages.length - 1];
    entry.frames = [];
  }
  return entry.page;
}

// Chromium drops a cookie with no expiry when it stops, unless it is set to
// continue where it left off. A login is often exactly such a cookie.
function keepSessionCookies() {
  const file = path.join(vmProfile, 'Default', 'Preferences');
  fs.mkdirSync(path.dirname(file), { recursive: true });
  let prefs = {};
  try { prefs = JSON.parse(fs.readFileSync(file, 'utf8')); } catch {}
  fs.writeFileSync(file, JSON.stringify({ ...prefs, session: { ...prefs.session, restore_on_startup: 1 } }));
}
async function vmEntry(run) {
  let r = runs.get(run);
  if (!r) {
    keepSessionCookies();
    const context = await chromium.launchPersistentContext(vmProfile, {
      executablePath, chromiumSandbox: false, ignoreHTTPSErrors: true,
      userAgent: DEFAULT_USER_AGENT,
      args: ['--disable-dev-shm-usage', '--force-webrtc-ip-handling-policy=disable_non_proxied_udp', '--disable-gpu', ...STEALTH_ARGS],
      proxy: { server: vmProxy },
      viewport: { width: 1280, height: 860 }, acceptDownloads: true,
    });
    await context.addInitScript(STEALTH_INIT_SCRIPT);
    r = { context, page: context.pages()[0] || await context.newPage(), filled: new Set(), frames: [], rendering: 0, network: [], downloads: [] };
    trackPages(r);
    runs.set(run, r);
  }
  activePage(r);
  return r;
}
async function runEntry(run) {
  if (vmProfile) return vmEntry(run);
  const at = epoch;
  if (!browser) {
    // A launch that fails is tried again on the next request.
    // Every connection Chromium makes goes through the egress proxy, loopback
    // included (Playwright adds `<-loopback>` to the bypass list); WebRTC may
    // not send UDP around it. Chromium's own sandbox stays on inside the jail.
    try { fs.accessSync(bwrap, fs.constants.X_OK); } catch {
      throw new Error(`This user cannot run the browser jail (${bwrap}): run install-browser-jail.sh from the release with sudo, then restart so the magnus group applies.`);
    }
    const launching = chromium.launch({
      executablePath: path.join(__dirname, 'jail.sh'),
      chromiumSandbox: true,
      args: ['--disable-dev-shm-usage', '--force-webrtc-ip-handling-policy=disable_non_proxied_udp', ...STEALTH_ARGS],
      proxy: { server: `http://127.0.0.1:${JAIL_PROXY_PORT}` },
      env: {
        MAGNUS_BWRAP: bwrap, MAGNUS_CHROME: fs.realpathSync(executablePath), MAGNUS_NODE: process.execPath, MAGNUS_WORK: work,
        MAGNUS_RELAY: path.join(__dirname, 'relay.js'), MAGNUS_PROXY_SOCK: proxySocket, MAGNUS_PROXY_PORT: String(JAIL_PROXY_PORT),
        PATH: process.env.PATH,
      },
    });
    browser = launching;
    launching.catch(() => { if (browser === launching) browser = undefined; });
  }
  const b = await browser;
  let r = runs.get(run);
  if (!r) {
    const context = await b.newContext({ viewport: { width: 1280, height: 860 }, userAgent: DEFAULT_USER_AGENT, acceptDownloads: false });
    if (at !== epoch) { await context.close().catch(() => {}); throw new Error('The browser was closed.'); }
    await context.addInitScript(STEALTH_INIT_SCRIPT);
    const p = await context.newPage();
    r = { context, page: p, filled: new Set(), frames: [], rendering: 0, network: [], downloads: [] };
    trackPages(r);
    runs.set(run, r);
  }
  activePage(r);
  return r;
}

// Serialized into the page by Playwright (`frame.evaluate(collectSnapshot, prefix)`).
// Must stay self-contained so it runs inside Chromium without module closures.
function collectSnapshot(prefix) {
  if (!document.body) return '';
  let n = 0;
  const lines = [];
  const skipTags = new Set(['script', 'style', 'noscript', 'svg', 'template', 'iframe', 'head']);
  const interactiveTags = new Set(['a', 'button', 'input', 'select', 'textarea', 'summary']);
  const interactiveRoles = new Set(['button', 'link', 'checkbox', 'tab', 'menuitem', 'option', 'textbox', 'combobox', 'radio', 'switch', 'searchbox', 'slider']);
  const clearRefs = root => {
    for (const el of root.children || []) {
      if (el.hasAttribute && el.hasAttribute('data-magnus-ref')) el.removeAttribute('data-magnus-ref');
      if (el.shadowRoot) clearRefs(el.shadowRoot);
      clearRefs(el);
    }
  };
  // A password, one-time code or card field's value is the person's
  // secret. The snapshot says the field is filled, never what it holds.
  const secret = el => el.hasAttribute('data-magnus-secret') || (el.tagName === 'INPUT' && el.type === 'password') ||
    (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/).some(t => ['current-password', 'new-password', 'one-time-code', 'cc-number', 'cc-csc'].includes(t) || t.startsWith('cc-exp'));
  const label = el => (el.getAttribute('aria-label') || el.innerText || el.textContent || (secret(el) ? '' : el.value) || el.placeholder || el.title || el.alt || '').trim().replace(/\s+/g, ' ').slice(0, 120);
  clearRefs(document.body);
  const walk = (el, depth, inInteractive) => {
    if (!(el instanceof Element)) return;
    const tag = el.tagName.toLowerCase();
    if (skipTags.has(tag)) return;
    if (el.hasAttribute('hidden') || el.getAttribute('aria-hidden') === 'true') return;
    const s = getComputedStyle(el);
    if (s.display === 'none' || s.visibility === 'hidden') return;
    const r = el.getBoundingClientRect();
    // Do not prune display: contents or zero-box wrappers whose children/shadowRoot may render.
    const selfVisible = s.display === 'contents' || (r.width > 0 && r.height > 0);
    const role = el.getAttribute('role');
    const interactive = interactiveTags.has(tag) || interactiveRoles.has(role) || el.isContentEditable;
    let nextInInteractive = inInteractive;
    if (interactive && selfVisible) {
      const ref = (prefix || '') + 'e' + (++n);
      el.setAttribute('data-magnus-ref', ref);
      const kind = role || (tag === 'a' ? 'link' : tag === 'input' ? (el.type || 'text') + ' input' : tag);
      const extra = tag === 'a' && el.href ? ` -> ${el.href}` : (tag === 'input' || tag === 'textarea') && el.value ? (secret(el) ? ' = (hidden)' : ` = "${String(el.value).slice(0, 60)}"`) : '';
      lines.push(`${'  '.repeat(Math.min(depth, 6))}[${ref}] ${kind} "${label(el)}"${extra}`);
      nextInInteractive = true;
    } else if (!inInteractive && selfVisible && /^h[1-6]$/.test(tag)) {
      lines.push(`${'  '.repeat(Math.min(depth, 6))}${tag}: ${label(el)}`);
      nextInInteractive = true;
    } else if (!inInteractive && selfVisible) {
      const own = [...el.childNodes].filter(c => c.nodeType === 3).map(c => c.textContent.trim()).join(' ').replace(/\s+/g, ' ');
      if (own) lines.push(`${'  '.repeat(Math.min(depth, 6))}${own.slice(0, 300)}`);
    }
    if (el.shadowRoot) {
      for (const c of el.shadowRoot.children) walk(c, depth + 1, nextInInteractive);
    }
    for (const c of el.children) walk(c, depth + 1, nextInInteractive);
  };
  walk(document.body, 0, false);
  return lines.join('\n');
}

// Interactive elements get refs [e1], [e2] ... (and [f1_e1] ... in child frames)
// that later calls can target.
async function snapshotEntry(entry) {
  const p = activePage(entry);
  visiblePage(p);
  const main = p.mainFrame();
  const indexedFrames = [main];
  const parts = [];
  const mainTree = await main.evaluate(collectSnapshot, '').catch(() => '');
  if (mainTree) parts.push(mainTree);
  for (const f of p.frames()) {
    if (f === main || f.isDetached()) continue;
    const url = f.url();
    if (!url || url === 'about:blank' || !/^(https?:|about:srcdoc)/.test(url)) continue;
    const idx = indexedFrames.length;
    const childTree = await f.evaluate(collectSnapshot, `f${idx}_`).catch(() => '');
    if (childTree) {
      indexedFrames.push(f);
      parts.push(`--- Frame ${idx}: ${url} ---\n${childTree}`);
    }
  }
  entry.frames = indexedFrames;
  const text = hide(entry.filled, `URL: ${p.url()}\nTitle: ${await p.title()}\n\n${parts.join('\n\n')}`);
  return text.length > MAX_TEXT ? text.slice(0, MAX_TEXT) + '\n[page shortened]' : text;
}

// A picture cannot be masked the way text is, so a page showing a value that
// was filled in is not photographed at all.
async function refuseIfShown(p, filled) {
  if (!filled.size) return;
  const values = [...filled];
  const shown = await p.evaluate(vs => {
    const seen = [document.body ? document.body.innerText : ''];
    for (const i of document.querySelectorAll('input, textarea')) if (i.type !== 'password') seen.push(i.value);
    return vs.some(v => seen.some(t => t.includes(v)));
  }, values);
  if (shown) throw new Error('this page shows a value that was filled in securely, so it was not captured');
}

function locate(p, target, frames) {
  const parsed = parseTarget(target);
  if (parsed) {
    const frame = parsed.frameIndex === 0 ? p.mainFrame() : (frames && frames[parsed.frameIndex]);
    if (parsed.frameIndex > 0 && (!frame || frame.isDetached())) {
      throw new Error('that frame is no longer on the page; take a new snapshot');
    }
    return frame.locator(`[data-magnus-ref="${parsed.ref}"]`).first();
  }
  return p.getByText(target, { exact: false }).first();
}

async function handle(req) {
  const { op, run } = req;
  if (op === 'close') {
    const r = runs.get(run);
    if (r) {
      r.filled.clear();
      await r.context.close();
      runs.delete(run);
    }
    return { ok: true };
  }
  // The kill switch: every run's pages close, with the browser itself; the
  // next request launches a new one.
  if (op === 'close_all') {
    epoch++;
    const b = browser;
    browser = undefined;
    const open = [...runs.values()];
    runs.clear();
    // Closing a profile's context is what writes its cookies out.
    await Promise.all(open.map(r => { r.filled.clear(); return r.context.close().catch(() => {}); }));
    if (b) await b.then(x => x.close()).catch(() => {});
    return { ok: true };
  }
  // HTML the agent wrote or an artifact's page, drawn with no network of any
  // kind: photographed so the agent can check it, or printed as a PDF. A
  // page that sets its own paper (a presentation, a page per slide) is
  // printed on it, edge to edge; `full_page` photographs all of a page, and
  // `width` draws it that wide.
  if (op === 'render_html') {
    const entry = await runEntry(run);
    entry.rendering++;
    let q;
    try {
      q = await entry.context.newPage();
    } finally {
      entry.rendering--;
    }
    try {
      const width = Math.round(Number(req.width));
      if (width >= RENDER_MIN_WIDTH && width <= RENDER_MAX_WIDTH) await q.setViewportSize({ width, height: RENDER_HEIGHT });
      await q.route('**/*', r => /^(data|about):/.test(r.request().url()) ? r.continue() : r.abort());
      await q.setContent(String(req.html), { waitUntil: 'load', timeout: ACTION_MS });
      if (req.pdf) {
        const paper = req.own_paper ? { preferCSSPageSize: true, margin: { top: '0', right: '0', bottom: '0', left: '0' } } : { format: 'A4', margin: PDF_MARGIN };
        const b = await q.pdf({ printBackground: true, ...paper });
        return { pdf_b64: b.toString('base64') };
      }
      const b = await q.screenshot({ type: 'png', fullPage: !!req.full_page });
      return { image_b64: b.toString('base64') };
    } finally { await q.close().catch(() => {}); }
  }
  if (op === 'navigate') { website(req.url); if (destinations) await destinations.check(req.url); }
  const entry = await runEntry(run);
  const p = activePage(entry);
  switch (op) {
    case 'navigate': {
      const resp = await p.goto(req.url, { waitUntil: 'domcontentloaded', timeout: ACTION_MS });
      // A redirect the proxy refused ends on its refusal.
      if (resp && resp.headers()['x-magnus-refused']) throw new Error(await resp.text());
      await p.waitForLoadState('networkidle', { timeout: 5000 }).catch(() => {});
      return { status: resp ? resp.status() : null, text: await snapshotEntry(entry) };
    }
    case 'snapshot': return { text: await snapshotEntry(entry) };
    case 'click': {
      await locate(p, req.target, entry.frames).click({ timeout: ACTION_MS });
      const cur = activePage(entry);
      await cur.waitForLoadState('domcontentloaded').catch(() => {});
      await cur.waitForTimeout(500);
      return { text: await snapshotEntry(entry) };
    }
    case 'type': {
      const l = locate(p, req.target, entry.frames); await l.fill(req.text, { timeout: ACTION_MS });
      if (req.submit) {
        await l.press('Enter');
        const cur = activePage(entry);
        await cur.waitForLoadState('domcontentloaded').catch(() => {});
        await cur.waitForTimeout(500);
      }
      return { text: await snapshotEntry(entry) };
    }
    // From the secure form or the vault. The field is marked so no snapshot
    // ever repeats what it holds, whatever kind of input it is.
    case 'fill_secret': {
      const l = locate(p, req.target, entry.frames);
      await l.evaluate(el => el.setAttribute('data-magnus-secret', ''), undefined, { timeout: ACTION_MS });
      // A code of three digits would blank every page that has those digits.
      if (!req.quiet && typeof req.value === 'string' && req.value.length > 0) entry.filled.add(req.value);
      await l.fill(req.value, { timeout: ACTION_MS });
      if (req.submit) {
        await l.press('Enter');
        const cur = activePage(entry);
        await cur.waitForLoadState('domcontentloaded').catch(() => {});
        await cur.waitForTimeout(500);
      }
      return { filled: true };
    }
    case 'select': { await locate(p, req.target, entry.frames).selectOption(req.value, { timeout: ACTION_MS }); return { text: await snapshotEntry(entry) }; }
    case 'scroll': {
      const dir = req.direction === 'up' ? -1 : 1;
      const rawAmount = Number(req.amount);
      const amount = Number.isFinite(rawAmount) && rawAmount > 0 ? Math.min(rawAmount, MAX_SCROLL_PX) : DEFAULT_SCROLL_PX;
      const moved = await p.evaluate(dy => {
        const before = window.scrollY;
        window.scrollBy(0, dy);
        return window.scrollY !== before;
      }, dir * amount).catch(() => false);
      if (!moved) await p.mouse.wheel(0, dir * amount);
      await p.waitForTimeout(300);
      return { text: await snapshotEntry(entry) };
    }
    case 'key': {
      if (!req.key || typeof req.key !== 'string') throw new Error('key is required');
      await p.keyboard.press(req.key);
      const cur = activePage(entry);
      await cur.waitForLoadState('domcontentloaded').catch(() => {});
      await cur.waitForTimeout(300);
      return { text: await snapshotEntry(entry) };
    }
    case 'back': { await p.goBack({ timeout: 15000 }).catch(() => {}); return { text: await snapshotEntry(entry) }; }
    case 'screenshot': { visiblePage(p); await refuseIfShown(p, entry.filled); const b = await p.screenshot({ type: 'png' }); return { image_b64: b.toString('base64'), text: `URL: ${p.url()}` }; }
    case 'network_log': {
      const filter = typeof req.filter === 'string' ? req.filter.toLowerCase() : '';
      const limit = Number.isFinite(Number(req.limit)) ? Math.min(Math.max(1, Number(req.limit)), MAX_NETWORK_ENTRIES) : 20;
      const items = (entry.network || []).filter(n => !filter || n.url.toLowerCase().includes(filter) || n.content_type.includes(filter)).slice(-limit);
      return { entries: items, text: JSON.stringify(items) };
    }
    case 'downloads': {
      const items = entry.downloads || [];
      return { downloads: items, text: JSON.stringify(items) };
    }
    case 'upload': {
      if (!vmProfile) throw new Error('File uploads are supported only inside a computer browser session.');
      const rawPath = typeof req.path === 'string' ? req.path.trim() : '';
      if (!rawPath) throw new Error('path is required');
      const resolved = path.resolve(rawPath);
      if (resolved !== WORKSPACE_ROOT && !resolved.startsWith(`${WORKSPACE_ROOT}/`)) {
        throw new Error('Uploads must come from /workspace.');
      }
      if (!fs.existsSync(resolved)) {
        throw new Error(`No file at ${resolved}`);
      }
      const realWorkspace = fs.existsSync(WORKSPACE_ROOT) ? fs.realpathSync(WORKSPACE_ROOT) : WORKSPACE_ROOT;
      const realResolved = fs.realpathSync(resolved);
      if (realResolved !== realWorkspace && !realResolved.startsWith(`${realWorkspace}/`)) {
        throw new Error('Uploads must stay inside /workspace.');
      }
      if (!fs.statSync(realResolved).isFile()) {
        throw new Error(`No file at ${resolved}`);
      }
      await locate(p, req.target, entry.frames).setInputFiles(realResolved, { timeout: ACTION_MS });
      return { uploaded: realResolved, text: await snapshotEntry(entry) };
    }
    default: return { error: `unknown op ${op}` };
  }
}

function createServer(handler = handle, maxBytes = MAX_REQ_BYTES) {
  return net.createServer(conn => {
    let chunks = [];
    let total = 0;
    let handled = false;
    conn.on('error', () => {});
    conn.on('data', async d => {
      if (handled) return;
      const nl = d.indexOf(0x0a);
      const upto = nl >= 0 ? total + nl : total + d.length;
      if (upto > maxBytes) {
        handled = true;
        chunks = [];
        conn.end(JSON.stringify({ error: 'request exceeds size limit' }) + '\n');
        return;
      }
      if (nl < 0) {
        chunks.push(d);
        total += d.length;
        return;
      }
      handled = true;
      chunks.push(d.subarray(0, nl));
      const line = Buffer.concat(chunks).toString('utf8');
      chunks = [];
      let out;
      try { out = await handler(JSON.parse(line)); } catch (e) { out = { error: formatError(e) }; }
      conn.end(JSON.stringify(out) + '\n');
    });
  });
}

if (require.main === module) {
  socket = arg('--socket');
  executablePath = process.env.MAGNUS_CHROMIUM;
  bwrap = process.env.MAGNUS_BWRAP;
  // In a browser VM: this identity's profile, and the proxy that is the VM's
  // only way out. The host's jail and destination list are for the host.
  vmProfile = process.env.MAGNUS_VM_PROFILE;
  vmProxy = process.env.MAGNUS_VM_PROXY;
  if (!socket || !executablePath || (!bwrap && !vmProfile)) {
    console.error('usage: MAGNUS_CHROMIUM=<chrome> MAGNUS_BWRAP=<bwrap> node sidecar.js --socket <path> [--allow <site>]...');
    process.exit(2);
  }
  // Internal sites the owner allows (`[browser] allow`); see destinations.js.
  destinations = vmProfile ? null : policy(process.argv.flatMap((a, i) => a === '--allow' ? [process.argv[i + 1]] : []));
  egress = vmProfile ? null : destinations.proxy();
  // The only directory Chromium shares with the host: its profile, and the
  // socket to the egress proxy. Made empty each start.
  work = `${socket}.d`;
  if (!vmProfile) {
    fs.rmSync(work, { recursive: true, force: true });
    fs.mkdirSync(work, { mode: 0o700 });
    process.env.TMPDIR = work;
  }
  proxySocket = path.join(work, 'p');

  try { fs.unlinkSync(socket); } catch {}
  const listen = then => (egress ? egress.listen(proxySocket, then) : then());
  listen(() => createServer(handle, MAX_REQ_BYTES).listen(socket, () => {
    try { fs.chmodSync(socket, 0o600); } catch {}
    console.error('browser sidecar listening');
  }));
}

module.exports = { hide, createServer, MAX_REQ_BYTES, formatError, parseTarget, collectSnapshot };

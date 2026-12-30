// The person's cloud computers (status, preview, takeover, files, activity)
// and this computer, connected through the desktop app.
UI.computer = '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>';
const PREVIEW_EVERY_MS = 3000, EDITABLE_BYTES = 256 * 1024, FILES_ROOT = "/workspace/";

route(/^#\/computer$/, main => showComputers(main));
route(/^#\/computer\/([^/]+)(?:\/([a-z]+))?$/, (main, id, tab) => showComputer(main, decodeURIComponent(id), tab || "screen"));

const stillAt = hash => location.hash === hash;
const bytesOf = b64 => Uint8Array.from(atob(b64), c => c.charCodeAt(0));
const b64Of = bytes => { let s = ""; for (const b of bytes) s += String.fromCharCode(b); return btoa(s); };
// Asleep or stopped, any use wakes it: nobody starts a computer by hand. One
// pill says how it stands and who is using it; the line after it, for whom.
const stateChip = c => {
  const w = controlWords(c, false), runs = (c.driving?.runs || []).filter(r => r.status === "running"), whom = workingForWhom(c);
  const tasks = runs.map(r => `<a href="#/task/${enc(r.task)}" data-open="task:${esc(r.task)}">${esc(taskName(r.task))}</a>`);
  const more = w.key === "working" && tasks.length ? ` <span class="small">${whom.length ? `for ${esc(andList(whom))} ` : ""}on ${tasks.join(", ")}</span>` : "";
  return `<span class="state-pill" data-pill="${w.key}">${esc(w.pill)}</span>${more}`;
};

/**
 * One computer, always there (spec rev 142): the person's agent has exactly
 * one, made with their account. Nobody makes or picks one, and a shared
 * project has none: each member's own Magnus works on their own.
 * @param {Array<{ id: string, name?: string, owner?: { person?: string }, queue_position?: number }>} computers as GET /v1/computers lists them
 */
function cloudComputers(computers) {
  const row = c => `<tr data-computer="${esc(c.id)}"><td><a href="#/computer/${enc(c.id)}">${esc(c.name || "Computer")}</a></td><td>${stateChip(c)}</td><td><button data-open="computer:${esc(c.id)}">Pin beside the conversation</button></td></tr>`;
  const mine = computers.filter(c => c.owner?.person);
  return `<h2>Your computer</h2>
    ${mine.length ? `<table class="t"><tbody>${mine.map(row).join("")}</tbody></table>` : `<p class="empty">Your computer is made the first time it is needed.</p>`}`;
}

async function showComputers(main) {
  const hash = location.hash;
  const draw = async () => {
    let computers = [], unavailable = "";
    try { computers = (await Server.computers.list()).computers; } catch (e) { unavailable = e.message; }
    const here = await thisComputerSection();
    if (!stillAt(hash)) return;
    paint(main, `<h1>Computers</h1>
      ${unavailable ? `<h2>Your computer</h2><p class="muted">${esc(unavailable)}</p>` : cloudComputers(computers)}
      ${here}`);
  };
  main.onclick = async e => {
    const b = e.target.closest("[data-act]");
    if (!b) return;
    try {
      if (await thisComputerAction(b, main)) await draw();
    } catch (err) { toast(err.message); }
  };
  await draw();
}

// The page's policy forbids a form from going anywhere: forms here are read
// by their own handlers.
document.addEventListener("submit", e => { if (e.target.closest("#main")) e.preventDefault(); });

// ---------- this computer ----------

/** Per computer, the person picks how Magnus may work there (spec, Work on the user's desktop: Modes). */
const LOCAL_MODES = { ask: "Asks each time", allow: "Allowed", never: "Never" };
const LOCAL_ASKS = { ask: "Ask me every time", allow: "Allow it", never: "Never" };

async function thisComputerSection() {
  const [known, running, atSignIn] = await Promise.all([Server.local.list().catch(() => []), Magnus.localState(), Magnus.loginStart().catch(() => null)]);
  // A shared project's or the admin's ceiling can make the mode stricter; the page says the one that holds.
  const modeWords = (c, held) => held && held !== c.mode ? `${LOCAL_MODES[held] || held}: the shared project or your admin allows no more than this` : LOCAL_MODES[c.mode] || c.mode;
  const rows = known.map(({ computer: c, online, in_use, in_force }) => `<tr data-local="${esc(c.id)}"><td>${esc(c.name)}<div class="small faint">${esc(c.folders.join(", "))}</div></td>
    <td><span class="chip ${online ? (in_use ? "warn" : "good") : ""}">${online ? (in_use ? "You are using it" : "Online") : "Offline"}</span> <span class="small faint" data-mode>${esc(modeWords(c, in_force))}</span>${online && in_use ? `<div class="small muted">Magnus waits while you use the mouse or keyboard, and goes on when you are idle.</div>` : ""}</td>
    <td><div class="row">${online && in_use ? `<button data-act="local-resume" data-id="${esc(c.id)}">Let Magnus go on now</button>` : ""}<button class="link" data-act="local-remove" data-id="${esc(c.id)}">Disconnect</button></div></td></tr>`).join("");
  const here = running?.running ? known.find(k => k.computer.name === running.name)?.computer : null;
  const modes = mode => Object.entries(LOCAL_ASKS).map(([v, l]) => `<option value="${v}"${v === mode ? " selected" : ""}>${l}</option>`).join("");
  const quickFolders = `<div class="row small" style="gap:6px;margin-top:4px;flex-wrap:wrap"><span class="muted">Quick add:</span>${["~/Projects", "~/Documents", "~/Desktop", "~/Downloads"].map(p => `<button type="button" class="small" data-act="local-add-folder" data-folder="${esc(p)}">+ ${esc(p)}</button>`).join("")}<button type="button" class="small" data-act="local-browse-folder">Browse folder…</button></div>`;
  const signIn = atSignIn === null ? "" : `<label class="small"><input type="checkbox" data-act="login-start"${atSignIn ? " checked" : ""}> Start Magnus when I sign in to this computer, so it can work here when I ask from my phone or a browser</label>`;
  const connect = !running ? installCard() : running.running
    ? `<div class="card flat"><p>This computer is connected as <b>${esc(running.name)}</b>${running.paused ? ". Magnus is paused here." : "."}</p><div class="row"><button data-act="local-pause" data-to="${running.paused ? "" : "1"}">${running.paused ? "Let Magnus work" : "Pause Magnus here"}</button><button class="link" data-act="local-stop">Stop</button></div>
        <p class="small muted">Closing this window keeps Magnus working here from the tray. Quit it there to stop.</p>${signIn}
        ${here ? `<form class="local-connect"><label>When Magnus wants to work here<select id="lc-mode">${modes(here.mode)}</select></label>
          <label>Folders it may use, one per line<textarea id="lc-folders" rows="3">${esc(here.folders.join("\n"))}</textarea></label>${quickFolders}
          <div class="row"><button type="button" data-act="local-change" data-name="${esc(running.name)}">Save</button></div></form>` : ""}</div>`
    : `<form class="card flat local-connect"><h3>Connect this computer</h3><p class="small muted">Magnus works here only inside the folders you name, only while this app runs (closing the window keeps it in the tray), and pauses while you use the mouse or keyboard. It can also look at this screen and use its mouse and keyboard, and asks you first unless you allow it.</p>
        <label>Name<input id="lc-name" value="${esc(running.suggested_name || "")}"></label>
        <label>Folders, one per line<textarea id="lc-folders" rows="3" placeholder="/home/me/Projects"></textarea></label>${quickFolders}
        <label>When Magnus wants to work here<select id="lc-mode">${modes("ask")}</select></label>${signIn}
        <div class="row"><button type="button" class="primary" data-act="local-connect">Connect</button></div></form>`;
  return `<h2>This computer</h2>${rows ? `<table class="t"><tbody>${rows}</tbody></table>` : `<p class="empty">No computer of yours is connected.</p>`}${known.map(madeThere).join("")}${connect}`;
}

/** In a browser: this computer is connected through the desktop app, so the page offers it. */
function installCard() {
  return `<div class="card flat"><h3>Connect a computer</h3><p class="small muted">Magnus works on a computer of yours through the Magnus app on it. Install the app there, sign in, and connect it on its Computers page. Then you can ask Magnus to use that computer from here, your phone or any browser.</p>
    <div class="row"><a class="button primary" href="/v1/updates/desktop/download/windows" download>Download for Windows</a><a class="button" href="/v1/updates/desktop/download/linux" download>Download for Linux</a></div></div>`;
}

/** The files Magnus wrote on one of the person's own computers, to keep or delete.
 * @param {{computer: {id: string, name: string}, online: boolean, files?: {path: string, at: string}[]}} k */
function madeThere({ computer: c, online, files = [] }) {
  if (!files.length) return "";
  const id = esc(c.id), dis = online ? "" : " disabled";
  return `<div class="card flat" data-local-files="${id}"><h3>Files Magnus made on ${esc(c.name)}</h3>
    ${online ? "" : `<p class="small muted">${esc(c.name)} is offline. Open Magnus on it to download or delete these.</p>`}
    <div class="row files-bar"><button data-act="local-files-save" data-id="${id}"${dis}>Download selected</button><button data-act="local-files-delete" data-id="${id}"${dis}>Delete selected</button></div>
    <table class="t files"><tbody>${files.map(f => `<tr data-path="${esc(f.path)}"><td><input type="checkbox" data-local-pick aria-label="Select ${esc(f.path)}"${dis}></td><td>${esc(f.path)}</td>
      <td class="small faint n">${esc(when(f.at))}</td><td><button class="link" data-act="local-file-save" data-id="${id}"${dis}>Download</button> <button class="link danger" data-act="local-file-delete" data-id="${id}"${dis}>Delete</button></td></tr>`).join("")}</tbody></table></div>`;
}

/** The paths an action on Magnus's files on this computer is for: its row, or the ones picked. */
function madePaths(b) {
  const row = b.closest("tr[data-path]");
  if (row) return [row.dataset.path];
  return $$("[data-local-pick]:checked", b.closest("[data-local-files]")).map(p => p.closest("tr").dataset.path);
}

async function madeAction(b, id) {
  const paths = madePaths(b), base = `/v1/local/computers/${enc(id)}/files`, q = p => `?path=${encodeURIComponent(p)}`;
  if (!paths.length) { toast("Pick the files first."); return false; }
  if (b.dataset.act.endsWith("-save")) {
    let failed = 0;
    for (const p of paths) { try { await Magnus.download(`${base}/raw${q(p)}`, p.split("/").pop()); } catch (e) { failed++; if (paths.length === 1) throw e; } }
    toast(failed ? `${failed} could not be downloaded.` : paths.length === 1 ? "Downloaded." : `${paths.length} files downloaded.`);
    return false;
  }
  if (!await ask(`Delete ${paths.length === 1 ? paths[0] : `${paths.length} files`} from this computer? This cannot be undone.`, "Delete")) return false;
  let failed = 0;
  for (const p of paths) { try { await Server.local.removeFile(id, p); } catch (e) { failed++; if (paths.length === 1) throw e; } }
  toast(failed ? `${failed} could not be deleted.` : "Deleted.");
  return true;
}

async function thisComputerAction(b, main) {
  const id = b.dataset.id;
  switch (b.dataset.act) {
    case "local-connect": {
      const folders = $("#lc-folders", main).value.split("\n").map(f => f.trim()).filter(Boolean);
      await Magnus.localStart({ name: $("#lc-name", main).value.trim(), mode: $("#lc-mode", main).value, folders });
      toast("Connected."); return true;
    }
    // The same connection, with a new mode or folders: the app restarts it.
    case "local-change": {
      const folders = $("#lc-folders", main).value.split("\n").map(f => f.trim()).filter(Boolean);
      await Magnus.localStart({ name: b.dataset.name, mode: $("#lc-mode", main).value, folders });
      toast("Saved."); return true;
    }
    case "local-pause": await Magnus.localPause(!!b.dataset.to); return true;
    case "login-start": await Magnus.setLoginStart(b.checked); toast(b.checked ? "Magnus will start when you sign in to this computer." : "Magnus will not start on its own."); return false;
    case "local-stop": await Magnus.localStop(); return true;
    case "local-resume": await Server.local.resume(id); toast("The agent will go on."); return true;
    case "local-remove": await Magnus.localStop(); await Server.local.remove(id); return true;
    case "local-add-folder": {
      const box = $("#lc-folders", main), folder = b.dataset.folder || "";
      if (box && folder) {
        const cur = box.value.split("\n").map(f => f.trim()).filter(Boolean);
        if (!cur.includes(folder)) { cur.push(folder); box.value = cur.join("\n"); }
        box.focus();
      }
      return false;
    }
    case "local-browse-folder": {
      const picked = typeof Magnus !== "undefined" && typeof Magnus.pickFolder === "function" ? await Magnus.pickFolder() : null;
      const box = $("#lc-folders", main);
      if (picked && box) {
        const cur = box.value.split("\n").map(f => f.trim()).filter(Boolean);
        if (!cur.includes(picked)) { cur.push(picked); box.value = cur.join("\n"); }
        box.focus();
      } else if (!picked) {
        toast("Folder picker is available in the desktop app or Chromium browsers. Use Quick add or paste a path.");
      }
      return false;
    }
    case "local-files-save": case "local-files-delete": case "local-file-save": case "local-file-delete": return madeAction(b, id);
  }
  return false;
}

// ---------- one computer ----------

// What each control on a computer does. Each returns the computer to show
// next: the same id, another one (a reset that erased it), or null to stay as
// it is. There is no delete: a reset takes its place, so the agent is never
// without its computer (spec rev 142).
const COMPUTER_ACTS = {
  start: async id => { await Server.computers.start(id); return id; },
  hibernate: async id => { await Server.computers.hibernate(id); return id; },
  // The kill switch: one step and no question, so it is as fast as it can be.
  pause: async id => {
    const r = await Server.computers.pause(id);
    toast(`Paused. ${accessWord(r.revoked)} taken back. Resume when you are ready.`);
    return id;
  },
  reset: async id => {
    const choice = await chooseReset();
    if (!choice) return null;
    const r = await Server.computers.reset(id, choice === "keep");
    toast(choice === "keep" ? "Reset. It is rebuilt when it is next used, with its apps installed again." : "Reset, and your files erased. It is rebuilt when it is next used, with its apps installed again.");
    return r.id;
  },
};
const accessWord = n => n === 1 ? "1 access was" : n ? `${n} accesses were` : "No access was";

// Reset asks which way: keep the person's files, or erase them too.
function chooseReset() {
  return new Promise(done => {
    const d = document.createElement("dialog");
    d.className = "ask";
    d.innerHTML = `<h3>Reset this computer?</h3>
      <p>The computer is stopped and put back to a fresh system. Running programs, anything the agent changed outside your files, and every access it was given are lost. Its apps are installed again when it next starts.</p>
      <p>You choose what happens to your files in /workspace:</p>
      <div class="row"><button data-ask="no">Back</button><button class="primary" data-ask="keep">Reset and keep my files</button><button class="danger" data-ask="erase">Reset and erase my files</button></div>
      <p class="small muted">Erasing your files also deletes the computer's backups and the passwords and tokens the vault keeps for it, and cannot be undone. Either way it stays the same computer, with an empty /workspace if you erase.</p>`;
    d.addEventListener("click", e => { const b = e.target.closest("[data-ask]"); if (b) d.close(b.dataset.ask); });
    d.addEventListener("close", () => { d.remove(); done(["keep", "erase"].includes(d.returnValue) ? d.returnValue : null); });
    document.body.append(d);
    d.showModal();
    // Keeping the files is the default (spec rev 142).
    $("[data-ask=keep]", d).focus();
  });
}

async function showComputer(main, id, tab) {
  const hash = location.hash, base = `/v1/computers/${enc(id)}`, TABS = [["screen", "Screen"], ["files", "Files"], ["apps", "Apps"], ["skills", "Skills"], ["activity", "Activity"]];
  const c = await Server.computers.get(id);
  if (!stillAt(hash)) return;
  // Opening it is a use, and any use wakes it: there is no Start button
  // (spec rev 131, Lifecycle). The kill switch's pause stays until Resume.
  if (c.status !== "paused") Server.computers.wake(id).catch(() => { /* The screen says how it stands. */ });
  // The buttons the state allows, redrawn as the screen's look finds it
  // changed: opened asleep, the page offers what a running computer does once
  // it is. Who holds control is said once, on the screen's own strip.
  const state = c => `<div class="row">
    ${c.status === "paused" ? `<button class="primary" data-act="start">Resume</button>` : ""}
    ${c.status === "running" ? `<button data-act="hibernate">Put to sleep</button>` : ""}<button data-open="computer:${esc(id)}">Pin beside the conversation</button>
    ${c.status === "running" ? `<button class="danger" data-act="pause" title="The kill switch: freezes the computer and takes back every access it was given">Pause now</button>` : ""}
    <button data-act="reset">Reset…</button></div>
    ${takeoverAsk(c)}`;
  const head = c => `<p class="small"><a href="#/computer">Computers</a></p><h1>${esc(c.name || "Computer")}</h1><div data-head>${state(c)}</div><nav class="tabs" aria-label="Computer">${TABS.map(([k, l]) => `<a href="#/computer/${enc(id)}/${k}" ${k === tab ? 'aria-current="page"' : ""}>${l}</a>`).join("")}</nav><div id="computer-tab"></div>`;
  paint(main, head(c));
  let drawn = state(c);
  const restate = now => { const el = $("[data-head]", main), html = state(now); if (el && html !== drawn) { drawn = html; el.innerHTML = html; } };
  const body = $("#computer-tab", main);
  main.onclick = async e => {
    const b = e.target.closest("[data-act]");
    if (!b || !COMPUTER_ACTS[b.dataset.act]) return;
    let next = id;
    try { next = await COMPUTER_ACTS[b.dataset.act](id); } catch (err) { return toast(err.message); }
    if (next === null) return;
    if (next !== id) { location.hash = next ? `#/computer/${enc(next)}` : "#/computer"; return; }
    main._html = null;
    showComputer(main, id, tab);
  };
  if (tab === "files") return computerFiles(body, id, base, hash);
  if (tab === "apps") { body.innerHTML = computerApps(c); return; }
  if (tab === "skills") return computerSkills(body, id, hash);
  if (tab === "activity") {
    const { activity } = await Server.computers.activity(id);
    body.innerHTML = activity.length ? `<table class="t"><tbody>${[...activity].reverse().map(a => `<tr><td>${esc(a.what)}</td><td class="small faint">${esc(a.who)}</td><td class="small faint n">${esc(when(a.at))}</td></tr>`).join("")}</tbody></table>` : `<p class="empty">Nothing has happened on this computer yet.</p>`;
    return;
  }
  computerScreen(body, c, hash, { onState: restate });
}

function computerSkills(body, id, hash) {
  const draw = async () => {
    let skills = [];
    try { ({ skills = [] } = await Server.computers.skills(id)); } catch (e) { body.innerHTML = `<p class="muted">${esc(e.message)}</p>`; return; }
    if (!stillAt(hash)) return;
    body.innerHTML = skills.length
      ? `<table class="t"><thead><tr><th>Skill</th><th>Version</th><th>Entrypoint</th><th></th></tr></thead><tbody>${skills.map(s => `<tr data-skill="${esc(s.name)}"><td>${esc(s.name)}${s.description ? `<div class="small muted">${esc(s.description)}</div>` : ""}</td><td class="n">${esc(s.version || "—")}</td><td class="small faint">${esc(s.entrypoint || s.path)}</td><td><button class="link danger" data-remove-skill="${esc(s.name)}">Remove</button></td></tr>`).join("")}</tbody></table>`
      : `<p class="empty">No saved skills on this computer yet.</p>`;
  };
  body.onclick = async e => {
    const btn = e.target.closest("[data-remove-skill]");
    if (!btn) return;
    const name = btn.dataset.removeSkill;
    if (!await ask(`Remove saved skill "${name}" from this computer?`, "Remove")) return;
    try { await Server.computers.removeSkill(id, name); toast("Skill removed."); draw(); } catch (err) { toast(err.message); }
  };
  draw();
}

/**
 * The apps the agent installed, from the manifest kept outside the computer
 * (spec, Installing and using apps): what each is, where it came from and
 * what it may reach. A reset or rebuild puts them all back.
 * @param {{ apps?: Array<{ name: string, version: string, source: string, hosts?: string[] }>, replay_error?: string|null, driving?: object }} c
 */
function computerApps(c) {
  const apps = c.apps || [];
  return `${c.replay_error ? `<div class="banner bad" role="status">Putting the apps back failed: ${esc(c.replay_error)}</div>` : ""}
    ${apps.length ? `<table class="t computer-apps"><thead><tr><th>App</th><th>Version</th><th>From</th><th>May also reach</th></tr></thead><tbody>${apps.map(a => `<tr data-app="${esc(a.name)}"><td>${esc(a.name)}</td><td class="n">${esc(a.version)}</td><td class="small">${esc(a.source)}</td><td class="small faint">${esc((a.hosts || []).join(", ") || "Nothing else")}</td></tr>`).join("")}</tbody></table>`
      : `<p class="empty">No apps installed yet.</p>`}`;
}

/**
 * The computer's screen with its control strip, on its page and pinned
 * beside the conversation alike (spec rev 131, User takeover and handback).
 * One frame holds the last screenshot, the live preview and the person's
 * own stream: it shows something whether the computer sleeps, wakes, works
 * or is in their hands, and taking or handing back control never empties
 * it. The strip always says who holds control and whether the agent is
 * paused, with Take control or I'm done, and Full screen.
 * @param {HTMLElement} body
 * @param {object} c the computer, as the server shows it
 * @param {string|(() => boolean)} alive the page's hash, or whether the view is still shown
 * @param {{ ask?: boolean, onState?: (c: object) => void }} [opts] ask: show the agent's takeover request here too; onState: told the computer as each look finds it
 */
function computerScreen(body, c, alive, opts = {}) {
  if (typeof alive === "string") { const hash = alive; alive = () => stillAt(hash); }
  body.innerHTML = `<div class="computer-view" data-view><div class="control-strip" data-screen-bar role="status" aria-live="polite"></div>${opts.ask ? `<div data-ask-host></div>` : ""}<div class="screen" data-screen><img id="preview" alt="The computer's screen"><canvas id="display" tabindex="0" aria-label="The computer's screen" hidden></canvas><div class="screen-veil" data-veil hidden></div></div><p class="small bad" id="display-error" hidden></p></div>`;
  const preview = $("#preview", body);
  const view = { c, alive, holding: false, live: false, done: null, looking: false, bar: "", shot: null, recording: false, recordedSteps: [] };
  const reviewRecordedSteps = steps => new Promise(done => {
    const d = document.createElement("dialog");
    d.className = "ask";
    const text = steps.map((s, idx) => `${idx + 1}. ${typeof s === "string" ? s : `Type [redacted text, ${s.count} char${s.count === 1 ? "" : "s"}]`}`).join("\n");
    d.innerHTML = `<h3>Review steps before sharing</h3>
      <p class="small muted">Typed values and screenshots are left out.</p>
      <textarea data-rec-edit rows="8" style="width:100%;margin:8px 0;"></textarea>
      <div class="row"><button type="button" data-rec-act="cancel">Discard</button><button type="button" class="primary" data-rec-act="send">Send to Magnus</button></div>`;
    $("[data-rec-edit]", d).value = text;
    d.onclick = e => { const b = e.target.closest("[data-rec-act]"); if (b) d.close(b.dataset.recAct); };
    d.onclose = () => { const val = d.returnValue === "send" ? $("[data-rec-edit]", d).value.trim() : ""; d.remove(); done(val); };
    document.body.append(d);
    d.showModal();
  });
  const toggleRecord = async () => {
    if (!view.recording) {
      view.recording = true;
      view.recordedSteps = [];
      strip();
      toast("Recording clicks and key actions (typed text & screenshots omitted)…");
      return;
    }
    view.recording = false;
    const steps = view.recordedSteps.splice(0);
    strip();
    if (!steps.length) { toast("No steps were recorded."); return; }
    const reviewed = await reviewRecordedSteps(steps);
    if (!reviewed) { toast("Recording discarded."); return; }
    const prompt = `Learn this workflow from the steps I demonstrated on the computer and turn it into a repeatable automation:\n${reviewed}`;
    await startChatWith(prompt);
  };
  view.stopRecording = toggleRecord;
  const take = async () => {
    if (view.holding) return;
    view.holding = true;
    let grant;
    try { grant = await Server.computers.takeover(view.c.id); } catch (e) { view.holding = false; strip(); return toast(e.message); }
    takeOver(body, view.c.id, grant, view, strip);
  };
  // A sleeping screen wakes when clicked; an awake one is taken (the mockup).
  const wakeNow = async () => {
    view.c = { ...view.c, waking: view.c.waking || { phase: "starting" } };
    strip();
    try { await Server.computers.wake(view.c.id); } catch (e) { toast(e.message); }
  };
  const handBack = async () => { if (!(await readyToHandBack(view.c.id))) return; try { const r = await Server.computers.handback(view.c.id); toast(`Handed back. ${closedNote(r)}${agentName(view.c)} carries on.`); } catch (e) { toast(e.message); } };
  const done = () => view.done ? view.done() : handBack();
  // The strip and the veil, from the computer as last seen; only what
  // changed is redrawn. The strip is the one place that says how it stands.
  const strip = () => {
    const bar = $("[data-screen-bar]", body);
    if (!bar) return;
    const c = view.c, html = controlStrip(c, view.holding, view.recording);
    if (html !== view.bar) { view.bar = html; bar.innerHTML = html; }
    const t = $("[data-take]", body), d = $("[data-done]", body), f = $("[data-full]", body), rec = $("[data-record-steps]", body), pasteBtn = $("[data-paste-clipboard]", body), ask = $("[data-ask-host]", body);
    if (t) t.onclick = take;
    if (d) d.onclick = done;
    if (rec) rec.onclick = toggleRecord;
    if (pasteBtn) pasteBtn.onclick = () => view.pasteClipboard?.();
    if (f) f.onclick = () => fullScreen($("[data-view]", body));
    if (ask) ask.innerHTML = takeoverAsk(c);
    const veil = view.holding ? "" : screenVeil(c, view.shot), v = $("[data-veil]", body);
    if (v && v.html !== veil) { v.innerHTML = veil; v.html = veil; }
    if (v) v.hidden = !veil;
    const asleep = !view.holding && c.status !== "running" && c.status !== "paused", frame = $("[data-screen]", body);
    if (frame) {
      frame.className = `screen${asleep || (c.waking && !view.holding) ? " asleep" : ""}${view.holding ? " held" : ""}${c.status === "paused" ? " still" : ""}`;
      frame.title = view.holding || c.status === "paused" ? "" : asleep && !c.waking ? "Click to wake it" : "Click to take control";
      frame.onclick = view.holding || c.status === "paused" ? null : asleep && !c.waking && c.status !== "queued" ? wakeNow : take;
    }
  };
  view.strip = strip;
  view.take = take;
  // One look loop: the computer's state for the strip, and while no live
  // stream is drawing, the screen (or, asleep, its last screenshot).
  const look = async () => {
    view.looking = true;
    while (view.alive()) {
      try {
        const [now, shot] = await Promise.all([Server.computers.get(view.c.id).catch(() => null), view.live ? null : Server.computers.screen(view.c.id)]);
        if (now?.status) view.c = view.holding && !now.controller ? { ...now, controller: App.me?.id || view.c.controller } : now;
        if (shot?.status) { view.c = { ...view.c, status: shot.status, waking: shot.waking }; view.shot = shot; }
        if (shot?.image_b64 && !view.live) preview.src = `data:image/png;base64,${shot.image_b64}`;
        strip();
        opts.onState?.(view.c);
      } catch { /* The next look may work. */ }
      await new Promise(r => setTimeout(r, PREVIEW_EVERY_MS));
    }
    view.looking = false;
    view.leave?.();
  };
  strip();
  look();
  // Asked for from a card, a banner or the pinned screen.
  if (Screen.takeOnOpen === c.id) { Screen.takeOnOpen = null; take(); }
  return view;
}

function fullScreen(frame) {
  if (!frame) return;
  if (document.fullscreenElement) document.exitFullscreen?.(); else frame.requestFullscreen?.().catch?.(() => toast("Full screen is not available here."));
}

// The person drives in the same frame until they say they are done. The
// last preview stays until the stream draws its first frame, and comes back
// if the stream fails, so the screen never disappears (2026-11-09: it went
// blank on takeover).
function takeOver(body, id, grant, view, strip) {
  const preview = $("#preview", body), canvas = $("#display", body), ctx = canvas.getContext("2d");
  view.holding = true;
  if (typeof UIStore !== "undefined") UIStore.patch({ takeoverHeld: true });
  view.c = { ...view.c, status: "running", controller: App.me?.id || view.c.controller, waking: null };
  let link, ended = false;
  const inputAbort = typeof AbortController === "function" ? new AbortController() : null;
  const bound = [];
  const onCanvas = (type, fn, opts) => {
    if (inputAbort) canvas.addEventListener(type, fn, opts ? { ...opts, signal: inputAbort.signal } : { signal: inputAbort.signal });
    else { canvas.addEventListener(type, fn, opts); bound.push([type, fn]); }
  };
  const detachCanvas = () => {
    if (inputAbort) inputAbort.abort();
    for (const [type, fn] of bound.splice(0)) canvas.removeEventListener?.(type, fn);
  };
  const showLive = live => { view.live = live; canvas.hidden = !live; preview.hidden = live; };
  const failed = message => {
    detachCanvas();
    if (typeof UIStore !== "undefined") UIStore.patch({ takeoverHeld: false });
    const p = $("#display-error", body);
    if (p) { p.hidden = false; p.textContent = message; }
    showLive(false);
  };
  const rfb = new Rfb({
    send: b => link.send(b),
    onSize: (w, h) => { canvas.width = w; canvas.height = h; },
    onRect: (x, y, w, h, rgba) => {
      ctx.putImageData(new ImageData(rgba, w, h), x, y);
      if (!view.live) { showLive(true); canvas.focus(); }
    },
    onCopy: (x, y, w, h, fromX, fromY) => ctx.drawImage(canvas, fromX, fromY, w, h, x, y, w, h),
    onCut: text => { if (text && typeof navigator !== "undefined") navigator.clipboard?.writeText?.(text).catch(() => {}); },
    onError: failed,
  });
  const sendClipboard = text => {
    if (!text) return;
    rfb.cut(text);
    rfb.key("Control", true); rfb.key("v", true); rfb.key("v", false); rfb.key("Control", false);
  };
  view.pasteClipboard = async () => {
    try {
      const text = await navigator.clipboard?.readText?.();
      if (!text) { toast("Clipboard is empty."); return; }
      sendClipboard(text);
    } catch { toast("The clipboard could not be read here. Type it on the screen instead."); }
  };
  const gone = () => { if (!view.alive()) leave(); };
  // Asked from I'm done, it first says what handing back closes. Left by
  // going elsewhere, it hands back only if that closes nothing; otherwise
  // the person keeps control and only the screen is closed: nothing of
  // theirs is closed without their word.
  const leave = async (asked = false) => {
    if (ended) return false;
    ended = true;
    const go = asked ? await readyToHandBack(id) : await closesNothing(id);
    if (!go && asked) { ended = false; return false; }
    detachCanvas();
    if (typeof UIStore !== "undefined") UIStore.patch({ takeoverHeld: false });
    window.removeEventListener("hashchange", gone);
    view.leave = null;
    link.close();
    if (!go) return false;
    try { const r = await Server.computers.handback(id); toast(`Handed back. ${closedNote(r)}${agentName(view.c)} carries on with a fresh look at the screen.`); }
    catch (e) { toast(e.message); showLive(false); view.holding = false; view.done = null; view.c = { ...view.c, controller: view.c.controller || App.me?.id || null }; if (view.alive()) strip(); return false; }
    return true;
  };
  view.leave = leave;
  link = Magnus.displayOpen(id, grant.ticket, grant.protocol_prefix, b => rfb.feed(b), reason => { if (!ended) failed(reason || "The connection to the screen ended."); });
  const at = e => { const r = canvas.getBoundingClientRect(); return [Math.round((e.clientX - r.left) * canvas.width / r.width), Math.round((e.clientY - r.top) * canvas.height / r.height)]; };
  const mask = e => (e.buttons & 1) | (e.buttons & 4 ? 2 : 0) | (e.buttons & 2 ? 4 : 0);
  for (const type of ["mousemove", "mousedown", "mouseup"]) onCanvas(type, e => {
    const [x, y] = at(e);
    // The press is kept from the page, so the browser does not focus the
    // screen itself: it takes the keyboard here, or keys go elsewhere.
    if (type === "mousedown") canvas.focus({ preventScroll: true });
    if (type === "mousedown" && view.recording) {
      view.recordedSteps.push(`Click at (${x}, ${y}) on ${canvas.width}x${canvas.height}`);
    }
    rfb.pointer(x, y, mask(e)); e.preventDefault();
  });
  onCanvas("wheel", e => { const [x, y] = at(e), bit = e.deltaY < 0 ? 8 : 16; rfb.pointer(x, y, bit); rfb.pointer(x, y, 0); e.preventDefault(); }, { passive: false });
  onCanvas("contextmenu", e => e.preventDefault());
  onCanvas("paste", e => { const text = e.clipboardData?.getData?.("text"); if (text) { e.preventDefault(); sendClipboard(text); } });
  for (const [type, down] of [["keydown", true], ["keyup", false]]) onCanvas(type, e => {
    if (down && view.recording) {
      const last = view.recordedSteps.at(-1);
      if (e.key.length === 1) {
        if (last && typeof last === "object" && last.type === "type") last.count++;
        else view.recordedSteps.push({ type: "type", count: 1 });
      } else if (!["Shift", "Control", "Alt", "Meta"].includes(e.key)) {
        view.recordedSteps.push(`Press ${e.key}`);
      }
    }
    // Ctrl+V pastes the person's own clipboard. Sent as keys it pasted the
    // computer's clipboard, and a shell took it as "insert the next key as
    // it is", so Enter came out as ^M.
    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === "v") {
      e.preventDefault();
      if (down) view.pasteClipboard();
      return;
    }
    if (rfb.key(e.key, down)) e.preventDefault();
  });
  // Handing back keeps the last frame on screen as the preview.
  view.done = async () => {
    if (view.recording && typeof view.stopRecording === "function") await view.stopRecording();
    if (!(await leave(true))) return;
    if (view.live) { try { preview.src = canvas.toDataURL(); } catch { /* The next look replaces it. */ } }
    showLive(false);
    view.holding = false;
    view.done = null;
    view.c = { ...view.c, controller: null };
    if (view.alive()) strip();
  };
  window.addEventListener("hashchange", gone);
  strip();
}

// ---------- the file explorer ----------

function computerFiles(body, id, base, hash) {
  let at = FILES_ROOT;
  const q = path => `?path=${encodeURIComponent(path)}`;
  const crumbs = () => { const parts = at.slice(FILES_ROOT.length).split("/").filter(Boolean); let so = FILES_ROOT; return `<button class="link" data-go="${FILES_ROOT}">Files</button>${parts.map(p => { so += `${p}/`; return ` / <button class="link" data-go="${esc(so)}">${esc(p)}</button>`; }).join("")}`; };
  const size = n => n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`;
  const draw = async () => {
    let entries;
    try { ({ entries } = await Server.computers.listing(id, at)); } catch (e) { body.innerHTML = `<p class="muted">${esc(e.message)}</p>`; return; }
    if (!stillAt(hash)) return;
    body.innerHTML = `<div class="row files-bar"><span>${crumbs()}</span><button data-bulk-save disabled>Download selected</button><button data-bulk disabled>Delete selected</button><button class="link" data-save-all>Download everything</button></div>
      ${entries.length ? `<table class="t files"><tbody>${entries.map(f => `<tr data-file="${esc(f.name)}" data-dir="${f.dir ? 1 : ""}">
        <td><input type="checkbox" data-pick aria-label="Select ${esc(f.name)}"></td><td><button class="link" data-browse>${esc(f.name)}${f.dir ? "/" : ""}</button></td>
        <td class="small faint n">${f.dir ? "" : esc(size(f.size))}</td><td class="small faint n">${esc(when(new Date(f.modified * 1000).toISOString()))}</td>
        <td>${f.dir ? "" : `<button class="link" data-save>Download</button>`}</td></tr>`).join("")}</tbody></table>` : `<p class="empty">This folder is empty.</p>`}<div id="file-open"></div>`;
  };
  const pathOf = row => `${at}${row.dataset.file}`;
  const open = async path => {
    const pane = $("#file-open", body);
    let file;
    try { file = await Server.computers.file(id, path); } catch (e) { return toast(e.message); }
    const bytes = bytesOf(file.data_b64);
    let text = null;
    if (bytes.length <= EDITABLE_BYTES) { try { text = new TextDecoder("utf-8", { fatal: true }).decode(bytes); } catch { /* Not text. */ } }
    if (text === null) { pane.innerHTML = `<p class="small muted">${esc(path)} cannot be edited here. Download it to open it.</p>`; return; }
    pane.innerHTML = `<h3>${esc(path)}</h3><textarea id="file-text" rows="16" spellcheck="false"></textarea><div class="row"><button class="primary" data-write>Save</button></div>`;
    $("#file-text", pane).value = text;
    $("[data-write]", pane).onclick = async () => {
      try { await Server.computers.writeFile(id, path, b64Of(new TextEncoder().encode($("#file-text", pane).value))); toast("Saved."); await draw(); } catch (e) { toast(e.message); }
    };
  };
  body.onclick = async e => {
    const go = e.target.closest("[data-go]");
    if (go) { at = go.dataset.go; return draw(); }
    const row = e.target.closest("tr[data-file]");
    if (e.target.closest("[data-browse]") && row) { if (row.dataset.dir) { at = `${pathOf(row)}/`; return draw(); } return open(pathOf(row)); }
    if (e.target.closest("[data-save]") && row) { try { await Magnus.download(`${base}/files/raw${q(pathOf(row))}`, row.dataset.file); toast("Downloaded."); } catch (err) { toast(err.message); } return; }
    if (e.target.closest("[data-pick]")) { const none = !$$("[data-pick]:checked", body).length; $("[data-bulk]", body).disabled = none; $("[data-bulk-save]", body).disabled = none; return; }
    // Many files leave as one archive; nothing picked is the whole volume with its apps.
    const archive = e.target.closest("[data-bulk-save]") ? $$("[data-pick]:checked", body).map(p => { const r = p.closest("tr"); return `${pathOf(r)}${r.dataset.dir ? "/" : ""}`; }) : e.target.closest("[data-save-all]") ? [] : null;
    if (archive) {
      toast("Packing the files…");
      try { const saved = await Magnus.download(`${base}/export?paths=${encodeURIComponent(archive.join("\n"))}`, `${id}-files.tar`); toast(saved ? `Saved to ${saved}.` : "Downloaded."); } catch (err) { toast(err.message); }
      return;
    }
    if (e.target.closest("[data-bulk]")) {
      const rows = $$("[data-pick]:checked", body).map(p => p.closest("tr"));
      if (!await ask(`Delete ${rows.length} item${rows.length === 1 ? "" : "s"}? They are also removed from backups.`, "Delete")) return;
      let failed = 0;
      for (const r of rows) { try { await Server.computers.removeFile(id, pathOf(r)); } catch { failed++; } }
      toast(failed ? `${failed} could not be deleted.` : "Deleted.");
      draw();
    }
  };
  draw();
}

// ---------- secure sign-in, on its card ----------

// Typed here and sent to the browser only: the agent never sees it.
function secureFormCard(i) {
  const d = i.details || {};
  if (!i.can_respond) return `<p class="small faint">Waiting for its person to sign in.</p>`;
  const hasPassword = !!d.password_field;
  const hasTotp = !!d.totp_field;
  return `<form class="secure-form" data-secure="${esc(i.id)}"><div class="what"><div class="field"><span>Site</span>${fieldValue(d.site)}</div></div>
    ${d.username_field ? `<label>Username<input data-username autocomplete="off"></label>` : ""}
    ${hasPassword ? `<label>Password<input type="password" data-password autocomplete="off" required></label>` : ""}
    ${hasTotp ? `<label>One-time code<input data-totp-code inputmode="numeric" autocomplete="one-time-code" placeholder="6-digit code (or save authenticator secret below)"></label>` : ""}
    <label>${hasTotp ? "Authenticator secret (optional, saved to vault)" : "Authenticator secret (optional, otpauth:// or Base32)"}<input type="password" data-totp-secret autocomplete="off" placeholder="otpauth://totp/... or Base32 key"></label>
    <label class="row small"><input type="checkbox" data-remember> Remember this sign-in in the vault</label>
    <div class="row" style="margin-top:12px"><button type="button" class="primary" data-fill>Sign in</button><button type="button" data-item="${esc(i.id)}" data-decision="decline">Decline</button></div></form>`;
}

document.addEventListener("submit", e => { if (e.target.matches("[data-secure], .local-connect")) e.preventDefault(); });

document.addEventListener("click", async e => {
  const button = e.target.closest("[data-fill]");
  if (!button) return;
  const form = button.closest("[data-secure]"), item = App.inbox.find(i => i.id === form.dataset.secure), d = item?.details;
  if (!d) return;
  const username = $("[data-username]", form)?.value.trim();
  const passwordEl = $("[data-password]", form), password = passwordEl ? passwordEl.value : "";
  const totpCodeEl = $("[data-totp-code]", form), totpCode = totpCodeEl ? totpCodeEl.value.trim() : "";
  const totpSecretEl = $("[data-totp-secret]", form), totpSecret = totpSecretEl ? totpSecretEl.value.trim() : "";
  const save = $("[data-remember]", form).checked;
  if (d.password_field && !password) return toast("Enter the password.");
  if (!d.password_field && d.totp_field && !totpCode && !totpSecret) return toast("Enter the one-time code or authenticator secret.");
  button.disabled = true;
  try {
    if (d.username_field && username) await Server.computers.secureForm(d.identity, { target: d.username_field, value: username, submit: false, save: false });
    if (d.password_field) {
      await Server.computers.secureForm(d.identity, {
        target: d.password_field,
        value: password,
        submit: !d.totp_field,
        save,
        username: save && username ? username : undefined,
        totp_secret: totpSecret || undefined,
      });
    }
    if (d.totp_field) {
      await Server.computers.secureForm(d.identity, {
        target: d.totp_field,
        value: totpCode,
        submit: true,
        save: !d.password_field && save,
        totp_secret: totpSecret || undefined,
        is_totp: true,
      });
    }
    if (passwordEl) passwordEl.value = "";
    if (totpCodeEl) totpCodeEl.value = "";
    if (totpSecretEl) totpSecretEl.value = "";
    toast("Signed in. The agent carries on.");
    await refresh();
  } catch (err) { toast(err.message); button.disabled = false; }
});

// The person's own computer's desktop is light or dark as their app is
// (spec rev 145, The desktop). It is told only when they differ. A shared
// project's computer keeps its own look: it has many people and no one theme.
function followDesktopLook() {
  const mode = Theme.look?.mode;
  if (mode !== "light" && mode !== "dark") return;
  for (const c of App.computers || []) {
    if (c.owner?.person !== App.me?.id || (c.role && c.role.kind !== "computer") || c.theme === mode) continue;
    c.theme = mode;
    Server.computers.setTheme(c.id, mode).catch(() => { c.theme = undefined; });
  }
}
window.addEventListener("magnus-theme", followDesktopLook);

/**
 * What a handback closed: what the person started during the takeover is
 * stopped then, so nothing of theirs runs while the agent works.
 * @param {{left_running?: {stopped_count?: number}}} r
 */
const closedNote = r => {
  const n = r?.left_running?.stopped_count || 0;
  return n ? `${n} ${n === 1 ? "program" : "programs"} you started ${n === 1 ? "was" : "were"} closed. ` : "";
};

/**
 * The sheet before handing back: the programs it closes, by name. Without a
 * list (the computer could not say), it says what handing back does anyway.
 * @param {string[] | null} programs
 */
function handBackSheet(programs) {
  const what = programs ? `<p>Handing back closes these programs you opened: <b>${programs.map(esc).join(", ")}</b>. Save your work in them first.</p>` : `<p>The computer could not say what is still open. Handing back closes every program you opened during your takeover. Save your work in them first.</p>`;
  return `<h3>Close what you opened?</h3>${what}<div class="row"><button data-ask="keep">Keep control</button><button class="primary" data-ask="close">Close them and hand back</button></div>`;
}

/** @param {string[] | null} programs @returns {Promise<boolean>} whether to close them and hand back */
function chooseHandBack(programs) {
  return new Promise(done => {
    const d = document.createElement("dialog");
    d.className = "ask";
    d.innerHTML = handBackSheet(programs);
    d.addEventListener("click", e => { const b = e.target.closest("[data-ask]"); if (b) d.close(b.dataset.ask); });
    d.addEventListener("close", () => { d.remove(); done(d.returnValue === "close"); });
    document.body.append(d);
    d.showModal();
    $("[data-ask=keep]", d).focus();
  });
}

/** Whether handing back would close nothing (false when the computer cannot say). @param {string} id */
async function closesNothing(id) {
  try { return !((await Server.computers.handbackCloses(id)).programs || []).length; } catch { return false; }
}

/**
 * Whether "I'm done" goes on: at once when it closes nothing, otherwise
 * only once the person has seen what it closes and agreed.
 * @param {string} id the computer
 */
async function readyToHandBack(id) {
  let programs = null;
  try { programs = (await Server.computers.handbackCloses(id)).programs || []; } catch { /* The sheet says it could not tell. */ }
  return (programs && !programs.length) || chooseHandBack(programs);
}

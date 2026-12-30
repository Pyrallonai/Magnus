// Shared Today Briefing & Staged Draft helpers across #/briefing, #/inbox,
// the side panel (#detail), and the home hero (discover.js).
"use strict";

const BriefingCard = (() => {
  const EDITABLE_KEY_RE = /^(to|cc|bcc|subject|title|body|message|text|content|channel)$/i;
  const MULTI_LINE_KEY_RE = /^(body|message|text|content)$/i;

  /**
   * Normalize `/v1/briefing` (`{ stats, overdue_commitments, ... }`) or flat test payloads.
   * @param {any} b
   */
  function normalize(b) {
    if (!b || typeof b !== "object") return null;
    const st = b.stats && typeof b.stats === "object" ? b.stats : b;
    const needs_count = Number(st.needs_count || 0);
    const staged_count = Number(st.staged_count ?? b.staged_count ?? 0);
    const active_count = Number(st.active_count || 0);
    const completed_24h = Number(st.completed_24h || 0);
    const overdueList = Array.isArray(b.overdue_commitments)
      ? b.overdue_commitments.filter((/** @type {any} */ o) => o && o.overdue !== false)
      : Array.isArray(b.overdue) ? b.overdue : [];
    const overdue_count = Number(st.overdue_count ?? overdueList.length ?? 0);
    const upcoming_schedules = Array.isArray(b.upcoming_schedules) ? b.upcoming_schedules : [];
    const total = needs_count + staged_count + active_count + completed_24h + overdue_count;
    return { needs_count, staged_count, active_count, completed_24h, overdue_count, overdue: overdueList, upcoming_schedules, total };
  }

  /**
   * One-line prose summary of a `/v1/briefing` response.
   * @param {any} brief
   * @param {any[]} [schedules]
   */
  function summary(brief, schedules) {
    const nrm = normalize(brief);
    if (!nrm) return "";
    const pl = (k, one, many) => `${k} ${k === 1 ? one : many}`;
    const parts = [];
    if (nrm.completed_24h) parts.push(`${pl(nrm.completed_24h, "task", "tasks")} finished in the last day`);
    if (nrm.active_count) parts.push(`${pl(nrm.active_count, "task is", "tasks are")} working now`);
    if (nrm.staged_count) parts.push(`${pl(nrm.staged_count, "draft waits", "drafts wait")} to be sent`);
    if (nrm.overdue_count) parts.push(`${pl(nrm.overdue_count, "commitment is", "commitments are")} overdue`);
    const list = Array.isArray(schedules) ? schedules : (typeof App !== "undefined" && Array.isArray(App.schedules) ? App.schedules : []);
    const next = nrm.upcoming_schedules
      .map((/** @type {any} */ u) => ({ ...u, sc: list.find(s => s.id === u.id) }))
      .find((/** @type {any} */ u) => u.sc && !u.sc.system);
    if (next) parts.push(`next up: ${next.sc.title || "a routine"}${next.next && typeof until === "function" ? ` ${until(next.next)}` : ""}`);
    if (!parts.length) return "";
    const s = parts.join(" · ");
    return s.charAt(0).toUpperCase() + s.slice(1) + ".";
  }

  /**
   * Compact Briefing card for `#/inbox` and the activity feed.
   * @param {any} raw
   */
  function compactHtml(raw) {
    const b = normalize(raw);
    if (!b || !b.total) return "";
    const stat = (n, lbl, attrs) => n ? `<a class="briefing-stat" ${attrs}><strong>${n}</strong><span>${esc(lbl)}</span></a>` : "";
    const stats = [
      stat(b.needs_count, "waiting", 'href="#/inbox" data-open="needs"'),
      stat(b.staged_count, "drafts", 'href="#/inbox" data-open="needs"'),
      stat(b.active_count, "running", 'href="#/tasks"'),
      stat(b.completed_24h, "done 24h", 'href="#/tasks"'),
      stat(b.overdue_count, "overdue", 'href="#/settings/memory"'),
    ].filter(Boolean).join("");
    const overdue = b.overdue.length
      ? `<ul class="small muted" style="margin:8px 0 0;padding-left:16px">${b.overdue.slice(0, 3).map((/** @type {any} */ o) => `<li><strong>${esc(o.what || "Promise")}</strong>${o.to ? ` · ${esc(o.to)}` : ""}${o.by && typeof when === "function" ? ` <span class="faint">(due ${esc(when(o.by))})</span>` : ""}</li>`).join("")}</ul>`
      : "";
    return `<section class="card flat briefing-card" data-briefing><div class="spread"><strong class="small">Briefing</strong><a class="small" href="#/briefing">Open Today →</a></div><div class="briefing-stats">${stats}</div>${overdue}</section>`;
  }

  /**
   * Compact Today strip for `Discover.heroHtml()` when items wait on the signed-in person.
   */
  function todayHeroHtml() {
    if (typeof App === "undefined") return "";
    const b = normalize(App.briefing);
    const waiting = b ? b.needs_count : (typeof needsMe === "function" ? needsMe().length : 0);
    const staged = Array.isArray(App.staged) && App.staged.length ? App.staged.length : (b ? b.staged_count : 0);
    const noticed = Number(App.noticedCount || 0);
    const overdue = b ? b.overdue_count : 0;
    const done24h = b ? b.completed_24h : 0;
    if (!(waiting + staged + noticed + overdue + done24h)) return "";
    const pill = (n, lbl, href) => n ? `<a class="briefing-stat" href="${href}"><strong>${n}</strong><span>${esc(lbl)}</span></a>` : "";
    const pills = [
      pill(waiting, waiting === 1 ? "decision waiting" : "decisions waiting", "#/inbox"),
      pill(staged, staged === 1 ? "draft to send" : "drafts to send", "#/briefing"),
      pill(noticed, "noticed about you", "#/you"),
      pill(overdue, "overdue", "#/briefing"),
      pill(done24h, "done 24h", "#/briefing"),
    ].filter(Boolean).join("");
    return `<section class="card flat briefing-card" data-today-hero style="margin:12px 0 0">
      <div class="spread"><strong class="small">Today at a glance</strong><a class="small" href="#/briefing">Open Morning Briefing →</a></div>
      <div class="briefing-stats">${pills}</div>
    </section>`;
  }

  /**
   * Extract editable `[key, stringValue]` pairs for a staged draft (`st.shown` + `st.input`).
   * @param {any} st
   * @returns {Array<[string, string]>}
   */
  function editableFields(st) {
    /** @type {Map<string, string>} */
    const map = new Map();
    const rec = st?.shown?.recipients;
    if (rec && typeof rec === "object") {
      for (const k of ["to", "cc", "bcc"]) {
        if (!(k in rec)) continue;
        const arr = Array.isArray(rec[k]) ? rec[k].filter(Boolean) : [];
        if (arr.length || k === "to" || k === "cc") map.set(k, arr.join(", "));
      }
    }
    const cnt = st?.shown?.content;
    if (cnt && typeof cnt === "object") {
      for (const [k, v] of Object.entries(cnt)) {
        if (EDITABLE_KEY_RE.test(k) && typeof v === "string") map.set(k, v);
      }
    }
    const inp = st?.input && typeof st.input === "object" ? st.input : {};
    for (const [k, v] of Object.entries(inp)) {
      if (!EDITABLE_KEY_RE.test(k)) continue;
      if (typeof v === "string") map.set(k, v);
      else if (Array.isArray(v) && v.every(x => typeof x === "string")) map.set(k, v.join(", "));
    }
    return [...map.entries()];
  }

  /**
   * Handle a click on `button[data-staged-act]` inside `root` (`#detail`, `#/briefing`, `#/inbox`).
   * Returns `true` when handled.
   * @param {MouseEvent} e
   * @param {ParentNode} root
   * @param {() => Promise<any>|any} [after]
   */
  async function resolveStagedClick(e, root, after) {
    const t = /** @type {?HTMLElement} */ (e && typeof e.target === "object" ? /** @type {any} */ (e.target) : null);
    const graceBtn = /** @type {?HTMLButtonElement} */ (t?.closest?.("button[data-grace-op]") || null);
    if (graceBtn) {
      const stId = graceBtn.dataset.id || "";
      const op = /** @type {"cancel"|"send_now"|"edit"} */ (graceBtn.dataset.graceOp || "cancel");
      const rev = Number(graceBtn.dataset.rev || "0");
      /** @type {Record<string, any>} */
      const payload = { command_id: `ui_grace_${stId}_${op}_${Date.now()}`, expected_revision: rev, operation: op };
      if (op === "edit") {
        const card = graceBtn.closest?.("[data-staged]") || root;
        /** @type {Record<string, string>} */
        const edited = {};
        for (const el of card.querySelectorAll?.("[data-staged-field]") || []) {
          const inp = /** @type {HTMLInputElement|HTMLTextAreaElement} */ (el);
          const k = inp.dataset.stagedField;
          if (k && inp.value !== (inp.dataset.orig ?? "")) edited[k] = inp.value;
        }
        if (!Object.keys(edited).length) {
          if (typeof toast === "function") toast("Change a field first to edit.");
          return true;
        }
        payload.edited_input = edited;
      }
      graceBtn.disabled = true;
      try {
        const res = await Server.staged.grace(stId, payload);
        if (typeof toast === "function") {
          toast(op === "cancel" ? "Scheduled send cancelled." : op === "edit" ? "Saved edit and held for review." : res?.executed ? "Sent now." : (res?.why || "Updated."));
        }
        if (typeof refresh === "function") await refresh();
        if (after) await after();
      } catch (err) {
        if (typeof toast === "function") toast(/** @type {Error} */ (err).message);
        graceBtn.disabled = false;
      }
      return true;
    }
    const gradBtn = /** @type {?HTMLButtonElement} */ (t?.closest?.("button[data-staged-graduate]") || null);
    if (gradBtn) {
      const stId = gradBtn.dataset.id || "";
      const scope = gradBtn.dataset.scope || "recipient";
      const graceSecs = Number(gradBtn.dataset.graceSecs || "300");
      const graduatedDestination = gradBtn.dataset.destination || "";
      gradBtn.disabled = true;
      try {
        const res = await Server.staged.resolve(stId, {
          outcome: "sent",
          scope,
          grace_window_secs: graceSecs,
          ...(graduatedDestination ? { graduated_destination: graduatedDestination } : {}),
        });
        if (typeof toast === "function") {
          toast(res?.grant_id ? "Sent and saved standing rule with undo window." : (res?.executed ? "Draft sent." : "Draft resolved."));
        }
        if (typeof refresh === "function") await refresh();
        if (after) await after();
      } catch (err) {
        if (typeof toast === "function") toast(/** @type {Error} */ (err).message);
        gradBtn.disabled = false;
      }
      return true;
    }
    const stagedBtn = /** @type {?HTMLButtonElement} */ (t?.closest?.("button[data-staged-act]") || null);
    if (!stagedBtn) return false;
    const stId = stagedBtn.dataset.id || "";
    const cardEl = stagedBtn.closest?.("[data-staged]") || root;
    const rawAct = stagedBtn.dataset.stagedAct || "sent";
    const scopeEl = /** @type {?HTMLSelectElement} */ (cardEl?.querySelector?.("[data-staged-scope]") || null);
    const scope = scopeEl?.value || "once";
    /** @type {Record<string, string>} */
    const edited = {};
    const fields = cardEl?.querySelectorAll ? Array.from(cardEl.querySelectorAll("[data-staged-field]")) : [];
    for (const inp of /** @type {Array<HTMLInputElement|HTMLTextAreaElement>} */ (fields)) {
      const key = inp.dataset?.stagedField;
      if (key && inp.value !== (inp.dataset.orig ?? "")) edited[key] = inp.value;
    }
    const hasEdits = Object.keys(edited).length > 0;
    const outcome = rawAct === "sent" && hasEdits ? "edited" : rawAct;
    stagedBtn.disabled = true;
    try {
      const res = await Server.staged.resolve(stId, { outcome, scope, ...(hasEdits ? { edited_input: edited } : {}) });
      if (typeof toast === "function") {
        toast(rawAct === "discarded" ? "Draft discarded." : res?.approved ? "Approved. It goes at its time." : res?.executed ? "Draft sent." : "Draft resolved.");
      }
      if (typeof refresh === "function") await refresh();
      if (after) await after();
    } catch (err) {
      if (typeof toast === "function") toast(/** @type {Error} */ (err).message);
      stagedBtn.disabled = false;
    }
    return true;
  }

  return { normalize, summary, compactHtml, todayHeroHtml, editableFields, resolveStagedClick, MULTI_LINE_KEY_RE };
})();

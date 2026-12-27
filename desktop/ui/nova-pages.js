// Full-stage Morning Briefing & Quiet Routines view (#/briefing) for Magnus.
"use strict";

const NovaPages = (() => {
  // How long the Briefing's snooze keeps notifications quiet.
  const BRIEF_SNOOZE_MINUTES = 120;
  // The briefing's summary, written from what /v1/briefing reports: what
  // finished in the last day, what is staged, commitments overdue and the
  // next routine. Nothing to say gives no summary.
  function briefSummary(brief) {
    if (typeof BriefingCard !== "undefined") return BriefingCard.summary(brief, App.schedules);
    const st = brief?.stats;
    if (!st) return "";
    const n = (k, one, many) => `${k} ${k === 1 ? one : many}`;
    const parts = [];
    if (st.completed_24h) parts.push(`${n(st.completed_24h, "task", "tasks")} finished in the last day`);
    if (st.active_count) parts.push(`${n(st.active_count, "task is", "tasks are")} working now`);
    if (st.staged_count) parts.push(`${n(st.staged_count, "draft waits", "drafts wait")} to be sent`);
    if (st.overdue_count) parts.push(`${n(st.overdue_count, "commitment is", "commitments are")} overdue`);
    const next = (brief.upcoming_schedules || []).map(u => ({ ...u, sc: (App.schedules || []).find(s => s.id === u.id) })).find(u => u.sc && !u.sc.system);
    if (next) parts.push(`next up: ${next.sc.title || "a routine"}${next.next && typeof until === "function" ? ` ${until(next.next)}` : ""}`);
    if (!parts.length) return "";
    const s = parts.join(" · ");
    return s.charAt(0).toUpperCase() + s.slice(1) + ".";
  }

  async function showBriefing(main) {
    if (typeof closePanel === "function" && Panel?.what) closePanel(false);
    App.thread = null;
    if (typeof sidebar === "function") sidebar();

    const draw = async () => {
      const pending = typeof needsMe === "function" ? needsMe() : [];
      const staged = Array.isArray(App.staged) ? App.staged : [];
      // The person's own routines that still run: a system schedule (the
      // retired heartbeat) or an ended one is not a routine to run.
      const scheds = (App.schedules || []).filter(s => !s.deleted && !s.ended && !s.system);
      let brief = null, spend = null, commitments = [], suggestions = [], onIt = [], telemetry = null;
      try {
        if (typeof Server !== "undefined" && Server.call) {
          const [b, sp, cmt, sug, ow, tel] = await Promise.all([
            Server.call("GET", "/v1/briefing"),
            Server.spend?.get?.().catch(() => null),
            Server.memory?.commitments?.().catch(() => null),
            Server.rules?.suggestions?.().catch(() => null),
            Server.memory?.openWork?.().catch(() => null),
            Server.telemetry?.objectives?.().catch(() => null),
          ]);
          brief = b;
          spend = sp;
          commitments = (cmt?.commitments || []).filter(c => c.status === "open").slice(0, 5);
          suggestions = (sug?.suggestions || []).slice(0, 4);
          onIt = (ow?.open_work || []).slice(0, 8);
          telemetry = tel;
        }
      } catch { /* optional endpoint */ }
      const dnd = typeof Notices !== "undefined" && Notices.isDnd?.();
      const usd = v => `$${Number(v || 0).toFixed(2)}`;
      const spendCard = spend && Number.isFinite(spend.spent_usd)
        ? `<div class="card"><span class="small muted">Spend This Month</span><strong class="nova-metric-val">${esc(usd(spend.spent_usd))}</strong><span class="small muted">${Number.isFinite(spend.limit_usd) ? `of ${esc(usd(spend.limit_usd))} limit` : "No limit set"}</span></div>`
        : "";
      const ecrCard = telemetry && typeof telemetry.ecr_pct === "number"
        ? `<div class="card" data-brief-ecr><span class="small muted">Autonomous Completion</span><strong class="nova-metric-val">${esc(String(Math.round(telemetry.ecr_pct)))}%</strong><span class="small muted">${esc(String(telemetry.autonomous_completed_objectives || 0))} of ${esc(String(telemetry.completed_objectives || 0))} completed hands-free</span></div>`
        : "";

      const graceStaged = staged.filter(st => !!st.grace);
      const reviewStaged = staged.filter(st => !st.grace);

      const headline = pending.length
        ? `${pending.length} ${pending.length === 1 ? "decision waits" : "decisions wait"} on you`
        : reviewStaged.length
          ? `${reviewStaged.length} ${reviewStaged.length === 1 ? "staged draft waits" : "staged drafts wait"} to be sent`
          : "All quiet — nothing needs your attention";

      const batchIds = typeof batchableApprovals === "function" ? batchableApprovals(pending) : [];
      const approvalsHtml = pending.length && typeof askCard === "function"
        ? `<section class="nova-brief-sec" data-brief-approvals>
            <div class="spread"><h2>Needs 1 decision</h2>${batchIds.length >= 2 ? `<button type="button" class="primary small" data-brief-batch>Allow all ${batchIds.length}</button>` : ""}</div>
            <div class="stack">${pending.slice(0, 3).map(i => `<div class="card flat">${askCard(i, i.can_respond !== false)}</div>`).join("")}</div>
            ${pending.length > 3 ? `<p class="small"><a href="#/inbox">View all ${pending.length} waiting in Inbox →</a></p>` : ""}
          </section>`
        : "";

      const stagedHtml = reviewStaged.length && typeof stagedDraftCard === "function"
        ? `<section class="nova-brief-sec" data-brief-staged>
            <h2>Staged drafts ready to send</h2>
            <div class="stack">${reviewStaged.slice(0, 5).map(st => stagedDraftCard(st)).join("")}</div>
          </section>`
        : "";

      const graceHtml = graceStaged.length && typeof stagedDraftCard === "function"
        ? `<section class="nova-brief-sec" data-brief-grace>
            <h2>Auto-sending with undo window</h2>
            <div class="stack">${graceStaged.slice(0, 5).map(st => stagedDraftCard(st)).join("")}</div>
          </section>`
        : "";

      const trustHtml = suggestions.length
        ? `<section class="nova-brief-sec" data-brief-trust>
            <h2>Suggested standing rules</h2>
            <div class="stack">${suggestions.map((sg, idx) => `<div class="card flat spread" data-brief-sug="${idx}"><div>
              <strong>${esc(sg.tool.replace(/^[^_]+__/, "").replace(/_/g, " "))}</strong> in <span class="mono">${esc(sg.connector)}</span> → <span class="mono">${esc(sg.destination)}</span>
              <div class="small muted">Approved ${esc(String(sg.count))} times</div></div>
              <button type="button" class="primary small" data-brief-graduate="${idx}">Allow with 5m undo</button></div>`).join("")}</div>
          </section>`
        : "";

      const DAY_MS = 24 * 60 * 60 * 1000;
      const done24h = (App.tasks || []).filter(t => t.status === "completed" && !t.routine && !t.system && t.ended_at && (Date.now() - Date.parse(t.ended_at)) < DAY_MS).slice(0, 5);
      const completedHtml = done24h.length
        ? `<section class="nova-brief-sec" data-brief-completed>
            <h2>Done for you (last 24 hours)</h2>
            <div class="stack">${done24h.map(t => `<a class="card flat spread" href="#/task/${enc(t.task_id)}"><div>
              <strong>${esc(t.title || "Completed task")}</strong>
              ${t.summary ? `<div class="small muted">${esc(String(t.summary).split("\n")[0].slice(0, 140))}</div>` : ""}</div>
              <span class="small muted num">${t.receipts_count ? `${t.receipts_count} verified` : "Done"}</span></a>`).join("")}</div>
          </section>`
        : "";

      const commitmentsHtml = commitments.length
        ? `<section class="nova-brief-sec" data-brief-commitments>
            <h2>Open commitments</h2>
            <div class="stack">${commitments.map(c => `<div class="card flat spread" data-brief-cmt="${esc(c.id)}"><div>
              <strong>${esc(c.what || "")}</strong>
              <div class="small muted">${c.to ? `For ${esc(c.to)}` : ""}${c.by ? `${c.to ? " · " : ""}By ${esc(c.by)}` : ""}</div></div>
              <button type="button" class="small" data-brief-cmt-done="${esc(c.id)}">Mark done</button></div>`).join("")}</div>
          </section>`
        : "";

      const onItLine = (/** @type {any} */ w) => {
        const parts = [];
        if (w.paused) parts.push("Paused");
        else if (w.status === "needs_you") parts.push(w.blocker?.summary ? `Blocked: ${w.blocker.summary}` : "Needs 1 decision");
        else if (w.waiting_from) parts.push(`Waiting on ${w.waiting_from}`);
        else if (w.waiting_app) parts.push(`Waiting on a reply in ${w.waiting_app}`);
        else parts.push("Active");
        if (w.by) parts.push(`by ${w.by}`);
        if (w.channel_origin?.channel) parts.push(`via ${w.channel_origin.channel}`);
        return parts.join(" · ");
      };
      const branchesHtml = (/** @type {any} */ w) => Array.isArray(w.branches) && w.branches.length
        ? `<div class="row" style="margin-top:4px;flex-wrap:wrap;gap:4px">${w.branches.map(b => `<span class="chip small">${esc(b.label || b.branch_id)} · ${esc(b.status || "active")}</span>`).join("")}</div>`
        : "";
      const onItHtml = onIt.length
        ? `<section class="nova-brief-sec" data-brief-open-work>
            <h2>In flight</h2>
            <div class="stack">${onIt.map(w => `<div class="card flat spread" data-brief-ow="${esc(w.id)}" data-ow-rev="${esc(String(w.revision || 0))}"><div>
              <strong>${esc(w.what || "")}</strong>
              <div class="small muted">${esc(onItLine(w))}</div>
              ${branchesHtml(w)}</div>
              <div class="row" style="flex-wrap:wrap">
                <button type="button" class="small" data-ow-details="${esc(w.id)}">Details</button>
                <button type="button" class="small" data-ow-op="${w.paused ? "resume" : "pause"}" data-ow-id="${esc(w.id)}" data-ow-rev="${esc(String(w.revision || 0))}">${w.paused ? "Resume" : "Pause"}</button>
                <button type="button" class="small" data-ow-op="take_over" data-ow-id="${esc(w.id)}" data-ow-rev="${esc(String(w.revision || 0))}">Take over</button>
                <button type="button" class="small" data-ow-op="cancel" data-ow-id="${esc(w.id)}" data-ow-rev="${esc(String(w.revision || 0))}">Cancel</button>
              </div><div class="small muted" data-ow-detail-pane="${esc(w.id)}" hidden></div></div>`).join("")}</div>
          </section>`
        : "";

      const routineRows = scheds.length
        ? scheds.map(s => `<div class="nova-routine-row" data-routine-id="${esc(s.id)}">
            <div class="nova-routine-main">
              <strong>${esc(s.title || s.name || "Routine")}</strong>
              <span class="small muted">${esc(typeof rule === "function" ? rule(s) : (s.daily_at || "Scheduled"))}${s.paused ? " · Paused" : s.next ? ` · Next ${esc(typeof until === "function" ? until(s.next) : s.next)}` : ""}</span>
            </div>
            <div class="row">
              <button type="button" class="small" data-routine-dry="${esc(s.id)}">Dry run</button>
              ${s.paused ? "" : `<button type="button" class="primary small" data-routine-run="${esc(s.id)}">Run now</button>`}
            </div>
          </div>`).join("")
        : `<p class="empty">No quiet routines scheduled yet. Ask Magnus to run any check on a schedule.</p>`;

      const summary = briefSummary(brief);
      const summaryHtml = summary
        ? `<p class="nova-brief-summary">${esc(summary)}</p>`
        : "";
      const mbChan = App.prefs?.morning_brief_channel || "none";

      paint(main, `<div class="nova-briefing-page">
        <header class="nova-brief-head">
          <div>
            <span class="small muted">Outcome Cockpit</span>
            <h1>${esc(headline)}</h1>
            ${summaryHtml}
          </div>
          <div class="row" style="flex-wrap:wrap">
            <label class="small muted">Morning brief
              <select data-brief-channel aria-label="Morning brief delivery">
                <option value="none"${mbChan === "none" ? " selected" : ""}>In-app only</option>
                <option value="slack"${mbChan === "slack" ? " selected" : ""}>Slack</option>
                <option value="telegram"${mbChan === "telegram" ? " selected" : ""}>Telegram</option>
              </select>
            </label>
            <button type="button" class="small" data-brief-dnd aria-pressed="${dnd ? "true" : "false"}">${dnd ? "Turn notifications back on" : "Snooze notifications 2h"}</button>
            ${pending.length ? `<a class="button primary small" href="#/inbox">Review ${pending.length} waiting</a>` : ""}
          </div>
        </header>
        <div class="nova-brief-metrics">
          <div class="card"><span class="small muted">Needs 1 Decision</span><strong class="nova-metric-val">${pending.length}</strong><span class="small muted">${pending.length ? "Waiting for your approval" : "Queue clear"}</span></div>
          ${ecrCard}
          <div class="card"><span class="small muted">Quiet Routines</span><strong class="nova-metric-val">${scheds.length}</strong><span class="small muted">Run silently in background</span></div>
          ${spendCard}
        </div>
        ${approvalsHtml}
        ${stagedHtml}
        ${graceHtml}
        ${trustHtml}
        ${onItHtml}
        ${completedHtml}
        ${commitmentsHtml}
        <section class="nova-brief-sec">
          <h2>Quiet Routines</h2>
          <div class="nova-routine-list">${routineRows}</div>
        </section>
      </div>`);

      main.onchange = async e => {
        const sel = /** @type {?HTMLSelectElement} */ (e.target?.closest?.("[data-brief-channel]") || null);
        if (sel && Server.preferences?.set) {
          try {
            App.prefs = await Server.preferences.set({ morning_brief_channel: sel.value });
            toast(sel.value === "none" ? "Morning brief stays in-app." : `Morning brief will send on ${sel.value === "slack" ? "Slack" : "Telegram"}.`);
          } catch (err) { toast(err.message); }
        }
      };

      main.onclick = async e => {
        const t = /** @type {HTMLElement} */ (e.target);
        if (typeof BriefingCard !== "undefined" && await BriefingCard.resolveStagedClick(e, main, draw)) {
          return;
        }
        if (t.closest?.("[data-brief-dnd]") && typeof Notices !== "undefined") {
          const on = Notices.isDnd();
          Notices.snooze(on ? 0 : BRIEF_SNOOZE_MINUTES);
          toast(on ? "Notifications are back on." : "Notifications snoozed for 2 hours. Approvals still wait in Inbox.");
          await draw();
          return;
        }
        const decideBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-item][data-decision]"));
        if (decideBtn && typeof respond === "function") {
          await respond(decideBtn, main);
          await draw();
          return;
        }
        if (t.closest?.("[data-brief-batch]") && batchIds.length) {
          const b = /** @type {HTMLButtonElement} */ (t.closest("[data-brief-batch]"));
          b.disabled = true;
          try {
            await Server.inbox.batch(batchIds, { decision: "approve", scope: "once" });
            toast(`Allowed ${batchIds.length} items.`);
            if (typeof refresh === "function") await refresh();
            await draw();
          } catch (err) { toast(err.message); b.disabled = false; }
          return;
        }
        const gradBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-brief-graduate]"));
        if (gradBtn) {
          const sg = suggestions[Number(gradBtn.dataset.briefGraduate)];
          if (!sg) return;
          gradBtn.disabled = true;
          try {
            await Server.rules.save(null, { connector: sg.connector, tool: sg.tool, destinations: [sg.destination], effect: "allow", words: sg.words, grace_window_secs: 300, tier: 2 });
            toast("Standing rule saved with 5-minute undo window.");
            await draw();
          } catch (err) { toast(err.message); gradBtn.disabled = false; }
          return;
        }
        const owDetailBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-ow-details]"));
        if (owDetailBtn && Server.memory?.getOpenWork) {
          const wid = owDetailBtn.dataset.owDetails || "";
          const pane = /** @type {?HTMLElement} */ (main.querySelector?.(`[data-ow-detail-pane="${wid}"]`) || null);
          if (pane && !pane.hidden) {
            pane.hidden = true;
            return;
          }
          try {
            const detail = await Server.memory.getOpenWork(wid);
            if (pane) {
              const evs = Array.isArray(detail.evidence_refs) ? detail.evidence_refs.length : 0;
              const deps = Array.isArray(detail.dependent_operations) ? detail.dependent_operations.length : 0;
              pane.textContent = `Rev ${detail.revision ?? 0} · ${evs} evidence ref${evs === 1 ? "" : "s"} · ${deps} active wait${deps === 1 ? "" : "s"}`;
              pane.hidden = false;
            }
          } catch (err) { toast(err.message); }
          return;
        }
        const owOpBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-ow-op]"));
        if (owOpBtn) {
          const wid = owOpBtn.dataset.owId || "";
          const op = /** @type {"pause"|"resume"|"cancel"|"take_over"} */ (owOpBtn.dataset.owOp || "cancel");
          const rev = Number(owOpBtn.dataset.owRev || "0");
          owOpBtn.disabled = true;
          try {
            await Server.memory.patchOpenWork(wid, { command_id: `ui_ow_${wid}_${op}_${Date.now()}`, expected_revision: rev, operation: op });
            toast(op === "pause" ? "Work paused." : op === "resume" ? "Work resumed." : op === "take_over" ? "Taken over by you." : "Work cancelled.");
            await draw();
          } catch (err) { toast(err.message); owOpBtn.disabled = false; }
          return;
        }
        const owBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-brief-ow-drop]"));
        if (owBtn) {
          owBtn.disabled = true;
          try {
            await Server.memory.dropOpenWork(owBtn.dataset.briefOwDrop);
            toast("Magnus stopped on it.");
            await draw();
          } catch (err) { toast(err.message); owBtn.disabled = false; }
          return;
        }
        const cmtBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-brief-cmt-done]"));
        if (cmtBtn) {
          cmtBtn.disabled = true;
          try {
            await Server.memory.updateCommitment(cmtBtn.dataset.briefCmtDone, { status: "done" });
            toast("Marked done.");
            await draw();
          } catch (err) { toast(err.message); cmtBtn.disabled = false; }
          return;
        }
        if (t.closest?.("[data-dry-dismiss]")) {
          t.closest("[data-dry-preview]")?.remove();
          return;
        }
        const runBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-routine-run]"));
        if (runBtn) {
          const id = runBtn.dataset.routineRun || "";
          runBtn.disabled = true;
          try {
            await Server.schedules.run(id);
            toast("Routine started.");
            if (typeof refresh === "function") await refresh();
            await draw();
          } catch (err) { toast(err.message); runBtn.disabled = false; }
          return;
        }
        const dryBtn = /** @type {?HTMLButtonElement} */ (t.closest?.("[data-routine-dry]"));
        if (dryBtn) {
          const id = dryBtn.dataset.routineDry || "";
          dryBtn.disabled = true;
          try {
            const r = await Server.schedules.run(id, { dry_run: true });
            const full = String(r?.prompt_preview || "").trim();
            const what = full.split("\n")[0].slice(0, 160);
            const row = dryBtn.closest?.("[data-routine-id]");
            row?.parentElement?.querySelector(`[data-dry-preview="${CSS.escape(id)}"]`)?.remove();
            if (row && typeof document !== "undefined") {
              const box = document.createElement("div");
              box.className = "card flat";
              box.setAttribute("data-dry-preview", id);
              box.innerHTML = `<div class="spread"><strong>${r?.would_run === false ? "Dry run · Paused (would not run)" : "Dry run preview · Nothing started"}</strong><button type="button" class="link small" data-dry-dismiss>Dismiss</button></div>
                ${full ? `<p class="small muted">${esc(full)}</p>` : ""}`;
              row.insertAdjacentElement("afterend", box);
            }
            toast(r?.would_run === false ? "Dry run: this routine is paused, so it would not run now." : `Dry run, nothing started: it would ask “${what}”.`);
          } catch (err) { toast(err.message); }
          dryBtn.disabled = false;
        }
      };
    };

    await draw();
  }

  return { showBriefing };
})();

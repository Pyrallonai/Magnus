// Admin › Rules (spec rev 141): workspace rules (allow, ask first or block)
// that cap every person's own rules, and whether Auto Review acts for the
// workspace. A workspace rule is checked as one of each person's, so its
// block and its ask first win over anyone's allow. The policy layers in
// Cedar are below, folded, for the admin who writes them.
"use strict";

/**
 * @typedef {{effect: "allow"|"ask"|"block", connector: string, tool: string, destinations: string[], words: ?string, by: string}} WorkspaceRule
 * @typedef {{rules: Array<{id: string, rule: WorkspaceRule}>, auto_review: {acts: boolean, set_here: boolean, config: boolean}}} AdminRules
 */

const WORKSPACE_RULE_EFFECTS = [["block", "Block"], ["ask", "Ask first"], ["allow", "Allow"]];

/** A rule as a sentence. @param {WorkspaceRule} r */
function ruleText(r) {
  const what = r.tool ? `${r.tool} in ${r.connector}` : `anything in ${r.connector}`;
  const where = r.destinations?.length ? ` to ${r.destinations.join(", ")}` : "";
  return `${WORKSPACE_RULE_EFFECTS.find(([e]) => e === r.effect)?.[1] || r.effect}: ${what}${where}`;
}

/** @param {AdminRules} v */
function rulesHtml(v) {
  const ar = v.auto_review || { acts: true, set_here: false, config: true };
  return `<h2>Rules</h2>
    <section class="card" data-auto-review><h3>Auto Review</h3>
      <label><input type="checkbox" data-auto-review-acts${ar.acts ? " checked" : ""}> Auto Review clears actions on its own for the workspace</label>
      <p class="small muted">Off, it still reviews every action that leaves a computer, and what it would allow asks the person first unless something they set up covers it.${ar.set_here ? "" : " Now as the server's config says."}</p></section>
    <h3>Workspace rules</h3>
    <p class="small muted">They apply to everyone. A block or ask first here wins over anyone's own allow.</p>
    ${v.rules?.length ? `<ul class="admin-rules" data-rules>${v.rules.map(({ id, rule }) => `<li data-rule="${esc(id)}"><span class="chip${rule.effect === "block" ? " bad" : ""}">${esc(ruleText(rule))}</span>${rule.words ? ` <span class="small">"${esc(rule.words)}"</span>` : ""} <button class="link" data-rule-remove>Remove</button></li>`).join("")}</ul>` : `<p class="small muted" data-rules>No workspace rules yet.</p>`}
    <form class="row" data-rule-new>
      <select name="effect" aria-label="What it does">${WORKSPACE_RULE_EFFECTS.map(([e, l]) => `<option value="${e}">${esc(l)}</option>`).join("")}</select>
      <input name="connector" placeholder="Connector, e.g. gmail" aria-label="Connector" required>
      <input name="tool" placeholder="Tool (any)" aria-label="Tool">
      <input name="destinations" placeholder="Destinations, comma-separated (any)" aria-label="Destinations">
      <input name="words" placeholder="In your words" aria-label="In your words">
      <button class="primary">Add rule</button>
    </form>
    <details data-policy><summary>The policy, in Cedar</summary><div data-policy-body><p class="small muted">Loading…</p></div></details>`;
}

/** The org layer's history, validated rollout presets, and a draft to test and apply. @param {HTMLElement} box */
async function rulesPolicy(box) {
  const [sets, history, tplRes] = await Promise.all([
    Server.admin.policy(),
    Server.admin.policyHistory("org"),
    Server.admin.policyTemplates?.().catch(() => ({ templates: [] })) || Promise.resolve({ templates: [] }),
  ]);
  const org = (sets.sets || []).find(s => s.id === "org") || {};
  const templates = Array.isArray(tplRes?.templates) ? tplRes.templates : [];
  const tplBar = templates.length
    ? `<div class="row" style="flex-wrap:wrap;margin-bottom:8px" data-policy-templates>
        <span class="small muted">Rollout presets:</span>
        ${templates.map(t => `<button type="button" class="small" data-policy-tpl="${esc(t.id)}" title="${esc(t.summary || "")}">${esc(t.title || t.id)}</button>`).join("")}
      </div>`
    : "";
  paint(box, `${tplBar}<p class="small muted" data-policy-tpl-meta hidden></p><form class="stack" data-policy-form>
      <textarea name="cedar" rows="10" class="mono" aria-label="The organisation's policy">${esc(org.draft ?? org.live ?? "")}</textarea>
      <div class="row"><button type="button" data-policy-draft>Save draft</button><button class="primary" type="submit">Apply</button></div></form>
    <h4>History</h4><ul class="small">${(history.versions || []).slice(-10).reverse().map(h => `<li>Version ${esc(h.version)} by ${esc(h.by || "")}, ${esc(when(h.at))}</li>`).join("") || "<li class=muted>No versions yet.</li>"}</ul>`);
  const form = /** @type {HTMLFormElement} */ ($("[data-policy-form]", box));
  const area = /** @type {?HTMLTextAreaElement} */ ($("textarea[name=\"cedar\"]", form));
  const metaEl = /** @type {?HTMLElement} */ ($("[data-policy-tpl-meta]", box));
  /** @type {any} */
  let selectedTpl = null;
  for (const btn of (typeof box.querySelectorAll === "function" ? box.querySelectorAll("[data-policy-tpl]") : [])) {
    /** @type {HTMLButtonElement} */ (btn).onclick = () => {
      const tpl = templates.find(t => t.id === btn.getAttribute("data-policy-tpl"));
      if (tpl && area) {
        selectedTpl = tpl;
        area.value = tpl.cedar || "";
        if (metaEl) {
          const graceLabel = Number.isFinite(tpl.recommended_grace_window_secs) ? `${Math.round(tpl.recommended_grace_window_secs / 60)}m (${tpl.recommended_grace_window_secs}s)` : "5m";
          metaEl.textContent = `${tpl.title}: sets Auto Review ${tpl.auto_review_acts ? "On" : "Off"} · Recommended standing-rule undo window: ${graceLabel}.`;
          metaEl.hidden = false;
        }
        toast(`Loaded preset: ${tpl.title}. Review and click Apply to activate.`);
      }
    };
  }
  const cedar = () => String(new FormData(form).get("cedar") || "");
  $("[data-policy-draft]", box).onclick = () => Server.admin.draftPolicy("org", cedar()).then(() => toast("Draft saved."), e => e.cancelled || toast(e.body?.error || e.message));
  form.onsubmit = async e => {
    e.preventDefault();
    try {
      const text = cedar();
      await Server.admin.applyPolicy("org", text);
      if (selectedTpl && text.trim() === String(selectedTpl.cedar || "").trim() && typeof selectedTpl.auto_review_acts === "boolean" && Server.admin.setAutoReview) {
        await Server.admin.setAutoReview(selectedTpl.auto_review_acts);
        const chk = typeof document !== "undefined" ? /** @type {?HTMLInputElement} */ (document.querySelector("[data-auto-review-acts]")) : null;
        if (chk) chk.checked = selectedTpl.auto_review_acts;
      }
      toast("Applied.");
    } catch (err) {
      if (!err.cancelled) toast(err.body?.error || err.message);
    }
  };
}

registerAdminSection("rules", async el => {
  /** @type {AdminRules} */
  const v = await Server.admin.rules();
  paint(el, rulesHtml(v));
  const again = () => AdminState.sections.get("rules")?.(el);
  /** @param {any} err */
  const failed = err => { if (!err.cancelled) toast(err.body?.message || err.message); };
  $("[data-auto-review-acts]", el).onchange = async e => {
    try { await Server.admin.setAutoReview(/** @type {HTMLInputElement} */ (e.target).checked); toast("Saved."); }
    catch (err) { failed(err); }
    await again();
  };
  $("[data-rule-new]", el).onsubmit = async e => {
    e.preventDefault();
    const f = Object.fromEntries(new FormData(/** @type {HTMLFormElement} */ (e.target)));
    const destinations = String(f.destinations || "").split(",").map(s => s.trim()).filter(Boolean);
    try { await Server.admin.addRule({ effect: f.effect, connector: f.connector, tool: f.tool, destinations, words: f.words }); toast("Rule added."); await again(); }
    catch (err) { failed(err); }
  };
  el.onclick = async e => {
    const b = /** @type {HTMLElement} */ (e.target).closest("[data-rule-remove]");
    if (!b) return;
    try { await Server.admin.removeRule(b.closest("[data-rule]")?.getAttribute("data-rule")); toast("Rule removed."); }
    catch (err) { failed(err); }
    await again();
  };
  $("[data-policy]", el).addEventListener("toggle", e => {
    if (/** @type {HTMLDetailsElement} */ (e.target).open) rulesPolicy($("[data-policy-body]", el)).catch(err => paint($("[data-policy-body]", el), `<p class="small bad">${esc(err.message)}</p>`));
  }, { once: true });
});

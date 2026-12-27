// Phase 2 regression check: BriefingCard normalization (/v1/briefing nested stats),
// Today hero strip in Discover.heroHtml(), NativeDraft editable fields from st.shown,
// shared BriefingCard.resolveStagedClick, and Morning Brief channel selector.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const uiDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../ui");
const read = f => fs.readFileSync(path.join(uiDir, f), "utf8");

const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

// 1. BriefingCard normalizes real /v1/briefing payloads ({ stats, overdue_commitments }) and Discover.heroHtml renders Today strip.
{
  const ctx = vm.createContext({
    esc,
    enc: encodeURIComponent,
    icon: () => "<svg></svg>",
    when: () => "2h ago",
    until: () => "in 1h",
    needsMe: () => [],
    App: {
      me: { name: "Sam Carter" },
      noticedCount: 3,
      staged: [{ id: "st_1" }],
      schedules: [{ id: "sc_1", title: "Daily Triage" }],
      briefing: {
        stats: { needs_count: 2, staged_count: 1, active_count: 0, completed_24h: 5, overdue_count: 1 },
        overdue_commitments: [{ id: "c1", what: "Send investor memo", to: "Board", by: "2026-11-29", overdue: true }],
        upcoming_schedules: [{ id: "sc_1", next: "2026-11-30T09:00:00Z" }],
      },
    },
  });
  vm.runInContext(`${read("briefing-card.js")}\n${read("discover.js")}\nthis.BriefingCard = BriefingCard; this.Discover = Discover;`, ctx);

  const compact = ctx.BriefingCard.compactHtml(ctx.App.briefing);
  assert.match(compact, /<strong>2<\/strong><span>waiting<\/span>/, "nested stats.needs_count rendered");
  assert.match(compact, /<strong>1<\/strong><span>drafts<\/span>/, "nested stats.staged_count rendered");
  assert.match(compact, /<strong>5<\/strong><span>done 24h<\/span>/, "nested stats.completed_24h rendered");
  assert.match(compact, /Send investor memo/, "overdue_commitments rendered");

  const hero = ctx.Discover.heroHtml();
  assert.match(hero, /data-today-hero/, "Discover.heroHtml includes Today at a glance when work waits");
  assert.match(hero, /<strong>3<\/strong><span>noticed about you<\/span>/, "Today strip surfaces noticed #/you count");
}

// 2. NativeDraft stagedDraftCard extracts editable to/cc/subject/body from st.shown and resolveStagedClick sends edited_input.
{
  const calls = [];
  const inboxSrc = read("app-inbox.js");
  const stagedFn = inboxSrc.match(/function stagedDraftCard\(st\) \{[\s\S]*?\n\}/)?.[0];
  const planLineFn = inboxSrc.match(/function planLine\(st\) \{[\s\S]*?\n\}/)?.[0];
  assert.ok(stagedFn && planLineFn, "stagedDraftCard and planLine exist in app-inbox.js");

  const ctx = vm.createContext({
    esc,
    when: () => "just now",
    toast: () => {},
    refresh: async () => {},
    Server: {
      staged: {
        resolve: async (id, body) => {
          calls.push({ id, body });
          return { id, outcome: body.outcome, sent: true, executed: true };
        },
      },
    },
  });
  vm.runInContext(`${read("briefing-card.js")}\n${planLineFn}\n${stagedFn}\nthis.BriefingCard = BriefingCard; this.stagedDraftCard = stagedDraftCard;`, ctx);

  const html = ctx.stagedDraftCard({
    id: "st_native_1",
    app: "google",
    app_title: "Gmail",
    tool: "google__send_draft",
    sentence: "Magnus wants to send draft in Gmail, to bob@acme.com.",
    input: { draft_id: "d_99" },
    shown: {
      recipients: { to: ["bob@acme.com"], cc: [], bcc: [] },
      content: { subject: "Q4 numbers", body: "Hello Bob,\n\nSee attached." },
    },
    offered_scopes: ["once", "recipient", "domain"],
    created_at: "2026-11-30T08:00:00Z",
  });
  assert.match(html, /data-staged-field="to"[^>]*value="bob@acme\.com"/, "NativeDraft shows editable to from st.shown.recipients");
  assert.match(html, /data-staged-field="cc"/, "NativeDraft shows editable cc field");
  assert.match(html, /data-staged-field="subject"[^>]*value="Q4 numbers"/, "NativeDraft shows editable subject from st.shown.content");
  assert.match(html, /data-staged-field="body"/, "NativeDraft shows editable body textarea from st.shown.content");
  assert.doesNotMatch(html, /data-staged-field="draft_id"/, "internal draft_id is never shown as an editable field");

  const fields = [
    { dataset: { stagedField: "to", orig: "bob@acme.com" }, value: "bob@acme.com" },
    { dataset: { stagedField: "cc", orig: "" }, value: "finance@acme.com" },
    { dataset: { stagedField: "body", orig: "Hello Bob,\n\nSee attached." }, value: "Hey Bob,\n\nSee attached.\n\nCheers,\nSam" },
  ];
  const cardEl = {
    querySelector: sel => (sel === "[data-staged-scope]" ? { value: "recipient" } : null),
    querySelectorAll: sel => (sel === "[data-staged-field]" ? fields : []),
  };
  const btn = {
    dataset: { id: "st_native_1", stagedAct: "sent" },
    disabled: false,
    closest: sel => (sel === "button[data-staged-act]" ? btn : sel === "[data-staged]" ? cardEl : null),
  };
  const handled = await ctx.BriefingCard.resolveStagedClick({ target: btn }, cardEl);
  assert.equal(handled, true);
  assert.equal(calls.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(calls[0])), {
    id: "st_native_1",
    body: {
      outcome: "edited",
      scope: "recipient",
      edited_input: {
        cc: "finance@acme.com",
        body: "Hey Bob,\n\nSee attached.\n\nCheers,\nSam",
      },
    },
  });
}

// 3. #/briefing renders staged drafts and saves morning_brief_channel preference.
{
  let html = "";
  let savedPref = null;
  const main = {};
  const ctx = vm.createContext({
    esc,
    enc: encodeURIComponent,
    when: () => "1h ago",
    until: () => "in 2h",
    rule: () => "Every day",
    needsMe: () => [],
    stagedDraftCard: st => `<div data-staged="${esc(st.id)}">Draft ${esc(st.id)}</div>`,
    paint: (_el, h) => { html = h; },
    toast: () => {},
    Notices: { isDnd: () => false, snooze: () => {} },
    App: {
      prefs: { morning_brief_channel: "telegram" },
      staged: [{ id: "st_brief_1" }],
      schedules: [],
      tasks: [],
    },
    Server: {
      call: async () => ({ stats: { needs_count: 0, staged_count: 1, active_count: 0, completed_24h: 0, overdue_count: 0 }, upcoming_schedules: [] }),
      preferences: {
        set: async p => {
          savedPref = p;
          return p;
        },
      },
    },
  });
  vm.runInContext(`${read("briefing-card.js")}\n${read("nova-pages.js")}\nthis.NovaPages = NovaPages;`, ctx);
  await ctx.NovaPages.showBriefing(main);
  assert.match(html, /data-brief-staged/, "#/briefing renders staged drafts section");
  assert.match(html, /Draft st_brief_1/, "#/briefing renders stagedDraftCard items");
  assert.match(html, /option value="telegram" selected/, "#/briefing reflects morning_brief_channel preference");

  const sel = { value: "slack", closest: q => (q === "[data-brief-channel]" ? sel : null) };
  await main.onchange({ target: sel });
  assert.deepEqual(JSON.parse(JSON.stringify(savedPref)), { morning_brief_channel: "slack" });
}

// 4. Outcome Cockpit renders ECR wire keys (`autonomous_completed_objectives` / `completed_objectives`), In flight branches + Details, and grace-window cards.
{
  let html = "";
  let fetchedDetail = null;
  const main = { querySelector: () => ({ hidden: true, textContent: "" }) };
  const ctx = vm.createContext({
    esc,
    enc: encodeURIComponent,
    when: () => "1h ago",
    until: () => "in 2h",
    rule: () => "Every day",
    needsMe: () => [],
    stagedDraftCard: st => `<div data-staged="${esc(st.id)}" data-has-grace="${st.grace ? "1" : "0"}">Draft ${esc(st.id)}</div>`,
    paint: (_el, h) => { html = h; },
    toast: () => {},
    Notices: { isDnd: () => false, snooze: () => {} },
    App: {
      prefs: {},
      staged: [{ id: "st_grace_1", grace: { state: "pending_grace", revision: 1, dispatch_at: "2026-12-27T20:00:00Z" } }],
      schedules: [],
      tasks: [],
    },
    Server: {
      call: async () => ({ stats: { needs_count: 0, staged_count: 1, active_count: 1, completed_24h: 2, overdue_count: 0 }, upcoming_schedules: [] }),
      telemetry: {
        objectives: async () => ({ ecr_pct: 80, autonomous_completed_objectives: 4, completed_objectives: 5 }),
      },
      memory: {
        openWork: async () => ({
          open_work: [{ id: "ow_1", what: "Q4 vendor close", status: "active", revision: 2, branches: [{ branch_id: "b1", label: "Draft deck", status: "active" }] }],
        }),
        getOpenWork: async id => {
          fetchedDetail = id;
          return { id, revision: 2, evidence: ["art_1"], dependent_operations: [] };
        },
        commitments: async () => ({ commitments: [] }),
      },
      rules: { suggestions: async () => ({ suggestions: [] }) },
    },
  });
  const detailPane = { hidden: true, textContent: "" };
  main.querySelector = () => detailPane;
  vm.runInContext(`${read("briefing-card.js")}\n${read("nova-pages.js")}\nthis.NovaPages = NovaPages;`, ctx);
  await ctx.NovaPages.showBriefing(main);
  assert.match(html, /4 of 5 completed hands-free/, "ECR card must read autonomous_completed_objectives and completed_objectives");
  assert.match(html, /data-brief-grace/, "grace-window staged items render in dedicated section");
  assert.match(html, /Draft deck/, "open-work branches render as chips");
  assert.match(html, /data-ow-details="ow_1"/, "open-work card exposes Details trigger");

  const detBtn = { dataset: { owDetails: "ow_1" }, closest: q => (q === "[data-ow-details]" ? detBtn : null) };
  await main.onclick({ target: detBtn });
  assert.equal(fetchedDetail, "ow_1", "Details click invokes Server.memory.getOpenWork");
  assert.match(detailPane.textContent, /1 evidence ref/, "Details pane must count detail.evidence");
}

// 5. Pending grace-window card exposes Edit & Save edit (`GraceOp::Edit`) and dispatches edited_input.
{
  const graceCalls = [];
  const inboxSrc = read("app-inbox.js");
  const stagedFn = inboxSrc.match(/function stagedDraftCard\(st\) \{[\s\S]*?\n\}/)?.[0];
  const planLineFn = inboxSrc.match(/function planLine\(st\) \{[\s\S]*?\n\}/)?.[0];
  const ctx = vm.createContext({
    esc,
    when: () => "just now",
    toast: () => {},
    refresh: async () => {},
    Server: {
      staged: {
        grace: async (id, body) => {
          graceCalls.push({ id, body });
          return { id, operation: body.operation, outcome: "edited", restaged_id: "st_restaged_1" };
        },
      },
    },
  });
  vm.runInContext(`${read("briefing-card.js")}\n${planLineFn}\n${stagedFn}\nthis.BriefingCard = BriefingCard; this.stagedDraftCard = stagedDraftCard;`, ctx);
  const html = ctx.stagedDraftCard({
    id: "st_grace_edit",
    app: "google",
    app_title: "Gmail",
    tool: "google__send_draft",
    sentence: "Send email to bob@acme.com",
    input: { to: "bob@acme.com", body: "Initial body" },
    grace: { state: "pending_grace", revision: 3, dispatch_at: "2026-12-27T21:00:00Z" },
    created_at: "2026-12-27T20:55:00Z",
  });
  assert.match(html, /data-grace-op="edit"/, "pending grace card renders Save edit button");
  assert.match(html, /Edit & hold for review/, "pending grace card exposes editable fields");

  const cardEl = {
    querySelectorAll: sel => (sel === "[data-staged-field]" ? [{ dataset: { stagedField: "body", orig: "Initial body" }, value: "Edited body" }] : []),
  };
  const editBtn = {
    dataset: { id: "st_grace_edit", graceOp: "edit", rev: "3" },
    disabled: false,
    closest: sel => (sel === "button[data-grace-op]" ? editBtn : sel === "[data-staged]" ? cardEl : null),
  };
  const handled = await ctx.BriefingCard.resolveStagedClick({ target: editBtn }, cardEl);
  assert.equal(handled, true);
  assert.equal(graceCalls.length, 1);
  assert.equal(graceCalls[0].id, "st_grace_edit");
  assert.equal(graceCalls[0].body.operation, "edit");
  assert.equal(graceCalls[0].body.expected_revision, 3);
  assert.deepEqual(JSON.parse(JSON.stringify(graceCalls[0].body.edited_input)), { body: "Edited body" });
}

console.log("briefing-and-staged-edit-check: ok");

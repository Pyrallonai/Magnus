// The page's one client of its server (decisions/2026-11-14-desktop-server-client.md).
// Each request the page makes is a named call here, grouped by what it acts
// on: `Server.schedules.remove(id)`, `Server.workspaces.invite(ws, email)`.
// This file builds every path, encodes every id and holds the one error
// policy; a script never spells out a method or a route. It sends through
// the host's transport, `Magnus.api` (bridge.js): the app's Rust side or the
// browser's fetch. Checks put an answer table in its place
// (desktop/tests/server-harness.mjs).
"use strict";

/**
 * @typedef {"GET"|"POST"|"PUT"|"PATCH"|"DELETE"} Method
 * @typedef {{background?: boolean, stepped?: boolean}} CallOptions
 *   background: not tied to the view on screen (a poll): sent as it is,
 *   with no step-up, no spend offer and no "view changed".
 * @typedef {string} Id
 */

const Server = (() => {
  const enc = encodeURIComponent;
  /** Methods that change nothing: a lost reply to one leaves nothing unknown. */
  const SAFE = ["GET", "HEAD", "OPTIONS"];

  const cancelled = message => Object.assign(new Error(message), { cancelled: true });

  /** Who is signed in where, and which view is drawn: a read answered after
   * any of them changed belongs to a view no longer on screen. */
  function stamp() {
    if (typeof App === "undefined") return "";
    return JSON.stringify([App.me?.id, App.server, App.sessionGeneration, App.seq]);
  }

  /** Send one request under the page's one error policy:
   * - 426: the app is older than the server takes; the page shows its update screen.
   * - 402 with a spend limit of the person's own: offer to ask for more (admin-spend.js).
   * - 403 step_up: an admin change the server holds for the password again
   *   (admin.js): ask once, then send it once more; cancelled, it throws a
   *   cancelled error and nothing is sent.
   * - A change whose reply was lost or failed on the server: "Outcome not confirmed".
   * - A read answered after the view changed: a cancelled error.
   * @param {Method} method @param {string} path @param {any} [body] @param {CallOptions} [opts]
   * @returns {Promise<any>} */
  async function call(method, path, body, opts = {}) {
    const before = stamp();
    let result;
    try { result = await Magnus.api(method, path, body); }
    catch (error) {
      if (error?.status === 426 && typeof window !== "undefined") window.dispatchEvent(new CustomEvent("magnus-update-required", { detail: error.body }));
      if (opts.background) throw error;
      if (error?.status === 402 && error.body?.spend_limit && typeof offerMoreSpend === "function") offerMoreSpend(error.body);
      if (error?.status === 403 && error.body?.error === "step_up" && !opts.stepped && typeof stepUp === "function") {
        if (!(await stepUp())) throw cancelled("The change was not made.");
        return call(method, path, body, { ...opts, stepped: true });
      }
      // A lost mutation reply does not establish whether its effect happened.
      if (!SAFE.includes(method) && (!error?.status || error.status >= 500))
        throw Object.assign(new Error(`Outcome not confirmed. ${error?.message || "Check the current state before trying again."}`), { status: error?.status, body: error?.body });
      throw error;
    }
    if (method === "GET" && !opts.background && before !== stamp()) throw cancelled("This view changed.");
    return result;
  }

  /** A query string from the pairs that have a value, with its "?".
   * @param {Record<string, any>} q */
  const query = q => { const s = Object.entries(q).filter(([, v]) => v !== undefined && v !== null && v !== "").map(([k, v]) => `${k}=${enc(v)}`).join("&"); return s ? `?${s}` : ""; };
  const get = (p, opts) => call("GET", p, undefined, opts);
  const post = (p, b = {}) => call("POST", p, b);
  const put = (p, b) => call("PUT", p, b);
  const patch = (p, b) => call("PATCH", p, b);
  const del = (p, b) => call("DELETE", p, b);

  const ws = (/** @type {Id} */ w) => `/v1/workspaces/${enc(w)}`;
  const channel = (/** @type {Id} */ w, /** @type {Id} */ c) => `${ws(w)}/channels/${enc(c)}`;
  const message = (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m) => `${channel(w, c)}/messages/${enc(m)}`;
  const knowledge = (/** @type {Id} */ w, /** @type {Id} */ k) => `${ws(w)}/knowledge/${enc(k)}`;
  const person = (/** @type {Id} */ p) => `/v1/admin/people/${enc(p)}`;
  const pc = (/** @type {Id} */ id) => `/v1/computers/${enc(id)}`;
  /** A file's path on a computer, always given, the root as "". */
  const atPath = (/** @type {string} */ p) => `?path=${enc(p)}`;

  /** The path that presses or releases a kill switch: the server's, or a level's.
   * @param {string} level @param {?string} target @param {"press"|"release"} act */
  const killPath = (level, target, act) => level === "server" ? `/v1/admin/kill-switch/${act}` : `/v1/admin/kill-switch/${level}/${enc(target || "")}/${act}`;

  return {
    call,

    /** Which kill switches affect the signed-in person. */
    stops: { list: (/** @type {CallOptions} */ opts) => get("/v1/stops", opts) },

    /** Who is signed in. */
    me: () => get("/v1/me"),
    /** What this server runs. @param {CallOptions} [opts] */
    version: opts => get("/v1/version", opts),
    /** Synthesized executive briefing for the signed-in person. */
    briefing: () => get("/v1/briefing"),
    /** Search everything of the person's. */
    search: (/** @type {string} */ q) => get(`/v1/search?q=${enc(q)}`),
    /** Read aloud: one sentence's audio. */
    /** Voice input: what was said, written down by the server. */
    transcribe: (/** @type {string} */ data_b64, /** @type {?string} */ language = null) => post("/v1/transcribe", { data_b64, ...(language ? { language } : {}) }),
    /** The person opened Home: the updates since they last did. */
    homeOpened: () => post("/v1/home/opened"),
    /** Explore: trigger a read-only background scan for fresh ideas in For you. */
    explore: { scan: () => post("/v1/explore/scan") },

    tasks: {
      get: (/** @type {Id} */ id) => get(`/v1/tasks/${enc(id)}`),
      timeline: (/** @type {Id} */ id) => get(`/v1/tasks/${enc(id)}/timeline`),
      cancel: (/** @type {Id} */ id) => post(`/v1/tasks/${enc(id)}/cancel`),
      pause: (/** @type {Id} */ id) => post(`/v1/tasks/${enc(id)}/pause`),
      resume: (/** @type {Id} */ id) => post(`/v1/tasks/${enc(id)}/resume`),
      steer: (/** @type {Id} */ id, /** @type {string} */ text) => post(`/v1/tasks/${enc(id)}/steer`, { text }),
      /** The person's own plan for a task still at work, made from `version`. @param {Id} id @param {{version: number, units: any[]}} body */
      plan: (id, body) => post(`/v1/tasks/${enc(id)}/plan`, body),
      /** A new task with no conversation. @param {string} text @param {Id} [project] */
      start: (text, project) => post("/v1/tasks", { text, project }),
      undo: (/** @type {Id} */ id, /** @type {Id} */ callId) => post(`/v1/tasks/${enc(id)}/undo/${enc(callId)}`),
      stopAll: () => post("/v1/tasks/stop-all"),
      /** One of a result's actions, started as a new request. @param {Id} id @param {number|string} index @param {any} [body] */
      action: (id, index, body) => call("POST", `/v1/tasks/${enc(id)}/actions/${enc(index)}`, body),
      verdict: (/** @type {Id} */ id, /** @type {string} */ verdict, /** @type {string} */ note) => post(`/v1/tasks/${enc(id)}/verdict`, { verdict, note }),
    },

    inbox: {
      /** Say which items the person has now seen. */
      opened: (/** @type {Id[]} */ ids) => post("/v1/inbox/opened", { ids }),
      answer: (/** @type {Id} */ id, /** @type {any} */ body) => post(`/v1/inbox/${enc(id)}`, body),
      /** Resolve multiple inbox items at once. @param {Id[]} ids @param {{decision: string, scope?: string, text?: string}} body */
      batch: (ids, body) => post("/v1/inbox/batch", { ids, ...body }),
    },

    staged: {
      /** Open staged drafts/actions with service read-back and destination provenance. */
      list: () => get("/v1/staged"),
      /** Resolve a staged item. @param {Id} id @param {{outcome: "sent"|"discarded"|"edited"|"sent_externally"|"deleted_externally", scope?: "once"|"recipient"|"domain"}} body */
      resolve: (id, body) => post(`/v1/staged/${enc(id)}`, body),
      /** Execute a checked command on a conditional planned send. @param {Id} id @param {{command_id: string, expected_revision: number, operation: "approve"|"renew_verification"|"authorize_unconditional"|"cancel"}} body */
      condition: (id, body) => post(`/v1/staged/${enc(id)}/condition`, body),
      /** Cancel, edit, or send immediately during a standing-mandate undo grace window. @param {Id} id @param {{command_id: string, expected_revision: number, operation: "cancel"|"send_now"|"edit", edited_input?: Record<string, any>}} body */
      grace: (id, body) => post(`/v1/staged/${enc(id)}/grace`, body),
    },

    telemetry: {
      /** Per-owner objective completion (ECR) and cache-hit efficiency telemetry. */
      objectives: () => get("/v1/telemetry/objectives"),
    },

    /** Apps the agent made, drawn in the conversation, and the elements they may use. */
    ui: {
      app: (/** @type {Id} */ id) => get(`/v1/ui/apps/${enc(id)}`),
      /** A tool call an app asks for. @param {Id} id @param {{tool: string, arguments: any}} body */
      appRequest: (id, body) => post(`/v1/ui/apps/${enc(id)}/request`, body),
      catalog: () => get("/v1/ui/catalog"),
      /** @param {{version: string, elements: string[]}} body */
      setCatalog: body => put("/v1/ui/catalog", body),
    },

    files: {
      /** @param {{q?: string, project?: Id}} [filter] */
      list: (filter = {}) => get(`/v1/files${query(filter)}`),
      info: (/** @type {Id} */ id) => get(`/v1/files/${enc(id)}/info`),
      /** A Word, Excel, PowerPoint or PDF file's parts, which the side panel draws. @param {Id} id @returns {Promise<any>} */
      view: (/** @type {Id} */ id) => get(`/v1/files/${enc(id)}/view`),
      /** @param {{name: string, media_type: string, data_b64: string, thread?: Id, project?: Id}} body */
      upload: body => post("/v1/files", body),
      /** Move a file or a conversation into a project, or out of one. @param {Id} item @param {?Id} project */
      move: (item, project) => post("/v1/moves", { item, project }),
    },

    /** A file made on the server from what the app shows (export-file.js): its id, to download. */
    exports: {
      /** @param {{format: string, title?: string, text?: string, html?: string, rows?: string[][]}} body */
      make: body => post("/v1/exports", body),
    },
    artifacts: {
      list: () => get("/v1/artifacts"),
      get: (/** @type {Id} */ id) => get(`/v1/artifacts/${enc(id)}`),
      /** A new version made on `base`; 409 when it conflicts with one since. @param {Id} id @param {{base: number, text: string, title?: string}} body */
      write: (id, body) => put(`/v1/artifacts/${enc(id)}`, body),
      remove: (/** @type {Id} */ id) => del(`/v1/artifacts/${enc(id)}`),
      /** One earlier version's text. @param {Id} id @param {number} n */
      version: (id, n) => get(`/v1/artifacts/${enc(id)}/versions/${n}`),
      /** One element redone by Magnus, in its kind's structure; not saved. @type {(id: Id, body: { element: object, around: string, ask: string }) => Promise<{ element: any }>} */
      redo: (id, body) => post(`/v1/artifacts/${enc(id)}/redo`, body),
      /** A spreadsheet being edited, worked out: what each cell shows. Nothing is kept. @type {(sheet: Workbook) => Promise<{ sheet: Workbook }>} */
      calc: sheet => post("/v1/artifacts/calc", { sheet }),
      /** A document's design worked out, to draw it in. @type {(theme: object, title: string) => Promise<{ look: object }>} */
      look: (theme, title) => post("/v1/artifacts/look", { theme, title }),
    },

    trash: {
      list: () => get("/v1/trash"),
      add: (/** @type {Id} */ item) => post("/v1/trash", { item }),
      restore: (/** @type {Id} */ item) => post(`/v1/trash/${enc(item)}/restore`),
      remove: (/** @type {Id} */ item) => del(`/v1/trash/${enc(item)}`),
      empty: () => post("/v1/trash/empty"),
    },

    projects: {
      get: (/** @type {Id} */ id) => get(`/v1/projects/${enc(id)}`),
      /** @param {{name: string, instructions: string}} body */
      create: body => post("/v1/projects", body),
      update: (/** @type {Id} */ id, /** @type {any} */ body) => put(`/v1/projects/${enc(id)}`, body),
      /** Share this project in place: it becomes a shared project (its
       * name, instructions and files) with these people in it, or `into`
       * becomes the shared project of the person's named. Sharing it again
       * is the same one. @param {Id} id @param {Id[]} people @param {Id} [into]
       * @returns {Promise<{workspace: Id}>} */
      share: (id, people, into) => post(`/v1/projects/${enc(id)}/share`, into ? { people, into } : { people }),
    },

    /** The models the person's agent runs on, and their providers' sign-ins. */
    models: {
      list: () => get("/v1/models"),
      choose: (/** @type {string} */ adapter, /** @type {string} */ model) => put("/v1/model", { adapter, model }),
      signIn: (/** @type {Id} */ adapter) => post(`/v1/adapters/${enc(adapter)}/sign-in`),
      /** @param {Id} adapter @param {{flow: string, input: any}} body */
      completeSignIn: (adapter, body) => post(`/v1/adapters/${enc(adapter)}/sign-in/complete`, body),
      conformance: (/** @type {Id} */ adapter) => post(`/v1/adapters/${enc(adapter)}/conformance`),
    },

    sessions: {
      list: () => get("/v1/sessions"),
      end: (/** @type {Id} */ id) => del(`/v1/sessions/${enc(id)}`),
    },

    /** Other places the person reaches their Magnus (Telegram, Slack): which
     * the server offers, linking one, and unlinking. Not `channels`: that
     * name is a shared conversation's calls. */
    reach: {
      list: () => get("/v1/channels"),
      link: (/** @type {string} */ id) => post(`/v1/channels/${enc(id)}/link`),
      /** A one-time link Magnus sent in Slack, claimed by the person signed in. */
      claim: (/** @type {string} */ code) => post("/v1/channels/slack/claim", { code }),
      /** A one-time link Magnus sent in a channel, claimed for `id`. */
      claimFor: (/** @type {string} */ id, /** @type {string} */ code) => post(`/v1/channels/${enc(id)}/claim`, { code }),
      unlink: (/** @type {string} */ id) => del(`/v1/channels/${enc(id)}`),
    },

    /** Zero-PII Web Push subscription registration and test pings. */
    push: {
      vapidKey: () => get("/v1/push/vapid-key"),
      list: () => get("/v1/push/subscriptions"),
      /** @param {{endpoint: string, keys: {p256dh: string, auth: string}, label?: string}} sub */
      subscribe: sub => post("/v1/push/subscriptions", sub),
      unsubscribe: (/** @type {Id} */ id) => del(`/v1/push/subscriptions/${enc(id)}`),
      test: () => post("/v1/push/test", {}),
    },

    /** Magnus's own Slack app, from Admin: its state, Add to Slack, taking
     * it out of a workspace, and each workspace's report channel. */
    slack: {
      status: () => get("/v1/slack"),
      install: () => post("/v1/slack/install"),
      add: (/** @type {string} */ botToken) => post("/v1/slack/workspaces", { bot_token: botToken }),
      manifest: () => get("/v1/slack/manifest"),
      remove: (/** @type {string} */ id) => del(`/v1/slack/workspaces/${enc(id)}`),
      /** The channels Magnus is in, to pick the report channel from. */
      channels: (/** @type {string} */ id) => get(`/v1/slack/workspaces/${enc(id)}/channels`),
      /** Set the report channel, or clear it with null. */
      report: (/** @type {string} */ id, /** @type {?string} */ channel) => put(`/v1/slack/workspaces/${enc(id)}/report`, { channel }),
    },

    /** The onboarding (decisions/2026-11-29-onboarding-gathers-context.md):
     * its state, Finish setup, About you, the company context, and what
     * Magnus noticed with Keep and Wrong. Reads and Finish run in the
     * background, so a server without them answers 404 to the caller. */
    onboarding: {
      state: () => get("/v1/onboarding", { background: true }),
      start: () => call("POST", "/v1/onboarding/start", undefined, { background: true }),
      about: () => get("/v1/onboarding/about", { background: true }),
      /** @param {Record<string, any>} body */
      setAbout: body => put("/v1/onboarding/about", body),
      company: () => get("/v1/onboarding/company", { background: true }),
      /** @param {Record<string, any>} body */
      setCompany: body => put("/v1/onboarding/company", body),
      noticed: () => get("/v1/memory/noticed", { background: true }),
      /** @param {Id} id @param {{text?: string, prefs?: Record<string, any>}} [body] */
      keep: (id, body = {}) => post(`/v1/memory/noticed/${enc(id)}/keep`, body),
      wrong: (/** @type {Id} */ id) => post(`/v1/memory/noticed/${enc(id)}/wrong`, {}),
    },

    preferences: {
      get: () => get("/v1/preferences"),
      set: (/** @type {Record<string, any>} */ changes) => put("/v1/preferences", changes),
    },

    /** The voices Magnus may speak in, and whether this server has one. */
    voices: () => get("/v1/voices"),

    /** What the agent keeps about the person, and what they asked it to forget. */
    memory: {
      list: () => get("/v1/memory"),
      /** @param {{fact: string, topic?: string}} body */
      add: body => post("/v1/memory", body),
      forget: (/** @type {Id} */ id) => del(`/v1/memory/${enc(id)}`),
      playbook: () => get("/v1/playbook"),
      retirePlaybook: (/** @type {Id} */ id) => del(`/v1/playbook/${enc(id)}`),
      deletionRequests: () => get("/v1/deletion-requests"),
      askToDelete: (/** @type {string} */ what) => post("/v1/deletion-requests", { what }),
      relationship: () => get("/v1/relationship"),
      /** @param {{action: "add"|"change"|"remove", note?: Id, text?: string}} body */
      note: body => post("/v1/relationship", body),
      disagreements: () => get("/v1/disagreements"),
      commitments: () => get("/v1/commitments"),
      updateCommitment: (/** @type {Id} */ id, /** @type {any} */ body) => put(`/v1/commitments/${enc(id)}`, body),
      removeCommitment: (/** @type {Id} */ id) => del(`/v1/commitments/${enc(id)}`),
      openWork: () => get("/v1/open-work"),
      getOpenWork: (/** @type {Id} */ id) => get(`/v1/open-work/${enc(id)}`),
      /** @param {Id} id @param {{command_id: string, expected_revision: number, operation: "amend"|"pause"|"resume"|"cancel"|"take_over"|"reassign", what?: string, note?: string, reason?: string, to_person?: string}} body */
      patchOpenWork: (id, body) => patch(`/v1/open-work/${enc(id)}`, body),
      dropOpenWork: (/** @type {Id} */ id) => del(`/v1/open-work/${enc(id)}`),
      grants: () => get("/v1/grants"),
      setGrant: (/** @type {Id} */ id, /** @type {any} */ body) => put(`/v1/grants/${enc(id)}`, body),
      removeGrant: (/** @type {Id} */ id) => del(`/v1/grants/${enc(id)}`),
    },

    routines: {
      /** The routine catalogue for the person, the ones they can run first. @returns {Promise<{ routines: RoutineEntry[] }>} */
      catalog: () => get("/v1/routines/catalog"),
    },
    schedules: {
      /** Creates a recurring schedule (every_minutes or daily_at). */
      create: (/** @type {{text: string, title?: string, every_minutes?: number, daily_at?: string, until?: string, max_runs?: number, project?: Id}} */ body) => post("/v1/schedules", body),
      /** Edits an existing schedule's prompt, cadence, or bounds. */
      edit: (/** @type {Id} */ id, /** @type {any} */ body) => patch(`/v1/schedules/${enc(id)}`, body),
      /** Fires a schedule immediately on demand, or previews when `{ dry_run: true }`. */
      run: (/** @type {Id} */ id, /** @type {any} */ body = {}) => post(`/v1/schedules/${enc(id)}/run`, body),
      /** Deletes a schedule: it is gone, and a run of it still going stops. */
      remove: (/** @type {Id} */ id) => del(`/v1/schedules/${enc(id)}`),
      /** Stops a schedule: no more runs, and a run still going stops; it stays, ended. */
      stop: (/** @type {Id} */ id) => post(`/v1/schedules/${enc(id)}/stop`),
      resume: (/** @type {Id} */ id) => post(`/v1/schedules/${enc(id)}/resume`),
      pause: (/** @type {Id} */ id) => post(`/v1/schedules/${enc(id)}/pause`),
    },

    /** The person's own chat with Magnus. */
    chat: {
      threads: () => get("/v1/chat"),
      send: (/** @type {{text: string, model?: string, files?: Id[], thread?: Id, project?: Id}} */ body) => post("/v1/chat", body),
      /** One of an entry's actions: resend, branch, share, save, spoken, reaction, task, delete.
       * @param {Id} thread @param {Id} entry @param {string} act @param {any} [body] */
      entry: (thread, entry, act, body = {}) => post(`/v1/chat/${enc(thread)}/entries/${enc(entry)}/${act}`, body),
      /** Answer an approval card. @param {Id} card @param {any} body */
      answerCard: (card, body) => post(`/v1/chat/cards/${enc(card)}`, body),
      /** Before sharing a chat: where it can go and its answers from private data. @param {Id} thread */
      sharePreview: thread => get(`/v1/chat/${enc(thread)}/share`),
      /** Share a chat: into its shared project, or on its own to people. @param {Id} thread
       * @param {{people: Id[], into_project: boolean, leave_out: boolean}} body */
      share: (thread, body) => post(`/v1/chat/${enc(thread)}/share`, body),
    },

    /** Everyone else on the server, for sharing. */
    directory: () => get("/v1/directory"),

    /** The person's own rules for their agent. */
    rules: {
      list: () => get("/v1/rules"),
      /** Repeated approvals that can graduate into standing rules. */
      suggestions: () => get("/v1/rules/suggestions"),
      /** Accept a rule the agent proposed. */
      accept: (/** @type {Id} */ id) => call("POST", `/v1/rules/${enc(id)}/accept`),
      remove: (/** @type {Id} */ id) => del(`/v1/rules/${enc(id)}`),
      /** A new rule, or a change to one. @param {?Id} id @param {any} body */
      save: (id, body) => id ? put(`/v1/rules/${enc(id)}`, body) : post("/v1/rules", body),
    },

    /** The person's own connections to apps. */
    connectors: {
      get: (/** @type {string} */ name) => get(`/v1/connectors/${enc(name)}`),
      /** Whether the app can push to this server, and how. */
      push: (/** @type {string} */ name) => get(`/v1/connectors/${enc(name)}/push`),
      setToken: (/** @type {string} */ name, /** @type {string} */ token) => put(`/v1/connectors/${enc(name)}/token`, { token }),
      removeGenerated: (/** @type {string} */ name) => del(`/v1/connectors/${enc(name)}/generated`),
      disconnect: (/** @type {string} */ name, /** @type {?string=} */ slot) => del(`/v1/connectors/${enc(name)}/connection${slot ? `?slot=${enc(slot)}` : ""}`),
      // A per-store app's sign-in names the store (`store`); `also` signs in to companion suite apps in one consent; `slot` adds a named secondary account.
      signIn: (/** @type {string} */ name, /** @type {string} */ redirect, /** @type {?string=} */ store, /** @type {string[]=} */ also, /** @type {?string=} */ slot) => {
        /** @type {Record<string, any>} */
        const body = { redirect_uri: redirect };
        if (store) body.store = store;
        if (Array.isArray(also) && also.length) body.also = also;
        if (slot) body.slot = slot;
        return post(`/v1/connectors/${enc(name)}/sign-in`, body);
      },
      /** @param {string} name @param {{state: string, code: string, iss?: string}} body */
      completeSignIn: (name, body) => post(`/v1/connectors/${enc(name)}/sign-in/complete`, body),
      terms: (/** @type {string} */ name) => get(`/v1/connectors/${enc(name)}/terms`),
      consent: (/** @type {string} */ name, /** @type {string} */ terms) => post(`/v1/connectors/${enc(name)}/consent`, { terms }),
    },

    /** Outside agents the person connected (another organisation's agents), beside their apps. */
    outsideAgents: {
      list: () => get("/v1/outside-agents"),
      /** Connect one by its agent card's address, with the credential its card asks for. @param {{card_url: string, credential?: string, client_id?: string, client_secret?: string}} body */
      connect: body => post("/v1/outside-agents", body),
      /** Let it ask the person, or a shared project as a guest. @param {Id} id @param {{person: string}|{project: string}} to */
      admit: (id, to) => post(`/v1/outside-agents/${enc(id)}/admit`, { to }),
      disconnect: (/** @type {Id} */ id) => del(`/v1/outside-agents/${enc(id)}`),
    },

    account: {
      password: () => get("/v1/account/password"),
      setPassword: (/** @type {string} */ current, /** @type {string} */ next) => post("/v1/account/password", { current_password: current, new_password: next }),
      totp: () => get("/v1/account/totp"),
      beginTotp: () => post("/v1/account/totp/begin"),
      confirmTotp: (/** @type {string} */ code, /** @type {string} */ current_password = "") => post("/v1/account/totp/confirm", { code, current_password }),
      removeTotp: (/** @type {string} */ current_password) => del("/v1/account/totp", { current_password }),
      exportData: () => get("/v1/account/export"),
      deleteAccount: (/** @type {string} */ confirm) => del("/v1/account", { confirm }),
      /** The server's mail settings. */
      mail: () => get("/v1/mail"),
      testMail: () => post("/v1/mail/test"),
      /** Store a credential in the vault. */
      setSecret: (/** @type {string} */ name, /** @type {string} */ value) => put(`/v1/secrets/${enc(name)}`, { value }),
    },

    /** Shared messages to tell the person about, since `after` (an ISO time) or all. */
    notices: (/** @type {?string} */ after) => get(`/v1/shared/notices${query({ after })}`),

    /** The terms, the privacy notice, usage data and the tester program. */
    legal: {
      status: () => get("/v1/legal"),
      /** @param {{terms: string, privacy: string}} body */
      terms: body => post("/v1/legal/terms", body),
      /** @param {{share: boolean, version: string}} body */
      usage: body => post("/v1/legal/usage", body),
      /** @param {"join"|"leave"|"decline"} act @param {{version: string}} body */
      testers: (act, body) => post(`/v1/legal/testers/${act === "join" ? "join" : act === "leave" ? "leave" : "decline"}`, body),
    },

    payments: {
      get: () => get("/v1/payments"),
      /** A link to connect a payment account. */
      link: () => call("POST", "/v1/payments/link"),
      unlink: () => del("/v1/payments/link"),
      removeCard: () => del("/v1/payments/card"),
      setCard: (/** @type {any} */ card) => put("/v1/payments/card", card),
    },

    /** The person's computers the desktop app bridges to their programs. */
    desktop: {
      devices: () => get("/v1/desktop/devices"),
      allowProgram: (/** @type {Id} */ device, /** @type {string} */ program, /** @type {boolean} */ allowed) => put(`/v1/desktop/devices/${enc(device)}/programs/${enc(program)}`, { allowed }),
    },

    spend: {
      /** The person's current monthly spend and limit. */
      get: () => get("/v1/spend"),
      /** Ask an admin for more to spend. @param {number} usd @param {string} reason */
      ask: (usd, reason) => post("/v1/spend/requests", { usd, reason }),
    },

    /** The agent's computers on the server. */
    computers: {
      list: () => get("/v1/computers"),
      get: (/** @type {Id} */ id) => get(pc(id)),
      screen: (/** @type {Id} */ id) => get(`${pc(id)}/screen`),
      activity: (/** @type {Id} */ id) => get(`${pc(id)}/activity`),
      start: (/** @type {Id} */ id) => post(`${pc(id)}/start`),
      hibernate: (/** @type {Id} */ id) => post(`${pc(id)}/hibernate`),
      wake: (/** @type {Id} */ id) => post(`${pc(id)}/wake`),
      /** The kill switch: pause it and take back every access. */
      pause: (/** @type {Id} */ id) => post(`${pc(id)}/kill`, { mode: "pause" }),
      reset: (/** @type {Id} */ id, /** @type {boolean} */ keepFiles) => post(`${pc(id)}/reset`, { keep_files: keepFiles }),
      takeover: (/** @type {Id} */ id) => post(`${pc(id)}/takeover`),
      handback: (/** @type {Id} */ id) => post(`${pc(id)}/handback`),
      /** What handing back would close. */
      handbackCloses: (/** @type {Id} */ id) => get(`${pc(id)}/handback/closes`),
      setTheme: (/** @type {Id} */ id, /** @type {string} */ theme) => put(`${pc(id)}/theme`, { theme }),
      listing: (/** @type {Id} */ id, /** @type {string} */ path) => get(`${pc(id)}/listing${atPath(path)}`),
      file: (/** @type {Id} */ id, /** @type {string} */ path) => get(`${pc(id)}/files${atPath(path)}`),
      writeFile: (/** @type {Id} */ id, /** @type {string} */ path, /** @type {string} */ dataB64) => put(`${pc(id)}/files`, { path, data_b64: dataB64 }),
      removeFile: (/** @type {Id} */ id, /** @type {string} */ path) => del(`${pc(id)}/files${atPath(path)}`),
      /** List owner-scoped VM skills under `/workspace/skills/`. */
      skills: (/** @type {Id} */ id) => get(`${pc(id)}/skills`),
      /** Delete one owner-scoped VM skill by filename. */
      removeSkill: (/** @type {Id} */ id, /** @type {string} */ name) => del(`${pc(id)}/skills/${enc(name)}`),
      /** Type into a sign-in form on the computer, outside the agent's sight.
       * @param {Id} identity @param {{target: string, value: string, submit: boolean, save: boolean, username?: string}} body */
      secureForm: (identity, body) => post(`/v1/identities/${enc(identity)}/secure-form`, body),
    },

    /** Computers of the person's own that the desktop app connects. */
    local: {
      list: () => get("/v1/local/computers"),
      resume: (/** @type {Id} */ id) => post(`/v1/local/computers/${enc(id)}/resume`),
      remove: (/** @type {Id} */ id) => del(`/v1/local/computers/${enc(id)}`),
      removeFile: (/** @type {Id} */ id, /** @type {string} */ path) => del(`/v1/local/computers/${enc(id)}/files${atPath(path)}`),
    },

    workspaces: {
      list: () => get("/v1/workspaces"),
      create: (/** @type {string} */ name) => post("/v1/workspaces", { name }),
      remove: (/** @type {Id} */ w) => del(ws(w)),
      rename: (/** @type {Id} */ w, /** @type {string} */ name) => patch(ws(w), { name }),
      join: (/** @type {string} */ code) => post(`/v1/invites/${enc(code)}/join`),
      home: (/** @type {Id} */ w) => get(`${ws(w)}/home`),
      setInstructions: (/** @type {Id} */ w, /** @type {string} */ instructions) => put(`${ws(w)}/instructions`, { instructions }),
      capabilities: (/** @type {Id} */ w) => get(`${ws(w)}/capabilities`),
      activity: (/** @type {Id} */ w) => get(`${ws(w)}/activity`),
      search: (/** @type {Id} */ w, /** @type {string} */ q) => get(`${ws(w)}/search${query({ q })}`),
      /** Open a direct conversation. @param {Id} w @param {{people: Id[]}} body */
      direct: (w, body) => post(`${ws(w)}/direct`, body),
      /** Start a channel by name. @param {Id} w @param {{name: string}} body */
      start: (w, body) => post(`${ws(w)}/start`, body),
      /** Invite by email, or make a link with no email. @param {Id} w @param {string} [email] */
      invite: (w, email) => post(`${ws(w)}/invites`, email === undefined ? {} : { email }),
      people: (/** @type {Id} */ w) => get(`${ws(w)}/people`),
      /** Add a member, or change their role. @param {Id} w @param {Id} who @param {string} role */
      setMember: (w, who, role) => post(`${ws(w)}/members`, { person: who, role }),
      removeMember: (/** @type {Id} */ w, /** @type {Id} */ who) => del(`${ws(w)}/members/${enc(who)}`),
      /** Grant an app to the workspace for these roles; none takes it away. @param {Id} w @param {string} app @param {string[]} roles */
      grantApp: (w, app, roles) => post(`${ws(w)}/connectors`, { app, roles }),
      /** Start the workspace's own sign-in to an app (its owner's). @param {Id} w @param {string} app @param {string} redirect_uri */
      appSignIn: (w, app, redirect_uri) => post(`${ws(w)}/connectors/${enc(app)}/sign-in`, { redirect_uri }),
      /** @param {Id} w @param {string} app @param {{state: string, code: string, iss?: string}} body */
      appSignInComplete: (w, app, body) => post(`${ws(w)}/connectors/${enc(app)}/sign-in/complete`, body),
      appDisconnect: (/** @type {Id} */ w, /** @type {string} */ app) => del(`${ws(w)}/connectors/${enc(app)}/connection`),
      removeFile: (/** @type {Id} */ w, /** @type {Id} */ file) => del(`${ws(w)}/files/${enc(file)}`),
      // A co-edited file (coedit.js): its history, a check-out, a revert, and this person's open changes.
      coedit: (/** @type {Id} */ w, /** @type {string} */ name) => get(`${ws(w)}/coedit/${enc(name)}`),
      checkOut: (/** @type {Id} */ w, /** @type {string} */ name) => post(`${ws(w)}/coedit/${enc(name)}/checkout`),
      checkIn: (/** @type {Id} */ w, /** @type {string} */ name) => post(`${ws(w)}/coedit/${enc(name)}/checkin`),
      revert: (/** @type {Id} */ w, /** @type {string} */ name, /** @type {number} */ to) => post(`${ws(w)}/coedit/${enc(name)}/revert`, { to }),
      coeditChanges: (/** @type {Id} */ w) => get(`${ws(w)}/coedit-changes`),
      /** @param {Id} w @param {Id} id @param {Record<string, CoeditKeep>} choices */
      landChange: (w, id, choices) => post(`${ws(w)}/coedit-changes/${enc(id)}/land`, { choices }),
      discardChange: (/** @type {Id} */ w, /** @type {Id} */ id) => post(`${ws(w)}/coedit-changes/${enc(id)}/discard`),
      knowledge: (/** @type {Id} */ w, /** @type {Id} */ project) => get(`${ws(w)}/knowledge${query({ project })}`),
      /** @param {Id} w @param {{statement: string, kind?: string, project?: Id}} body */
      addKnowledge: (w, body) => post(`${ws(w)}/knowledge`, body),
      correctKnowledge: (/** @type {Id} */ w, /** @type {Id} */ id, /** @type {string} */ statement) => post(`${knowledge(w, id)}/correct`, { statement }),
      flagKnowledge: (/** @type {Id} */ w, /** @type {Id} */ id, /** @type {string} */ why) => post(`${knowledge(w, id)}/flag`, { why }),
      retireKnowledge: (/** @type {Id} */ w, /** @type {Id} */ id) => post(`${knowledge(w, id)}/retire`),
      /** Share Magnus's private answer, or a whisper, with the channel. */
      shareAnswer: (/** @type {Id} */ w, /** @type {Id} */ id) => post(`${ws(w)}/answers/${enc(id)}/share`),
      shareWhisper: (/** @type {Id} */ w, /** @type {Id} */ id) => post(`${ws(w)}/whispers/${enc(id)}/share`),
    },

    /** A shared conversation or a direct one. */
    channels: {
      view: (/** @type {Id} */ w, /** @type {Id} */ c) => get(`${channel(w, c)}/view`),
      whispers: (/** @type {Id} */ w, /** @type {Id} */ c) => get(`${channel(w, c)}/whispers`),
      read: (/** @type {Id} */ w, /** @type {Id} */ c) => post(`${channel(w, c)}/read`),
      typing: (/** @type {Id} */ w, /** @type {Id} */ c) => post(`${channel(w, c)}/typing`),
      /** @param {Id} w @param {Id} c @param {{text: string, thread?: Id, whisper?: boolean, model?: string}} body */
      post: (w, c, body) => post(`${channel(w, c)}/messages`, body),
      clear: (/** @type {Id} */ w, /** @type {Id} */ c) => post(`${channel(w, c)}/clear`),
      /** A channel action the command bar or the header names (rename, topic, members...).
       * @param {Id} w @param {Id} c @param {string} what @param {any} body */
      act: (w, c, what, body) => post(`${channel(w, c)}/${what}`, body),
      react: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m, /** @type {string} */ emoji, /** @type {boolean} */ on) => post(`${message(w, c, m)}/react`, { emoji, on }),
    },

    /** One message in a shared conversation. */
    messages: {
      edit: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m, /** @type {string} */ text) => put(message(w, c, m), { text }),
      retry: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m) => post(`${message(w, c, m)}/retry`),
      share: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m, /** @type {Id} */ to) => post(`${message(w, c, m)}/share`, { person: to }),
      save: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m) => post(`${message(w, c, m)}/save`),
      pin: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m, /** @type {boolean} */ pinned) => post(`${message(w, c, m)}/pin`, { pinned }),
      remove: (/** @type {Id} */ w, /** @type {Id} */ c, /** @type {Id} */ m) => del(message(w, c, m)),
    },

    /** The developer view (dev.js). */
    dev: {
      /** @param {URLSearchParams} filter status, failure, experiment, ids */
      runs: filter => get(`/v1/dev/runs?${filter}`),
      run: (/** @type {Id} */ id) => get(`/v1/dev/runs/${enc(id)}`),
      /** A page of a run's log, after the event numbered `after`. @param {Id} id @param {number} after @param {number} rows */
      runLog: (id, after, rows) => get(`/v1/dev/runs/${enc(id)}/log?after=${enc(after)}&limit=${enc(rows)}`),
      experiments: () => get("/v1/dev/experiments"),
      /** @param {Id} id @param {URLSearchParams} [want] k, base */
      experiment: (id, want) => get(`/v1/dev/experiments/${enc(id)}${want?.size ? `?${want}` : ""}`),
      metrics: () => get("/v1/dev/metrics"),
      policy: () => get("/v1/dev/policy"),
      toolScreens: () => get("/v1/dev/tool-screens"),
      playbook: () => get("/v1/dev/playbook"),
      computers: () => get("/v1/dev/computers"),
      pauseComputer: (/** @type {Id} */ id) => post(`/v1/dev/computers/${enc(id)}/pause`),
      startComputer: (/** @type {Id} */ id) => post(`/v1/dev/computers/${enc(id)}/start`),
      /** @param {Id} id @param {number} after the last row seen */
      egress: (id, after) => get(`/v1/dev/computers/${enc(id)}/egress?after=${enc(after)}`),
    },

    admin: {
      standing: (/** @type {CallOptions} */ opts) => get("/v1/admin/standing", opts),
      stepUp: (/** @type {string} */ password, /** @type {?string} */ code) => post("/v1/admin/step-up", { password, code }),
      overview: () => get("/v1/admin/overview"),
      killSwitch: () => get("/v1/admin/kill-switch"),
      killSwitches: () => get("/v1/admin/kill-switches"),
      /** Pressing needs no step-up; releasing may. @param {string} level @param {?Id} target */
      press: (level, target) => post(killPath(level, target, "press")),
      release: (/** @type {string} */ level, /** @type {?Id} */ target) => post(killPath(level, target, "release")),
      agents: () => get("/v1/admin/agents"),
      pauseAgent: (/** @type {Id} */ id) => post(`/v1/admin/agents/${enc(id)}/pause`),
      resumeAgent: (/** @type {Id} */ id) => post(`/v1/admin/agents/${enc(id)}/resume`),
      connectors: () => get("/v1/admin/connectors"),
      /** @param {string} name @param {{enabled?: boolean, access_groups?: string[]}} changes */
      updateConnector: (name, changes) => patch(`/v1/admin/connectors/${enc(name)}`, changes),
      setConnectorCredential: (/** @type {string} */ name, /** @type {string} */ value) => put(`/v1/admin/connectors/${enc(name)}/credential`, { value }),
      /** @param {string} name @param {string[]} [access_groups] */
      publishConnector: (name, access_groups) => post(`/v1/admin/connectors/${enc(name)}/publish`, { access_groups: access_groups || [] }),
      updates: () => get("/v1/admin/updates"),
      install: () => post("/v1/admin/updates/install"),
      rollback: () => post("/v1/admin/updates/rollback"),
      /** Which channel the server, or the desktop app, updates from. @param {"server"|"desktop"} which @param {string} name */
      setUpdateChannel: (which, name) => put(`/v1/admin/updates/${which === "server" ? "server" : "desktop"}-channel`, { channel: name }),
      backups: () => get("/v1/admin/backups"),
      backUp: () => post("/v1/admin/backups"),
      computers: () => get("/v1/admin/computers"),
      health: () => get("/v1/admin/health"),
      people: () => get("/v1/admin/people"),
      /** @param {{name: string, email: string, role: string, send: boolean}} body */
      addPerson: body => post("/v1/admin/people", body),
      setRole: (/** @type {Id} */ id, /** @type {string} */ role) => patch(person(id), { role }),
      resendInvite: (/** @type {Id} */ id) => post(`${person(id)}/invite`, { send: true }),
      cancelInvite: (/** @type {Id} */ id) => post(`${person(id)}/cancel-invite`),
      /** A one-time password for someone invited or active: they sign in with it once, then choose their own. */
      setOneTimePassword: (/** @type {Id} */ id, /** @type {string} */ password) => post(`${person(id)}/password`, { password }),
      signOut: (/** @type {Id} */ id) => post(`${person(id)}/sign-out`),
      disable: (/** @type {Id} */ id) => post(`${person(id)}/disable`),
      enable: (/** @type {Id} */ id) => post(`${person(id)}/enable`),
      /** @param {Id} id @param {any} body what becomes of their work */
      removePerson: (id, body) => del(person(id), body),
      workspaces: () => get("/v1/admin/workspaces"),
      policy: () => get("/v1/admin/policy"),
      policyTemplates: () => get("/v1/admin/policy/templates"),
      policyHistory: (/** @type {string} */ layer) => get(`/v1/admin/policy/history${query({ layer })}`),
      draftPolicy: (/** @type {string} */ layer, /** @type {string} */ cedar) => post("/v1/admin/policy/draft", { layer, cedar }),
      applyPolicy: (/** @type {string} */ layer, /** @type {string} */ cedar) => post("/v1/admin/policy/apply", { layer, cedar }),
      rules: () => get("/v1/admin/rules"),
      /** @param {{effect: string, connector: string, tool: string, destinations: string[], words: string}} body */
      addRule: body => post("/v1/admin/rules", body),
      removeRule: (/** @type {Id} */ id) => del(`/v1/admin/rules/${enc(id)}`),
      setAutoReview: (/** @type {boolean} */ acts) => put("/v1/admin/auto-review", { acts }),
      signInPolicy: () => get("/v1/admin/sign-in-policy"),
      setSignInPolicy: (/** @type {any} */ body) => put("/v1/admin/sign-in-policy", body),
      /** @param {string} [filter] a query string without its "?" */
      audit: filter => get(`/v1/admin/audit${filter ? `?${filter}` : ""}`),
      auditExport: (/** @type {string} */ filter) => get(`/v1/admin/audit/export${filter ? `?${filter}` : ""}`),
      retention: () => get("/v1/admin/retention"),
      /** @param {{trash_days: number, backup_days: number}} body */
      setRetention: body => put("/v1/admin/retention", body),
      developerAccess: () => get("/v1/admin/developer-access"),
      identityProvider: () => get("/v1/admin/identity-provider"),
      testIdentityProvider: (/** @type {any} */ body) => post("/v1/admin/identity-provider/test", body),
      pollIdentityProviderTest: () => post("/v1/admin/identity-provider/test/poll"),
      /** Use the provider just tested, or none. @param {any} provider */
      setIdentityProvider: provider => put("/v1/admin/identity-provider", { provider }),
      /** @param {string} [month] YYYY-MM */
      spend: month => get(`/v1/admin/spend${query({ month })}`),
      setSpendLimit: (/** @type {any} */ body) => post("/v1/admin/spend/limits", body),
      /** @param {Id} id @param {{approve: boolean, usd: ?number, note: string}} body */
      answerSpendRequest: (id, body) => post(`/v1/admin/spend/requests/${enc(id)}`, body),
      models: () => get("/v1/admin/models"),
      providers: () => get("/v1/admin/providers"),
      /** @param {Id} id @param {{enabled?: boolean, default_model?: string}} changes */
      updateProvider: (id, changes) => patch(`/v1/admin/providers/${enc(id)}`, changes),
      testProvider: (/** @type {Id} */ id) => post(`/v1/admin/providers/${enc(id)}/test`),
      /** @param {any} body {person|group: who, models} */
      setModelAccess: body => post("/v1/admin/models/access", body),
      testers: () => get("/v1/admin/testers"),
      inviteTester: (/** @type {Id} */ who) => post("/v1/admin/testers/invite", { person: who }),
      /** @param {string} [filter] query string without "?" (e.g. "month=2026-12") */
      roi: filter => get(`/v1/admin/roi${filter ? `?${filter}` : ""}`),
      compliancePublicKey: () => get("/v1/admin/compliance/public-key"),
      /** @param {string} [filter] query string without "?" */
      complianceBundle: filter => get(`/v1/admin/compliance/bundle${filter ? `?${filter}` : ""}`),
      /** @param {string} [filter] query string without "?" */
      auditNdjson: filter => get(`/v1/admin/audit/ndjson${filter ? `?${filter}` : ""}`),
      doctor: () => get("/v1/admin/doctor"),
    },
  };
})();

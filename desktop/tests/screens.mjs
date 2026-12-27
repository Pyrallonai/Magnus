// The desktop app's screens, in a browser against a real server with a
// real computer. MAGNUS_URL, MAGNUS_TOKEN, MAGNUS_CHROMIUM; MAGNUS_SHOTS optional.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { mkdirSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "../..");
const { chromium } = createRequire(import.meta.url)(join(root, "browser/node_modules/playwright-core"));
const env = k => { const v = process.env[k]; if (!v) { console.error(`${k} is not set`); process.exit(2); } return v; };
const [base, token] = ["MAGNUS_URL", "MAGNUS_TOKEN"].map(env), shots = process.env.MAGNUS_SHOTS;
if (shots) mkdirSync(shots, { recursive: true });
const T = 120_000;

const browser = await chromium.launch({ executablePath: env("MAGNUS_CHROMIUM"), args: ["--no-sandbox", "--disable-dev-shm-usage"] });
const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, extraHTTPHeaders: { authorization: `Bearer ${token}` } });
const page = await context.newPage();
page.setDefaultTimeout(T);
const errors = [];
const badResponses = [];
const computerTraffic = [];
page.on("pageerror", e => errors.push(String(e)));
page.on("console", m => { if (m.type() === "error") errors.push(`console: ${m.text()}`); });
page.on("response", async r => {
  const path = new URL(r.url()).pathname;
  if (path.startsWith("/v1/computers/")) computerTraffic.push(`${r.request().method()} ${path} -> ${r.status()}`);
  if (r.status() >= 400) badResponses.push(`${r.status()} ${r.request().method()} ${path}: ${(await r.text().catch(() => "")).slice(0, 200)}`);
});
page.on("dialog", d => d.accept());
let n = 0;
const step = async (name, f) => {
  try { await f(); if (shots) await page.screenshot({ path: join(shots, `${String(++n).padStart(2, "0")}-${name.replaceAll(" ", "-")}.png`) }); console.log(`ok   ${name}`); }
  catch (e) { if (shots) await page.screenshot({ path: join(shots, `FAILED-${name.replaceAll(" ", "-")}.png`) }).catch(() => {}); const toasts = await page.locator(".toast, [data-nova-say]").allTextContents().catch(() => []); const bar = await page.locator("[data-screen-bar]").innerHTML().catch(() => ""); console.error(`FAIL ${name}: ${e.message}\npage errors: ${errors.join("; ")}\ntoasts: ${toasts.join("; ")}\nhttp errors: ${badResponses.join(" | ")}\ncomputer traffic: ${computerTraffic.slice(-20).join(" | ")}\nbar: ${bar}`); await browser.close(); process.exit(1); }
};
const go = hash => page.evaluate(h => { location.hash = h; }, hash);
const ask = async text => {
  await go("#/chat/new");
  await page.locator("#msg").fill(text);
  await page.locator("#send").click();
};
// The page's policy forbids waitForFunction.
const until = async fn => {
  for (const end = Date.now() + T; Date.now() < end; await page.waitForTimeout(100)) if (await page.evaluate(fn)) return;
  throw new Error(`timed out: ${fn}`);
};
let computer;

// The Computers link is in the Developer section only (c00e7e9); the
// person's computer is still at #/computer.
await step("open the app", async () => {
  await page.goto(base);
  await page.locator("#main").waitFor();
  // A newcomer is shown the onboarding once; close it as they would.
  await page.locator("#onboarding[open] [data-onb-close]").click({ timeout: 10000 }).catch(() => {});
});

// The person's one computer is there with nobody making it (spec rev 142),
// and opening it is a use, which wakes it: there is no Start button (spec
// rev 131, Lifecycle).
await step("open your computer, and opening it wakes it", async () => {
  await go("#/computer");
  await page.locator("[data-computer] a").first().click();
  computer = new URL(page.url()).hash.split("/")[2];
});

await step("watch its screen", async () => {
  await until(() => document.querySelector("#preview")?.src.startsWith("data:image"));
});

await step("take control and hand back", async () => {
  await page.getByRole("button", { name: "Take control" }).click();
  await until(() => { const c = document.querySelector("#display"); return c?.width > 0 && c.getContext("2d").getImageData(0, 0, 1, 1).data[3] === 255; });
  await page.locator("#display").click({ position: { x: 50, y: 50 } });
  await page.keyboard.press("a");
  assert.equal(await page.locator("#display-error").isHidden(), true);
  const held = await page.evaluate(id => Magnus.api("GET", `/v1/computers/${id}`), computer);
  assert.ok(held.controller, "nobody holds the screen");
  // The control strip's button; the screen's hold overlay has its own (90cd678).
  await page.locator("button[data-done]").click();
  await page.getByRole("button", { name: "Take control" }).waitFor();
  const after = await page.evaluate(id => Magnus.api("GET", `/v1/computers/${id}`), computer);
  assert.equal(after.controller, null, "the screen was not handed back");
});

await step("see the takeover in the activity", async () => {
  await page.locator("nav.tabs").getByRole("link", { name: "Activity", exact: true }).click();
  await page.locator("#computer-tab tr").first().waitFor();
});

await step("browse, edit and bulk delete files", async () => {
  const write = (path, text) => page.evaluate(([id, path, text]) => Magnus.api("PUT", `/v1/computers/${id}/files`, { path, data_b64: btoa(text) }), [computer, path, text]);
  await write("/workspace/note.txt", "first");
  await write("/workspace/old.txt", "gone soon");
  await page.locator("nav.tabs").getByRole("link", { name: "Files", exact: true }).click();
  const row = name => page.locator(`tr[data-file="${name}"]`);
  await row("note.txt").locator("[data-browse]").click();
  await page.locator("#file-text").fill("second");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await row("note.txt").waitFor();
  const raw = await context.request.get(`${base}/v1/computers/${computer}/files/raw?path=${encodeURIComponent("/workspace/note.txt")}`);
  assert.equal(await raw.text(), "second", "the edit was not saved");
  await row("note.txt").locator("[data-pick]").check();
  await row("old.txt").locator("[data-pick]").check();
  await page.getByRole("button", { name: "Delete selected" }).click();
  await page.locator("dialog.ask").getByRole("button", { name: "Delete" }).click();
  await row("old.txt").waitFor({ state: "detached" });
  await row("note.txt").waitFor({ state: "detached" });
});

// The shared project is a shared chat (decisions/2026-11-09-team-workspace-experience.md):
// a new workspace opens on its first channel, files and knowledge belong to a
// project, and people join by invite. A channel is the one chat view, the
// personal chat's (chat-view.js): its composer and list are the same.
const composer = () => page.locator("#say");

await step("use a shared project", async () => {
  // A shared project is started from the sidebar's Projects group
  // (eea5aa0); its conversation is the one chat view on the unified Stage,
  // with no rail of its own (46d0dd8).
  await page.getByRole("group", { name: "Projects" }).getByRole("link", { name: "Shared", exact: true }).click();
  await page.locator("#shared-name").fill("Research");
  await page.getByRole("button", { name: "Create" }).click();
  await page.locator("#msg").fill("Hello everyone");
  await composer().getByRole("button", { name: "Send" }).click();
  await page.locator("#thread [data-entry]", { hasText: "Hello everyone" }).waitFor();
});

await step("whisper and share it", async () => {
  await page.locator("#msg").fill("Say something privately");
  await page.locator("#say [data-whisper]").check();
  await composer().getByRole("button", { name: "Send" }).click();
  // Checking is internal (spec rev 140): no review comes first.
  await page.locator("#thread [data-whisper]", { hasText: "A private answer" }).waitFor();
  assert.equal(await page.locator("#thread [data-entry]", { hasText: "A private answer" }).count(), 0, "the whisper reached the channel");
  await page.locator("#thread [data-whisper]").getByRole("button", { name: "Share" }).click();
  await page.locator("#thread [data-entry]", { hasText: "A private answer" }).waitFor();
});

await step("invite someone, and keep files and knowledge in a project", async () => {
  // People are added from the conversation's Members chip, projects made
  // from the one Ctrl+K palette, and a project's views are the links of the
  // head's Workspace views menu (#/shared/:ws/p/:id/files, shown in stage
  // themes): followed here as that menu does.
  await page.getByRole("button", { name: "Members and project settings" }).first().click();
  await page.getByLabel("Add collaborator by name or email").fill("newcomer@corp.example");
  await page.locator("[data-people-invite]").getByRole("button", { name: "Add", exact: true }).click();
  await page.locator("[data-invite-result]", { hasText: "Send them this link" }).waitFor();
  await page.keyboard.press("Control+K");
  await page.locator("#workspace-query").fill("Launch");
  await page.locator("#workspace-search").getByRole("option", { name: /^New project Launch/ }).click();
  await page.waitForURL(/#\/shared\/[^/]+\/p\/[^/]+$/);
  const project = await page.evaluate(() => location.hash);
  const view = tab => go(`${project}/${tab}`);
  await view("files");
  await page.locator("[data-project-files]").setInputFiles({ name: "plan.txt", mimeType: "text/plain", buffer: Buffer.from("the plan") });
  const file = page.locator('[data-coedit-file="plan.txt"]');
  await file.waitFor();
  await file.locator("[data-file-delete]").click();
  await page.locator("dialog.ask").getByRole("button", { name: "Delete" }).click();
  await file.waitFor({ state: "detached" });
  await view("knowledge");
  await page.getByLabel("Statement").fill("Fridays are for reviews");
  await page.locator("[data-new-entry]").getByRole("button", { name: "Add" }).click();
  await page.locator("[data-entry]", { hasText: "Fridays" }).waitFor();
});

await step("run agent-made html with no network", async () => {
  await ask("Make a page");
  await page.frameLocator("iframe.ui-html").locator("body", { hasText: "script ran" }).waitFor();
});

await step("show a connector's view", async () => {
  await ask("Look at record 42");
  await page.frameLocator("iframe.ui-html").locator("body", { hasText: "view got" }).waitFor();
});

await step("sign in through a secure card", async () => {
  const sent = [];
  await page.route("**/v1/identities/ident/secure-form", r => { sent.push(r.request().postDataJSON()); r.fulfill({ json: { filled: true } }); });
  await go("#/projects");
  await page.getByRole("heading", { name: "Shared projects" }).waitFor();
  await page.evaluate(() => {
    const item = { id: "sf", kind: "secure_form", status: "open", can_respond: true, summary: "Sign in", details: { identity: "ident", site: "example.test", password_field: "#p", username_field: "#u" } };
    App.inbox.push(item);
    document.querySelector("#main").innerHTML = card(item);
  });
  await page.getByRole("button", { name: "Decline" }).waitFor();
  await page.getByLabel("Username").fill("ada");
  await page.getByLabel("Password").fill("hunter2");
  await page.getByRole("button", { name: "Sign in" }).click();
  await until(() => document.querySelector("#main [data-password]")?.value === "" || !document.querySelector("#main [data-password]"));
  assert.deepEqual(sent.map(s => [s.target, s.value, s.submit]), [["#u", "ada", false], ["#p", "hunter2", true]]);
  await page.unroute("**/v1/identities/ident/secure-form");
  await page.evaluate(() => { App.inbox = App.inbox.filter(i => i.id !== "sf"); });
});

await step("settle what the monitor held", async () => {
  await go("#/inbox");
  const held = page.locator("article.item.monitor");
  await held.waitFor();
  await held.getByRole("button", { name: "Allow" }).click();
  await held.waitFor({ state: "detached" });
});

assert.deepEqual(errors, [], "the page threw");
await browser.close();
console.log("screens ok");

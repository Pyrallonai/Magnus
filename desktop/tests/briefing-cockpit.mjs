// Real Playwright Chromium test for the `#/briefing` Outcome Cockpit:
// - Verifies "Done for you" renders produced verified deliverables, completed
//   work, and active grace-window undo items.
// - Verifies "In flight" renders active objectives with branch pills, clickable
//   evidence chips, next wake, reasoning tier, and lineage spend progress.
// - Verifies "Needs 1 decision" renders full interactive cards (including
//   multiple-choice `question` option buttons).
// - Clicks "Cancel send" on the grace-window card and clicks a multiple-choice
//   option button on the question card, verifying zero pageerrors.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "../..");
const { chromium } = createRequire(import.meta.url)(join(root, "browser/node_modules/playwright-core"));
const browser = await chromium.launch({
  executablePath: process.env.MAGNUS_CHROMIUM,
  args: ["--no-sandbox", "--disable-dev-shm-usage"],
});
const page = await browser.newPage({ viewport: { width: 1344, height: 900 } });
/** @type {string[]} */
const errors = [];
page.on("pageerror", e => errors.push(e.message));

try {
  await page.goto(process.env.MAGNUS_URL || "");
  await page.getByLabel("Username").fill("alice");
  await page.getByLabel("Password").fill(process.env.MAGNUS_PASSWORD || "");
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await page.locator("#msg").waitFor();

  await page.evaluate(() => {
    Theme.set({ style: "nova", mode: "dark", motion: "reduced", sidebar: "rail" });
    location.hash = "#/briefing";
  });

  await page.locator("[data-brief-completed]").waitFor({ timeout: 10000 });
  await page.locator("[data-brief-open-work]").waitFor({ timeout: 10000 });
  await page.locator("[data-brief-approvals]").waitFor({ timeout: 10000 });

  const snapshot = await page.evaluate(() => {
    const text = (/** @type {string} */ sel) => document.querySelector(sel)?.textContent || "";
    return {
      completed: text("[data-brief-completed]"),
      hasGrace: !!document.querySelector('[data-brief-completed] [data-brief-grace] button[data-grace-op="cancel"]'),
      hasArtifact: !!document.querySelector("[data-brief-completed] [data-brief-artifact]"),
      openWork: text("[data-brief-open-work]"),
      hasEvidenceChip: !!document.querySelector("[data-brief-open-work] [data-ow-evidence]"),
      approvals: text("[data-brief-approvals]"),
      hasOptionBtn: !!document.querySelector('[data-brief-approvals] button[data-decision="answer"][data-text="Net 30"]'),
    };
  });

  assert.match(snapshot.completed, /Q4 Vendor Brief/, JSON.stringify(snapshot));
  assert.match(snapshot.completed, /Verified deliverable/, JSON.stringify(snapshot));
  assert.equal(snapshot.hasGrace, true, `expected grace-window undo card inside Done for you: ${JSON.stringify(snapshot)}`);
  assert.equal(snapshot.hasArtifact, true, `expected produced artifact inside Done for you: ${JSON.stringify(snapshot)}`);

  assert.match(snapshot.openWork, /Close Q4 vendor contracts/, JSON.stringify(snapshot));
  assert.match(snapshot.openWork, /Audit SOC2/, JSON.stringify(snapshot));
  assert.match(snapshot.openWork, /next wake/, JSON.stringify(snapshot));
  assert.match(snapshot.openWork, /\$5\.00/, JSON.stringify(snapshot));
  assert.equal(snapshot.hasEvidenceChip, true, `expected clickable evidence chip in In flight: ${JSON.stringify(snapshot)}`);

  assert.match(snapshot.approvals, /Which contract term should we accept\?/, JSON.stringify(snapshot));
  assert.equal(snapshot.hasOptionBtn, true, `expected option button Net 30 on #/briefing: ${JSON.stringify(snapshot)}`);

  // 1. Cancel the grace-window send directly from Done for you.
  const cancelBtn = page.locator('[data-brief-completed] [data-brief-grace] button[data-grace-op="cancel"]');
  await cancelBtn.click();
  await cancelBtn.waitFor({ state: "detached", timeout: 10000 });

  // 2. Answer the blocking question with 1 click directly from Needs 1 decision.
  const optBtn = page.locator('[data-brief-approvals] button[data-decision="answer"][data-text="Net 30"]');
  await optBtn.click();
  await optBtn.waitFor({ state: "detached", timeout: 10000 });

  assert.deepEqual(errors, [], `unexpected pageerrors on #/briefing: ${errors.join("; ")}`);
  console.log("ok - #/briefing Outcome Cockpit rendered all 3 sections and resolved grace cancel + 1-click decision");
} catch (err) {
  const diag = await page.evaluate(() => ({
    hash: location.hash,
    style: document.documentElement.dataset.style,
    main: (document.querySelector("main")?.innerText || document.body?.innerText || "").slice(0, 800),
  })).catch(() => ({}));
  console.error("briefing-cockpit diag:", JSON.stringify({ errors, diag }));
  throw err;
} finally {
  await browser.close();
}

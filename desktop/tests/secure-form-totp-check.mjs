// Verifies desktop/ui/computers.js renders and submits password+TOTP and
// TOTP-only secure_form cards, forwarding totp_secret to Server.computers.secureForm.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

const ui = path.resolve(import.meta.dirname, "../ui");
const src = fs.readFileSync(path.join(ui, "computers.js"), "utf8");

let clickHandler = null;
const calls = [];
const toasts = [];

function makeEl(init = {}) {
  return {
    value: "",
    checked: false,
    disabled: false,
    dataset: {},
    ...init,
  };
}

const ctx = {
  UI: {},
  route() {},
  window: { addEventListener() {} },
  document: {
    addEventListener(ev, fn) {
      if (ev === "click") clickHandler = fn;
    },
  },
  App: { inbox: [], computers: [], me: { id: "alice" } },
  Theme: { look: { mode: "light" } },
  Server: {
    computers: {
      async secureForm(id, body) {
        calls.push({ id, body });
        return { filled: true };
      },
    },
  },
  esc: s => String(s ?? "").replace(/[&<>"]/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c])),
  fieldValue: v => `<span>${v ?? ""}</span>`,
  toast: m => toasts.push(m),
  refresh: async () => {},
  $: (sel, root) => root._map?.[sel] || null,
  $$: () => [],
};
vm.createContext(ctx);
vm.runInContext(src, ctx);

assert.equal(typeof ctx.secureFormCard, "function");
assert.equal(typeof clickHandler, "function");

// 1. Password + TOTP card renders both password and TOTP inputs
const htmlBoth = ctx.secureFormCard({
  id: "item_1",
  can_respond: true,
  details: { identity: "id_1", site: "https://erp.example", username_field: "e1", password_field: "e2", totp_field: "e3" },
});
assert.match(htmlBoth, /data-password/);
assert.match(htmlBoth, /data-totp-code/);
assert.match(htmlBoth, /data-totp-secret/);

// 2. TOTP-only card omits password input and renders TOTP inputs
const htmlTotpOnly = ctx.secureFormCard({
  id: "item_2",
  can_respond: true,
  details: { identity: "id_2", site: "https://erp.example", totp_field: "e9" },
});
assert.doesNotMatch(htmlTotpOnly, /data-password/);
assert.match(htmlTotpOnly, /data-totp-code/);
assert.match(htmlTotpOnly, /data-totp-secret/);

// 3. Submitting TOTP-only card with authenticator secret forwards totp_secret to Server.computers.secureForm
ctx.App.inbox = [{ id: "item_2", can_respond: true, details: { identity: "id_2", site: "https://erp.example", totp_field: "e9" } }];
const totpSecretEl = makeEl({ value: "JBSWY3DPEHPK3PXP" });
const totpCodeEl = makeEl({ value: "" });
const rememberEl = makeEl({ checked: true });
const form = {
  dataset: { secure: "item_2" },
  _map: { "[data-totp-code]": totpCodeEl, "[data-totp-secret]": totpSecretEl, "[data-remember]": rememberEl },
};
const btn = makeEl({ closest: sel => (sel === "[data-secure]" ? form : sel === "[data-fill]" ? btn : null) });
await clickHandler({ target: btn });

assert.equal(calls.length, 1);
assert.equal(calls[0].id, "id_2");
assert.deepEqual(JSON.parse(JSON.stringify(calls[0].body)), {
  target: "e9",
  value: "",
  submit: true,
  save: true,
  totp_secret: "JBSWY3DPEHPK3PXP",
  is_totp: true,
});
assert.equal(totpSecretEl.value, "", "secret input must be cleared after submit");
assert.equal(toasts.at(-1), "Signed in. The agent carries on.");

console.log("secure-form-totp-check: ok");

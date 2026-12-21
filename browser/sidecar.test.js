'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { describe, it } = require('node:test');
const { hide, createServer, formatError, parseTarget, collectSnapshot } = require('./sidecar');

describe('sidecar secret masking & Unix socket framing', () => {
  it('hide masks only the given run secret set', () => {
    const runA = new Set(['alpha-secret']);
    const runB = new Set(['beta-secret']);
    const body = 'alpha-secret and beta-secret';
    assert.equal(hide(runA, body), '(hidden) and beta-secret');
    assert.equal(hide(runB, body), 'alpha-secret and (hidden)');
    assert.equal(hide(new Set(['']), body), body);
  });

  it('reassembles split multi-byte UTF-8 chunks without corruption', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidecar-test-'));
    const sock = path.join(dir, 's.sock');
    const srv = createServer(async req => ({ echo: req.text }));
    await new Promise(r => srv.listen(sock, () => { fs.chmodSync(sock, 0o600); r(); }));
    try {
      assert.equal(fs.statSync(sock).mode & 0o777, 0o600);
      const raw = Buffer.from(JSON.stringify({ text: 'café 🎉' }) + '\n', 'utf8');
      // Split right inside multi-byte UTF-8 sequences ('é' and '🎉').
      const reply = await new Promise((resolve, reject) => {
        const c = net.connect(sock, () => {
          let off = 0;
          const step = () => {
            if (off >= raw.length) return;
            c.write(raw.subarray(off, off + 2));
            off += 2;
            setTimeout(step, 2);
          };
          step();
        });
        const chunks = [];
        c.on('data', d => chunks.push(d));
        c.on('end', () => resolve(JSON.parse(Buffer.concat(chunks).toString('utf8'))));
        c.on('error', reject);
      });
      assert.equal(reply.echo, 'café 🎉');
    } finally {
      srv.close();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it('rejects requests exceeding maxBytes', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidecar-cap-'));
    const sock = path.join(dir, 's.sock');
    const srv = createServer(async () => ({ ok: true }), 32);
    await new Promise(r => srv.listen(sock, r));
    try {
      const reply = await new Promise((resolve, reject) => {
        const c = net.connect(sock, () => c.write('{"text":"' + 'a'.repeat(64) + '"}\n'));
        const chunks = [];
        c.on('data', d => chunks.push(d));
        c.on('end', () => resolve(JSON.parse(Buffer.concat(chunks).toString('utf8'))));
        c.on('error', reject);
      });
      assert.equal(reply.error, 'request exceeds size limit');
    } finally {
      srv.close();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it('formatError keeps up to 3 lines and caps length at 500 chars', () => {
    assert.equal(formatError(new Error('line 1\nline 2\nline 3\nline 4')), 'line 1\nline 2\nline 3');
    assert.equal(formatError(new Error('x'.repeat(700))).length, 500);
  });

  it('parseTarget distinguishes main-frame refs, child-frame refs, and text', () => {
    assert.deepEqual(parseTarget('e12'), { frameIndex: 0, ref: 'e12' });
    assert.deepEqual(parseTarget('f2_e7'), { frameIndex: 2, ref: 'f2_e7' });
    assert.equal(parseTarget('Sign in'), null);
  });

  it('collectSnapshot walks shadow DOM, display: contents, zero-box wrappers, semantic tags, and nested interactives', () => {
    class MockElement {
      constructor(tag, { attrs = {}, style = {}, rect = { width: 100, height: 20 }, text = '', children = [], shadowChildren = null, href = '', value = '', role = null } = {}) {
        this.tagName = tag.toUpperCase();
        this.attrs = { ...attrs };
        if (role) this.attrs.role = role;
        this.style = { display: 'block', visibility: 'visible', ...style };
        this.rect = rect;
        this.childNodes = text ? [{ nodeType: 3, textContent: text }] : [];
        this.children = children;
        this.shadowRoot = shadowChildren ? { children: shadowChildren } : null;
        this.href = href;
        this.value = value;
        this.innerText = text;
        this.textContent = text;
        this.isContentEditable = false;
      }
      hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
      getAttribute(k) { return this.attrs[k] ?? null; }
      setAttribute(k, v) { this.attrs[k] = v; }
      removeAttribute(k) { delete this.attrs[k]; }
      getBoundingClientRect() { return this.rect; }
    }

    const oldDoc = globalThis.document;
    const oldEl = globalThis.Element;
    const oldStyle = globalThis.getComputedStyle;
    try {
      const shadowBtn = new MockElement('button', { text: 'Shadow OK' });
      const nestedBtn = new MockElement('button', { text: 'Nested Action' });
      const body = new MockElement('body', {
        children: [
          new MockElement('script', { text: 'ignore me' }),
          new MockElement('div', { attrs: { hidden: '' }, children: [new MockElement('p', { text: 'hidden text' })] }),
          new MockElement('div', { attrs: { 'aria-hidden': 'true' }, children: [new MockElement('p', { text: 'aria hidden' })] }),
          new MockElement('main', {
            style: { display: 'contents' },
            rect: { width: 0, height: 0 },
            children: [
              new MockElement('article', { text: 'Article lead' }),
              new MockElement('section', {
                rect: { width: 0, height: 0 },
                children: [
                  new MockElement('time', { text: '2026-12-21' }),
                  new MockElement('figcaption', { text: 'Caption text' }),
                  new MockElement('custom-card', { shadowChildren: [shadowBtn] }),
                  new MockElement('div', {
                    role: 'button',
                    text: 'Outer Card',
                    children: [nestedBtn],
                  }),
                ],
              }),
            ],
          }),
          new MockElement('h1', {
            text: 'Headline',
            children: [new MockElement('a', { text: 'Headline Link', href: 'https://example.test/' })],
          }),
        ],
      });
      globalThis.document = { body };
      globalThis.Element = MockElement;
      globalThis.getComputedStyle = el => el.style;

      const mainSnap = collectSnapshot('');
      assert.match(mainSnap, /Article lead/);
      assert.match(mainSnap, /2026-12-21/);
      assert.match(mainSnap, /Caption text/);
      assert.match(mainSnap, /\[e1\] button "Shadow OK"/);
      assert.match(mainSnap, /\[e2\] button "Outer Card"/);
      assert.match(mainSnap, /\[e3\] button "Nested Action"/);
      assert.match(mainSnap, /h1: Headline/);
      assert.match(mainSnap, /\[e4\] link "Headline Link" -> https:\/\/example\.test\//);
      assert.doesNotMatch(mainSnap, /ignore me|hidden text|aria hidden/);

      const childSnap = collectSnapshot('f1_');
      assert.match(childSnap, /\[f1_e1\] button "Shadow OK"/);
      assert.equal(shadowBtn.getAttribute('data-magnus-ref'), 'f1_e1');
    } finally {
      globalThis.document = oldDoc;
      globalThis.Element = oldEl;
      globalThis.getComputedStyle = oldStyle;
    }
  });
});

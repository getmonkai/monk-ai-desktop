// Runs in Monk AI's browser window before any script of the page: reads the page as lines and things to use, and uses them.
// It answers only with text, which Rust treats as untrusted. Limit: it shares the page's world, so a hostile page can lie to
// it (patched DOM methods, misleading labels) or call it. It gets nothing from that which it could not do to itself.
(() => {
  'use strict';
  const W = window, D = document;
  // Taken now, before the page can replace them.
  const stringify = JSON.stringify, style = W.getComputedStyle.bind(W), now = Date.now;
  const click = HTMLElement.prototype.click, dispatch = EventTarget.prototype.dispatchEvent;
  const setter = (C) => Object.getOwnPropertyDescriptor(C.prototype, 'value').set;
  const setInput = setter(HTMLInputElement), setArea = setter(HTMLTextAreaElement), setSelect = setter(HTMLSelectElement);
  const requestSubmit = HTMLFormElement.prototype.requestSubmit;

  let last = now();
  const busy = new Set();
  new MutationObserver(() => { last = now(); }).observe(D, { subtree: true, childList: true, characterData: true });
  const track = () => {
    const t = { at: now() };
    busy.add(t);
    return () => { busy.delete(t); last = now(); };
  };
  const realFetch = W.fetch;
  if (realFetch) {
    W.fetch = function (...a) {
      const done = track(), p = Reflect.apply(realFetch, W, a);
      p.then(done, done);
      return p;
    };
  }
  const realSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function (...a) {
    const done = track();
    this.addEventListener('loadend', done, { once: true });
    return Reflect.apply(realSend, this, a);
  };

  const THINGS = 'a[href],button,input:not([type=hidden]),textarea,select,summary,[onclick],[contenteditable=""],[contenteditable=true],[role=button],[role=link],[role=checkbox],[role=radio],[role=switch],[role=tab],[role=menuitem],[role=option],[role=combobox],[role=textbox],[role=searchbox]';
  const MENU = 'nav,aside,footer,header,[role=navigation],[role=banner],[role=contentinfo],[role=complementary],[role=menu],[role=menubar]';
  const SKIP = new Set(['script', 'style', 'noscript', 'template', 'svg', 'canvas', 'iframe', 'video', 'audio', 'head']);
  const els = [], secrets = new WeakSet();
  // Half an emoji left by a cut would make the whole answer unreadable for Rust, so lone halves go.
  const clean = (s) => String(s || '').replace(/\p{Cs}/gu, '').replace(/\s+/g, ' ').trim();
  const cut = (s, n) => clean(clean(s).slice(0, n));

  // Tauri's dialog plugin replaces the page's message boxes, and its confirm() returns a promise, which a page reads as
  // "yes". The real ones are out of reach, so a box is never shown: the answer is "no", and a job is told what was asked.
  let asked = '';
  const box = (no) => (text) => {
    asked = cut(text, 150) || 'message';
    return no;
  };
  W.alert = box();
  W.confirm = box(false);
  W.prompt = box(null);
  // A new tab opens in this window anyway. Said before Tauri's opener script (a bubbling listener) swallows the click.
  const here = (x) => x?.getAttribute?.('target') !== '_self' && (x?.getAttribute?.('target') || D.querySelector('base[target]')) && x.setAttribute('target', '_self');
  W.addEventListener('click', (e) => here(e.composedPath().find((x) => x.localName === 'a' || x.localName === 'area')), true);
  W.addEventListener('submit', (e) => here(e.target), true);

  // Once seen as a password or card box it stays one, also after "show password".
  const isSecret = (e) => {
    const t = e.localName;
    if ((t === 'input' || t === 'textarea' || e.isContentEditable) && (e.type === 'password'
      || /password|cc-/i.test(e.getAttribute('autocomplete') || '')
      || /passw|card.?num|cvc|cvv/i.test((e.getAttribute('name') || '') + ' ' + (e.id || '')))) secrets.add(e);
    return secrets.has(e);
  };

  const kindOf = (e) => {
    const t = e.localName, r = e.getAttribute('role'), type = t === 'input' ? e.type : '';
    if (isSecret(e)) return 'password';
    if (type === 'checkbox' || type === 'radio' || r === 'checkbox' || r === 'radio' || r === 'switch') return 'checkbox';
    if (['button', 'submit', 'reset', 'image', 'file'].includes(type)) return 'button';
    if (t === 'select') return 'select';
    if (t === 'input' || t === 'textarea' || e.isContentEditable || r === 'textbox' || r === 'searchbox' || r === 'combobox') return 'field';
    if (t === 'a' || r === 'link') return 'link';
    return 'button';
  };

  const labelText = (l) => {
    let s = '';
    const w = D.createTreeWalker(l, NodeFilter.SHOW_TEXT);
    while (w.nextNode()) if (!w.currentNode.parentElement.closest('select,textarea,script,style')) s += w.currentNode.nodeValue + ' ';
    return s;
  };

  // Everything that names it, so a label read only by screen readers cannot hide the words on the button, or the other way round.
  const nameOf = (e, kind) => {
    const out = [];
    const add = (s) => {
      s = cut(s, 120);
      if (s && !out.some((x) => x.toLowerCase().includes(s.toLowerCase()))) out.push(s);
    };
    const attr = (a) => add(e.getAttribute(a));
    const by = () => (e.getAttribute('aria-labelledby') || '').split(/\s+/).forEach((id) => id && add(D.getElementById(id)?.textContent));
    if (kind === 'field' || kind === 'select' || kind === 'checkbox' || kind === 'password') {
      for (const l of e.labels || []) add(labelText(l));
      attr('aria-label'); by(); attr('placeholder');
      if (kind === 'checkbox') add(e.innerText);
      if (!out.length) attr('title');
      if (!out.length) attr('name');
    } else {
      add(e.localName === 'input' ? e.value : e.innerText || e.textContent);
      attr('aria-label'); by(); attr('alt');
      for (const i of e.querySelectorAll('img[alt],svg title,[aria-label]')) add(i.getAttribute('alt') || i.getAttribute('aria-label') || i.textContent);
      if (!out.length || kind === 'button') attr('title');
    }
    return cut(out.join(' / '), 300);
  };

  const formOf = (e) => e.form || e.closest('form');
  const submitter = (f) => f.querySelector('button:not([type]),button[type=submit],input[type=submit],input[type=image]');
  const web = (u) => {
    try {
      const a = new URL(u, D.baseURI);
      return a.protocol === 'http:' || a.protocol === 'https:' ? a.href : null;
    } catch { return null; }
  };

  const about = (e, enter) => {
    const kind = kindOf(e);
    let name = nameOf(e, kind), url = null;
    const link = e.closest('a[href]');
    const t = e.localName;
    const submits = ((t === 'button' && e.type === 'submit') || (t === 'input' && (e.type === 'submit' || e.type === 'image'))) && e.form;
    if (link) url = web(link.getAttribute('href'));
    else if (submits || (enter && formOf(e))) {
      const f = formOf(e), b = submits ? e : submitter(f);
      url = web(b?.getAttribute('formaction') || f.getAttribute('action') || D.URL);
    }
    if (enter) {
      const f = formOf(e), b = f && submitter(f);
      name = clean(`${name} submit ${b ? nameOf(b, 'button') : ''}`);
    }
    return { name, kind, url };
  };

  const snap = () => {
    const lines = [], things = [];
    let buf = '', bufMain = false, hold = 0, size = 0;
    const roots = [...D.querySelectorAll('main,[role=main]')];
    if (!roots.length) {
      const a = D.querySelectorAll('article');
      if (a.length === 1) roots.push(a[0]);
    }
    const root = roots.sort((a, b) => b.textContent.length - a.textContent.length).find((r) => r.textContent.trim().length > 200);
    const push = (t, main) => {
      if (!t || size > 300000 || lines.at(-1)?.t === t) return;
      size += t.length;
      lines.push({ t, main });
    };
    const flush = () => {
      if (hold) { buf += ' '; return; }
      push(clean(buf), bufMain);
      buf = '';
    };
    const walk = (node, main, menu, seen) => {
      const kids = node.shadowRoot ? node.shadowRoot.childNodes : node.localName === 'slot' && node.assignedNodes().length ? node.assignedNodes() : node.childNodes;
      for (const c of kids) {
        if (size > 300000) return;
        if (c.nodeType === 3) {
          if (seen && c.nodeValue.trim()) bufMain = main && !menu;
          if (seen) buf += c.nodeValue;
          continue;
        }
        if (c.nodeType !== 1 || SKIP.has(c.localName)) continue;
        // Footnote marks such as [12] only cost room.
        if (c.localName === 'sup' && /^\s*\[.{1,12}\]\s*$/.test(c.textContent)) continue;
        const s = style(c);
        if (s.display === 'none') continue;
        const visible = s.visibility !== 'hidden' && s.visibility !== 'collapse';
        const inMain = main || c === root;
        const isMenu = menu || (c.matches(MENU) && !(c.localName === 'header' && c.closest('main,article')));
        if (c.localName === 'br') { flush(); continue; }
        if (visible && things.length < 1500 && c.matches(THINGS) && c.getClientRects().length) {
          things.push({ e: c, line: lines.length, main: inMain && !isMenu });
          if (c.matches('input,textarea,select') || c.isContentEditable) continue;
        }
        const inline = s.display.startsWith('inline') || s.display === 'contents';
        if (c.localName === 'tr' && !hold && c.textContent.length < 600 && !c.querySelector('table,ul,ol,p')) {
          flush();
          const cells = [];
          hold++;
          for (const cell of c.children) {
            walk(cell.parentNode === c ? { childNodes: [cell] } : cell, inMain, isMenu, visible);
            if (clean(buf)) cells.push(clean(buf));
            buf = '';
          }
          hold--;
          push(cells.length === 2 ? `${cells[0].replace(/:$/, '')}: ${cells[1]}` : cells.join(' | '), inMain && !isMenu);
          continue;
        }
        if (!inline) flush();
        else if (s.display !== 'inline') buf += ' ';
        walk(c, inMain, isMenu, visible);
        if (!inline) flush();
        else if (s.display !== 'inline') buf += ' ';
      }
    };
    if (D.body) walk(D.body, !root, false, true);
    flush();

    // Main content first, then menus and the rest; the numbers follow that order.
    const at = new Array(lines.length);
    const order = [...lines.keys()].sort((a, b) => lines[b].main - lines[a].main || a - b);
    order.forEach((from, to) => { at[from] = to; });
    things.sort((a, b) => b.main - a.main);
    els.length = 0;
    const list = things.map((t) => {
      const e = t.e, { name, kind } = about(e);
      els.push(e);
      const o = { n: els.length, kind, name, line: at[Math.min(t.line, lines.length - 1)] ?? 0, main: t.main };
      if (kind === 'field') o.value = cut(e.isContentEditable ? e.innerText : e.value, 80);
      if (kind === 'select') {
        o.value = cut(e.selectedOptions?.[0]?.text, 80);
        o.options = [...(e.options || [])].slice(0, 12).map((p) => cut(p.text, 30)).join(', ');
      }
      if (kind === 'checkbox') o.value = e.checked || e.getAttribute('aria-checked') === 'true' ? 'on' : 'off';
      return o;
    });
    return { title: clean(D.title), lines: order.map((i) => lines[i].t), things: list };
  };

  const find = (n) => {
    const e = els[n - 1];
    if (!e || !e.isConnected) throw new Error(`There is no thing number ${n} on this page now. Read it again (site.read).`);
    return e;
  };

  const key = (e, type) => Reflect.apply(dispatch, e, [new KeyboardEvent(type, { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true, composed: true })]);
  const fire = (e, ev) => Reflect.apply(dispatch, e, [ev]);

  // Found, checked and used in one go, so the page cannot swap it in between.
  const act = (a) => {
    const e = find(a.n);
    const is = about(e, a.enter);
    if (is.kind === 'password') throw new Error('Monk AI does not use password or card boxes. Sign in yourself in the Monk AI browser.');
    if (is.name !== a.name || is.kind !== a.kind || is.url !== (a.url ?? null)) throw new Error('That part of the page changed. Read it again (site.read).');
    if (e.disabled || e.getAttribute('aria-disabled') === 'true') throw new Error('That is switched off on the page now.');
    asked = '';
    last = now();
    e.scrollIntoView({ block: 'center' });
    e.focus?.();
    if (a.do === 'press') {
      if (e.type === 'file') throw new Error('Monk AI does not choose files on a website.');
      const o = { bubbles: true, cancelable: true, composed: true, view: W, button: 0 };
      fire(e, new PointerEvent('pointerdown', o));
      fire(e, new MouseEvent('mousedown', o));
      fire(e, new PointerEvent('pointerup', o));
      fire(e, new MouseEvent('mouseup', o));
      if (e instanceof HTMLElement) Reflect.apply(click, e, []);
      else fire(e, new MouseEvent('click', o));
      return { asked };
    }
    const text = String(a.text ?? ''), t = e.localName;
    const changed = () => {
      fire(e, new InputEvent('input', { bubbles: true, composed: true, inputType: 'insertText', data: text }));
      fire(e, new Event('change', { bubbles: true }));
    };
    if (t === 'select') {
      const want = clean(text).toLowerCase(), all = [...e.options];
      const o = all.find((p) => clean(p.text).toLowerCase() === want || p.value.toLowerCase() === want) || all.find((p) => want && clean(p.text).toLowerCase().includes(want));
      if (!o) throw new Error('That choice is not in the list.');
      Reflect.apply(setSelect, e, [o.value]);
      changed();
    } else if (t === 'textarea' || (t === 'input' && !['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'file'].includes(e.type))) {
      if (e.readOnly) throw new Error('That box cannot be changed.');
      Reflect.apply(t === 'input' ? setInput : setArea, e, [text]);
      changed();
      fire(e, new KeyboardEvent('keyup', { bubbles: true }));
    } else if (e.isContentEditable) {
      getSelection().selectAllChildren(e);
      if (!D.execCommand('insertText', false, text)) throw new Error('The page did not take the text.');
    } else {
      throw new Error('Nothing can be typed there. Press it instead, or pick another thing.');
    }
    if (a.enter) {
      const go = key(e, 'keydown') && key(e, 'keypress');
      const f = formOf(e);
      if (go && f) {
        const b = submitter(f);
        Reflect.apply(requestSubmit, f, b && b.form === f ? [b] : []);
      }
      key(e, 'keyup');
    }
    return { asked };
  };

  const ops = {
    state: () => {
      // A request that stays open (long polling) must not hold a job.
      let open = 0;
      for (const t of busy) if (now() - t.at < 3000) open++;
      return { id: performance.timeOrigin, ready: D.readyState, quiet: now() - last, busy: open, asked };
    },
    snap,
    facts: (a) => about(find(a.n), a.enter),
    act,
    back: () => { last = now(); history.back(); return {}; },
  };
  Object.defineProperty(W, '__KEY__', {
    value: (op, arg) => {
      try { return stringify(ops[op](arg || {})); } catch (err) { return stringify({ error: String(err?.message || err) }); }
    },
  });
})();

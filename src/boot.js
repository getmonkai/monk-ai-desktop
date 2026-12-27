// Runs before the app: gets what its code reads without waiting, then loads it.
(async () => {
  const files = document.currentScript.dataset.app.split(' ');
  const t = window.__TAURI__;
  if (t) window.__MONK_BOOT__ = { ...(await t.core.invoke('phone_boot')), vault: await t.core.invoke('vault_folder') };
  // Windows: no title bar (owner, 2026-12-27). The app's own three buttons, and a strip along the top to move the window by.
  if (t && window.__MONK_BOOT__.os === 'windows') {
    const w = t.window.getCurrentWindow();
    const bar = document.createElement('div');
    bar.id = 'bar';
    bar.setAttribute('data-tauri-drag-region', '');
    for (const [name, d, act] of [
      ['Minimize', 'M1 5.5h9', () => w.minimize()],
      ['Maximize', 'M1.5 1.5h8v8h-8z', () => w.toggleMaximize()],
      ['Close', 'M1.5 1.5l8 8m0-8l-8 8', () => w.close()],
    ]) {
      const b = document.createElement('button');
      b.setAttribute('aria-label', name);
      // Not in the Tab order, like the window's own buttons were not: Alt+F4 and Win+arrow keys do the same.
      b.tabIndex = -1;
      b.innerHTML = '<svg width="11" height="11" fill="none" stroke="currentColor" aria-hidden="true"><path d="' + d + '"/></svg>';
      b.onclick = act;
      bar.append(b);
    }
    document.body.append(bar);
  }
  for (const src of files) {
    await new Promise((done, fail) => {
      const s = document.createElement('script');
      s.src = src;
      s.onload = done;
      s.onerror = fail;
      document.body.append(s);
    });
  }
})();

// Runs before the app: gets what its code reads without waiting, then loads it.
(async () => {
  const files = document.currentScript.dataset.app.split(' ');
  const t = window.__TAURI__;
  if (t) window.__MONK_BOOT__ = { ...(await t.core.invoke('phone_boot')), vault: await t.core.invoke('vault_folder') };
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

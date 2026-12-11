/* Compatibility adapter: existing UI -> Tauri commands. */
(() => {
  'use strict';
  if (!window.__TAURI__?.core?.invoke || window.pywebview) return;
  window.pywebview = { api: new Proxy({}, {
    get: (_, method) => (...args) => window.__TAURI__.core.invoke('backend_call', { method, args })
      .catch(error => ({ ok: false, error: String(error), message: String(error) })),
  }) };
  window.addEventListener('DOMContentLoaded', () => {
    window.dispatchEvent(new Event('pywebviewready'));
  });
})();

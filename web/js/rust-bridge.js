/* Compatibility adapter: existing UI -> native Rust IPC. No HTTP listener. */
(() => {
  'use strict';
  if (!window.ipc || window.pywebview) return;
  let nextId = 0;
  const pending = new Map();
  window.__rustResolve = (id, value) => {
    const call = pending.get(id);
    if (call) { pending.delete(id); call(value); }
  };
  window.pywebview = { api: new Proxy({}, {
    get: (_, method) => (...args) => new Promise((resolve) => {
      const id = ++nextId;
      pending.set(id, resolve);
      window.ipc.postMessage(JSON.stringify({ id, method, args }));
    }),
  }) };
  window.addEventListener('DOMContentLoaded', () => {
    window.dispatchEvent(new Event('pywebviewready'));
  });
})();

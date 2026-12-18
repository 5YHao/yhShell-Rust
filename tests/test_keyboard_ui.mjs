// Run: node tests/test_keyboard_ui.mjs
import fs from 'node:fs';
import assert from 'node:assert/strict';
import puppeteer from 'puppeteer-core';

const browser = await puppeteer.launch({
  executablePath: process.env.YHS_EDGE || 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  headless: true,
  args: ['--allow-file-access-from-files'],
});
try {
  const page = await browser.newPage();
  await page.evaluateOnNewDocument(fs.readFileSync(new URL('mock_bridge.js', import.meta.url), 'utf8'));
  await page.goto(new URL('../web/index.html', import.meta.url).href);
  await page.waitForFunction(() => window.__yhState?.booted);
  await page.click('#side-nav [data-view="hosts"]');
  await page.click('#host-cards .host-card [data-act="connect"]');
  await page.waitForFunction(() => [...window.__yhState.sessions.values()].some(s => s.status === 'connected'));
  const chord = async key => {
    await page.keyboard.down('Control');
    await page.keyboard.down('Shift');
    await page.keyboard.press(key);
    await page.keyboard.up('Shift');
    await page.keyboard.up('Control');
  };
  const plainChord = async key => {
    await page.keyboard.down('Control');
    await page.keyboard.press(key);
    await page.keyboard.up('Control');
  };
  const terminalFocus = () => page.evaluate(() => {
    window.__yhState.sessions.get(window.__yhState.activeId).term.focus();
    window.__yhMockWrites.length = 0;
  });
  const inTerminal = () => page.evaluate(() => !!document.activeElement.closest('.terminal-host'));
  const writes = () => page.evaluate(() => window.__yhMockWrites.map(w => w.data));
  const visible = id => page.$eval(`#${id}`, n => !n.classList.contains('hidden'));

  // Seed the real browser clipboard through a trusted copy shortcut. Mock the
  // app clipboard calls, leaving native paste enabled so this catches a
  // shortcut that accidentally takes both clipboard paths.
  const clipboardText = '/etc/profile.d/colorls.sh';
  await page.evaluate(text => {
    const source = document.createElement('textarea');
    source.id = 'clipboard-source';
    source.value = text;
    document.body.appendChild(source);
    source.focus();
    source.select();
    window.__yhClipboardReads = 0;
    Object.defineProperty(navigator.clipboard, 'readText', {
      configurable: true,
      value: async () => {
        window.__yhClipboardReads++;
        return text;
      },
    });
    window.__yhClipboardWrites = [];
    Object.defineProperty(navigator.clipboard, 'writeText', {
      configurable: true,
      value: async value => { window.__yhClipboardWrites.push(value); },
    });
  }, clipboardText);
  await plainChord('KeyC');
  await page.evaluate(() => document.querySelector('#clipboard-source').remove());
  // Observe the event after xterm handles it: returning false from its custom
  // handler alone does not cancel Chromium's native clipboard action.
  await page.evaluate(() => {
    window.__yhPasteKeys = [];
    document.addEventListener('keydown', event => {
      if (event.ctrlKey && event.code === 'KeyV') {
        window.__yhPasteKeys.push({ shift: event.shiftKey, canceled: event.defaultPrevented });
      }
    });
  });
  await terminalFocus();
  await plainChord('KeyV');
  assert.deepEqual(await writes(), [clipboardText], 'Ctrl+V must paste exactly once');
  assert.deepEqual(await page.evaluate(() => window.__yhPasteKeys), [{ shift: false, canceled: true }]);
  assert.equal(await page.evaluate(() => window.__yhClipboardReads), 1);

  await page.evaluate(() => { window.__yhPasteKeys.length = 0; });
  await terminalFocus();
  await chord('KeyV');
  assert.deepEqual(await writes(), [clipboardText], 'Ctrl+Shift+V must paste exactly once');
  assert.deepEqual(await page.evaluate(() => window.__yhPasteKeys), [{ shift: true, canceled: true }]);
  assert.equal(await page.evaluate(() => window.__yhClipboardReads), 2);

  // Native paste events remain available, without reading through the app.
  await terminalFocus();
  await page.evaluate(text => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain', text);
    document.activeElement.dispatchEvent(new ClipboardEvent('paste', {
      clipboardData, bubbles: true, cancelable: true,
    }));
  }, clipboardText);
  assert.deepEqual(await writes(), [clipboardText], 'native paste must still paste once');
  assert.equal(await page.evaluate(() => window.__yhClipboardReads), 2);

  await terminalFocus();
  await page.click('.terminal-host', { button: 'right' });
  await page.click('#terminal-menu [data-action="paste"]');
  assert.deepEqual(await writes(), [clipboardText], 'context-menu paste must paste exactly once');

  await terminalFocus();
  await chord('KeyW');
  assert.equal(await visible('confirm-modal'), true);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'confirm-cancel');
  await page.keyboard.type('x');
  await page.keyboard.press('Tab');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'confirm-ok');
  await page.keyboard.press('Tab');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'confirm-cancel');
  await page.keyboard.down('Shift');
  await page.keyboard.press('Tab');
  await page.keyboard.up('Shift');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'confirm-ok');
  // Even an explicit attempt to focus xterm or paste cannot feed a hidden terminal.
  await page.evaluate(() => {
    const term = window.__yhState.sessions.get(window.__yhState.activeId).term;
    term.focus();
    term.paste('blocked');
  });
  assert.equal(await page.evaluate(() => !!document.activeElement.closest('#confirm-modal')), true);
  assert.deepEqual(await writes(), []);
  // Parser-generated DSR replies must survive even while user input is blocked.
  await page.evaluate(() => new Promise(resolve => {
    window.__yhState.sessions.get(window.__yhState.activeId).term.write('\x1b[6n', resolve);
  }));
  assert.match((await writes()).join(''), /^\x1b\[\d+;\d+R$/);
  await page.evaluate(() => { window.__yhMockWrites.length = 0; });
  await page.keyboard.press('Escape');
  assert.equal(await visible('confirm-modal'), false);
  assert.equal(await inTerminal(), true);
  assert.deepEqual(await writes(), []);

  // Opening an earlier DOM sibling above a confirmation must also update visual order.
  await chord('KeyW');
  await page.evaluate(() => document.querySelector('#btn-settings').click());
  assert.equal(await visible('settings-modal'), true);
  assert.equal(await visible('confirm-modal'), true);
  assert.equal(await page.evaluate(() => Number(getComputedStyle(document.querySelector('#settings-modal')).zIndex)
    > Number(getComputedStyle(document.querySelector('#confirm-modal')).zIndex)), true);
  await page.keyboard.press('Escape');
  assert.equal(await visible('settings-modal'), false);
  assert.equal(await visible('confirm-modal'), true);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'confirm-cancel');
  await page.keyboard.press('Escape');
  assert.equal(await inTerminal(), true);

  // Enter on the default cancel action must cancel, never execute the remote line.
  await chord('KeyW');
  await page.keyboard.press('Enter');
  assert.equal(await visible('confirm-modal'), false);
  assert.equal(await page.evaluate(() => window.__yhState.sessions.size), 1);
  assert.deepEqual(await writes(), []);

  await chord('KeyT');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'host-name');
  await page.keyboard.type('retained name');
  for (const key of ['KeyK', 'KeyW', 'Comma', 'KeyT']) await chord(key);
  assert.equal(await visible('snippet-palette'), false);
  assert.equal(await visible('confirm-modal'), false);
  assert.equal(await visible('settings-modal'), false);
  assert.equal(await page.$eval('#host-name', n => n.value), 'retained name');
  await page.keyboard.press('Escape');
  assert.equal(await visible('host-modal'), false);
  assert.equal(await inTerminal(), true);

  // A legitimate nested dialog restores its parent's field; Escape closes one layer.
  await chord('Comma');
  await page.click('.settings-nav [data-pane="models"]');
  // Use existing settings controls to open a provider dialog.
  await page.click('#btn-add-provider');
  assert.equal(await visible('model-modal'), true);
  await page.keyboard.press('Escape');
  assert.equal(await visible('model-modal'), false);
  assert.equal(await visible('settings-modal'), true);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'btn-add-provider');
  await page.keyboard.press('Escape');
  assert.equal(await inTerminal(), true);
  await chord('KeyK');
  assert.equal(await visible('snippet-palette'), true);
  await page.keyboard.press('Escape');
  assert.equal(await visible('snippet-palette'), false);
  assert.equal(await inTerminal(), true);
  await terminalFocus();
  const selectedText = await page.evaluate(() => {
    const term = window.__yhState.sessions.get(window.__yhState.activeId).term;
    term.selectAll();
    return term.getSelection();
  });
  assert.ok(selectedText, 'test setup must select terminal text');
  await plainChord('KeyC');
  assert.deepEqual(await writes(), [], 'Ctrl+C with terminal selection must not send SIGINT');
  assert.deepEqual(await page.evaluate(() => window.__yhClipboardWrites), [selectedText]);
  await page.evaluate(() => {
    const term = window.__yhState.sessions.get(window.__yhState.activeId).term;
    term.clearSelection();
    term.focus();
  });
  await plainChord('c');
  assert.deepEqual(await writes(), ['\x03']);

  const offscreenText = await page.evaluate(async () => {
    const term = window.__yhState.sessions.get(window.__yhState.activeId).term;
    await new Promise(resolve => term.write('scrollback selection\r\n'.repeat(80), resolve));
    term.scrollToTop();
    term.select(0, 0, 8);
    term.scrollToBottom();
    const position = term.getSelectionPosition();
    if (!position || position.end.y >= term.buffer.active.viewportY) return '';
    return term.getSelection();
  });
  assert.ok(offscreenText, 'test setup must leave a selection above the viewport');
  await terminalFocus();
  await plainChord('KeyC');
  assert.deepEqual(await writes(), ['\x03'], 'Ctrl+C must interrupt with an offscreen selection');
  assert.deepEqual(await page.evaluate(() => window.__yhClipboardWrites), [selectedText]);
  await page.evaluate(() => {
    const term = window.__yhState.sessions.get(window.__yhState.activeId).term;
    term.select(0, 0, 8);
  });
  await chord('KeyC');
  assert.deepEqual(await writes(), ['\x03'], 'Ctrl+Shift+C must not send another interrupt');
  assert.deepEqual(await page.evaluate(() => window.__yhClipboardWrites), [selectedText, offscreenText]);
  await page.evaluate(() => window.__yhState.sessions.get(window.__yhState.activeId).term.clearSelection());

  const healthyId = await page.evaluate(() => {
    const api = window.pywebview.api;
    const { connect, poll, close_session: close, reconnect_session: reconnect } = api;
    window.restoreMockConnection = () => Object.assign(api, {
      connect, poll, close_session: close, reconnect_session: reconnect,
    });
    let failed;
    let attempts = 0;
    api.connect = async () => {
      if (++attempts === 1) return { ok: false, error: '请求失败' };
      failed = { id: 'failed', status: 'connecting', name: '失败主机', host: 'localhost', port: 22, username: 'user' };
      return { ok: true, session: { ...failed } };
    };
    api.poll = async () => {
      const res = await poll();
      if (failed) res.sessions = [...res.sessions, { ...failed }];
      return res;
    };
    api.reconnect_session = async (id) => {
      if (id !== failed?.id) return { ok: false, error: '会话不匹配' };
      failed.status = 'connecting';
      return { ok: true, session: { ...failed } };
    };
    api.close_session = async (id) => {
      if (id === failed?.id) failed = null;
      return close(id);
    };
    window.failMockConnection = (error) => Object.assign(failed, { status: 'error', error });
    return window.__yhState.activeId;
  });
  const waitForError = (text) => page.waitForFunction(message => {
    const modal = document.querySelector('#connection-error-modal');
    return !modal.classList.contains('hidden') && modal.textContent.includes(message);
  }, {}, text);
  await page.click('#side-nav [data-view="hosts"]');
  await page.click('#host-cards .host-card [data-act="connect"]');
  await waitForError('请求失败');
  await page.click('#connection-error-cancel');
  assert.equal(await page.evaluate(() => window.__yhState.sessions.size), 1);
  await page.click('#host-cards .host-card [data-act="connect"]');
  await page.waitForSelector('#tabs [data-gid="failed"]');
  await page.evaluate(() => window.failMockConnection('首次超时'));
  await waitForError('首次超时');
  await page.click('#connection-error-retry');
  await page.waitForFunction(() => window.__yhState.sessions.get('failed')?.status === 'connecting');
  assert.equal(await visible('connection-error-modal'), false);
  assert.equal(await page.evaluate(() => window.__yhState.sessions.size), 2);
  await page.evaluate(() => window.failMockConnection('再次超时'));
  await waitForError('再次超时');
  assert.equal(await page.$('#toasts .toast.error'), null);
  await page.keyboard.press('Escape');
  await page.waitForFunction(() => !window.__yhState.sessions.has('failed'));
  assert.equal(await page.$('#tabs [data-gid="failed"]'), null);
  assert.deepEqual(await page.evaluate(() => [...window.__yhState.sessions.keys()]), [healthyId]);
  assert.equal(await visible('confirm-modal'), false);
  await page.evaluate(() => window.restoreMockConnection());

  // Simulate minimize/restore resetting xterm's viewport while the window is blurred.
  for (const line of [null, 40]) {
    await page.evaluate(async position => {
      const { sessions, activeId } = window.__yhState;
      const { term } = sessions.get(activeId);
      if (position === null) {
        await new Promise(resolve => term.write('scrollback line\r\n'.repeat(300), resolve));
        term.scrollToBottom();
      } else {
        term.scrollToLine(position);
      }
      window.dispatchEvent(new Event('blur'));
      term.scrollToTop();
      window.dispatchEvent(new Event('focus'));
    }, line);
    await page.waitForFunction(() => {
      const { sessions, activeId } = window.__yhState;
      return !sessions.get(activeId).pendingScroll;
    });
    const { viewportY, baseY } = await page.evaluate(() => {
      const { sessions, activeId } = window.__yhState;
      const buffer = sessions.get(activeId).term.buffer.active;
      return { viewportY: buffer.viewportY, baseY: buffer.baseY };
    });
    assert.ok(baseY > 100, 'test setup must have scrollback');
    assert.equal(viewportY, line ?? baseY, 'window focus must restore the previous viewport');
  }

  // Drag a background workspace past the last tab without activating it.
  for (const index of [2, 3]) {
    await page.click('#side-nav [data-view="hosts"]');
    await page.click(`#host-cards .host-card:nth-child(${index}) [data-act="connect"]`);
  }
  await page.waitForFunction(() => window.__yhState.sessions.size === 3
    && [...window.__yhState.sessions.values()].every(s => s.status === 'connected'));
  const tabOrder = () => page.$$eval('#tabs .tab', tabs => tabs.map(tab => tab.dataset.gid));
  const activeTab = () => page.evaluate(() => window.__yhState.activeTabId);
  const [first, second, last] = await tabOrder();
  assert.equal(await activeTab(), last);
  const [start, , end] = await page.$$eval('#tabs .tab', tabs => tabs.map(tab => {
    const { left, right, top, width, height } = tab.getBoundingClientRect();
    return { x: left + width / 2, y: top + height / 2, right };
  }));
  await page.mouse.move(start.x, start.y);
  await page.mouse.down();
  await page.mouse.move(end.right + 2, start.y, { steps: 8 });
  assert.equal(await page.$eval('#tabs .tab-placeholder', tab => tab.dataset.gid), first);
  assert.ok(await page.$('.tab-ghost'));
  await page.mouse.up();
  await page.waitForFunction(() => !document.querySelector('.tab-ghost, .tab-placeholder'));
  assert.deepEqual(await tabOrder(), [second, last, first]);
  assert.equal(await activeTab(), last, 'drag must not activate the moved workspace');
  await page.click(`#tabs .tab[data-gid="${first}"] .tab-label`);
  assert.equal(await activeTab(), first, 'click must still activate the moved workspace');
  assert.deepEqual(await tabOrder(), [second, last, first]);

  assert.deepEqual(await page.evaluate(() => window.__yhErrors), []);
  console.log('PASS keyboard and terminal UI: clipboard shortcuts, modal isolation and focus, connection recovery, scroll restoration and workspace dragging');
} finally {
  await browser.close();
}

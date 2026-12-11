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
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.evaluateOnNewDocument(fs.readFileSync(new URL('mock_bridge.js', import.meta.url), 'utf8'));
  await page.goto(new URL('../web/index.html', import.meta.url).href);
  await page.waitForFunction(() => window.__yhState?.booted);
  await page.click('#btn-new-host');
  assert.equal(await page.$$eval('#host-auth button', buttons => buttons.length), 5);
  for (const auth of ['none', 'password', 'password_mfa', 'key', 'key_mfa']) {
    await page.click(`#host-auth [data-value="${auth}"]`);
    const visible = await page.$$eval('#host-form .auth-panel', panels => panels
      .filter(panel => !panel.classList.contains('hidden')).map(panel => panel.dataset.auth));
    assert.deepEqual(visible, auth.startsWith('password') ? ['password'] : auth.startsWith('key') ? ['key', 'key'] : []);
    assert.equal(await page.$eval('#host-mfa-hint', node => !node.classList.contains('hidden')), auth.endsWith('_mfa'));
  }
  await page.click('#host-auth [data-value="password"]');
  await page.type('#host-address', 'localhost');
  await page.type('#host-user', 'tester');
  await page.type('#host-password', 'test-password');
  await page.evaluate(() => {
    window.pywebview.api.test_ssh_connection = async () => ({ ok: false, requiresInteraction: true });
  });
  await page.click('#host-test');
  await page.waitForFunction(() => document.querySelector('#host-test-status').textContent.includes('需要交互式认证'));
  assert.equal(await page.$eval('#host-test-status', node => node.textContent.includes('测试未通过')), false);
  assert.equal(await page.$eval('#host-test-copy', node => getComputedStyle(node).display), 'none');
  const detail = '认证失败\n服务器返回的第二行详情';
  await page.evaluate(error => {
    const api = window.pywebview.api;
    api.test_ssh_connection = api.connect = async () => ({ ok: false, error });
    window.copiedErrors = [];
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: {
      writeText: async text => window.copiedErrors.push(text),
    } });
  }, detail);
  await page.click('#host-test');
  await page.waitForSelector('#host-test-copy', { visible: true });
  assert.equal(await page.$eval('#host-test-status', node => getComputedStyle(node).userSelect), 'text');
  await page.click('#host-test-copy');
  await page.click('#host-connect');
  await page.waitForSelector('#connection-error-modal:not(.hidden)');
  assert.equal(await page.$eval('#connection-error-text', node => getComputedStyle(node).userSelect), 'text');
  await page.click('#connection-error-copy');
  assert.deepEqual(await page.evaluate(() => window.copiedErrors), [`测试未通过：${detail}`, detail]);
  await page.evaluate(() => {
    navigator.clipboard.writeText = async () => { throw new Error('Clipboard unavailable'); };
  });
  await page.click('#connection-error-copy');
  await page.waitForFunction(error => window.getSelection().toString() === error, {}, detail);
  await page.click('#connection-error-cancel');
  await page.click('#host-modal [data-close]');
  await page.evaluate(() => {
    const api = window.pywebview.api;
    const originalPoll = api.poll;
    window.authTest = { challenge: { id: 'challenge-one', title: 'MFA', instructions: 'Enter OTP', prompts: [
      { text: 'Verification code', echo: false }, { text: 'Account', echo: true },
    ] }, responses: [], closes: [] };
    api.poll = async () => {
      const result = await originalPoll();
      result.sessions = [{ id: 'auth-test', name: 'Test host', host: 'localhost', username: 'tester', port: 22,
        status: 'connecting', authChallenge: window.authTest.challenge }];
      return result;
    };
    api.ssh_auth_respond = async (...args) => {
      window.authTest.responses.push(args);
      window.authTest.challenge = null;
      return { ok: true };
    };
    api.close_session = async (sessionId) => {
      window.authTest.closes.push(sessionId);
      window.authTest.challenge = null;
      return { ok: true };
    };
  });
  await page.waitForSelector('#auth-modal:not(.hidden)');
  assert.deepEqual(await page.$$eval('#auth-fields input', inputs => inputs.map(input => input.type)), ['password', 'text']);
  await page.type('#auth-answer-0', '123456');
  await page.type('#auth-answer-1', 'tester');
  await page.click('#auth-form [type="submit"]');
  await page.waitForSelector('#auth-modal.hidden');
  assert.deepEqual(await page.evaluate(() => window.authTest.responses), [['auth-test', 'challenge-one', ['123456', 'tester']]]);
  assert.equal(await page.$$eval('#auth-fields input', inputs => inputs.length), 0);
  await page.evaluate(() => {
    window.authTest.challenge = { id: 'challenge-two', title: 'MFA', prompts: [{ text: 'OTP', echo: false }] };
  });
  await page.waitForSelector('#auth-modal:not(.hidden)');
  await page.keyboard.press('Escape');
  await page.waitForSelector('#auth-modal.hidden');
  assert.deepEqual(await page.evaluate(() => window.authTest.responses), [['auth-test', 'challenge-one', ['123456', 'tester']]]);
  assert.deepEqual(await page.evaluate(() => window.authTest.closes), ['auth-test']);
  assert.deepEqual(errors, []);
  console.log('PASS: five authentication cards, credential fields, MFA submission and disconnect on cancel');
} finally {
  await browser.close();
}

// Independent Rust <-> zmodem.js integration tests. No npm installation needed
// when the original project's test dependency is available.
// rustc --edition 2024 src/bin/zmodem-peer.rs -o .tools/zmodem-peer.exe
// node tests/zmodem_interop.mjs .tools/zmodem-peer.exe
// Override module location with ZMODEM_JS_PATH (module directory/entrypoint).
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const candidates = [process.env.ZMODEM_JS_PATH, 'zmodem.js', path.resolve('../yhShell/tests/node_modules/zmodem.js')].filter(Boolean);
let Zmodem;
for (const candidate of candidates) { try { Zmodem = require(candidate); break; } catch {} }
if (!Zmodem) throw new Error('Cannot resolve zmodem.js: set ZMODEM_JS_PATH to the original tests/node_modules/zmodem.js');
const exe = path.resolve(process.argv[2] || (process.platform === 'win32' ? 'target/debug/zmodem-peer.exe' : 'target/debug/zmodem-peer'));
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'yhs-rust-interop-'));
const allBytes = Buffer.concat([Buffer.from(Array.from({ length: 256 }, (_, i) => i)), crypto.randomBytes(120_000), Buffer.from([0,24,17,19,42,13,10])]);
async function test(rustRole, name, payload, fragment) {
  const dir = fs.mkdtempSync(path.join(root, `${rustRole}-`));
  const source = path.join(dir, name);
  const destination = path.join(dir, 'incoming');
  fs.mkdirSync(destination);
  fs.writeFileSync(source, payload);
  const child = spawn(exe, [rustRole, rustRole === 'send' ? source : destination], { stdio: ['pipe', 'pipe', 'pipe'] });
  let diagnostics = '';
  let received = [];
  let sessionEnded = false;
  let sessionFailure;
  const sentry = new Zmodem.Sentry({
    to_terminal: () => {}, on_retract: () => {},
    sender(octets) {
      const b = Buffer.from(octets);
      if (fragment) { for (let i=0;i<b.length;i+=7) child.stdin.write(b.subarray(i,i+7)); }
      else child.stdin.write(b);
    },
    on_detect(detection) {
      const expected = rustRole === 'send' ? 'receive' : 'send';
      assert.equal(detection.get_session_role(), expected);
      const session = detection.confirm();
      session.on('session_end', () => { sessionEnded = true; });
      if (expected === 'receive') {
        session.on('offer', offer => {
          assert.equal(offer.get_details().name, name);
          offer.on('input', octets => received.push(Buffer.from(octets)));
          offer.accept().catch(e => { sessionFailure = e; child.kill(); });
        });
        session.start();
      } else {
        session.send_offer({name, size: payload.length, mode: 0o100644, mtime: 0}).then(async transfer => {
          assert.ok(transfer, 'Rust receiver must accept offer');
          for (let i=0; i<payload.length; i+=8192) transfer.send(Array.from(payload.subarray(i,i+8192)));
          await transfer.end();
          await session.close();
        }).catch(e => { sessionFailure = e; child.kill(); });
      }
    }
  });
  child.stderr.on('data', b => { diagnostics += b; });
  child.stdout.on('data', b => { try { sentry.consume(b); } catch (e) { sessionFailure=e; child.kill(); } });
  child.stdin.on('error', e => { if (e.code !== 'EPIPE') sessionFailure=e; });
  const deadline = setTimeout(() => { sessionFailure = new Error('Protocol timeout (30 seconds)'); child.kill(); }, 30_000);
  try {
    const code = await new Promise((resolve,reject) => {child.once('error',reject);child.once('close',resolve);});
    if (sessionFailure) throw sessionFailure;
    assert.equal(code,0,diagnostics);
    assert.ok(sessionEnded,'zmodem.js session must finish');
    const actual = rustRole === 'send' ? Buffer.concat(received) : fs.readFileSync(path.join(destination,name));
    assert.deepEqual(actual,payload);
    console.log(`PASS Rust ${rustRole} ${name}, ${payload.length} bytes${fragment ? ', fragmented wire' : ''}`);
  } finally { clearTimeout(deadline); child.stdin.destroy(); if (child.exitCode === null) child.kill(); }
}
try {
  for (const role of ['send','recv']) {
    await test(role,'all-bytes.bin',allBytes,false);
    await test(role,'empty.txt',Buffer.alloc(0),false);
    await test(role,'中文 空格.bin',allBytes.subarray(0,20000),true);
  }
  console.log('All 6 independent zmodem.js interop cases passed.');
} finally { fs.rmSync(root,{recursive:true,force:true}); }

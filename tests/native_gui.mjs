import puppeteer from 'puppeteer-core';
import {spawn} from 'node:child_process';
import {mkdir,writeFile} from 'node:fs/promises';
import path from 'node:path';
const root=path.resolve(import.meta.dirname,'..');
const home=path.join(root,'.testhome','native-browser');
await mkdir(home,{recursive:true});await mkdir(path.join(root,'.shots'),{recursive:true});
const child=spawn(process.argv[2]||path.join(root,'target/debug/yhshell-rust.exe'),[],{cwd:root,env:{...process.env,YHSHELL_HOME:home,WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS:'--remote-debugging-port=9337'},stdio:'inherit'});
let browser;
try {
 let endpoint;for(let i=0;i<40;i++){try{const r=await fetch('http://127.0.0.1:9337/json/version');endpoint=(await r.json()).webSocketDebuggerUrl;if(endpoint)break;}catch{}await new Promise(r=>setTimeout(r,250));}
 if(!endpoint)throw new Error('Native WebView2 debug endpoint did not start');
 browser=await puppeteer.connect({browserWSEndpoint:endpoint,defaultViewport:null});
 let page;for(let i=0;i<30;i++){const pages=await browser.pages();page=pages.find(p=>p.url().includes('yhshell.localhost'));if(page)break;await new Promise(r=>setTimeout(r,200));}
 if(!page)throw new Error('Native application page missing');
 await page.waitForFunction(()=>!!window.pywebview&&document.querySelector('#session-total')?.textContent==='0');
 const state=await page.evaluate(async()=>({bootstrap:await window.pywebview.api.bootstrap(),errors:window.__yhErrors,url:location.href}));
 if(!state.bootstrap.ok||state.errors.length)throw new Error(JSON.stringify(state));
 const count=state.bootstrap.snippets.reduce((n,g)=>n+(g.items||g.commands||[]).length,0);
 await page.screenshot({path:path.join(root,'.shots/native-rust.png')});
 const windowState=await page.evaluate(async()=>{const api=window.pywebview.api;const a=await api.window_state();await api.window_toggle_maximize();const b=await api.window_state();await api.window_toggle_maximize();return{before:a,after:b};});
 if(windowState.before.maximized===windowState.after.maximized)throw new Error('Native maximize did not toggle');
 await writeFile(path.join(home,'native-result.json'),JSON.stringify({ok:true,url:state.url,groups:state.bootstrap.snippets.length,commandCount:count,errors:state.errors,windowState},null,2));
 console.log('PASS native WebView2: Rust bootstrap IPC, embedded assets, no JS errors, native maximize/restore, screenshot');
 await page.evaluate(()=>{ setTimeout(()=>window.pywebview.api.window_close(),100); });
} finally {if(browser)browser.disconnect();if(child.exitCode===null)child.kill();}

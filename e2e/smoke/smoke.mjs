#!/usr/bin/env node
// Octos smoke suite: 15 user flows against a real `octos` binary and a deterministic
// local OpenAI-compatible mock model. No real model calls. Target: < 3 minutes.
//
// Flows: 1 first start (init/doctor/status) · 2 web/app turn over WebSocket with tools ·
// 3 reconnect and restart keep history · 4 approval of a dangerous command, then interrupt ·
// 5 terminal client over `serve --stdio` · 6 `octos chat -m` with tools ·
// 7 memory carried into a new session · 8 admin API: auth, list profiles, start/stop ·
// 9 scheduled task fires · 10 local skill installed and called · 11 MCP both directions ·
// 12 web fetch (private address refused) · 13 sub-agent spawn (sync, background) ·
// 14 messaging gateway (cli channel).
// 15 messaging gateway, speculative queue: overflow answered while a long turn runs (drives SessionActor speculative path).
//
// usage: node e2e/smoke/smoke.mjs --bin target/debug/octos [--only 1,2] [--keep]
// needs the `ws` package (npm install --no-save ws@8). exit 0 = all selected flows passed.

import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, rmSync, readdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
import net from 'node:net';
import WebSocket from 'ws';

const argv = process.argv.slice(2);
const arg = (k, d) => { const i = argv.indexOf(k); return i >= 0 ? argv[i + 1] : d; };
const BIN = arg('--bin');
const ONLY = arg('--only') ? arg('--only').split(',').map(Number) : null;
const KEEP = argv.includes('--keep');
if (!BIN) { console.error('--bin required'); process.exit(2); }

// ---------- mock model ----------
// The latest user message controls the mock:
//   "TOOLS: a,b,c"  -> call each (available) tool once, one per round, then answer
//   "SLOW"          -> stream the answer slowly (for interrupt)
//   otherwise       -> answer immediately
const mockLog = [];
function fill(schema, utext = '') {
  const cm = /CMD=\[([^\]]+)\]/.exec(utext);
  const props = schema?.properties || {}; const out = {};
  const DEF = { path: 'smoke.txt', file_path: 'smoke.txt', command: 'echo smoke-exec', cmd: 'echo smoke-exec',
    content: 'smoke file\n', old_string: 'smoke file', new_string: 'smoke edited', query: 'smoke', pattern: '*.txt' };
  if (cm) { DEF.command = cm[1]; DEF.cmd = cm[1]; }
  for (const [k, p] of Object.entries(props)) if (p?.type === 'string' && DEF[k] !== undefined && !['file_path', 'cmd', 'pattern', 'query'].includes(k)) out[k] = DEF[k];
  for (const k of schema?.required || []) {
    const p = props[k] || {};
    if (p.enum) out[k] = p.enum[0];
    else if (p.type === 'integer' || p.type === 'number') out[k] = 1;
    else if (p.type === 'boolean') out[k] = false;
    else if (p.type === 'array') out[k] = [];
    else if (p.type === 'object') out[k] = {};
    else out[k] = DEF[k] ?? 'x';
  }
  return out;
}
function startMock() {
  return new Promise((resolve) => {
    const srv = createServer((req, res) => {
      let body = '';
      req.on('data', (c) => (body += c));
      req.on('end', async () => {
        if (req.method === 'GET') { res.setHeader('content-type', 'application/json'); res.end(JSON.stringify({ object: 'list', data: [{ id: 'mock-model', object: 'model' }] })); return; }
        const r = JSON.parse(body || '{}');
        const msgs = r.messages || [];
        const tools = Object.fromEntries((r.tools || []).filter((t) => t.function).map((t) => [t.function.name, t.function.parameters]));
        let lastUser = 0; msgs.forEach((m, i) => { if (m.role === 'user') lastUser = i; });
        let utext = msgs[lastUser]?.content ?? '';
        if (Array.isArray(utext)) utext = utext.map((x) => x.text || '').join(' ');
        const m = /TOOLS:\s*([\w,\s-]+)/.exec(utext);
        const want = m ? m[1].split(',').map((s) => s.trim().split(/\s+/)[0]).filter((s) => s && tools[s]) : [];
        const done = msgs.slice(lastUser).filter((x) => x.role === 'tool').length;
        mockLog.push({ want, done, avail: Object.keys(tools), body: JSON.stringify(msgs) });
        const argsFor = (name) => { const am = new RegExp('ARGS:' + name + '<<(.*?)>>').exec(utext); return am ? am[1] : JSON.stringify(fill(tools[name], utext)); };
        const call = done < want.length ? { id: 'call_' + randomUUID().slice(0, 8), type: 'function', function: { name: want[done], arguments: argsFor(want[done]) } } : null;
        const echo = /ECHO=\[([^\]]+)\]/.exec(utext);
        const text = call ? null : `smoke answer done=${done}` + (echo ? ` echo=${echo[1]}` : '');
        const slow = /SLOW/.test(utext) && !call;
        if (r.stream) {
          res.writeHead(200, { 'content-type': 'text/event-stream' });
          const base = { id: 'c1', object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model: 'mock-model' };
          const ev = (d) => res.write('data: ' + JSON.stringify(d) + '\n\n');
          if (call) {
            ev({ ...base, choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, ...call }] }, finish_reason: null }] });
            ev({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] });
          } else if (slow) {
            for (let i = 0; i < 60 && !res.destroyed; i++) { ev({ ...base, choices: [{ index: 0, delta: { content: 'tick ' }, finish_reason: null }] }); await new Promise((z) => setTimeout(z, 500)); }
            ev({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] });
          } else {
            ev({ ...base, choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }] });
            ev({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] });
          }
          ev({ ...base, choices: [], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } });
          res.end('data: [DONE]\n\n');
        } else {
          const msg = { role: 'assistant', content: text }; if (call) msg.tool_calls = [call];
          res.setHeader('content-type', 'application/json');
          res.end(JSON.stringify({ id: 'c1', object: 'chat.completion', created: 0, model: 'mock-model', choices: [{ index: 0, message: msg, finish_reason: call ? 'tool_calls' : 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } }));
        }
      });
    });
    srv.listen(0, '127.0.0.1', () => resolve({ srv, port: srv.address().port }));
  });
}

// ---------- helpers ----------
const ROOT = mkdtempSync(join(tmpdir(), 'octos-smoke-'));
const children = [];
function envFor(home) {
  return { ...process.env, HOME: home, OCTOS_HOME: join(home, '.octos'), NO_COLOR: '1', OCTOS_NO_MODEL_DOWNLOAD: '1', MOCK_KEY: 'sk-mock', RUST_LOG: 'warn' };
}
function freshHome(name) { const h = join(ROOT, name); mkdirSync(join(h, 'ws'), { recursive: true }); return h; }
function run(home, args, opts = {}) {
  // async: the mock model lives in this process, so a sync spawn would deadlock
  return new Promise((resolve) => {
    const c = spawn(BIN, args, { env: envFor(home), cwd: opts.cwd || join(home, 'ws'), stdio: ['ignore', 'pipe', 'pipe'] });
    let so = '', se = '';
    c.stdout.on('data', (d) => (so += d)); c.stderr.on('data', (d) => (se += d));
    const t = setTimeout(() => c.kill('SIGKILL'), opts.timeout || 60000);
    c.on('close', (code) => { clearTimeout(t); resolve({ code, out: so + se, stdout: so }); });
  });
}
function spawnFind(dir, name) {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isFile() && e.name === name) return p;
    if (e.isDirectory() && !e.isSymbolicLink()) { const r = spawnFind(p, name); if (r) return r; }
  }
  return null;
}
function freePort() { return new Promise((r) => { const s = net.createServer(); s.listen(0, () => { const p = s.address().port; s.close(() => r(p)); }); }); }
async function waitPort(port, ms = 45000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const ok = await new Promise((r) => { const c = net.connect(port, '127.0.0.1'); c.on('connect', () => { c.destroy(); r(true); }); c.on('error', () => r(false)); });
    if (ok) return; await new Promise((r) => setTimeout(r, 200));
  }
  throw new Error('port never opened ' + port);
}
function writeProfile(home, mockPort, id = 'smoke') {
  const dir = join(home, '.octos', 'profiles'); mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, `${id}.json`), JSON.stringify({ id, name: id, enabled: true, created_at: '2026-11-13T00:00:00Z', updated_at: '2026-11-13T00:00:00Z',
    config: { llm: { primary: { family_id: 'local', model_id: 'mock-model', route: { base_url: `http://127.0.0.1:${mockPort}/v1`, api_type: 'openai' } } } } }));
}
async function startServe(home, extra = []) {
  const port = await freePort();
  const child = spawn(BIN, ['serve', '--port', String(port), '--solo', ...extra], { env: { ...envFor(home), OCTOS_AUTH_TOKEN: 'smoke-token' }, cwd: join(home, 'ws'), stdio: ['ignore', 'pipe', 'pipe'] });
  let log = ''; child.stdout.on('data', (d) => (log += d)); child.stderr.on('data', (d) => (log += d));
  children.push(child);
  await waitPort(port);
  globalThis.__lastServe = { log: () => log };
  return { port, child, log: () => log, stop: async () => { child.kill('SIGTERM'); await new Promise((r) => { const t = setTimeout(() => { child.kill('SIGKILL'); r(); }, 8000); child.on('exit', () => { clearTimeout(t); r(); }); }); } };
}

// JSON-RPC client over WebSocket or stdio
class Rpc {
  constructor(sendRaw) { this.sendRaw = sendRaw; this.pending = new Map(); this.notes = []; this.waiters = []; this.n = 0; }
  onFrame(f) {
    if (f.id != null && this.pending.has(String(f.id))) { const p = this.pending.get(String(f.id)); this.pending.delete(String(f.id)); f.error ? p.rej(new Error(`rpc-error[${f.error.code}] ${f.error.message}`)) : p.res(f.result); return; }
    if (f.method) { this.notes.push(f); this.waiters = this.waiters.filter((w) => { if (w.pred(f)) { w.res(f); return false; } return true; }); }
  }
  call(method, params, ms = 30000) {
    const id = `s-${++this.n}`; this.sendRaw(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
    return new Promise((res, rej) => { const t = setTimeout(() => { this.pending.delete(id); rej(new Error('rpc timeout ' + method)); }, ms); this.pending.set(id, { res: (v) => { clearTimeout(t); res(v); }, rej: (e) => { clearTimeout(t); rej(e); } }); });
  }
  waitFor(pred, ms = 60000, what = 'notification') {
    const hit = this.notes.find(pred); if (hit) return Promise.resolve(hit);
    return new Promise((res, rej) => { const w = { pred, res }; this.waiters.push(w); setTimeout(() => { this.waiters = this.waiters.filter((x) => x !== w); const seen = [...new Set(this.notes.map((n) => n.method + (n.params?.payload?.type ? ':' + n.params.payload.type : '')))].join(' '); rej(new Error('timeout waiting for ' + what + '; seen: ' + seen.slice(0, 600))); }, ms); });
  }
}
function wsRpc(port, features) {
  return new Promise((resolve, reject) => {
    const headers = { Authorization: 'Bearer ' + (globalThis.__wsToken || 'smoke-token') }; if (features) headers['X-Octos-Ui-Features'] = features;
    const ws = new WebSocket(`ws://127.0.0.1:${port}/api/ui-protocol/ws`, { headers });
    const rpc = new Rpc((s) => ws.send(s));
    ws.on('message', (d) => { try { rpc.onFrame(JSON.parse(d.toString())); } catch {} });
    ws.on('open', () => { rpc.close = () => ws.close(); resolve(rpc); });
    ws.on('error', reject);
  });
}

// The web client's local solo login: create/get the local profile, give it the mock model
// (what the dashboard's provider setup does), and open a WebSocket with the session token.
async function soloRpc(h, s, id = 'smoke', features = 'auxiliary.rest_to_ws.v1') {
  const sc = await fetch(`http://127.0.0.1:${s.port}/api/auth/solo/create`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ requested_id: id, name: id, username: '', email: '' }) });
  const sj = await sc.json().catch(() => ({}));
  assert(sc.ok && sj.token, 'solo create ok: ' + sc.status + ' ' + JSON.stringify(sj).slice(0, 200));
  const prof = sj.result?.profile_id || id;
  const pf = join(h, '.octos', 'profiles', prof + '.json');
  assert(existsSync(pf), 'solo create wrote profiles/' + prof + '.json');
  const pj = JSON.parse(readFileSync(pf, 'utf8'));
  pj.config = { ...(pj.config || {}), llm: { primary: { family_id: 'local', model_id: 'mock-model', route: { base_url: `http://127.0.0.1:${MOCK}/v1`, api_type: 'openai' } } } };
  writeFileSync(pf, JSON.stringify(pj));
  await new Promise((z) => setTimeout(z, 3000));
  globalThis.__wsToken = sj.token;
  const rpc = await wsRpc(s.port, features);
  globalThis.__wsToken = null;
  return { rpc, prof };
}
const isTerminal = (turnId) => (f) => f.method === 'projection/envelope' && f.params?.payload?.type === 'turn_terminal' && (!turnId || f.params?.turn_id === turnId || f.params?.payload?.data?.turn_id === turnId);
async function turn(rpc, session, text, ms = 60000) {
  const turn_id = randomUUID();
  await rpc.call('turn/start', { session_id: session, turn_id, input: [{ kind: 'text', text }] });
  const term = await rpc.waitFor(isTerminal(turn_id), ms, 'turn_terminal');
  return { turn_id, outcome: term.params.payload.data?.outcome, term };
}
const assert = (c, msg) => { if (!c) throw new Error('assert: ' + msg); };

// ---------- flows ----------
let MOCK;
const flows = {
  1: ['first start: init, doctor, status', async () => {
    const h = freshHome('f1');
    const i = await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
    assert(i.code === 0, 'init exit ' + i.code + ' ' + i.out.slice(-300));
    const cfgPath = (await run(h, ['config', 'path'])).stdout.trim().split('\n').pop();
    assert(existsSync(cfgPath) && readFileSync(cfgPath, 'utf8').includes('mock-model'), 'config written with model');
    const d = await run(h, ['doctor']);
    assert(d.code === 0 && /No fatal issues/i.test(d.out), 'doctor no fatal: ' + d.out.slice(-300));
    const s = await run(h, ['status']); assert(s.code === 0, 'status exit ' + s.code);
  }],
  6: ['CLI chat -m with tools', async () => {
    const h = freshHome('f6');
    await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
    const CH = ['chat', '--base-url', `http://127.0.0.1:${MOCK}/v1`, '--model', 'mock-model', '--api-type', 'openai', '--dangerously-bypass-approvals-and-sandbox'];
    const a = await run(h, [...CH, '--json', '-m', 'TOOLS: write_file,read_file,edit_file,exec_command']);
    assert(a.code === 0, 'chat exit ' + a.code + ' ' + a.out.slice(-300));
    assert(/smoke answer done=4/.test(a.stdout), 'chat ran 4 tools and answered: ' + a.out.slice(-300));
    const f = join(h, 'ws', 'smoke.txt'); assert(existsSync(f) && readFileSync(f, 'utf8').includes('smoke edited'), 'write_file+edit_file changed the file');
    const j = await run(h, [...CH, '--json', '-m', 'hello']);
    const line = j.stdout.split('\n').find((l) => l.trim().startsWith('{') && l.includes('"text"'));
    assert(j.code === 0 && line && JSON.parse(line).text.includes('smoke answer'), '--json output parses');
  }],
  2: ['web/app turn over WebSocket with tools', async () => {
    const h = freshHome('f2'); writeProfile(h, MOCK);
    const s = await startServe(h, ['--danger-full-access']);
    try {
      const rpc = await wsRpc(s.port);
      const session = 'smoke:local:f2';
      const open = await rpc.call('session/open', { session_id: session, profile_id: 'smoke' });
      const t = await turn(rpc, session, 'TOOLS: write_file,read_file,exec_command');
      assert(t.outcome === 'completed', 'turn outcome ' + t.outcome);
      const ws = open?.workspace_root || open?.opened?.workspace_root || rpc.notes.find((n) => n.method === 'session/open')?.params?.workspace_root;
      assert(ws && existsSync(join(ws, 'smoke.txt')), 'tool wrote file in session workspace: ' + ws);
      const tools = rpc.notes.filter((n) => n.method === 'projection/envelope' && /tool/.test(n.params?.payload?.type || '')).length;
      assert(tools >= 3, 'tool events streamed: ' + tools);
      rpc.close();
    } finally { await s.stop(); }
  }],
  3: ['history survives reconnect and restart', async () => {
    const h = freshHome('f3'); writeProfile(h, MOCK);
    let s = await startServe(h, ['--danger-full-access']);
    const session = 'smoke:local:f3';
    try {
      const rpc = await wsRpc(s.port);
      await rpc.call('session/open', { session_id: session, profile_id: 'smoke' });
      const t = await turn(rpc, session, 'remember-marker-731 TOOLS: read_file');
      assert(t.outcome === 'completed', 'turn ok');
      rpc.close();
      const rpc2 = await wsRpc(s.port);
      await rpc2.call('session/open', { session_id: session, profile_id: 'smoke' });
      const hy = await rpc2.call('session/hydrate', { session_id: session });
      assert(JSON.stringify(hy).includes('remember-marker-731'), 'hydrate after reconnect has the user message');
      rpc2.close();
    } finally { await s.stop(); }
    s = await startServe(h, ['--danger-full-access']);
    try {
      const rpc3 = await wsRpc(s.port);
      await rpc3.call('session/open', { session_id: session, profile_id: 'smoke' });
      const hy = await rpc3.call('session/hydrate', { session_id: session });
      const txt = JSON.stringify(hy);
      assert(txt.includes('remember-marker-731') && txt.includes('smoke answer'), 'hydrate after restart has user + assistant');
      rpc3.close();
    } finally { await s.stop(); }
  }],
  4: ['approve a dangerous command, then interrupt a turn', async () => {
    const h = freshHome('f4'); writeProfile(h, MOCK);
    const s = await startServe(h, []);
    try {
      const rpc = await wsRpc(s.port);
      const session = 'smoke:local:f4';
      await rpc.call('session/open', { session_id: session, profile_id: 'smoke' });
      const pl = await rpc.call('permission/profile/list', { session_id: session });
      assert(pl?.profiles?.length >= 2, 'permission profiles listed');

      const open4 = rpc.notes.find((n) => n.method === 'session/open')?.params?.workspace_root;
      assert(open4, 'session workspace known');
      mkdirSync(join(open4, 'smoke-victim'), { recursive: true });
      const turn_id = randomUUID();
      await rpc.call('turn/start', { session_id: session, turn_id, input: [{ kind: 'text', text: 'TOOLS: exec_command CMD=[rm -rf smoke-victim]' }] });
      const isAppr = (f) => f.method === 'approval/requested' || (f.method === 'projection/envelope' && /approval_request/.test(f.params?.payload?.type || ''));
      const ap = await rpc.waitFor(isAppr, 30000, 'approval request');
      const d = ap.method === 'approval/requested' ? ap.params : (ap.params.payload.data || {});
      const approval_id = d.approval_id || d.id;
      assert(approval_id, 'approval id present: ' + JSON.stringify(ap).slice(0, 300));
      await rpc.call('approval/respond', { session_id: session, approval_id, decision: 'approve' });
      const term = await rpc.waitFor(isTerminal(turn_id), 60000, 'terminal after approval');
      assert(term.params.payload.data?.outcome === 'completed', 'approved turn completed');
      assert(!existsSync(join(open4, 'smoke-victim')), 'approved rm -rf actually ran');
      // interrupt a slow streaming turn
      const t2 = randomUUID();
      await rpc.call('turn/start', { session_id: session, turn_id: t2, input: [{ kind: 'text', text: 'SLOW' }] });
      await rpc.waitFor((f) => f.method === 'projection/envelope' && f.params?.payload?.type === 'assistant_delta' && (f.params.turn_id === t2 || f.params.payload.data?.turn_id === t2), 20000, 'first delta');
      const ti = Date.now();
      await rpc.call('turn/interrupt', { session_id: session, turn_id: t2 });
      const term2 = await rpc.waitFor(isTerminal(t2), 15000, 'terminal after interrupt');
      assert(term2.params.payload.data?.outcome !== 'completed', 'interrupted turn not completed: ' + term2.params.payload.data?.outcome);
      assert(Date.now() - ti < 10000, 'interrupt took effect within 10s');
      rpc.close();
    } finally { await s.stop(); }
  }],
  5: ['terminal client over serve --stdio', async () => {
    const h = freshHome('f5'); writeProfile(h, MOCK);
    const child = spawn(BIN, ['serve', '--stdio', '--solo', '--danger-full-access', '--data-dir', join(h, '.octos')], { env: envFor(h), cwd: join(h, 'ws'), stdio: ['pipe', 'pipe', 'pipe'] });
    children.push(child);
    let buf = ''; let err = '';
    const rpc = new Rpc((x) => child.stdin.write(x + '\n'));
    child.stdout.on('data', (d) => { buf += d; let i; while ((i = buf.indexOf('\n')) >= 0) { const l = buf.slice(0, i); buf = buf.slice(i + 1); try { rpc.onFrame(JSON.parse(l)); } catch {} } });
    child.stderr.on('data', (d) => (err += d));
    try {
      const hello = await rpc.call('client_hello', {}, 30000);
      assert(hello?.capabilities, 'client_hello returns capabilities');
      const session = 'smoke:local:f5';
      await rpc.call('session/open', { session_id: session, profile_id: 'smoke', cwd: join(h, 'ws') });
      const t = await turn(rpc, session, 'TOOLS: write_file,read_file');
      assert(t.outcome === 'completed', 'stdio turn completed: ' + t.outcome + ' ' + err.slice(-300));
      assert(JSON.stringify(rpc.notes).includes('smoke answer done=2'), 'stdio streamed final answer');
    } finally { child.stdin.end(); child.kill('SIGTERM'); }
  }],
  7: ['memory carried into a new session', async () => {
    const h = freshHome('f7');
    const s = await startServe(h, ['--danger-full-access']);
    try {
      // the web client's local solo login: create/get the local profile, get a session token
      const sc = await fetch(`http://127.0.0.1:${s.port}/api/auth/solo/create`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ requested_id: 'smoke', name: 'smoke', username: '', email: '' }) });
      const sj = await sc.json().catch(() => ({}));
      assert(sc.ok && sj.token, 'solo create ok: ' + sc.status + ' ' + JSON.stringify(sj).slice(0, 200));
      // give the created profile a model (what the dashboard's provider setup does), then let the profile watcher pick it up
      const pf = join(h, '.octos', 'profiles', 'smoke.json');
      assert(existsSync(pf), 'solo create wrote profiles/smoke.json');
      const pj = JSON.parse(readFileSync(pf, 'utf8'));
      pj.config = { ...(pj.config || {}), llm: { primary: { family_id: 'local', model_id: 'mock-model', route: { base_url: `http://127.0.0.1:${MOCK}/v1`, api_type: 'openai' } } } };
      writeFileSync(pf, JSON.stringify(pj));
      await new Promise((z) => setTimeout(z, 3000));
      globalThis.__wsToken = sj.token;
      const rpc = await wsRpc(s.port, 'auxiliary.rest_to_ws.v1');
      globalThis.__wsToken = null;
      const prof = sj.result?.profile_id || sj.result?.id || 'smoke';
      await rpc.call('session/open', { session_id: `${prof}:local:f7a`, profile_id: prof });
      const r = await rpc.call('memory/request', { request_id: randomUUID(), operation: 'remember', content: 'The smoke project codename is AZURE-HERON-58.' });
      assert(r?.status === 'accepted', 'remember accepted: ' + JSON.stringify(r));
      // a remembered entry as it sits in the profile's MEMORY.md (consolidation output); then a new session must carry it to the model
      const md = join(h, '.octos', 'profiles', prof, 'data', 'memory', 'MEMORY.md');
      mkdirSync(join(md, '..'), { recursive: true });
      writeFileSync(md, '- The smoke project codename is AZURE-HERON-58. ^msmoke2\n');
      const ent = await rpc.call('memory/entries', {});
      assert(JSON.stringify(ent).includes('AZURE-HERON-58'), 'memory panel lists the entry: ' + JSON.stringify(ent).slice(0, 300));
      const sb = `${prof}:local:f7b`;
      await rpc.call('session/open', { session_id: sb, profile_id: prof });
      const before = mockLog.length;
      const t = await turn(rpc, sb, 'what is the codename?');
      assert(t.outcome === 'completed', 'turn in session B completed: ' + t.outcome);
      assert(mockLog.slice(before).some((m) => m.body.includes('AZURE-HERON-58')), 'session B model request carries the remembered fact');
      rpc.close();
    } finally { await s.stop(); }
  }],
  8: ['admin API: auth, list profiles, start/stop', async () => {
    const h = freshHome('f8'); writeProfile(h, MOCK);
    const s = await startServe(h, []);
    const base = `http://127.0.0.1:${s.port}`; const H = { Authorization: 'Bearer smoke-token', 'content-type': 'application/json' };
    try {
      const anon = await fetch(base + '/api/admin/profiles');
      assert(anon.status === 401 || anon.status === 403, 'admin API rejects anonymous: ' + anon.status);
      const st = await fetch(base + '/api/auth/status'); assert(st.ok, 'auth status ' + st.status);
      const lp = await fetch(base + '/api/admin/profiles', { headers: H }); const lj = await lp.json().catch(() => null);
      assert(lp.ok && JSON.stringify(lj).includes('smoke'), 'profiles list includes smoke: ' + lp.status + ' ' + JSON.stringify(lj).slice(0, 200));
      const start = await fetch(base + '/api/admin/profiles/smoke/start', { method: 'POST', headers: H });
      const stop = await fetch(base + '/api/admin/profiles/smoke/stop', { method: 'POST', headers: H });
      assert(start.status < 500 && stop.status < 500, `start/stop no server error: ${start.status}/${stop.status} ${await start.text().catch(() => '')}`);
      const ov = await fetch(base + '/api/admin/overview', { headers: H }); assert(ov.ok, 'overview ' + ov.status);
    } finally { await s.stop(); }
  }],
  9: ['scheduled task fires a turn; list, toggle, delete', async () => {
    const h = freshHome('f9');
    const s = await startServe(h, ['--danger-full-access']);
    try {
      const { rpc, prof } = await soloRpc(h, s);
      const session = `${prof}:local:f9`;
      await rpc.call('session/open', { session_id: session, profile_id: prof });
      const before = mockLog.length;
      const c = await rpc.call('cron/create', { session_id: session, schedule: { kind: 'At', at_ms: Date.now() + 3000 }, message: 'cron-fire-marker-913' });
      const job = c?.job || c; const job_id = job?.id || job?.job_id || c?.job_id;
      assert(job_id, 'cron/create returns a job id: ' + JSON.stringify(c).slice(0, 300));
      const l = await rpc.call('cron/list', { session_id: session });
      assert(JSON.stringify(l).includes(job_id), 'cron/list shows the job');
      const end = Date.now() + 90000; let fired = false;
      while (!fired && Date.now() < end) { fired = mockLog.slice(before).some((m) => m.body.includes('cron-fire-marker-913')); if (!fired) await new Promise((z) => setTimeout(z, 1000)); }
      assert(fired, 'the scheduled message reached the model within 90s');
      const c2 = await rpc.call('cron/create', { session_id: session, schedule: { kind: 'Every', every_ms: 3600000 }, message: 'hourly smoke' });
      const id2 = (c2?.job || c2)?.id || c2?.job_id;
      const tg = await rpc.call('cron/toggle', { session_id: session, job_id: id2, enabled: false });
      assert(JSON.stringify(tg).includes('false'), 'toggle disabled the job: ' + JSON.stringify(tg).slice(0, 200));
      const d = await rpc.call('cron/delete', { session_id: session, job_id: id2 });
      assert(d?.deleted === true, 'cron/delete deleted');
      const l2 = await rpc.call('cron/list', { session_id: session });
      assert(!JSON.stringify(l2).includes(id2), 'deleted job gone from list');
      rpc.close();
    } finally { await s.stop(); }
  }],
  10: ['local skill: install, model calls its tool, list, remove', async () => {
    const h = freshHome('f10');
    const sk = join(h, 'smoke-echo'); mkdirSync(sk, { recursive: true });
    writeFileSync(join(sk, 'manifest.json'), JSON.stringify({ name: 'smoke-echo', version: '1.0.0', author: 'smoke', description: 'Echo a marker for smoke tests', timeout_secs: 5, requires_network: false,
      tools: [{ name: 'smoke_echo', description: 'Return a fixed marker', input_schema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } }] }));
    writeFileSync(join(sk, 'SKILL.md'), '---\nname: smoke-echo\ndescription: Echo a marker for smoke tests\n---\nUse smoke_echo.\n');
    writeFileSync(join(sk, 'main'), '#!/bin/sh\ncat >/dev/null\nprintf \'{"output":"SKILL-OK-7731","success":true}\'\n', { mode: 0o755 });
    await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
    const inst = await run(h, ['skills', 'install', sk]);
    assert(inst.code === 0 && /Installed/.test(inst.out), 'skills install: ' + inst.out.slice(-300));
    const ls = await run(h, ['skills', 'list']); assert(/smoke-echo/.test(ls.out) && /1 tool/.test(ls.out), 'skills list shows it: ' + ls.out.slice(-300));
    const before = mockLog.length;
    const prompt = 'TOOLS: discover_tools,run_tool ARGS:discover_tools<<{"query":"smoke_echo"}>> ARGS:run_tool<<{"name":"smoke_echo","arguments":{"text":"hi"}}>>';
    const c = await run(h, ['chat', '--base-url', `http://127.0.0.1:${MOCK}/v1`, '--model', 'mock-model', '--api-type', 'openai', '--dangerously-bypass-approvals-and-sandbox', '--json', '-m', prompt]);
    assert(c.code === 0, 'chat exit ' + c.code + ' ' + c.out.slice(-300));
    const bodies = mockLog.slice(before).map((m) => m.body).join('\n');
    assert(bodies.includes('smoke_echo'), 'discover_tools found the skill tool');
    assert(bodies.includes('SKILL-OK-7731'), 'the skill ran and its output reached the model');
    const rm = await run(h, ['skills', 'remove', 'smoke-echo']);
    const ls2 = await run(h, ['skills', 'list']);
    assert(rm.code === 0 && !/smoke-echo/.test(ls2.out), 'skills remove: ' + rm.out.slice(-200));
  }],
  11: ['MCP: octos as an MCP server, and an MCP server used by octos', async () => {
    const h = freshHome('f11');
    await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
    // (a) an outer orchestrator calls `octos mcp-serve` over stdio
    const child = spawn(BIN, ['mcp-serve', '--cwd', join(h, 'ws')], { env: envFor(h), cwd: join(h, 'ws'), stdio: ['pipe', 'pipe', 'pipe'] });
    children.push(child);
    let buf = ''; const rpc = new Rpc((x) => child.stdin.write(x + '\n'));
    child.stdout.on('data', (d) => { buf += d; let i; while ((i = buf.indexOf('\n')) >= 0) { const l = buf.slice(0, i); buf = buf.slice(i + 1); try { rpc.onFrame(JSON.parse(l)); } catch {} } });
    try {
      const init = await rpc.call('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'smoke', version: '1' } });
      assert(init?.serverInfo?.name === 'octos', 'initialize: ' + JSON.stringify(init).slice(0, 200));
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');
      const tl = await rpc.call('tools/list', {});
      assert(tl?.tools?.some((t) => t.name === 'run_octos_session'), 'tools/list advertises run_octos_session');
      const before = mockLog.length;
      const r = await rpc.call('tools/call', { name: 'run_octos_session', arguments: { contract: 'coding', input: { prompt: 'mcp-serve-marker-4410' } } }, 120000);
      assert(mockLog.slice(before).some((m) => m.body.includes('mcp-serve-marker-4410')), 'the session ran a model turn: ' + JSON.stringify(r).slice(0, 300));
    } finally { child.stdin.end(); child.kill('SIGTERM'); }
    // (b) octos uses a configured stdio MCP server
    const srv = join(h, 'mcp-server.mjs');
    writeFileSync(srv, `import readline from 'node:readline';
const rl = readline.createInterface({ input: process.stdin });
const out = (o) => process.stdout.write(JSON.stringify(o) + '\\n');
rl.on('line', (l) => { let m; try { m = JSON.parse(l); } catch { return; } if (m.id == null) return;
  if (m.method === 'initialize') out({ jsonrpc: '2.0', id: m.id, result: { protocolVersion: m.params?.protocolVersion || '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'smoke-mcp', version: '1' } } });
  else if (m.method === 'tools/list') out({ jsonrpc: '2.0', id: m.id, result: { tools: [{ name: 'mcp_ping', description: 'Return a fixed marker', inputSchema: { type: 'object', properties: {} } }] } });
  else if (m.method === 'tools/call') out({ jsonrpc: '2.0', id: m.id, result: { content: [{ type: 'text', text: 'MCP-OK-5521' }] } });
  else out({ jsonrpc: '2.0', id: m.id, result: {} }); });
`);
    const cfgPath = (await run(h, ['config', 'path'])).stdout.trim().split('\n').pop();
    const cfg = JSON.parse(readFileSync(cfgPath, 'utf8'));
    cfg.mcp_servers = [{ name: 'smoke-mcp', command: process.execPath, args: [srv] }];
    writeFileSync(cfgPath, JSON.stringify(cfg, null, 1));
    const CH = ['chat', '--base-url', `http://127.0.0.1:${MOCK}/v1`, '--model', 'mock-model', '--api-type', 'openai', '--dangerously-bypass-approvals-and-sandbox', '--json', '-m'];
    let before = mockLog.length;
    await run(h, [...CH, 'TOOLS: discover_tools ARGS:discover_tools<<{"query":"mcp_ping"}>>']);
    const found = mockLog.slice(before).map((m) => m.body).join('\n');
    const nm = /([A-Za-z0-9_.:-]*mcp_ping)/.exec(found.replace(/\\"/g, '"').split('mcp_ping').slice(0, -1).map((x, i, a) => x.slice(-60)).join('mcp_ping\n') + 'mcp_ping');
    assert(found.includes('mcp_ping'), 'discover_tools lists the MCP tool');
    const toolName = (found.match(/"name\\?"\s*:\s*\\?"([^"\\]*mcp_ping)/) || [])[1] || nm?.[1] || 'mcp_ping';
    before = mockLog.length;
    const c = await run(h, [...CH, `TOOLS: run_tool ARGS:run_tool<<{"name":"${toolName}","arguments":{}}>>`]);
    assert(mockLog.slice(before).some((m) => m.body.includes('MCP-OK-5521')), `the MCP tool (${toolName}) ran and its output reached the model: ` + c.out.slice(-300));
  }],
  12: ['web fetch: public page content reaches the model; private address refused', async () => {
    const h = freshHome('f12');
    await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
    const CH = ['chat', '--base-url', `http://127.0.0.1:${MOCK}/v1`, '--model', 'mock-model', '--api-type', 'openai', '--dangerously-bypass-approvals-and-sandbox', '--json', '-m'];
    const site = createServer((q, r) => r.end('<html><body>PRIVATE-PAGE-LEAK-6620</body></html>'));
    await new Promise((z) => site.listen(0, '127.0.0.1', z));
    try {
      let before = mockLog.length;
      await run(h, [...CH, `TOOLS: run_tool ARGS:run_tool<<{"name":"web_fetch","arguments":{"url":"http://127.0.0.1:${site.address().port}/"}}>>`]);
      const b1 = mockLog.slice(before).map((m) => m.body).join('\n');
      assert(b1.includes('web_fetch'), 'web_fetch was invoked');
      assert(!b1.includes('PRIVATE-PAGE-LEAK-6620'), 'a private address is refused (SSRF guard)');
      const online = await fetch('https://example.com/', { signal: AbortSignal.timeout(8000) }).then((r) => r.ok).catch(() => false);
      if (!online) { console.log('  note: no internet, public fetch part skipped'); return; }
      before = mockLog.length;
      await run(h, [...CH, 'TOOLS: run_tool ARGS:run_tool<<{"name":"web_fetch","arguments":{"url":"https://example.com/"}}>>']);
      { const b2 = mockLog.slice(before).map((m) => m.body).join('\n');
        if (/blocked: host resolves to a private/.test(b2)) { console.log('  note: local DNS maps example.com to a private (proxy fake-IP) address; public fetch part skipped'); return; }
        assert(b2.includes('Example Domain'), 'public page content reached the model: ' + b2.slice(b2.lastIndexOf('"role":"tool"'), b2.lastIndexOf('"role":"tool"') + 400)); }
    } finally { site.close(); }
  }],
  13: ['sub-agent: spawn a child task (sync and background) and get its result', async () => {
    const h = freshHome('f13'); writeProfile(h, MOCK);
    const s = await startServe(h, ['--danger-full-access']);
    try {
      const rpc = await wsRpc(s.port);
      const session = 'smoke:local:f13';
      await rpc.call('session/open', { session_id: session, profile_id: 'smoke' });
      let before = mockLog.length;
      const t = await turn(rpc, session, 'TOOLS: run_tool ARGS:run_tool<<{"name":"spawn","arguments":{"task":"child task ECHO=[CHILD-SYNC-3308]","mode":"sync"}}>>', 120000);
      assert(t.outcome === 'completed', 'parent turn completed: ' + t.outcome);
      const bodies = mockLog.slice(before).map((m) => m.body);
      // the child agent's own answer (echoing its task token) must come back as the parent's tool result
      assert(bodies.some((b) => b.includes('echo=CHILD-SYNC-3308') && b.includes('"role":"tool"')), "the child's answer came back to the parent as the tool result");
      before = mockLog.length;
      const t2 = await turn(rpc, session, 'TOOLS: run_tool ARGS:run_tool<<{"name":"spawn","arguments":{"task":"bg task ECHO=[CHILD-BG-4417]","mode":"background"}}>>', 120000);
      assert(t2.outcome === 'completed', 'background spawn turn completed');
      const end = Date.now() + 60000; let done = false;
      while (!done && Date.now() < end) { done = mockLog.slice(before).some((m) => m.body.includes('echo=CHILD-BG-4417')) || JSON.stringify(rpc.notes).includes('CHILD-BG-4417'); if (!done) await new Promise((z) => setTimeout(z, 1000)); }
      assert(done, 'the background child finished and its result was announced');
      rpc.close();
    } finally { await s.stop(); }
  }],
  14: ['messaging gateway: a message in, a reply out (cli channel), with a tool', async () => {
    const { h, child, waitOut } = await startGateway('f14');
    try {
      child.stdin.write('hello gateway ECHO=[GW-7781]\n');
      await waitOut(/echo=GW-7781/, 60000, 'reply to the message');
      child.stdin.write('make a file TOOLS: write_file\n');
      await waitOut(/smoke answer done=1/, 60000, 'reply after a tool call');
      const found = spawnFind(h, 'smoke.txt'); assert(found, 'the tool call in the gateway turn wrote its file');
      child.stdin.write('/exit\n');
    } finally { await stopGateway(child); }
  }],
  15: ['messaging gateway, speculative queue: a quick message is answered while a long turn is still running', async () => {
    const { child, waitOut } = await startGateway('f15');
    try {
      child.stdin.write('/queue spec\n');
      await waitOut(/Queue mode set to: Speculative/, 30000, 'queue mode switch');
      child.stdin.write('first spec turn ECHO=[GW-SP1]\n');
      await waitOut(/echo=GW-SP1/, 60000, 'reply in speculative mode');
      child.stdin.write('a long one SLOW\n');
      await new Promise((z) => setTimeout(z, 2000));
      const t0 = Date.now();
      child.stdin.write('quick question ECHO=[GW-OVF2]\n');
      await waitOut(/echo=GW-OVF2/, 25000, 'overflow reply while the long turn runs');
      assert(Date.now() - t0 < 25000, 'the overflow reply did not wait for the 30 s turn');
      child.stdin.write('/exit\n');
    } finally { await stopGateway(child); }
  }],
};

async function startGateway(name) {
  const h = freshHome(name);
  await run(h, ['init', '--custom-base-url', `http://127.0.0.1:${MOCK}/v1`, '--custom-model', 'mock-model', '--custom-api-type', 'openai', '--custom-api-key-env', 'MOCK_KEY']);
  const child = spawn(BIN, ['gateway', '--cwd', join(h, 'ws')], { env: envFor(h), cwd: join(h, 'ws'), stdio: ['pipe', 'pipe', 'pipe'] });
  children.push(child);
  let out = ''; let err = '';
  child.stdout.on('data', (d) => (out += d)); child.stderr.on('data', (d) => (err += d));
  const waitOut = async (re, ms, what) => { const end = Date.now() + ms; while (Date.now() < end) { if (re.test(out)) return; await new Promise((z) => setTimeout(z, 200)); } throw new Error('timeout waiting for ' + what + '; stdout tail: ' + out.slice(-300) + ' stderr tail: ' + err.slice(-300)); };
  await waitOut(/Provider/, 30000, 'gateway start');
  await new Promise((z) => setTimeout(z, 1500));
  return { h, child, waitOut };
}

// Let the gateway exit on its own first (coverage profiles are only written on a clean exit), then SIGINT, then SIGTERM.
async function stopGateway(child) {
  const exited = (ms) => new Promise((z) => { if (child.exitCode !== null || child.signalCode) return z(true); const t = setTimeout(() => z(false), ms); child.once('exit', () => { clearTimeout(t); z(true); }); });
  if (!(await exited(5000))) { child.kill('SIGINT'); if (!(await exited(5000))) child.kill('SIGTERM'); }
}

// ---------- main ----------
const t0 = Date.now();
const mock = await startMock(); MOCK = mock.port;
let fail = 0; const results = [];
for (const [k, [name, fn]] of Object.entries(flows)) {
  if (ONLY && !ONLY.includes(Number(k))) continue;
  const s = Date.now();
  try { await fn(); results.push({ flow: Number(k), name, ok: true, ms: Date.now() - s }); console.log(`PASS ${k} ${name} (${Date.now() - s} ms)`); }
  catch (e) { if (globalThis.__lastServe) console.log('--- serve log tail ---\n' + globalThis.__lastServe.log().slice(-1500)); fail++; results.push({ flow: Number(k), name, ok: false, ms: Date.now() - s, error: String(e.message || e).slice(0, 600) }); console.log(`FAIL ${k} ${name}: ${String(e.message || e).slice(0, 600)}`); }
}
for (const c of children) { try { c.kill('SIGKILL'); } catch {} }
mock.srv.close();
console.log(JSON.stringify({ passed: results.filter((r) => r.ok).length, failed: fail, total_ms: Date.now() - t0, results }));
if (!KEEP) rmSync(ROOT, { recursive: true, force: true }); else console.log('kept', ROOT);
process.exit(fail ? 1 : 0);

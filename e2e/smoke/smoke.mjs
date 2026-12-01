#!/usr/bin/env node
// Octos smoke suite: 3 user flows against a real `octos` binary and a deterministic
// local OpenAI-compatible mock model. No real model calls. Runs in a few seconds.
//
// Flows: 1 first start (init/doctor/status) · 2 web/app turn over WebSocket with tools ·
// 3 `octos chat -m` with tools.
//
// usage: node e2e/smoke/smoke.mjs --bin target/debug/octos [--only 1,2] [--keep]
// needs the `ws` package (npm install --no-save ws@8). exit 0 = all selected flows passed.

import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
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
//   otherwise       -> answer immediately
const mockLog = [];
function fill(schema) {
  const props = schema?.properties || {}; const out = {};
  const DEF = { path: 'smoke.txt', file_path: 'smoke.txt', command: 'echo smoke-exec', cmd: 'echo smoke-exec',
    content: 'smoke file\n', old_string: 'smoke file', new_string: 'smoke edited', query: 'smoke', pattern: '*.txt' };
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
        const call = done < want.length ? { id: 'call_' + randomUUID().slice(0, 8), type: 'function', function: { name: want[done], arguments: JSON.stringify(fill(tools[want[done]])) } } : null;
        const text = call ? null : `smoke answer done=${done}`;
        if (r.stream) {
          res.writeHead(200, { 'content-type': 'text/event-stream' });
          const base = { id: 'c1', object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model: 'mock-model' };
          const ev = (d) => res.write('data: ' + JSON.stringify(d) + '\n\n');
          if (call) {
            ev({ ...base, choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, ...call }] }, finish_reason: null }] });
            ev({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] });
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
function wsRpc(port) {
  return new Promise((resolve, reject) => {
    const headers = { Authorization: 'Bearer smoke-token' };
    const ws = new WebSocket(`ws://127.0.0.1:${port}/api/ui-protocol/ws`, { headers });
    const rpc = new Rpc((s) => ws.send(s));
    ws.on('message', (d) => { try { rpc.onFrame(JSON.parse(d.toString())); } catch {} });
    ws.on('open', () => { rpc.close = () => ws.close(); resolve(rpc); });
    ws.on('error', reject);
  });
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
  3: ['CLI chat -m with tools', async () => {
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
};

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

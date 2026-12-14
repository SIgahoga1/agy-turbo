#!/usr/bin/env node
/**
 * Reproducible head-to-head benchmark: agy-fast (Node.js) vs agy-turbo (Rust + Win32 NT API + AVX2)
 * Usage:
 *   node benchmarks/compare_agy_fast.mjs <agy-turbo.exe> <agy-fast-dir> <small-dir> <medium-dir>
 */
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';

const home = os.homedir();
const turboBin = process.argv[2] || path.join(home, '.gemini', 'config', 'plugins', 'agy-turbo', 'bin', 'agy-turbo.exe');
const fastDir = process.argv[3] || path.join(home, '.gemini', 'config', 'plugins', 'agy-fast');
const smallDir = process.argv[4] || path.resolve('src');
const mediumDir = process.argv[5] || path.join(home, '.gemini', 'config', 'plugins');
const fastServer = path.join(fastDir, 'dist', 'mcp-server.mjs');
const fastHook = path.join(fastDir, 'dist', 'session-start.mjs');

const hrUs = (t0) => Number(process.hrtime.bigint() - t0) / 1000;
const pct = (arr, p) => {
  const s = [...arr].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.floor((s.length - 1) * p))];
};
const med = (arr) => pct(arr, 0.5);

function getMemMB(pid) {
  const r = spawnSync('powershell', [
    '-NoProfile', '-Command',
    `$p=Get-Process -Id ${pid} -ErrorAction SilentlyContinue; if($p){"$($p.WorkingSet64),$($p.PrivateMemorySize64)"}`
  ], { encoding: 'utf8' });
  const parts = (r.stdout || '').trim().split(',').map(Number);
  if (parts.length === 2 && !Number.isNaN(parts[0])) {
    return { wsMB: +(parts[0] / 1048576).toFixed(2), privMB: +(parts[1] / 1048576).toFixed(2) };
  }
  return { wsMB: null, privMB: null };
}

class McpClient {
  constructor(cmd, args) {
    this.proc = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'ignore'] });
    this.rl = readline.createInterface({ input: this.proc.stdout });
    this.pending = new Map();
    this.id = 1;
    this.rl.on('line', (line) => {
      const t = line.trim();
      if (!t) return;
      try {
        const msg = JSON.parse(t);
        if (msg.id !== undefined && this.pending.has(msg.id)) {
          const res = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          res(msg);
        }
      } catch { /* ignore non-json noise */ }
    });
  }
  req(method, params = {}) {
    const id = this.id++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`timeout on ${method}`)), 30000);
      this.pending.set(id, (msg) => { clearTimeout(timer); resolve(msg); });
      this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    });
  }
  call(name, args) { return this.req('tools/call', { name, arguments: args }); }
  close() { this.rl.close(); this.proc.kill(); }
}

async function benchColdStart(cmd, args, runs = 10) {
  const times = [];
  for (let i = 0; i < runs; i++) {
    const t0 = process.hrtime.bigint();
    const c = new McpClient(cmd, args);
    await c.req('initialize', { protocolVersion: '2024-11-05', capabilities: {}, clientInfo: { name: 'bench', version: '1' } });
    await c.req('tools/list');
    times.push(hrUs(t0) / 1000);
    c.close();
  }
  return { p50_ms: +med(times).toFixed(2), p95_ms: +pct(times, 0.95).toFixed(2) };
}

function benchHook(cmd, args, workspace, runs = 8) {
  const payload = JSON.stringify({ workspacePaths: [workspace] });
  const times = [];
  let sampleLen = 0;
  for (let i = 0; i < runs; i++) {
    const t0 = process.hrtime.bigint();
    const out = spawnSync(cmd, args, { input: payload, encoding: 'utf8' });
    times.push(hrUs(t0) / 1000);
    if (i === 0) sampleLen = (out.stdout || '').trim().length;
  }
  return { p50_ms: +med(times).toFixed(2), p95_ms: +pct(times, 0.95).toFixed(2), outBytes: sampleLen };
}

// Prepare deterministic temp fixtures
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'agy_cmp_'));
const bigFile = path.join(tmp, 'big_crlf.rs');
const lines = [];
for (let i = 1; i <= 5000; i++) lines.push(`pub fn func_${i}(x: usize) -> usize { x + ${i} } // marker_${i}`);
const bigOrig = lines.join('\r\n') + '\r\n';
fs.writeFileSync(bigFile, bigOrig);

const hunks20 = [];
for (let k = 1; k <= 20; k++) {
  const ln = k * 240;
  hunks20.push({ target: `marker_${ln}`, replacement: `patched_${ln}`, startLine: ln, endLine: ln });
}

const srcFiles = ['main.rs', 'mcp.rs', 'nt.rs', 'fs_ops.rs', 'edits.rs', 'index.rs'].map((f) => path.join(smallDir, f));
const sliceSpecs = [
  `${path.join(smallDir, 'main.rs')}:1-24`,
  `${path.join(smallDir, 'mcp.rs')}:1-40`,
  `${path.join(smallDir, 'nt.rs')}:1-40`,
  `${path.join(smallDir, 'edits.rs')}:1-40`,
];

async function runSuite(label, cmd, args, isTurbo) {
  const cold = await benchColdStart(cmd, args, 10);
  const c = new McpClient(cmd, args);
  await c.req('initialize', { protocolVersion: '2024-11-05', capabilities: {}, clientInfo: { name: 'bench', version: '1' } });
  await c.req('tools/list');
  const memIdle = getMemMB(c.proc.pid);

  // 1. tools/list
  const tList = [];
  for (let i = 0; i < 200; i++) { const t0 = process.hrtime.bigint(); await c.req('tools/list'); tList.push(hrUs(t0)); }

  // 2. apply_edits 5k CRLF x 20 hunks dryRun
  fs.writeFileSync(bigFile, bigOrig);
  const tDry = [];
  for (let i = 0; i < 30; i++) {
    const t0 = process.hrtime.bigint();
    const r = await c.call('apply_edits', { cwd: tmp, edits: [{ path: 'big_crlf.rs', hunks: hunks20 }], dryRun: true });
    if (r.result?.isError) throw new Error(`${label} dryRun err: ${r.result.content[0].text}`);
    tDry.push(hrUs(t0));
  }

  // 3. apply_edits 5k CRLF x 20 hunks real write
  const tWrite = [];
  for (let i = 0; i < 15; i++) {
    fs.writeFileSync(bigFile, bigOrig);
    const t0 = process.hrtime.bigint();
    const r = await c.call('apply_edits', { cwd: tmp, edits: [{ path: 'big_crlf.rs', hunks: hunks20 }] });
    if (r.result?.isError) throw new Error(`${label} write err: ${r.result.content[0].text}`);
    tWrite.push(hrUs(t0));
  }

  // 4. apply_edits + verify (git --version)
  const vName = `v_${label}.txt`;
  const tVerify = [];
  for (let i = 0; i < 10; i++) {
    const t0 = process.hrtime.bigint();
    const r = await c.call('apply_edits', {
      cwd: tmp,
      edits: [{ path: vName, create: `run ${i}\n`, overwrite: true }],
      verify: 'git --version',
    });
    if (r.result?.isError) throw new Error(`${label} verify err: ${r.result.content[0].text}`);
    tVerify.push(hrUs(t0) / 1000);
  }

  // 5. quick_outline 6 files (cold + warm)
  const relSrcFiles = ['main.rs', 'mcp.rs', 'nt.rs', 'fs_ops.rs', 'edits.rs', 'index.rs'];
  const relSliceSpecs = ['main.rs:1-24', 'mcp.rs:1-40', 'nt.rs:1-40', 'edits.rs:1-40'];
  const t0oc = process.hrtime.bigint();
  const roc = await c.call('quick_outline', { cwd: smallDir, paths: relSrcFiles });
  if (roc.result?.isError) throw new Error(`${label} outline err: ${roc.result.content[0].text}`);
  const outColdUs = hrUs(t0oc);
  const tOut = [];
  for (let i = 0; i < 60; i++) {
    const t0 = process.hrtime.bigint();
    await c.call('quick_outline', { cwd: smallDir, paths: relSrcFiles });
    tOut.push(hrUs(t0));
  }

  // 6. read_slices 4 files lineRanges (cold + warm)
  const t0sc = process.hrtime.bigint();
  const rsc = await c.call('read_slices', { cwd: smallDir, lineRanges: relSliceSpecs });
  if (rsc.result?.isError) throw new Error(`${label} slices err: ${rsc.result.content[0].text}`);
  const sliceColdUs = hrUs(t0sc);
  const tSlice = [];
  for (let i = 0; i < 60; i++) {
    const t0 = process.hrtime.bigint();
    await c.call('read_slices', { cwd: smallDir, lineRanges: relSliceSpecs });
    tSlice.push(hrUs(t0));
  }

  // 7. Search smallDir (6 files)
  const searchSmallCall = () => isTurbo
    ? c.call('explore', { path: smallDir, query: 'NtQuery|atomic|FsCache', withOutlines: false })
    : c.call('batch_search', { cwd: smallDir, queries: [{ type: 'regex', pattern: 'NtQuery|atomic|FsCache', maxResults: 30 }] });
  const t0ss = process.hrtime.bigint();
  const rss = await searchSmallCall();
  if (rss.result?.isError) throw new Error(`${label} small search err: ${rss.result.content[0].text}`);
  const searchSmallColdMs = hrUs(t0ss) / 1000;
  const tSearchSmall = [];
  for (let i = 0; i < 30; i++) {
    const t0 = process.hrtime.bigint();
    await searchSmallCall();
    tSearchSmall.push(hrUs(t0) / 1000);
  }

  // 8. Search mediumDir (~957 files / 44 MB)
  const searchMedCall = () => isTurbo
    ? c.call('explore', { path: mediumDir, query: 'apply_edits|fastsh|turbo', withOutlines: false })
    : c.call('batch_search', { cwd: mediumDir, queries: [{ type: 'regex', pattern: 'apply_edits|fastsh|turbo', maxResults: 30 }] });
  const t0sm = process.hrtime.bigint();
  const rsm = await searchMedCall();
  if (rsm.result?.isError) throw new Error(`${label} med search err: ${rsm.result.content[0].text}`);
  const searchMedColdMs = hrUs(t0sm) / 1000;
  const tSearchMed = [];
  for (let i = 0; i < 15; i++) {
    const t0 = process.hrtime.bigint();
    await searchMedCall();
    tSearchMed.push(hrUs(t0) / 1000);
  }

  // Extra for agy-turbo: explore WITH outlines + fast_fs ops
  let extras = null;
  if (isTurbo) {
    const tExpOut = [];
    for (let i = 0; i < 15; i++) {
      const t0 = process.hrtime.bigint();
      await c.call('explore', { path: mediumDir, query: 'apply_edits|fastsh|turbo', withOutlines: true });
      tExpOut.push(hrUs(t0) / 1000);
    }
    const tScan = [];
    let scanInfo = '';
    for (let i = 0; i < 8; i++) {
      const t0 = process.hrtime.bigint();
      const r = await c.call('fast_fs', { action: 'scan', path: path.dirname(mediumDir) });
      scanInfo = r.result.content[0].text.split('\n')[1] || '';
      tScan.push(hrUs(t0) / 1000);
    }
    // Clone + rm benchmark on 200 files
    const treeSrc = path.join(tmp, 'tree200');
    fs.mkdirSync(treeSrc, { recursive: true });
    const payload4k = 'A'.repeat(4096);
    for (let i = 0; i < 200; i++) fs.writeFileSync(path.join(treeSrc, `f_${i}.txt`), payload4k);
    const treeDstTurbo = path.join(tmp, 'tree200_turbo');
    const treeDstNode = path.join(tmp, 'tree200_node');
    const t0cl = process.hrtime.bigint();
    const rcl = await c.call('fast_fs', { action: 'clone', path: treeSrc, dst: treeDstTurbo });
    const cloneTurboMs = +(hrUs(t0cl) / 1000).toFixed(2);
    const t0cn = process.hrtime.bigint();
    fs.cpSync(treeSrc, treeDstNode, { recursive: true });
    const cloneNodeMs = +(hrUs(t0cn) / 1000).toFixed(2);
    const t0rm = process.hrtime.bigint();
    const rrm = await c.call('fast_fs', { action: 'rm', path: treeDstTurbo });
    const rmTurboMs = +(hrUs(t0rm) / 1000).toFixed(2);
    const t0rmn = process.hrtime.bigint();
    fs.rmSync(treeDstNode, { recursive: true, force: true });
    const rmNodeMs = +(hrUs(t0rmn) / 1000).toFixed(2);

    extras = {
      explore_med_with_outlines_warm_ms: +med(tExpOut).toFixed(2),
      fast_fs_scan_ms: +med(tScan).toFixed(2),
      fast_fs_scan_info: scanInfo,
      fast_fs_clone_200f_ms: cloneTurboMs,
      node_cpSync_200f_ms: cloneNodeMs,
      fast_fs_clone_info: rcl.result.content[0].text.split('\n')[1] || '',
      fast_fs_rm_200f_ms: rmTurboMs,
      node_rmSync_200f_ms: rmNodeMs,
      fast_fs_rm_info: rrm.result.content[0].text.split('\n')[1] || '',
    };
  }

  const memWarm = getMemMB(c.proc.pid);
  c.close();

  return {
    label,
    cold_start: cold,
    mem_idle: memIdle,
    mem_warm: memWarm,
    tools_list_us: +med(tList).toFixed(1),
    apply_dry_us: +med(tDry).toFixed(1),
    apply_write_us: +med(tWrite).toFixed(1),
    apply_verify_ms: +med(tVerify).toFixed(2),
    outline_6_cold_us: +outColdUs.toFixed(1),
    outline_6_warm_us: +med(tOut).toFixed(1),
    slices_4_cold_us: +sliceColdUs.toFixed(1),
    slices_4_warm_us: +med(tSlice).toFixed(1),
    search_small_cold_ms: +searchSmallColdMs.toFixed(2),
    search_small_warm_ms: +med(tSearchSmall).toFixed(2),
    search_med_cold_ms: +searchMedColdMs.toFixed(2),
    search_med_warm_ms: +med(tSearchMed).toFixed(2),
    extras,
  };
}

const repoForHook = path.dirname(smallDir);
const fastHookRes = benchHook('node', [fastHook], repoForHook, 8);
const turboHookRes = benchHook(turboBin, ['snapshot'], repoForHook, 8);

const agyFast = await runSuite('agy-fast', 'node', [fastServer], false);
const agyTurbo = await runSuite('agy-turbo', turboBin, ['mcp'], true);

fs.rmSync(tmp, { recursive: true, force: true });

console.log(JSON.stringify({
  env: {
    os: `${os.type()} ${os.release()} (${os.arch()})`,
    cpu: os.cpus()[0]?.model,
    cores: os.cpus().length,
    node: process.version,
    turboBytes: fs.statSync(turboBin).size,
    fastDistBytes: fs.statSync(fastServer).size + fs.statSync(fastHook).size,
  },
  snapshot_hook: { agy_fast: fastHookRes, agy_turbo: turboHookRes },
  agy_fast: agyFast,
  agy_turbo: agyTurbo,
}, null, 2));

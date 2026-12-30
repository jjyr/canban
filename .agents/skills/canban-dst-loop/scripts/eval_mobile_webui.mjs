#!/usr/bin/env node
/**
 * Portable Mobile WebUI evaluation harness for Canban.
 *
 * Launches an isolated temporary `canban serve` + `canban web start` instance,
 * seeds realistic workspace data, drives Playwright under iPhone 15 Pro
 * emulation (390x844 @3x, touch, 4x CPU throttle), captures 7 view screenshots,
 * audits 44x44px touch targets and horizontal DOM overflow, measures INP / Long Tasks /
 * Scroll FPS / scroll retention / WASM wire size / ETag 304 / memory & DOM growth, and
 * writes `report.json` + `nav_snapshot.json` into `OUT_DIR`.
 */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import { fileURLToPath } from 'node:url';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const require = createRequire(import.meta.url);

function printHelp() {
  console.log(`Usage: node eval_mobile_webui.mjs [options]

Options:
  --repo-root <dir>     Repository root (default: auto-detected from script/cwd)
  --canban-bin <path>   Path to canban CLI binary (env: CANBAN_BIN)
  --wasm-path <path>    Path to canban_web.wasm (env: WASM_PATH)
  --assets-dir <dir>    Path to static web assets dir (env: ASSETS_SRC)
  --out-dir <dir>       Output directory for screenshots & report.json (env: OUT_DIR)
  --chrome-path <path>  Optional Chrome/Chromium executable path (env: CHROME_EXECUTABLE_PATH)
  --cpu-throttle <n>    CDP CPU throttling rate (default: 4, env: CPU_THROTTLE)
  -h, --help            Show this help message
`);
}

function parseArgs(argv) {
  const opts = {};
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '-h' || arg === '--help') {
      opts.help = true;
      continue;
    }
    const next = argv[i + 1];
    switch (arg) {
      case '--repo-root':
        opts.repoRoot = next;
        i++;
        break;
      case '--canban-bin':
        opts.canbanBin = next;
        i++;
        break;
      case '--wasm-path':
        opts.wasmPath = next;
        i++;
        break;
      case '--assets-dir':
        opts.assetsDir = next;
        i++;
        break;
      case '--out-dir':
        opts.outDir = next;
        i++;
        break;
      case '--chrome-path':
        opts.chromePath = next;
        i++;
        break;
      case '--cpu-throttle':
        opts.cpuThrottle = Number(next);
        i++;
        break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }
  return opts;
}

function resolveRepoRoot(cliRoot) {
  const candidates = [
    cliRoot,
    process.env.REPO_ROOT,
    process.cwd(),
    path.resolve(__dirname, '../../../..'),
  ].filter(Boolean);

  for (const dir of candidates) {
    const resolved = path.resolve(dir);
    if (fs.existsSync(path.join(resolved, 'crates/web/assets'))) {
      return resolved;
    }
  }
  return path.resolve(cliRoot || process.env.REPO_ROOT || process.cwd());
}

function resolveCanbanBin(cliBin, repoRoot) {
  const explicit = cliBin || process.env.CANBAN_BIN;
  if (explicit) {
    const resolved = path.resolve(explicit);
    if (!fs.existsSync(resolved)) {
      throw new Error(`CANBAN_BIN not found: ${resolved}`);
    }
    return resolved;
  }

  const candidates = [
    path.join(repoRoot, 'target/debug/canban'),
    path.join(repoRoot, 'target/release/canban'),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(
    `Could not find canban binary in target/debug/canban or target/release/canban. Build it first or pass --canban-bin / CANBAN_BIN.`
  );
}

function resolveWasmPath(cliWasm, repoRoot) {
  const explicit = cliWasm || process.env.WASM_PATH;
  const resolved = path.resolve(
    explicit || path.join(repoRoot, 'target/wasm32-unknown-unknown/wasm-release/canban_web.wasm')
  );
  if (!fs.existsSync(resolved)) {
    throw new Error(
      `WASM bundle not found: ${resolved}. Run "mise run build-web-wasm" first or pass --wasm-path / WASM_PATH.`
    );
  }
  return resolved;
}

function loadPlaywright() {
  const candidates = [];
  if (process.env.PLAYWRIGHT_PATH) {
    candidates.push(process.env.PLAYWRIGHT_PATH);
  }
  candidates.push('playwright');
  candidates.push('playwright-core');
  candidates.push(
    path.join(os.homedir(), '.cache', 'canban-playwright', 'node_modules', 'playwright-core')
  );
  candidates.push(
    path.join(os.homedir(), '.cache', 'canban-playwright', 'node_modules', 'playwright')
  );

  try {
    const npmRoot = execFileSync('npm', ['root', '-g'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    if (npmRoot) {
      candidates.push(path.join(npmRoot, 'playwright'));
    }
  } catch {
    // Ignore if npm is unavailable or global root cannot be resolved.
  }

  for (const modPath of candidates) {
    try {
      return require(modPath);
    } catch {
      // Try next candidate.
    }
  }
  throw new Error(
    'Unable to load Playwright. Install it locally/globally (`npm i -g playwright`) or set NODE_PATH / PLAYWRIGHT_PATH.'
  );
}

function resolveChromeExecutable(cliChrome) {
  const explicit = cliChrome || process.env.CHROME_EXECUTABLE_PATH;
  if (explicit) return explicit;
  if (process.platform === 'darwin') {
    const macChrome = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
    if (fs.existsSync(macChrome)) return macChrome;
  }
  return undefined;
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

function buildIsolatedEnv(tmpDir) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (key.startsWith('HC_') || key.startsWith('CANBAN_')) {
      delete env[key];
    }
  }
  env.CANBAN_UPDATES_DISABLED = '1';
  env.CANBAN_GH_BIN = '/usr/bin/false';
  env.HC_SESSION = `canban-eval-${process.pid}`;
  env.HC_SOCKET = path.join(tmpDir, 'hc.sock');
  env.XDG_STATE_HOME = path.join(tmpDir, 'xdg-state');
  env.XDG_CONFIG_HOME = path.join(tmpDir, 'xdg-config');
  fs.mkdirSync(env.XDG_STATE_HOME, { recursive: true });
  fs.mkdirSync(env.XDG_CONFIG_HOME, { recursive: true });
  return env;
}

function httpRequest({ port, method = 'GET', reqPath, headers = {}, body = null }) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: '127.0.0.1', port, method, path: reqPath, headers },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => {
          resolve({
            status: res.statusCode,
            headers: res.headers,
            body: Buffer.concat(chunks),
          });
        });
      }
    );
    req.on('error', reject);
    if (body) req.write(body);
    req.end();
  });
}

async function waitForFile(filePath, timeoutMs = 20000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (fs.existsSync(filePath)) return;
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`Timed out waiting for ${filePath}`);
}

async function waitForHttp(port, timeoutMs = 20000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const res = await httpRequest({ port, reqPath: '/' });
      if (res.status === 200) return;
    } catch {
      // Retry until ready.
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Timed out waiting for HTTP on port ${port}`);
}

function canbanCall(canbanBin, homeDir, env, method, params = {}) {
  const out = execFileSync(
    canbanBin,
    ['--home', homeDir, 'call', method, JSON.stringify(params)],
    { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }
  );
  return JSON.parse(out);
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    return;
  }

  const repoRoot = resolveRepoRoot(opts.repoRoot);
  const canbanBin = resolveCanbanBin(opts.canbanBin, repoRoot);
  const wasmPath = resolveWasmPath(opts.wasmPath, repoRoot);
  const assetsSrc = path.resolve(
    opts.assetsDir || process.env.ASSETS_SRC || path.join(repoRoot, 'crates/web/assets')
  );
  if (!fs.existsSync(assetsSrc)) {
    throw new Error(`Static assets directory not found: ${assetsSrc}`);
  }

  const outDir = opts.outDir || process.env.OUT_DIR
    ? path.resolve(opts.outDir || process.env.OUT_DIR)
    : fs.mkdtempSync(path.join(os.tmpdir(), 'canban-mobile-eval-out-'));
  fs.mkdirSync(outDir, { recursive: true });

  const cpuThrottle = Number.isFinite(opts.cpuThrottle)
    ? opts.cpuThrottle
    : Number(process.env.CPU_THROTTLE || 4);

  const { chromium } = loadPlaywright();
  const chromeExecutable = resolveChromeExecutable(opts.chromePath);

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'canban-mobile-eval-'));
  const homeDir = path.join(tmpDir, 'home');
  const assetsDir = path.join(tmpDir, 'assets');
  const repoDir = path.join(tmpDir, 'demo-repo');
  const procs = [];

  let cleanedUp = false;
  const cleanup = async () => {
    if (cleanedUp) return;
    cleanedUp = true;
    const waitExits = [];
    for (const p of procs) {
      if (p && p.exitCode === null && !p.killed) {
        waitExits.push(
          new Promise((resolve) => {
            const killTimer = setTimeout(() => {
              try {
                p.kill('SIGKILL');
              } catch {}
              resolve();
            }, 400);
            killTimer.unref();
            p.once('exit', () => {
              clearTimeout(killTimer);
              resolve();
            });
            try {
              p.kill('SIGTERM');
            } catch {
              clearTimeout(killTimer);
              resolve();
            }
          })
        );
      }
    }
    if (waitExits.length > 0) {
      await Promise.all(waitExits);
    }
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    } catch {}
  };

  process.on('SIGINT', () => {
    cleanup().finally(() => process.exit(130));
  });
  process.on('SIGTERM', () => {
    cleanup().finally(() => process.exit(143));
  });

  let browser;
  try {
    fs.mkdirSync(homeDir, { recursive: true });
    fs.mkdirSync(assetsDir, { recursive: true });
    fs.mkdirSync(repoDir, { recursive: true });

    // Prepare temp assets dir with static assets + release wasm + precompressed variants
    for (const f of fs.readdirSync(assetsSrc)) {
      const srcFile = path.join(assetsSrc, f);
      if (fs.statSync(srcFile).isFile()) {
        fs.copyFileSync(srcFile, path.join(assetsDir, f));
      }
    }
    fs.copyFileSync(wasmPath, path.join(assetsDir, 'canban_web.wasm'));
    for (const ext of ['.br', '.gz']) {
      const precompressed = `${wasmPath}${ext}`;
      if (fs.existsSync(precompressed)) {
        fs.copyFileSync(precompressed, path.join(assetsDir, `canban_web.wasm${ext}`));
      }
    }

    // Init tiny git repo for project seeding
    execFileSync('git', ['init', '-b', 'main'], { cwd: repoDir, stdio: 'ignore' });
    fs.writeFileSync(path.join(repoDir, 'README.md'), '# Demo Project\n');
    execFileSync('git', ['add', '.'], { cwd: repoDir, stdio: 'ignore' });
    execFileSync(
      'git',
      ['-c', 'user.name=Eval', '-c', 'user.email=eval@example.com', 'commit', '-m', 'init'],
      { cwd: repoDir, stdio: 'ignore' }
    );

    const env = buildIsolatedEnv(tmpDir);
    const port = await getFreePort();
    const serveLog = fs.openSync(path.join(outDir, 'serve.log'), 'w');
    const webLog = fs.openSync(path.join(outDir, 'web.log'), 'w');

    const serveProc = spawn(canbanBin, ['--home', homeDir, 'serve'], {
      env,
      stdio: ['ignore', serveLog, serveLog],
    });
    procs.push(serveProc);
    await waitForFile(path.join(homeDir, 'app.sock'), 20000);

    const webProc = spawn(
      canbanBin,
      [
        '--home',
        homeDir,
        'web',
        'start',
        '--bind',
        '127.0.0.1',
        '--port',
        String(port),
        '--assets-dir',
        assetsDir,
      ],
      { env, stdio: ['ignore', webLog, webLog] }
    );
    procs.push(webProc);
    await waitForHttp(port, 20000);

    // =========================================================================
    // 1. WIRE & COMPRESSION CHECK
    // =========================================================================
    const wasmBrRes = await httpRequest({
      port,
      reqPath: '/canban_web.wasm',
      headers: { 'Accept-Encoding': 'br' },
    });
    const wasmGzipRes = await httpRequest({
      port,
      reqPath: '/canban_web.wasm',
      headers: { 'Accept-Encoding': 'gzip' },
    });
    const etag = wasmBrRes.headers['etag'];
    const rawSize = wasmBrRes.headers['x-canban-raw-size'];
    const contentEncoding = wasmBrRes.headers['content-encoding'];
    const wireBytes = wasmBrRes.body.length;

    const wasm304 = await httpRequest({
      port,
      reqPath: '/canban_web.wasm',
      headers: { 'Accept-Encoding': 'br', 'If-None-Match': etag || '' },
    });

    const wireReport = {
      status: wasmBrRes.status,
      contentEncoding,
      gzipContentEncoding: wasmGzipRes.headers['content-encoding'] || null,
      gzipWireBytes: wasmGzipRes.body.length,
      etag,
      rawSizeHeader: rawSize,
      wireBytes,
      wireMB: +(wireBytes / (1024 * 1024)).toFixed(3),
      under3_5MB: wireBytes <= 3.5 * 1024 * 1024,
      etag304Status: wasm304.status,
      etag304BodyBytes: wasm304.body.length,
    };
    console.log('=== WIRE REPORT ===');
    console.log(JSON.stringify(wireReport, null, 2));

    // =========================================================================
    // 2. SEED DATA VIA RPC
    // =========================================================================
    const projRes = canbanCall(canbanBin, homeDir, env, 'project.create', {
      name: 'Mobile Platform',
      directory: repoDir,
    });
    const projectId = projRes.project?.id || projRes.id;
    const stateRes = canbanCall(canbanBin, homeDir, env, 'app.state', {});
    const project =
      (stateRes.projects || []).find((p) => p.id === projectId) || stateRes.projects?.[0];
    const columns =
      (project?.columns || []).length > 0
        ? project.columns.map((c) => c.id || c.name)
        : ['backlog', 'todo', 'in_progress', 'review', 'done'];

    const cardTitles = [
      'Implement swipe-back gesture for chat thread',
      'Optimize Brotli WASM streaming instantiation',
      'Fix keyboard viewport inset on iOS Safari',
      'Add skeleton loader for initial snapshot hydration',
      'Audit 44pt touch targets across bottom tab bar',
      'Persist board scroll offset across tab switches',
      'Add pull-to-refresh indicator on Chats list',
      'Reduce DOM node count in Kanban column virtualizer',
      'Add Escape and backdrop dismiss to New Bot sheet',
      'Format unread badge counter with 99+ cap',
      'Support image attachments in mobile composer',
      'Verify WebSocket reconnect backoff after sleep',
      'Add dark mode contrast check for hairline dividers',
      'Cache schedule list across rapid tab navigation',
      'Add haptic-style press scale on list rows',
      'Fix card detail modal safe-area bottom padding',
      'Eliminate layout thrash during fast board scroll',
      'Add ETag 304 caching for nsh.js and wasm',
    ];
    const createdCardIds = [];
    for (let i = 0; i < cardTitles.length; i++) {
      const col = columns.length > 0 ? columns[i % columns.length] : 'todo';
      const created = canbanCall(canbanBin, homeDir, env, 'card.create', {
        project_id: projectId,
        title: cardTitles[i],
        description: `Detailed mobile engineering specification for task #${i + 1}. Includes performance budget, iOS HIG alignment, and verification checklist.`,
        column: col,
      });
      const cid = created.card?.id || created.id;
      if (cid) createdCardIds.push(cid);
    }

    const convSpecs = [
      { scope_id: '__global', title: 'Design Critic Review' },
      { scope_id: '__global', title: 'Perf Profiler Notes' },
      { scope_id: '__global', title: 'Release Captain Checklist' },
      { project_id: projectId, title: 'Bug Triage Thread' },
      { project_id: projectId, title: 'QA Automation Sweep' },
    ];
    for (const spec of convSpecs) {
      canbanCall(canbanBin, homeDir, env, 'chat.thread.create', spec);
    }

    const threadsRes = canbanCall(canbanBin, homeDir, env, 'chat.threads.list', {});
    const threads = threadsRes.threads || threadsRes || [];
    const mainThread = threads.find((t) => t.id === 'thread:bot:main') || threads[0];

    if (mainThread) {
      const mainThreadId = mainThread.id;
      for (let i = 0; i < 12; i++) {
        canbanCall(canbanBin, homeDir, env, 'chat.send', {
          thread_id: mainThreadId,
          text: `Mobile UX checkpoint #${i + 1}: Checking tap responsiveness, touch targets, and scroll smoothness on iPhone 15 Pro.`,
          sender_kind: 'user',
          sender_id: 'user',
          client_request_key: `seed-u-${i}`,
        });
        try {
          canbanCall(canbanBin, homeDir, env, 'chat.cancel', { thread_id: mainThreadId });
        } catch {}
        canbanCall(canbanBin, homeDir, env, 'chat.send', {
          thread_id: mainThreadId,
          text: `Checkpoint #${i + 1} acknowledged. Verified Brotli WASM compression, sheet transitions, and zero layout shifts across all 7 mobile views.`,
          sender_kind: 'bot',
          sender_id: threads[0].bot_id || 'chief',
          client_request_key: `seed-b-${i}`,
        });
      }
      // Seed a Bot Chat overflow stress fixture with a long unbroken URL/path,
      // RichEmbed(kind: "card"), and ActionCard so mobile horizontal overflow is exercised.
      const sampleCardId = createdCardIds[0] || 'eval-card-overflow-1';
      const longUrl =
        'https://canban.example.com/workspaces/mobile-platform/artifacts/2026-12-12/horizontal-overflow-regression-verification-report-with-very-long-unbroken-segment-0123456789abcdef';
      const longPath =
        '/Users/developer/workspace/canban/crates/ui/src/mobile/chats/render_mobile_card_embed_and_action_card_layout_audit.rs';
      canbanCall(canbanBin, homeDir, env, 'chat.send', {
        thread_id: mainThreadId,
        text: `Dispatched mobile overflow audit card. Reference: ${longUrl} and ${longPath}`,
        sender_kind: 'bot',
        sender_id: threads[0].bot_id || 'chief',
        trigger_turn: false,
        client_request_key: 'seed-b-overflow-fixture',
        parts: [
          {
            type: 'text',
            text: `Dispatched mobile overflow audit card. Reference: ${longUrl} and ${longPath}`,
          },
          {
            type: 'rich_embed',
            kind: 'card',
            title: cardTitles[0],
            subtitle: 'Mobile Platform',
            status: 'in_progress',
            resource_ref: { kind: 'card', id: sampleCardId },
            fields: [
              { label: 'Artifact', value: longUrl },
              { label: 'Source', value: longPath },
            ],
            payload: {
              card_id: sampleCardId,
              project_id: projectId,
              project_name: 'Mobile Platform',
              title: cardTitles[0],
              stage: 'in_progress',
            },
          },
          {
            type: 'action_card',
            action_id: 'eval-overflow-action-1',
            kind: 'card_proposal',
            title: `Verify_${longPath}`,
            body: `Review proposed card dispatch for ${longUrl}`,
            status: 'open',
            options: [
              { id: 'dispatch', label: 'Dispatch', style: 'primary' },
              { id: 'dismiss', label: 'Dismiss' },
            ],
            payload: {
              project_id: projectId,
              title: cardTitles[0],
            },
          },
        ],
      });
      for (let t = 1; t < Math.min(threads.length, 6); t++) {
        canbanCall(canbanBin, homeDir, env, 'chat.send', {
          thread_id: threads[t].id,
          text: `Latest status update from ${threads[t].title || 'specialist bot'}: all mobile checks are green and ready for review.`,
          sender_kind: 'bot',
          sender_id: threads[t].bot_id || 'bot',
          client_request_key: `seed-other-${t}`,
        });
      }
    }

    canbanCall(canbanBin, homeDir, env, 'bot.schedule.create', {
      scope_id: '__global',
      name: 'Morning Mobile Perf Digest',
      cron: '0 9 * * 1-5',
      timezone: 'UTC',
      prompt: 'Summarize mobile WebUI INP, WASM size, and open card blockers.',
      enabled: true,
    });

    // Pair a WebUI session
    const pairRpc = canbanCall(canbanBin, homeDir, env, 'web.pair.create', {
      device_label: 'iPhone 15 Pro Eval',
    });
    const pairCode = pairRpc.code || pairRpc.pairing_code;
    if (!pairCode) {
      throw new Error('Failed to obtain pairing code from web.pair.create');
    }

    const pairHttp = await httpRequest({
      port,
      method: 'POST',
      reqPath: '/api/auth/pair',
      headers: {
        'Content-Type': 'application/json',
        Origin: `http://127.0.0.1:${port}`,
      },
      body: JSON.stringify({ code: pairCode, device_label: 'iPhone 15 Pro Eval' }),
    });
    if (pairHttp.status !== 200) {
      throw new Error(`Pair failed: ${pairHttp.status} ${pairHttp.body.toString()}`);
    }
    const setCookie = pairHttp.headers['set-cookie']?.[0] || '';
    const cookieVal = setCookie.split(';')[0].split('=').slice(1).join('=');

    // =========================================================================
    // 3. PLAYWRIGHT IPHONE 15 PRO + CPU THROTTLING
    // =========================================================================
    const launchOptions = { headless: true };
    if (chromeExecutable) {
      launchOptions.executablePath = chromeExecutable;
    }
    browser = await chromium.launch(launchOptions);
    const context = await browser.newContext({
      viewport: { width: 390, height: 844 },
      deviceScaleFactor: 3,
      hasTouch: true,
      isMobile: true,
      userAgent:
        'Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1',
    });

    await context.addCookies([
      {
        name: 'canban_web_session',
        value: cookieVal,
        domain: '127.0.0.1',
        path: '/',
        httpOnly: true,
      },
    ]);

    const page = await context.newPage();
    const cdp = await context.newCDPSession(page);
    await cdp.send('Emulation.setCPUThrottlingRate', { rate: cpuThrottle });

    const consoleErrors = [];
    const pageErrors = [];
    const wasmPanics = [];
    page.on('console', (msg) => {
      const txt = msg.text();
      if (msg.type() === 'error') consoleErrors.push(txt);
      if (/panicked at|unreachable executed|RuntimeError/i.test(txt)) wasmPanics.push(txt);
    });
    page.on('pageerror', (err) => {
      pageErrors.push(String(err));
      if (/panicked at|unreachable|RuntimeError/i.test(String(err))) wasmPanics.push(String(err));
    });

    await page.addInitScript(() => {
      window.__evalMetrics = {
        longTasksBoot: [],
        longTasksInteraction: [],
        eventTimings: [],
        phase: 'boot',
        wasmMemories: [],
      };
      const origInst = WebAssembly.instantiate;
      WebAssembly.instantiate = async function (...args) {
        const res = await origInst.apply(this, args);
        const inst = res.instance || res;
        if (inst?.exports?.memory) window.__evalMetrics.wasmMemories.push(inst.exports.memory);
        return res;
      };
      if (WebAssembly.instantiateStreaming) {
        const origStream = WebAssembly.instantiateStreaming;
        WebAssembly.instantiateStreaming = async function (...args) {
          const res = await origStream.apply(this, args);
          const inst = res.instance || res;
          if (inst?.exports?.memory) window.__evalMetrics.wasmMemories.push(inst.exports.memory);
          return res;
        };
      }
      try {
        const po = new PerformanceObserver((list) => {
          for (const entry of list.getEntries()) {
            const rec = {
              duration: +entry.duration.toFixed(1),
              startTime: +entry.startTime.toFixed(1),
            };
            if (window.__evalMetrics.phase === 'boot') {
              window.__evalMetrics.longTasksBoot.push(rec);
            } else {
              window.__evalMetrics.longTasksInteraction.push(rec);
            }
          }
        });
        po.observe({ type: 'longtask', buffered: true });
      } catch {}
      try {
        const eo = new PerformanceObserver((list) => {
          for (const entry of list.getEntries()) {
            if (entry.interactionId && window.__evalMetrics.phase === 'interaction') {
              window.__evalMetrics.eventTimings.push({
                name: entry.name,
                duration: +entry.duration.toFixed(1),
                processingStart: +(entry.processingStart - entry.startTime).toFixed(1),
                processingEnd: +(entry.processingEnd - entry.startTime).toFixed(1),
                interactionId: entry.interactionId,
              });
            }
          }
        });
        eo.observe({ type: 'event', durationThreshold: 16, buffered: false });
      } catch {}
    });

    const navStart = Date.now();
    await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: 'domcontentloaded' });

    await page.waitForFunction(
      () => {
        const txt = document.body.innerText || '';
        return txt.includes('Design Critic') || txt.includes('Perf Profiler');
      },
      { timeout: 30000 }
    );
    await page.evaluate(
      () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)))
    );
    const coldBootMs = Date.now() - navStart;

    await page.evaluate(() => {
      window.__evalMetrics.phase = 'interaction';
    });

    const getStats = () =>
      page.evaluate(() => {
        const domNodes = document.querySelectorAll('*').length;
        const wasmBytes = (window.__evalMetrics.wasmMemories || []).reduce(
          (acc, m) => acc + (m?.buffer?.byteLength || 0),
          0
        );
        return { domNodes, wasmMB: +(wasmBytes / (1024 * 1024)).toFixed(2) };
      });

    const initStats = await getStats();

    const auditTouchTargets = (screenName) =>
      page.evaluate((name) => {
        const vw = window.innerWidth;
        const vh = window.innerHeight;
        const selector =
          'button, a, input, textarea, select, [role="button"], [role="tab"], [role="switch"], [tabindex]:not([tabindex="-1"])';
        const els = Array.from(document.querySelectorAll(selector));
        const failing = [];
        let totalVisible = 0;
        for (const el of els) {
          const style = window.getComputedStyle(el);
          if (
            style.display === 'none' ||
            style.visibility === 'hidden' ||
            parseFloat(style.opacity) === 0
          ) {
            continue;
          }
          // Inline markdown prose links (wrapped line boxes inside paragraphs) are not 44px buttons.
          if (
            el.tagName.toLowerCase() === 'a' &&
            el.classList.contains('nsh-link') &&
            style.display === 'inline'
          ) {
            continue;
          }
          const rect = el.getBoundingClientRect();
          if (rect.width === 0 || rect.height === 0) continue;
          if (rect.bottom < 0 || rect.top > vh || rect.right < 0 || rect.left > vw) continue;
          totalVisible++;
          if (rect.width < 43.5 || rect.height < 43.5) {
            failing.push({
              tag: el.tagName.toLowerCase(),
              role: el.getAttribute('role') || '',
              ariaLabel: el.getAttribute('aria-label') || '',
              text: (el.innerText || el.value || '').trim().slice(0, 40),
              className: (el.className || '').toString().slice(0, 60),
              w: +rect.width.toFixed(1),
              h: +rect.height.toFixed(1),
              x: +rect.left.toFixed(1),
              y: +rect.top.toFixed(1),
            });
          }
        }
        return { screen: name, totalVisible, failingCount: failing.length, failing };
      }, screenName);

    const auditHorizontalOverflow = (screenName) =>
      page.evaluate((name) => {
        const vw = window.innerWidth;
        const vh = window.innerHeight;
        const docScrollWidth = document.documentElement ? document.documentElement.scrollWidth : 0;
        const bodyScrollWidth = document.body ? document.body.scrollWidth : 0;
        const docOverflow = docScrollWidth > vw + 1 || bodyScrollWidth > vw + 1;

        const isIntentionalHorizontalScroller = (el, cs) => {
          if (cs.overflowX !== 'auto' && cs.overflowX !== 'scroll') return false;
          if (el.matches('pre, code, table')) return true;
          if (cs.overflowY === 'hidden' || cs.overflowY === 'clip') return true;
          const r = el.getBoundingClientRect();
          return el.scrollHeight <= el.clientHeight + 2 && r.height <= vh * 0.35;
        };

        const hasHorizontalScrollAncestor = (el) => {
          let cur = el.parentElement;
          while (cur && cur !== document.documentElement) {
            const cs = window.getComputedStyle(cur);
            if (isIntentionalHorizontalScroller(cur, cs)) {
              const r = cur.getBoundingClientRect();
              if (r.right <= vw + 1) return true;
            }
            cur = cur.parentElement;
          }
          return false;
        };

        const buildSelector = (el) => {
          const parts = [];
          let cur = el;
          for (let depth = 0; cur && cur.nodeType === 1 && depth < 4; depth++) {
            let seg = cur.tagName.toLowerCase();
            if (cur.id) {
              seg += `#${cur.id}`;
            } else {
              const role = cur.getAttribute('role');
              const aria = cur.getAttribute('aria-label');
              const cls =
                typeof cur.className === 'string'
                  ? cur.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
                  : '';
              if (cls) seg += `.${cls}`;
              if (role) seg += `[role="${role}"]`;
              if (aria) seg += `[aria-label="${aria.slice(0, 24)}"]`;
            }
            parts.unshift(seg);
            cur = cur.parentElement;
          }
          return parts.join(' > ');
        };

        const offending = [];
        const els = Array.from(document.querySelectorAll('body *'));
        for (const el of els) {
          // Skip custom overlay scrollbar thumb nodes rendered outside the 390px viewport.
          if (el.closest('.nsh-track') && el.closest('.nsh-box-none')) {
            continue;
          }
          const style = window.getComputedStyle(el);
          if (
            style.display === 'none' ||
            style.visibility === 'hidden' ||
            parseFloat(style.opacity) === 0
          ) {
            continue;
          }
          const rect = el.getBoundingClientRect();
          if (rect.width === 0 || rect.height === 0) continue;
          if (rect.bottom < 0 || rect.top > vh) continue;

          const isHorizontalScroller = isIntentionalHorizontalScroller(el, style);
          const insideHorizontalScroller = hasHorizontalScrollAncestor(el);
          const isIntentionalEllipsis =
            style.textOverflow === 'ellipsis' && style.whiteSpace === 'nowrap';

          const clientOverflow =
            !(el instanceof SVGElement) &&
            !isHorizontalScroller &&
            !insideHorizontalScroller &&
            !isIntentionalEllipsis &&
            el.clientWidth > 0 &&
            el.scrollWidth > el.clientWidth + 1;

          const rightOverflow = rect.right > vw + 1 && !insideHorizontalScroller;

          if (clientOverflow || rightOverflow) {
            offending.push({
              selector: buildSelector(el),
              tag: el.tagName.toLowerCase(),
              role: el.getAttribute('role') || '',
              ariaLabel: el.getAttribute('aria-label') || '',
              reasons: [
                ...(clientOverflow ? ['scrollWidth>clientWidth'] : []),
                ...(rightOverflow ? ['rect.right>viewportWidth'] : []),
              ],
              scrollWidth: Math.round(el.scrollWidth),
              clientWidth: Math.round(el.clientWidth),
              rectLeft: +rect.left.toFixed(1),
              rectRight: +rect.right.toFixed(1),
              viewportWidth: vw,
              overflowPx: +Math.max(
                clientOverflow ? el.scrollWidth - el.clientWidth : 0,
                rightOverflow ? rect.right - vw : 0
              ).toFixed(1),
              text: (el.innerText || el.textContent || '')
                .trim()
                .replace(/\s+/g, ' ')
                .slice(0, 80),
            });
          }
        }

        offending.sort((a, b) => b.overflowPx - a.overflowPx);
        const overflowCount = offending.length + (docOverflow ? 1 : 0);

        return {
          screen: name,
          viewportWidth: vw,
          docScrollWidth,
          bodyScrollWidth,
          docOverflow,
          overflowCount,
          offendingElementCount: offending.length,
          samples: offending.slice(0, 20),
        };
      }, screenName);

    async function measureTap(label, locator) {
      const box = await locator.boundingBox();
      if (!box) return { label, error: 'Element not found or invisible' };
      const cx = box.x + box.width / 2;
      const cy = box.y + box.height / 2;
      const t0 = await page.evaluate(() => performance.now());
      await page.touchscreen.tap(cx, cy);
      const dt = await page.evaluate(
        (start) =>
          new Promise((resolve) => {
            requestAnimationFrame(() => {
              requestAnimationFrame(() => {
                resolve(+(performance.now() - start).toFixed(1));
              });
            });
          }),
        t0
      );
      return { label, ms: dt };
    }

    async function measureScrollFps(label) {
      return page.evaluate(async (lbl) => {
        const candidates = Array.from(document.querySelectorAll('*')).filter((el) => {
          const s = getComputedStyle(el);
          return (
            (s.overflowY === 'auto' || s.overflowY === 'scroll') &&
            el.scrollHeight > el.clientHeight + 20 &&
            el.getBoundingClientRect().height > 200
          );
        });
        const scroller =
          candidates.sort((a, b) => b.scrollHeight - a.scrollHeight)[0] ||
          document.scrollingElement;
        if (!scroller) return { label: lbl, error: 'no scroller' };
        const maxScroll = scroller.scrollHeight - scroller.clientHeight;
        let frames = 0;
        let dropped = 0;
        let last = performance.now();
        const start = last;
        const duration = 900;
        return new Promise((resolve) => {
          function step(now) {
            const delta = now - last;
            if (delta > 25) dropped++;
            last = now;
            frames++;
            const progress = Math.min(1, (now - start) / duration);
            scroller.scrollTop = Math.round(maxScroll * progress);
            if (now - start < duration) {
              requestAnimationFrame(step);
            } else {
              const elapsedSec = (now - start) / 1000;
              resolve({
                label: lbl,
                fps: +(frames / elapsedSec).toFixed(1),
                frames,
                droppedFramesOver25ms: dropped,
                maxScroll,
              });
            }
          }
          requestAnimationFrame(step);
        });
      }, label);
    }

    const navSnapshot = await page.evaluate(() => {
      return Array.from(document.querySelectorAll('button, [role="tab"], [role="button"]')).map(
        (el) => {
          const r = el.getBoundingClientRect();
          return {
            text: (el.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 40),
            aria: el.getAttribute('aria-label') || '',
            role: el.getAttribute('role') || '',
            x: Math.round(r.x),
            y: Math.round(r.y),
            w: Math.round(r.width),
            h: Math.round(r.height),
          };
        }
      );
    });
    fs.writeFileSync(path.join(outDir, 'nav_snapshot.json'), JSON.stringify(navSnapshot, null, 2));

    const touchAudits = [];
    const overflowAudits = [];
    const inpResults = [];

    // --- SCREEN 1: CHATS ---
    await page.screenshot({ path: path.join(outDir, '01_chats.png') });
    touchAudits.push(await auditTouchTargets('Chats'));
    overflowAudits.push(await auditHorizontalOverflow('Chats'));

    async function measureBackTap(label) {
      const box = await page.evaluate(() => {
        const els = Array.from(document.querySelectorAll('[role="button"], button, a'));
        const candidates = [];
        for (const el of els) {
          const s = getComputedStyle(el);
          if (
            s.display === 'none' ||
            s.visibility === 'hidden' ||
            parseFloat(s.opacity) === 0
          ) {
            continue;
          }
          const r = el.getBoundingClientRect();
          if (
            r.width >= 24 &&
            r.height >= 24 &&
            r.top >= 0 &&
            r.top < 48 &&
            r.left >= 0 &&
            r.left < 100
          ) {
            candidates.push({
              x: r.left,
              y: r.top,
              width: r.width,
              height: r.height,
              text: (el.innerText || '').trim(),
            });
          }
        }
        candidates.sort((a, b) => a.y - b.y || a.x - b.x);
        return candidates[0] || null;
      });
      if (!box) return { label, error: 'Top-left back button not found' };
      const cx = box.x + box.width / 2;
      const cy = box.y + box.height / 2;
      const t0 = await page.evaluate(() => performance.now());
      await page.touchscreen.tap(cx, cy);
      const dt = await page.evaluate(
        (start) =>
          new Promise((resolve) => {
            requestAnimationFrame(() => {
              requestAnimationFrame(() => {
                resolve(+(performance.now() - start).toFixed(1));
              });
            });
          }),
        t0
      );
      return { label, ms: dt, targetText: box.text };
    }

    const tabLocator = (name) => page.locator(`[role="button"][aria-label="${name}"]:visible`).first();

    // --- TAB SWITCH: Chats -> Board ---
    inpResults.push(await measureTap('Chats -> Board', tabLocator('Board')));
    await page.waitForTimeout(350);

    // --- SCREEN 4: BOARD ---
    await page.screenshot({ path: path.join(outDir, '04_board.png') });
    touchAudits.push(await auditTouchTargets('Board'));
    overflowAudits.push(await auditHorizontalOverflow('Board'));

    const boardScrollFps = await measureScrollFps('Board');
    const boardScrollBeforeSwitch = await page.evaluate(() => {
      const c = Array.from(document.querySelectorAll('*')).find((el) => {
        const s = getComputedStyle(el);
        return (s.overflowY === 'auto' || s.overflowY === 'scroll') && el.scrollTop > 0;
      });
      return c ? c.scrollTop : 0;
    });

    const visibleCard = page.getByText('Cache schedule list across rapid tab navigation').first();
    inpResults.push(await measureTap('Open Card Detail', visibleCard));
    await page.waitForTimeout(450);

    // --- SCREEN 5: CARD DETAIL ---
    await page.screenshot({ path: path.join(outDir, '05_card_detail.png') });
    touchAudits.push(await auditTouchTargets('Card Detail'));
    overflowAudits.push(await auditHorizontalOverflow('Card Detail'));

    inpResults.push(await measureBackTap('Back from Card Detail'));
    await page.waitForTimeout(350);

    // --- TAB SWITCH: Board -> Settings ---
    inpResults.push(await measureTap('Board -> Settings', tabLocator('Settings')));
    await page.waitForTimeout(350);

    // --- SCREEN 7: SETTINGS ---
    await page.screenshot({ path: path.join(outDir, '07_settings.png') });
    touchAudits.push(await auditTouchTargets('Settings'));
    overflowAudits.push(await auditHorizontalOverflow('Settings'));

    // --- SCREEN 6: SCHEDULES ---
    const schedRow = page.getByText('Schedules').first();
    if (await schedRow.isVisible().catch(() => false)) {
      inpResults.push(await measureTap('Settings -> Schedules', schedRow));
      await page.waitForTimeout(400);
      await page.screenshot({ path: path.join(outDir, '06_schedules.png') });
      touchAudits.push(await auditTouchTargets('Schedules'));
      overflowAudits.push(await auditHorizontalOverflow('Schedules'));
      inpResults.push(await measureBackTap('Back from Schedules'));
      await page.waitForTimeout(350);
    }

    // Verify retained scroll on Board
    await measureTap('Settings -> Board (scroll check)', tabLocator('Board'));
    await page.waitForTimeout(250);
    const boardScrollAfterReturn = await page.evaluate(() => {
      const c = Array.from(document.querySelectorAll('*')).find((el) => {
        const s = getComputedStyle(el);
        return (s.overflowY === 'auto' || s.overflowY === 'scroll') && el.scrollTop > 0;
      });
      return c ? c.scrollTop : 0;
    });
    await measureTap('Board -> Settings (return)', tabLocator('Settings'));
    await page.waitForTimeout(250);

    // --- TAB SWITCH: Settings -> Chats ---
    inpResults.push(await measureTap('Settings -> Chats', tabLocator('Chats')));
    await page.waitForTimeout(350);

    // --- OPEN CHAT THREAD ---
    const chatRow = page.getByText('Bot', { exact: true }).first();
    inpResults.push(await measureTap('Open Chat thread', chatRow));
    await page.waitForTimeout(450);

    // --- SCREEN 2: CHAT THREAD ---
    await page.screenshot({ path: path.join(outDir, '02_chat_thread.png') });
    touchAudits.push(await auditTouchTargets('Chat Thread'));
    overflowAudits.push(await auditHorizontalOverflow('Chat Thread'));

    const chatScrollFps = await measureScrollFps('Chat Thread');

    inpResults.push(await measureBackTap('Back to Chats'));
    await page.waitForTimeout(350);

    // --- OPEN NEW CONVERSATION (ZERO-FORM) & THREAD SETTINGS SHEET ---
    const convRow = page.getByText('Design Critic Review').first();
    inpResults.push(await measureTap('Open General conversation', convRow));
    await page.waitForTimeout(400);
    await page.screenshot({ path: path.join(outDir, '03_conversation_thread.png') });
    touchAudits.push(await auditTouchTargets('Conversation Thread'));
    overflowAudits.push(await auditHorizontalOverflow('Conversation Thread'));

    const settingsBtn = page
      .locator('[aria-label*="Settings" i], [aria-label*="Thread" i], [role="button"]:has-text("Settings")')
      .first();
    let sheetClosedByEscape = true;
    let sheetClosedByBackdrop = true;
    if (await settingsBtn.isVisible().catch(() => false)) {
      inpResults.push(await measureTap('Open Thread Settings sheet', settingsBtn));
      await page.waitForTimeout(450);
      await page.screenshot({ path: path.join(outDir, '03b_thread_settings_sheet.png') });
      touchAudits.push(await auditTouchTargets('Thread Settings Sheet'));
      overflowAudits.push(await auditHorizontalOverflow('Thread Settings Sheet'));
      await page.keyboard.press('Escape');
      await page.waitForTimeout(350);
    }
    inpResults.push(await measureBackTap('Back to Chats (from conv)'));
    await page.waitForTimeout(350);

    // =========================================================================
    // 4. 10x RAPID-NAVIGATION STRESS TEST
    // =========================================================================
    for (let i = 0; i < 10; i++) {
      const row = page.getByText('Bot', { exact: true }).first();
      if (await row.isVisible().catch(() => false)) {
        const b = await row.boundingBox();
        if (b) await page.touchscreen.tap(b.x + b.width / 2, b.y + b.height / 2);
      }
      await page.waitForTimeout(60);
      await measureBackTap('stress-back');
      await page.waitForTimeout(50);
      for (const t of ['Board', 'Settings', 'Chats']) {
        const loc = tabLocator(t);
        if (await loc.isVisible().catch(() => false)) {
          const b = await loc.boundingBox();
          if (b) await page.touchscreen.tap(b.x + b.width / 2, b.y + b.height / 2);
        }
        await page.waitForTimeout(40);
      }
      if (await convRow.isVisible().catch(() => false)) {
        const b = await convRow.boundingBox();
        if (b) await page.touchscreen.tap(b.x + b.width / 2, b.y + b.height / 2);
        await page.waitForTimeout(60);
        await measureBackTap('stress-conv-back');
      }
    }
    await page.waitForTimeout(300);
    const postStressStats = await getStats();

    const longTasks = await page.evaluate(() => ({
      boot: window.__evalMetrics.longTasksBoot,
      interaction: window.__evalMetrics.longTasksInteraction,
      eventTimings: window.__evalMetrics.eventTimings,
    }));

    const browserInpMaxMs = longTasks.eventTimings.reduce((m, e) => Math.max(m, e.duration), 0);
    const totalTouchTargetFailures = touchAudits.reduce((sum, a) => sum + a.failingCount, 0);
    const totalHorizontalOverflows = overflowAudits.reduce((sum, a) => sum + a.overflowCount, 0);
    const interactionCountOver100ms = longTasks.interaction.filter((t) => t.duration > 100).length;
    const totalErrors = consoleErrors.length + pageErrors.length + wasmPanics.length;

    const report = {
      outDir,
      wireReport,
      coldBootMs,
      browserInpMaxMs,
      browserEventTimingsTop5: [...longTasks.eventTimings]
        .sort((a, b) => b.duration - a.duration)
        .slice(0, 5),
      inpResults,
      longTasksSummary: {
        bootCountOver50ms: longTasks.boot.filter((t) => t.duration > 50).length,
        bootCountOver100ms: longTasks.boot.filter((t) => t.duration > 100).length,
        interactionCountOver50ms: longTasks.interaction.filter((t) => t.duration > 50).length,
        interactionCountOver100ms,
        interactionMaxMs: longTasks.interaction.reduce((m, t) => Math.max(m, t.duration), 0),
        interactionTasks: longTasks.interaction,
      },
      scrollFps: {
        board: boardScrollFps,
        chatThread: chatScrollFps,
      },
      scrollRetention: {
        boardScrollBeforeSwitch,
        boardScrollAfterReturn,
        retained:
          boardScrollBeforeSwitch > 0 &&
          Math.abs(boardScrollAfterReturn - boardScrollBeforeSwitch) < 5,
      },
      memoryAndDom: {
        init: initStats,
        postStress: postStressStats,
        domNodeGrowth: postStressStats.domNodes - initStats.domNodes,
        wasmMemoryGrowthMB: +(postStressStats.wasmMB - initStats.wasmMB).toFixed(2),
      },
      errors: {
        consoleErrors,
        pageErrors,
        wasmPanics,
      },
      touchAudits,
      overflowCount: totalHorizontalOverflows,
      overflowAudits,
      hardGateSummary: {
        wireOver3_5MB: !wireReport.under3_5MB,
        brotliMissing: wireReport.contentEncoding !== 'br',
        etag304Broken: wireReport.etag304Status !== 304,
        totalTouchTargetFailures,
        totalHorizontalOverflows,
        interactionLongTasksOver100ms: interactionCountOver100ms,
        consoleOrPageOrWasmErrors: totalErrors,
        passedAllHardGates:
          wireReport.under3_5MB &&
          wireReport.contentEncoding === 'br' &&
          wireReport.etag304Status === 304 &&
          totalTouchTargetFailures === 0 &&
          totalHorizontalOverflows === 0 &&
          interactionCountOver100ms === 0 &&
          totalErrors === 0,
      },
    };

    fs.writeFileSync(path.join(outDir, 'report.json'), JSON.stringify(report, null, 2));
    console.log('=== EVALUATION REPORT ===');
    console.log(JSON.stringify(report, null, 2));
  } finally {
    if (browser) await browser.close().catch(() => {});
    await cleanup();
  }
}

main().catch((err) => {
  console.error('EVAL FAILED:', err);
  process.exit(1);
});

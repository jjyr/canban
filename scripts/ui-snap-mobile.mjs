#!/usr/bin/env node
/**
 * Deterministic Mobile WebUI (390x844) visual snapshot runner via Playwright.
 *
 * Serves the real compiled `canban_web.wasm`, `crates/web/assets/index.html`, and
 * `crates/web/assets/nsh.js` against a local deterministic HTTP + RFC 6455 WS
 * gateway backed by the exact fixture JSON exported by `ui_snap`.
 *
 * Usage:
 *   node scripts/ui-snap-mobile.mjs --fixture <path> --out <dir> [--pages mobile-diff,mobile-insights] [--theme light|dark|both]
 */

import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

const MOBILE_PAGES = ["mobile-card", "mobile-diff", "mobile-insights", "mobile-chat"];

function parseArgs(argv) {
  let fixturePath = null;
  let outDir = "/tmp/canban-ui-snap";
  let pages = [...MOBILE_PAGES];
  let theme = "both";
  let width = 390;
  let height = 844;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--fixture") {
      fixturePath = argv[++i];
    } else if (arg === "--out") {
      outDir = argv[++i];
    } else if (arg === "--page" || arg === "--pages") {
      pages = String(argv[++i] || "")
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
    } else if (arg === "--theme") {
      theme = String(argv[++i] || "both").toLowerCase();
    } else if (arg === "--width") {
      width = Number(argv[++i]);
    } else if (arg === "--height") {
      height = Number(argv[++i]);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  if (!fixturePath) {
    throw new Error("--fixture <path> is required");
  }
  for (const p of pages) {
    if (!MOBILE_PAGES.includes(p)) {
      throw new Error(`Unknown mobile page '${p}'. Valid: ${MOBILE_PAGES.join(", ")}`);
    }
  }
  const themes =
    theme === "light" ? ["light"] : theme === "dark" ? ["dark"] : theme === "both" ? ["dark", "light"] : null;
  if (!themes) {
    throw new Error(`Invalid --theme '${theme}'. Expected light, dark, or both`);
  }
  return { fixturePath, outDir, pages, themes, width, height };
}

function resolvePlaywright() {
  const require = createRequire(import.meta.url);
  const candidates = [
    process.env.PLAYWRIGHT_MODULE,
    path.join(os.homedir(), ".cache", "canban-playwright", "node_modules", "playwright-core"),
    "playwright-core",
    "playwright",
  ].filter(Boolean);
  for (const mod of candidates) {
    try {
      const pw = require(mod);
      if (pw && pw.chromium) return pw;
    } catch {}
  }
  throw new Error(
    "Playwright not found. Set PLAYWRIGHT_MODULE or install playwright-core under ~/.cache/canban-playwright."
  );
}

function resolveChromiumExecutable() {
  if (process.env.CHROMIUM_PATH && fs.existsSync(process.env.CHROMIUM_PATH)) {
    return process.env.CHROMIUM_PATH;
  }
  const cacheDir = path.join(os.homedir(), ".cache", "ms-playwright");
  if (fs.existsSync(cacheDir)) {
    const dirs = fs
      .readdirSync(cacheDir)
      .filter((d) => d.startsWith("chromium-") || d.startsWith("chromium_headless_shell-"))
      .sort()
      .reverse();
    for (const d of dirs) {
      for (const rel of [
        path.join("chrome-linux64", "chrome"),
        path.join("chrome-linux", "chrome"),
        path.join("chrome-headless-shell-linux64", "chrome-headless-shell"),
        path.join("chrome-mac", "Chromium.app", "Contents", "MacOS", "Chromium"),
      ]) {
        const full = path.join(cacheDir, d, rel);
        if (fs.existsSync(full)) return full;
      }
    }
  }
  return undefined;
}

function resolveWasmPath() {
  const candidates = [
    process.env.CANBAN_WEB_WASM,
    process.env.CARGO_TARGET_DIR
      ? path.join(process.env.CARGO_TARGET_DIR, "wasm32-unknown-unknown", "wasm-release", "canban_web.wasm")
      : null,
    path.join(REPO_ROOT, "target", "wasm32-unknown-unknown", "wasm-release", "canban_web.wasm"),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(
    `canban_web.wasm not found. Run 'mise run build-web-wasm' first or set CANBAN_WEB_WASM.\nChecked:\n${candidates.join("\n")}`
  );
}

function createFixtureGateway({ indexHtml, nshJs, wasmBytes, fixture }) {
  let activeTheme = "canban";
  const wsClients = new Set();

  function buildActivityBuckets(boundaries) {
    if (!Array.isArray(boundaries) || boundaries.length < 2) {
      return fixture.insights_activity_buckets;
    }
    const baseBuckets = fixture.insights_activity_buckets?.buckets || [];
    const out = [];
    for (let i = 0; i < boundaries.length - 1; i += 1) {
      const tmpl = baseBuckets[i % Math.max(1, baseBuckets.length)] || {
        dwell: { card: 600000, terminal: 300000, other: 120000 },
        agent_ms: 3600000,
        by_project: {},
        by_agent: [],
      };
      out.push({
        ...tmpl,
        start_ms: boundaries[i],
        end_ms: boundaries[i + 1],
      });
    }
    return { buckets: out };
  }

  function buildTokenUsage(boundaries) {
    if (!Array.isArray(boundaries) || boundaries.length < 2) {
      return fixture.insights_token_usage;
    }
    const base = fixture.insights_token_usage;
    const baseBuckets = base?.buckets || [];
    const buckets = [];
    for (let i = 0; i < boundaries.length - 1; i += 1) {
      const tmpl = baseBuckets[i % Math.max(1, baseBuckets.length)] || {
        uncached_input_tokens: 24000,
        cached_read_tokens: 185000,
        cached_write_tokens: 18000,
        output_tokens: 14000,
        thought_tokens: 6000,
        turns: 6,
      };
      buckets.push({
        ...tmpl,
        start_ms: boundaries[i],
        end_ms: boundaries[i + 1],
      });
    }
    return {
      ...base,
      buckets,
    };
  }

  function buildActivitySegments(fromMs, toMs) {
    const base = fixture.insights_activity?.segments || [];
    if (!Number.isFinite(fromMs) || !Number.isFinite(toMs) || toMs <= fromMs || base.length === 0) {
      return { segments: base };
    }
    const span = toMs - fromMs;
    const step = Math.max(60000, Math.floor(span / Math.max(2, base.length)));
    const segments = base.map((seg, idx) => {
      const dur = Math.max(60000, (seg.end_ms || 0) - (seg.start_ms || 0));
      const start = fromMs + idx * step;
      return {
        ...seg,
        start_ms: start,
        end_ms: Math.min(toMs, start + dur),
      };
    });
    return { segments };
  }

  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    if (url.pathname === "/" || url.pathname === "/index.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(indexHtml);
      return;
    }
    if (url.pathname.endsWith("/nsh.js")) {
      res.writeHead(200, { "content-type": "application/javascript; charset=utf-8" });
      res.end(nshJs);
      return;
    }
    if (url.pathname.endsWith("/canban_web.wasm")) {
      res.writeHead(200, { "content-type": "application/wasm" });
      res.end(wasmBytes);
      return;
    }
    if (url.pathname === "/manifest.webmanifest" || url.pathname === "/manifest.json") {
      res.writeHead(200, { "content-type": "application/manifest+json" });
      res.end("{}");
      return;
    }
    if (url.pathname === "/sw.js") {
      res.writeHead(200, { "content-type": "application/javascript; charset=utf-8" });
      res.end("self.addEventListener('fetch', () => {});");
      return;
    }
    if (url.pathname === "/api/auth/session") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          authenticated: true,
          session_id: "ui-snap-session-1",
          device_label: "UI Snap Mobile",
          host_name: "local",
        })
      );
      return;
    }
    if (url.pathname === "/api/rpc" && req.method === "POST") {
      let body = "";
      req.on("data", (c) => (body += c));
      req.on("end", () => {
        const parsed = JSON.parse(body || "{}");
        const method = parsed.method || "";
        const params = parsed.params || {};

        let result = { ok: true };
        if (method === "app.state") {
          result = fixture.snapshot;
        } else if (method === "git.refs") {
          result = fixture.git_refs;
        } else if (method === "git.compare") {
          result = fixture.git_compare;
        } else if (method === "git.log") {
          result = { commits: fixture.git_compare?.commits || [] };
        } else if (method === "workflow.sources") {
          result = fixture.workflow_sources;
        } else if (method === "chat.messages.list") {
          const tid = params.thread_id || fixture.thread_bot_id;
          result = { messages: fixture.chat_messages?.[tid] || [], has_more: false };
        } else if (method === "acp.runtimes.list") {
          result = fixture.acp_runtimes;
        } else if (method === "acp.commands.list" || method === "bot.commands.list") {
          result = { commands: [] };
        } else if (method === "usage.status") {
          result = { busy: false, readings: [] };
        } else if (method === "utility.get") {
          result = { preferences: { theme: activeTheme } };
        } else if (method === "web.push.vapid_public_key") {
          result = { public_key: "" };
        } else if (method === "timeline.list") {
          result = {
            events: fixture.insights_events?.events || [],
            has_more_before: false,
            highwater: 3,
          };
        } else if (method === "insights.events") {
          result = fixture.insights_events;
        } else if (method === "insights.activity") {
          result = buildActivitySegments(params.from_ms, params.to_ms);
        } else if (method === "insights.activity_buckets") {
          result = buildActivityBuckets(params.boundaries);
        } else if (method === "insights.token_usage") {
          result = buildTokenUsage(params.boundaries);
        } else if (method === "insights.task_effort") {
          result = fixture.insights_task_effort;
        }

        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true, result }));
      });
      return;
    }
    res.writeHead(404);
    res.end("not found");
  });

  server.on("upgrade", (req, socket) => {
    const key = req.headers["sec-websocket-key"];
    if (!key) {
      socket.destroy();
      return;
    }
    const accept = crypto
      .createHash("sha1")
      .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
      .digest("base64");
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\n" +
        "Upgrade: websocket\r\n" +
        "Connection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
    );
    wsClients.add(socket);
    socket.on("close", () => wsClients.delete(socket));
    socket.on("error", () => wsClients.delete(socket));
  });

  return {
    server,
    setTheme(themeId) {
      activeTheme = themeId;
    },
    closeSockets() {
      for (const sock of wsClients) {
        try {
          sock.destroy();
        } catch {}
      }
      wsClients.clear();
    },
  };
}

async function main() {
  const cfg = parseArgs(process.argv.slice(2));
  const fixture = JSON.parse(fs.readFileSync(cfg.fixturePath, "utf8"));
  const { chromium } = resolvePlaywright();
  const executablePath = resolveChromiumExecutable();
  const wasmPath = resolveWasmPath();

  const indexHtml = fs
    .readFileSync(path.join(REPO_ROOT, "crates/web/assets/index.html"), "utf8")
    .replaceAll("{{ASSET_BASE}}", "/assets/snap");
  const nshJs = fs.readFileSync(path.join(REPO_ROOT, "crates/web/assets/nsh.js"));
  const wasmBytes = fs.readFileSync(wasmPath);

  fs.mkdirSync(cfg.outDir, { recursive: true });

  const gw = createFixtureGateway({ indexHtml, nshJs, wasmBytes, fixture });
  await new Promise((resolve) => gw.server.listen(0, "127.0.0.1", resolve));
  const port = gw.server.address().port;
  const baseUrl = `http://127.0.0.1:${port}/`;

  const browser = await chromium.launch({
    headless: true,
    ...(executablePath ? { executablePath } : {}),
  });

  const images = [];
  const pageErrors = [];

  try {
    for (const themeLabel of cfg.themes) {
      const themeId = themeLabel === "light" ? "paper" : "canban";
      gw.setTheme(themeId);

      const ctx = await browser.newContext({
        viewport: { width: cfg.width, height: cfg.height },
        deviceScaleFactor: 2,
        hasTouch: true,
        isMobile: true,
        colorScheme: themeLabel === "light" ? "light" : "dark",
      });

      // Freeze Date.now() to the deterministic fixture timestamp inside the page.
      await ctx.addInitScript(
        ({ fixedNow, themeIdValue }) => {
          const OrigDate = Date;
          class FixedDate extends OrigDate {
            constructor(...args) {
              if (args.length === 0) {
                super(fixedNow);
              } else {
                super(...args);
              }
            }
            static now() {
              return fixedNow;
            }
          }
          window.Date = FixedDate;
          try {
            localStorage.setItem(
              "canban_web_prefs_v1",
              JSON.stringify({ theme: themeIdValue })
            );
            localStorage.setItem(
              "canban_web_theme_bg_v1",
              themeIdValue === "paper" ? "#f7f8fa" : "#131720"
            );
          } catch {}
        },
        { fixedNow: fixture.fixed_now_ms, themeIdValue: themeId }
      );

      for (const pageName of cfg.pages) {
        const page = await ctx.newPage();
        page.on("pageerror", (err) => pageErrors.push(`${pageName}/${themeLabel}: ${err.message}`));

        const cardId = encodeURIComponent(fixture.card_proof_id);
        const threadId = encodeURIComponent(fixture.thread_card_id || "thread:card:" + fixture.card_proof_id);
        const hash =
          pageName === "mobile-card"
            ? `#card/${cardId}`
            : pageName === "mobile-diff"
              ? `#card/${cardId}/diff`
              : pageName === "mobile-chat"
                ? `#chat/${threadId}`
                : "#settings/insights";
        await page.goto(`${baseUrl}${hash}`, { waitUntil: "domcontentloaded" });

        if (pageName === "mobile-card") {
          await page.waitForFunction(
            () =>
              document.body.innerText.includes("Delivered") ||
              document.body.innerText.includes("Deterministic review proof"),
            { timeout: 20000 }
          );
          await page.waitForTimeout(300);
          await page.evaluate(() => {
            for (const el of document.querySelectorAll("*")) {
              if (el.scrollTop > 0) el.scrollTop = 0;
            }
          });
        } else if (pageName === "mobile-diff") {
          await page.waitForFunction(
            () =>
              document.body.innerText.includes("outbox.rs") ||
              document.body.innerText.includes("proof_strip.rs"),
            { timeout: 20000 }
          );
        } else if (pageName === "mobile-chat") {
          await page.waitForFunction(
            () =>
              document.body.innerText.includes("Delivery Pipeline") ||
              document.body.innerText.includes("Run DST + Lint"),
            { timeout: 20000 }
          );
        } else {
          await page.waitForFunction(
            () =>
              document.body.innerText.includes("Insights") &&
              (document.body.innerText.includes("Overview") ||
                document.body.innerText.includes("Leverage")),
            { timeout: 20000 }
          );
        }
        await page.waitForTimeout(450);

        const outPath = path.join(cfg.outDir, `${pageName}-${themeLabel}.png`);
        await page.screenshot({ path: outPath, fullPage: false });
        const stat = fs.statSync(outPath);
        images.push({
          page: pageName,
          theme: themeLabel,
          path: outPath,
          bytes: stat.size,
        });
        await page.close();
      }

      await ctx.close();
    }
  } finally {
    await browser.close();
    gw.closeSockets();
    await new Promise((resolve) => gw.server.close(resolve));
  }

  if (pageErrors.length > 0) {
    throw new Error(`Mobile WebUI page errors:\n${pageErrors.join("\n")}`);
  }

  console.log(JSON.stringify({ out: cfg.outDir, images }, null, 2));
}

main().catch((err) => {
  console.error(err?.stack || String(err));
  process.exit(1);
});

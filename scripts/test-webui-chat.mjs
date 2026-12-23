#!/usr/bin/env node
/**
 * Real-browser Playwright E2E regression suite for Canban Mobile WebUI chat.
 *
 * Runs the real compiled `canban_web.wasm`, `crates/web/assets/index.html`, and
 * `crates/web/assets/nsh.js` in headless Chromium against a deterministic local
 * HTTP + RFC 6455 WebSocket test gateway, locking down:
 *   1. Composer tap/click focus + mobile soft keyboard open/close/reopen
 *      (must NEVER unmount/remount `<textarea>`, blur focus, or reload page).
 *   2. Typing, sending (`chat.send`), live streaming (`chat.delta`), and
 *      receiving completed replies.
 *   3. Typing while streaming (Queue button + focus preservation during live
 *      deltas) and interrupting generation (`Stop` -> `chat.cancel` ->
 *      `interrupted` status -> immediate recovery on next message).
 *   4. Background / non-streaming reply arrival while composer is focused with
 *      an unsent draft (must render reply without wiping draft or losing focus).
 *   5. Desktop-width viewport click, typing, sending, and receiving replies.
 */

import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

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
      .filter((d) => d.startsWith("chromium-"))
      .sort()
      .reverse();
    for (const d of dirs) {
      for (const rel of [
        path.join("chrome-linux64", "chrome"),
        path.join("chrome-linux", "chrome"),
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
    path.resolve(REPO_ROOT, "..", "..", "..", "target", "wasm32-unknown-unknown", "wasm-release", "canban_web.wasm"),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(
    `canban_web.wasm not found. Run 'mise run build-web-wasm' first or set CANBAN_WEB_WASM.\nChecked:\n${candidates.join("\n")}`
  );
}

// Minimal RFC 6455 WebSocket server frame encoder (server -> client, unmasked text frame).
function encodeWsTextFrame(text) {
  const payload = Buffer.from(text, "utf8");
  const len = payload.length;
  let header;
  if (len < 126) {
    header = Buffer.alloc(2);
    header[0] = 0x81;
    header[1] = len;
  } else if (len < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

function createTestGateway({ indexHtml, nshJs, wasmBytes }) {
  const THREAD_ID = "thread:bot:main";
  const BOT_ID = "main";
  const nowBase = Date.now();
  let seqCounter = 0;
  let wsSeq = 0;
  const messages = [];
  const rpcLog = [];
  const wsClients = new Set();

  function buildSnapshot() {
    const now = Date.now();
    return {
      projects: [
        {
          id: "global",
          name: "General",
          path: "/tmp/canban-webui-test",
          directory: "/tmp/canban-webui-test",
          scope: "global",
          created_at: nowBase,
          updated_at: now,
        },
      ],
      cards: [],
      bots: [
        {
          id: BOT_ID,
          slug: "mentat",
          name: "Mentat",
          enabled: true,
          is_main: true,
          created_at: nowBase,
          updated_at: now,
        },
      ],
      chat_threads: [
        {
          id: THREAD_ID,
          title: "Mentat",
          owner: { kind: "bot", bot_id: BOT_ID },
          project_id: "global",
          unread_count: 0,
          last_message_at: now,
          created_at: nowBase,
          updated_at: now,
        },
      ],
      acp_sessions: [],
      pending_actions: [],
      terminals: [],
      workflow_runs: [],
      host_summaries: {
        local: {
          id: "local",
          name: "Local",
          is_local: true,
          connection: "connected",
        },
      },
    };
  }

  const acpRuntimes = {
    runtimes: [
      {
        id: "claude",
        name: "Claude Code",
        installed: true,
        supports_image: true,
        models: [{ id: "claude-sonnet-4", name: "Claude Sonnet 4" }],
        default_model: "claude-sonnet-4",
      },
    ],
  };

  function broadcastWs(frame) {
    const raw = encodeWsTextFrame(JSON.stringify(frame));
    for (const sock of wsClients) {
      if (!sock.destroyed && sock.writable) {
        sock.write(raw);
      }
    }
  }

  function pushChatMessage(msg, { emitStateChanged = false } = {}) {
    const idx = messages.findIndex((m) => m.id === msg.id);
    if (idx >= 0) {
      messages[idx] = msg;
    } else {
      messages.push(msg);
    }
    wsSeq += 1;
    broadcastWs({
      type: "event",
      topic: "chat.delta",
      id: String(wsSeq),
      payload: {
        thread_id: msg.thread_id,
        message: msg,
      },
    });
    if (emitStateChanged) {
      wsSeq += 1;
      broadcastWs({
        type: "event",
        topic: "chat",
        id: String(wsSeq),
        payload: {},
      });
    }
  }

  function makeMessage({
    id,
    senderKind,
    senderId,
    text,
    parts = undefined,
    status = "completed",
    clientRequestKey = undefined,
    sequence = undefined,
  }) {
    const seq = sequence ?? ++seqCounter;
    const now = Date.now();
    const msg = {
      id: id || `msg-${seq}`,
      thread_id: THREAD_ID,
      sequence: seq,
      sender_kind: senderKind,
      sender_id: senderId,
      parts: parts ?? [{ type: "text", text }],
      status,
      created_at: now,
      updated_at: now,
    };
    if (clientRequestKey) msg.client_request_key = clientRequestKey;
    return msg;
  }

  // Turn behavior hooks so each scenario can drive streaming / interrupt deterministically.
  let onChatSend = null;
  let onChatCancel = null;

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
          session_id: "e2e-session-1",
          device_label: "Playwright E2E",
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
        rpcLog.push({ method, params, at: Date.now() });

        let result = { ok: true };
        if (method === "app.state") {
          result = buildSnapshot();
        } else if (method === "chat.messages.list") {
          result = { messages: [...messages], has_more: false };
        } else if (method === "acp.runtimes.list") {
          result = acpRuntimes;
        } else if (method === "usage.status") {
          result = { busy: false, readings: [] };
        } else if (method === "utility.get") {
          result = { preferences: {} };
        } else if (method === "acp.commands.list" || method === "bot.commands.list") {
          result = { commands: [] };
        } else if (method === "web.push.vapid_public_key") {
          result = { public_key: "" };
        } else if (method === "chat.send") {
          const userMsg = makeMessage({
            senderKind: "user",
            senderId: "human",
            text: params.text || "",
            status: "completed",
            clientRequestKey: params.client_request_key,
          });
          pushChatMessage(userMsg);
          result = { ok: true, message: userMsg };
          if (onChatSend) onChatSend(params, userMsg);
        } else if (method === "chat.cancel") {
          result = { ok: true };
          if (onChatCancel) onChatCancel(params);
        } else if (method === "workspace.file.read") {
          const reqPath = String(params.path || "");
          if (reqPath.endsWith("src/lib.rs")) {
            result = {
              path: "/tmp/canban-webui-test/src/lib.rs",
              text: "pub fn init() {}\npub fn canban_preview_marker() -> &'static str { \"ok\" }\n",
              revision: "rev-lib-1",
            };
          } else if (reqPath.endsWith("src/preview_diff.rs")) {
            result = {
              path: "/tmp/canban-webui-test/src/preview_diff.rs",
              text: "pub const DIFF_PREVIEW_OK: bool = true;\n",
              revision: "rev-diff-1",
            };
          } else {
            res.writeHead(200, { "content-type": "application/json" });
            res.end(
              JSON.stringify({
                ok: false,
                error: { message: `Cannot open ${reqPath}` },
              })
            );
            return;
          }
        } else if (method === "workspace.file.read_chunk") {
          const reqPath = String(params.path || "");
          // Valid 1x1 red PNG
          const samplePngB64 =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
          const rawLen = Buffer.from(samplePngB64, "base64").length;
          if (reqPath.endsWith("diagram.png")) {
            result = {
              path: "/tmp/canban-webui-test/diagram.png",
              offset: 0,
              next_offset: rawLen,
              total_size: rawLen,
              version: "v-diagram-1",
              data_base64: samplePngB64,
              eof: true,
            };
          } else {
            res.writeHead(200, { "content-type": "application/json" });
            res.end(
              JSON.stringify({
                ok: false,
                error: { message: `Cannot open ${reqPath}` },
              })
            );
            return;
          }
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
    THREAD_ID,
    BOT_ID,
    messages,
    rpcLog,
    makeMessage,
    pushChatMessage,
    setHandlers({ send, cancel }) {
      onChatSend = send || null;
      onChatCancel = cancel || null;
    },
    clearMessages() {
      messages.length = 0;
      seqCounter = 0;
    },
  };
}

async function openBotChat(page, baseUrl) {
  await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
  await page.waitForFunction(
    () => location.hash === "#chats" && document.body.innerText.includes("Bot"),
    { timeout: 20000 }
  );
  await page.waitForTimeout(200);

  const clicked = await page.evaluate(() => {
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const t = walker.currentNode.textContent?.trim();
      if (t === "Bot" || t === "Mentat") {
        walker.currentNode.parentElement.click();
        return t;
      }
    }
    return null;
  });
  assert.ok(clicked, "Expected to find and click Bot row in #chats");

  await page.waitForFunction(
    () =>
      location.hash.includes("thread%3Abot%3Amain") &&
      document.querySelector("textarea") !== null,
    { timeout: 15000 }
  );
  await page.waitForTimeout(250);
}

async function clickAriaButton(page, label) {
  const btn = page.locator(`[aria-label="${label}"]`).first();
  await btn.waitFor({ state: "visible", timeout: 10000 });
  await btn.click({ timeout: 5000 });
}

async function main() {
  const { chromium } = resolvePlaywright();
  const executablePath = resolveChromiumExecutable();
  const wasmPath = resolveWasmPath();

  const indexHtml = fs
    .readFileSync(path.join(REPO_ROOT, "crates/web/assets/index.html"), "utf8")
    .replaceAll("{{ASSET_BASE}}", "/assets/e2e");
  const nshJs = fs.readFileSync(path.join(REPO_ROOT, "crates/web/assets/nsh.js"));
  const wasmBytes = fs.readFileSync(wasmPath);

  const gw = createTestGateway({ indexHtml, nshJs, wasmBytes });
  await new Promise((resolve) => gw.server.listen(0, "127.0.0.1", resolve));
  const port = gw.server.address().port;
  const baseUrl = `http://127.0.0.1:${port}/`;

  const browser = await chromium.launch({
    headless: true,
    ...(executablePath ? { executablePath } : {}),
  });

  const pageErrors = [];
  let passed = 0;
  function step(name) {
    passed += 1;
    console.log(`  [PASS ${passed}] ${name}`);
  }

  try {
    // =========================================================================
    // MOBILE VIEWPORT SUITE (390x844, touch + soft keyboard simulation)
    // =========================================================================
    console.log("Running Mobile WebUI Chat E2E Suite (390x844)...");
    const mobileCtx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      hasTouch: true,
      isMobile: true,
    });
    const page = await mobileCtx.newPage();
    page.on("pageerror", (err) => pageErrors.push(`mobile pageerror: ${err.message}`));

    let mainFrameNavs = 0;
    page.on("framenavigated", (frame) => {
      if (frame === page.mainFrame()) mainFrameNavs += 1;
    });

    await openBotChat(page, baseUrl);
    step("Booted WebUI WASM, authenticated, and opened Bot chat thread");

    // Track textarea DOM identity & removals across the entire mobile session.
    await page.evaluate(() => {
      window.__taRef = document.querySelector("textarea");
      window.__taRemovals = 0;
      const mo = new MutationObserver((muts) => {
        for (const m of muts) {
          for (const n of m.removedNodes) {
            if (n === window.__taRef || (n.contains && window.__taRef && n.contains(window.__taRef))) {
              window.__taRemovals += 1;
            }
          }
        }
      });
      mo.observe(document.getElementById("app"), { childList: true, subtree: true });
    });

    const navsBeforeTap = mainFrameNavs;

    // -------------------------------------------------------------------------
    // Test 1: Tap composer + soft keyboard open/close/reopen must NOT lose focus
    //         or unmount/reload the textarea.
    // -------------------------------------------------------------------------
    const ta = page.locator("textarea").first();
    await ta.tap({ timeout: 5000 });
    await page.waitForTimeout(150);

    let state = await page.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      connected: window.__taRef?.isConnected === true,
      focused: document.activeElement === window.__taRef,
      removals: window.__taRemovals,
      hash: location.hash,
    }));
    assert.equal(state.sameNode, true, "Textarea node changed on tap");
    assert.equal(state.connected, true, "Textarea disconnected on tap");
    assert.equal(state.focused, true, "Textarea did not receive focus on tap");
    assert.equal(state.removals, 0, "Textarea was removed on tap");

    // Simulate mobile keyboard opening: hostEvent + visualViewport shrink
    await page.evaluate(() => {
      window.player.hostEvent("canban:viewport:keyboard", { open: true, height: 300 });
    });
    await page.setViewportSize({ width: 390, height: 544 });
    await page.waitForTimeout(300);

    state = await page.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      connected: window.__taRef?.isConnected === true,
      focused: document.activeElement === window.__taRef,
      removals: window.__taRemovals,
      hash: location.hash,
    }));
    assert.equal(state.sameNode, true, "Textarea DOM node was remounted when soft keyboard opened");
    assert.equal(state.connected, true, "Textarea was disconnected when soft keyboard opened");
    assert.equal(state.focused, true, "Textarea LOST FOCUS when soft keyboard opened");
    assert.equal(state.removals, 0, "Textarea was removed from DOM when soft keyboard opened");
    assert.equal(mainFrameNavs, navsBeforeTap, "Unexpected page navigation/reload on keyboard open");

    // Simulate keyboard closing and reopening
    await page.evaluate(() => {
      window.player.hostEvent("canban:viewport:keyboard", { open: false, height: 0 });
    });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.waitForTimeout(200);
    await ta.tap({ timeout: 5000 });
    await page.evaluate(() => {
      window.player.hostEvent("canban:viewport:keyboard", { open: true, height: 300 });
    });
    await page.setViewportSize({ width: 390, height: 544 });
    await page.waitForTimeout(250);

    state = await page.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      connected: window.__taRef?.isConnected === true,
      focused: document.activeElement === window.__taRef,
      removals: window.__taRemovals,
    }));
    assert.equal(state.sameNode, true, "Textarea remounted on keyboard close/reopen cycle");
    assert.equal(state.focused, true, "Textarea lost focus on keyboard reopen");
    assert.equal(state.removals, 0, "Textarea removed during keyboard toggle");
    step("Composer kept exact DOM node and focus across tap + keyboard open/close/reopen");

    // -------------------------------------------------------------------------
    // Test 3: Streaming + typing while streaming + Queue submit + auto-drain
    // -------------------------------------------------------------------------
    let activeStreamId = null;
    let activeStreamSeq = null;
    let cancelledCount = 0;

    gw.setHandlers({
      send(params) {
        if (params.text === "Hello from WebUI E2E") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Streaming part 1...",
            status: "streaming",
          });
          setTimeout(() => {
            gw.pushChatMessage(reply);
          }, 50);
          setTimeout(() => {
            gw.pushChatMessage({
              ...reply,
              parts: [{ type: "text", text: "Streaming part 1... and completed reply!" }],
              status: "completed",
              updated_at: Date.now(),
            });
          }, 300);
        } else if (params.text === "Streaming turn for queue") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Queue turn streaming...",
            status: "streaming",
          });
          setTimeout(() => {
            gw.pushChatMessage(reply);
          }, 50);
          setTimeout(() => {
            gw.pushChatMessage({
              ...reply,
              parts: [{ type: "text", text: "Queue turn finished!" }],
              status: "completed",
              updated_at: Date.now(),
            });
          }, 550);
        } else if (params.text === "Queued follow-up message") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Queued follow-up answered!",
            status: "completed",
          });
          setTimeout(() => {
            gw.pushChatMessage(reply);
          }, 80);
        } else if (params.text === "Long task to interrupt") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Working on long task chunk 1...",
            status: "streaming",
          });
          activeStreamId = reply.id;
          activeStreamSeq = reply.sequence;
          setTimeout(() => {
            gw.pushChatMessage(reply);
          }, 50);
          setTimeout(() => {
            if (activeStreamId === reply.id) {
              gw.pushChatMessage({
                ...reply,
                parts: [{ type: "text", text: "Working on long task chunk 1... chunk 2..." }],
                status: "streaming",
                updated_at: Date.now(),
              });
            }
          }, 250);
        } else if (params.text === "After interrupt message") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Recovered cleanly after interrupt",
            status: "completed",
          });
          setTimeout(() => {
            gw.pushChatMessage(reply);
          }, 80);
        }
      },
      cancel() {
        cancelledCount += 1;
        if (activeStreamId) {
          const id = activeStreamId;
          const seq = activeStreamSeq;
          activeStreamId = null;
          setTimeout(() => {
            gw.pushChatMessage({
              id,
              thread_id: gw.THREAD_ID,
              sequence: seq,
              sender_kind: "bot",
              sender_id: gw.BOT_ID,
              parts: [{ type: "text", text: "Working on long task chunk 1... [stopped]" }],
              status: "interrupted",
              created_at: Date.now(),
              updated_at: Date.now(),
            });
          }, 60);
        }
      },
    });

    await page.keyboard.type("Hello from WebUI E2E");
    await page.waitForTimeout(100);
    assert.equal(
      await page.evaluate(() => document.querySelector("textarea")?.value),
      "Hello from WebUI E2E",
      "Typed text did not appear in composer textarea"
    );

    await clickAriaButton(page, "Send");

    // Wait for streaming text and then completed reply
    await page.waitForFunction(
      () => document.body.innerText.includes("Streaming part 1... and completed reply!"),
      { timeout: 10000 }
    );
    assert.equal(
      await page.evaluate(() => document.querySelector("textarea")?.value),
      "",
      "Composer draft did not clear after sending"
    );
    assert.ok(
      gw.rpcLog.some((r) => r.method === "chat.send" && r.params.text === "Hello from WebUI E2E"),
      "Expected chat.send RPC with exact text"
    );
    step("Typed, sent message, streamed delta, and rendered completed bot reply");

    // Queue follow-up while streaming and verify auto-drain once stream finishes
    await ta.tap({ timeout: 5000 });
    await page.keyboard.type("Streaming turn for queue");
    await clickAriaButton(page, "Send");
    await page.locator('[aria-label="Stop"]').first().waitFor({ state: "visible", timeout: 10000 });
    await ta.tap({ timeout: 5000 });
    await page.keyboard.type("Queued follow-up message");
    await clickAriaButton(page, "Queue");
    await page.waitForFunction(
      () =>
        document.body.innerText.includes("Queue turn finished!") &&
        document.body.innerText.includes("Queued follow-up answered!"),
      { timeout: 10000 }
    );
    assert.ok(
      gw.rpcLog.some((r) => r.method === "chat.send" && r.params.text === "Queued follow-up message"),
      "Expected queued follow-up message to auto-drain via chat.send"
    );
    step("Queued a follow-up while streaming and auto-drained it after completion");

    // -------------------------------------------------------------------------
    // Test 4: Streaming + typing while streaming + Stop interrupt
    // -------------------------------------------------------------------------
    await ta.tap({ timeout: 5000 });
    await page.keyboard.type("Long task to interrupt");
    await clickAriaButton(page, "Send");

    // Wait for Stop button and streaming text to appear
    await page.locator('[aria-label="Stop"]').first().waitFor({ state: "visible", timeout: 10000 });
    await page.waitForFunction(
      () => document.body.innerText.includes("Working on long task chunk 1..."),
      { timeout: 10000 }
    );

    // Focus composer and type while streaming deltas arrive
    await ta.tap({ timeout: 5000 });
    await page.keyboard.type("Draft while streaming");
    await page.waitForTimeout(350); // allow chunk 2 delta to arrive while typing

    state = await page.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      focused: document.activeElement === window.__taRef,
      value: document.querySelector("textarea")?.value,
      removals: window.__taRemovals,
      hasQueueBtn: document.querySelector('[aria-label="Queue"]') !== null,
      hasStopBtn: document.querySelector('[aria-label="Stop"]') !== null,
    }));
    assert.equal(state.sameNode, true, "Textarea remounted while streaming deltas arrived");
    assert.equal(state.focused, true, "Textarea lost focus while streaming deltas arrived");
    assert.equal(state.value, "Draft while streaming", "Draft wiped while streaming deltas arrived");
    assert.equal(state.removals, 0, "Textarea removed while streaming");
    assert.equal(state.hasQueueBtn, true, "Expected Queue button when typing during streaming");
    assert.equal(state.hasStopBtn, true, "Expected Stop button to remain visible during streaming");

    // Click Stop to interrupt generation
    await clickAriaButton(page, "Stop");
    await page.waitForFunction(
      () => document.body.innerText.includes("Working on long task chunk 1... [stopped]"),
      { timeout: 10000 }
    );
    await page.locator('[aria-label="Stop"]').first().waitFor({ state: "hidden", timeout: 10000 }).catch(() => {});
    assert.ok(cancelledCount >= 1, "Expected chat.cancel RPC to be invoked on Stop");
    assert.ok(
      gw.rpcLog.some((r) => r.method === "chat.cancel" && r.params.thread_id === gw.THREAD_ID),
      "Expected chat.cancel RPC with thread_id"
    );
    step("Preserved focus/draft during live streaming, showed Queue+Stop, and interrupted via chat.cancel");

    // -------------------------------------------------------------------------
    // Test 4: Immediate recovery after interrupt (clear draft, send new message)
    // -------------------------------------------------------------------------
    await ta.fill("After interrupt message");
    await clickAriaButton(page, "Send");
    await page.waitForFunction(
      () => document.body.innerText.includes("Recovered cleanly after interrupt"),
      { timeout: 10000 }
    );
    step("Recovered cleanly after interrupt and received new bot reply");

    // -------------------------------------------------------------------------
    // Test 5: Background non-streaming message arrival while composer focused
    // -------------------------------------------------------------------------
    await ta.tap({ timeout: 5000 });
    await page.keyboard.type("Unsent draft in progress");
    await page.waitForTimeout(100);

    const bgMsg = gw.makeMessage({
      senderKind: "bot",
      senderId: gw.BOT_ID,
      text: "Background notification reply while drafting",
      status: "completed",
    });
    gw.pushChatMessage(bgMsg, { emitStateChanged: true });

    await page.waitForFunction(
      () => document.body.innerText.includes("Background notification reply while drafting"),
      { timeout: 10000 }
    );
    state = await page.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      focused: document.activeElement === window.__taRef,
      value: document.querySelector("textarea")?.value,
      removals: window.__taRemovals,
    }));
    assert.equal(state.sameNode, true, "Textarea remounted when background message arrived");
    assert.equal(state.focused, true, "Textarea lost focus when background message arrived");
    assert.equal(state.value, "Unsent draft in progress", "Unsent draft lost when background message arrived");
    assert.equal(state.removals, 0, "Textarea was removed during mobile session");
    step("Received background message without losing composer focus or unsent draft");

    await mobileCtx.close();

    // =========================================================================
    // DESKTOP VIEWPORT SUITE (1280x800, mouse click)
    // =========================================================================
    console.log("Running Desktop WebUI Chat E2E Suite (1280x800)...");
    gw.clearMessages();
    gw.setHandlers({
      send(params) {
        if (params.text === "Desktop click test") {
          const reply = gw.makeMessage({
            senderKind: "bot",
            senderId: gw.BOT_ID,
            text: "Desktop reply ok",
            status: "completed",
          });
          setTimeout(() => gw.pushChatMessage(reply), 60);
        }
      },
    });

    const desktopCtx = await browser.newContext({
      viewport: { width: 1280, height: 800 },
      hasTouch: false,
      isMobile: false,
    });
    const dPage = await desktopCtx.newPage();
    dPage.on("pageerror", (err) => pageErrors.push(`desktop pageerror: ${err.message}`));

    await openBotChat(dPage, baseUrl);
    await dPage.evaluate(() => {
      window.__taRef = document.querySelector("textarea");
    });
    const dTa = dPage.locator("textarea").first();
    await dTa.click({ timeout: 5000 });
    await dPage.waitForTimeout(200);
    await dPage.keyboard.type("Desktop click test");
    const dState = await dPage.evaluate(() => ({
      sameNode: document.querySelector("textarea") === window.__taRef,
      focused: document.activeElement === window.__taRef,
      value: document.querySelector("textarea")?.value,
    }));
    assert.equal(dState.sameNode, true, "Desktop textarea remounted on click/type");
    assert.equal(dState.focused, true, "Desktop textarea lost focus on click/type");
    assert.equal(dState.value, "Desktop click test", "Desktop textarea did not retain typed text");
    await clickAriaButton(dPage, "Send");
    await dPage.waitForFunction(
      () => document.body.innerText.includes("Desktop reply ok"),
      { timeout: 10000 }
    );
    step("Desktop viewport click, focus, typing, send, and reply succeeded");

    // -------------------------------------------------------------------------
    // Test 6: Clicking filenames (Markdown links & Diff Summary rows) and
    // images (thumbnail, filename caption, and Markdown image link) opens
    // preview sheets with loaded content/images and closes cleanly.
    // -------------------------------------------------------------------------
    const SAMPLE_PNG_B64 =
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    const previewMsg = gw.makeMessage({
      senderKind: "bot",
      senderId: gw.BOT_ID,
      status: "completed",
      parts: [
        {
          type: "text",
          text: "Inspect [src/lib.rs:2](src/lib.rs:2) and [diagram.png](diagram.png) below.",
        },
        {
          type: "image",
          name: "architecture-shot.png",
          mime_type: "image/png",
          data_base64: SAMPLE_PNG_B64,
          width: 1,
          height: 1,
        },
        {
          type: "diff_summary",
          summary: "Preview diff",
          files_changed: 1,
          insertions: 1,
          deletions: 0,
          files: [{ path: "src/preview_diff.rs", insertions: 1, deletions: 0 }],
        },
      ],
    });
    gw.pushChatMessage(previewMsg, { emitStateChanged: true });

    await dPage.waitForFunction(
      () =>
        document.body.innerText.includes("src/lib.rs:2") &&
        document.body.innerText.includes("architecture-shot.png") &&
        document.body.innerText.includes("Preview diff"),
      { timeout: 10000 }
    );

    const closePreviewSheet = async (p) => {
      const sheet = p.locator('[aria-label="Mobile sheet"]').last();
      await sheet.waitFor({ state: "visible", timeout: 5000 });
      const doneBtn = sheet.getByText("Done", { exact: true }).first();
      await doneBtn.waitFor({ state: "visible", timeout: 5000 });
      await doneBtn.click({ timeout: 5000 });
      await sheet.waitFor({ state: "hidden", timeout: 5000 });
      await p.waitForTimeout(150);
    };

    const clickTextNode = async (p, exactText) => {
      const box = await p.evaluate((needle) => {
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
        while (walker.nextNode()) {
          const t = walker.currentNode.textContent?.trim();
          if (t === needle) {
            const range = document.createRange();
            range.selectNodeContents(walker.currentNode);
            const rect = range.getBoundingClientRect();
            if (rect.width > 0 && rect.height > 0) {
              return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
            }
          }
        }
        return null;
      }, exactText);
      assert.ok(box, `Expected visible text node "${exactText}"`);
      await p.mouse.click(box.x, box.y);
    };

    // 6a. Click Markdown text filename link -> workspace.file.read + text preview sheet
    await clickTextNode(dPage, "src/lib.rs:2");
    await dPage.waitForFunction(
      () => document.body.innerText.includes("canban_preview_marker"),
      { timeout: 10000 }
    );
    assert.ok(
      gw.rpcLog.some((r) => r.method === "workspace.file.read" && String(r.params.path).endsWith("src/lib.rs")),
      "Expected workspace.file.read RPC when clicking Markdown filename link"
    );
    await closePreviewSheet(dPage);
    step("Clicked Markdown filename link and verified file preview sheet loaded text");

    // 6b. Click Markdown image filename link -> workspace.file.read_chunk + loaded <img>
    await clickTextNode(dPage, "diagram.png");
    const diagramSheet = dPage.locator('[aria-label="Mobile sheet"]').last();
    await diagramSheet.waitFor({ state: "visible", timeout: 10000 });
    try {
      await dPage.waitForFunction(
        () => {
          const sheets = document.querySelectorAll('[aria-label="Mobile sheet"]');
          const sheet = sheets[sheets.length - 1];
          if (!sheet) return false;
          const imgs = Array.from(sheet.querySelectorAll("img"));
          return imgs.some((img) => img.complete && img.naturalWidth > 0);
        },
        { timeout: 10000 }
      );
    } catch (e) {
      const diag = await dPage.evaluate(() => {
        const sheets = document.querySelectorAll('[aria-label="Mobile sheet"]');
        const sheet = sheets[sheets.length - 1];
        return {
          sheetText: sheet ? sheet.innerText : null,
          imgs: sheet
            ? Array.from(sheet.querySelectorAll("img")).map((i) => ({
                src: i.src?.slice(0, 60),
                complete: i.complete,
                naturalWidth: i.naturalWidth,
              }))
            : [],
        };
      });
      console.error("6b diag:", JSON.stringify({ diag, rpcs: gw.rpcLog.slice(-6) }, null, 2));
      throw e;
    }
    assert.ok(
      gw.rpcLog.some((r) => r.method === "workspace.file.read_chunk" && String(r.params.path).endsWith("diagram.png")),
      "Expected workspace.file.read_chunk RPC when clicking Markdown image filename link"
    );
    await closePreviewSheet(dPage);
    step("Clicked Markdown image filename link and verified image preview sheet loaded");

    // 6c. Click inline image thumbnail -> ImagePreview sheet opens with loaded <img>
    const inlinePreviewBtn = dPage.locator('[aria-label="Preview architecture-shot.png"]').first();
    await inlinePreviewBtn.waitFor({ state: "visible", timeout: 10000 });
    const inlineThumbImg = inlinePreviewBtn.locator("img").first();
    const thumbBox = await inlineThumbImg.boundingBox();
    assert.ok(thumbBox && thumbBox.width > 0 && thumbBox.height > 0, "Expected visible inline image thumbnail");
    await dPage.mouse.click(thumbBox.x + thumbBox.width / 2, thumbBox.y + thumbBox.height / 2);
    await dPage.waitForFunction(
      () => {
        const sheets = document.querySelectorAll('[aria-label="Mobile sheet"]');
        const sheet = sheets[sheets.length - 1];
        if (!sheet) return false;
        const imgs = Array.from(sheet.querySelectorAll("img"));
        return imgs.some((img) => img.complete && img.naturalWidth > 0);
      },
      { timeout: 10000 }
    );
    await closePreviewSheet(dPage);
    step("Clicked inline image thumbnail and verified full image preview sheet");

    // 6d. Click inline image filename caption -> ImagePreview sheet opens with loaded <img>
    await clickTextNode(dPage, "architecture-shot.png");
    await dPage.waitForFunction(
      () => {
        const sheets = document.querySelectorAll('[aria-label="Mobile sheet"]');
        const sheet = sheets[sheets.length - 1];
        if (!sheet) return false;
        const imgs = Array.from(sheet.querySelectorAll("img"));
        return imgs.some((img) => img.complete && img.naturalWidth > 0);
      },
      { timeout: 10000 }
    );
    await closePreviewSheet(dPage);
    step("Clicked inline image filename caption and verified full image preview sheet");

    // 6e. Expand Diff Summary and click filename row -> workspace.file.read + file preview sheet
    await clickTextNode(dPage, "Preview diff");
    await dPage.waitForFunction(
      () => document.body.innerText.includes("preview_diff.rs"),
      { timeout: 10000 }
    );
    const diffFileBtn = dPage.locator('[aria-label="Preview src/preview_diff.rs"]').first();
    await diffFileBtn.waitFor({ state: "visible", timeout: 10000 });
    await diffFileBtn.click({ timeout: 5000 });
    await dPage.waitForFunction(
      () => document.body.innerText.includes("DIFF_PREVIEW_OK"),
      { timeout: 10000 }
    );
    assert.ok(
      gw.rpcLog.some((r) => r.method === "workspace.file.read" && String(r.params.path).endsWith("src/preview_diff.rs")),
      "Expected workspace.file.read RPC when clicking Diff Summary filename row"
    );
    await closePreviewSheet(dPage);
    step("Clicked Diff Summary filename row and verified file preview sheet loaded text");

    await desktopCtx.close();

    assert.deepEqual(pageErrors, [], `Unexpected browser page errors: ${pageErrors.join("; ")}`);
    console.log(`\nALL ${passed} WEBUI CHAT E2E ASSERTIONS PASSED.`);
  } finally {
    await browser.close();
    gw.server.close();
  }
}

main().catch((err) => {
  console.error("\nWEBUI CHAT E2E FAILED:", err);
  process.exit(1);
});

const SHELL_CACHE = "canban-shell-{{ASSET_HASH}}";
// Precache only tiny shell assets during install so first load never downloads
// the large canban_web.wasm twice concurrently over slow links.
const PRECACHE_ASSETS = [
  "/",
  "{{ASSET_BASE}}/nsh.js",
  "/manifest.webmanifest",
  "{{ASSET_BASE}}/icon.svg",
  "{{ASSET_BASE}}/apple-touch-icon.png",
  "{{ASSET_BASE}}/icon-192.png",
];
const SHELL_ASSETS = [
  "{{ASSET_BASE}}/nsh.js",
  "{{ASSET_BASE}}/canban_web.wasm",
  "/manifest.webmanifest",
  "{{ASSET_BASE}}/icon.svg",
  "{{ASSET_BASE}}/apple-touch-icon.png",
  "{{ASSET_BASE}}/icon-192.png",
  "{{ASSET_BASE}}/icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(SHELL_CACHE)
      .then((cache) =>
        Promise.all(
          PRECACHE_ASSETS.map((asset) =>
            cache.add(asset).catch(() => {})
          )
        )
      )
      .then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((key) => key !== SHELL_CACHE)
            .map((key) => caches.delete(key))
        )
      )
      .then(() => self.clients.claim())
  );
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith("/api/")) return;

  // Network-first fallback cache for the root app shell so PWA reloads recover across brief blips.
  if (req.mode === "navigate" || url.pathname === "/" || url.pathname === "/index.html") {
    event.respondWith(
      caches.open(SHELL_CACHE).then((cache) =>
        fetch(req)
          .then((resp) => {
            if (resp && resp.status === 200) {
              cache.put("/", resp.clone()).catch(() => {});
            }
            return resp;
          })
          .catch(() =>
            cache.match("/").then(
              (cached) =>
                cached ||
                new Response("Offline", {
                  status: 503,
                  headers: { "Content-Type": "text/plain; charset=utf-8" },
                })
            )
          )
      )
    );
    return;
  }

  if (SHELL_ASSETS.includes(url.pathname)) {
    event.respondWith(
      caches.open(SHELL_CACHE).then((cache) =>
        cache.match(req).then((cached) => {
          if (cached) {
            if (url.pathname.startsWith("/assets/")) {
              return cached;
            }
            const etag = cached.headers.get("ETag");
            const revalidate = fetch(req.url, {
              headers: etag ? { "If-None-Match": etag } : undefined,
              cache: "no-cache",
            })
              .then((resp) => {
                if (resp && resp.status === 200) {
                  return cache.put(req, resp.clone());
                }
              })
              .catch(() => {});
            event.waitUntil(revalidate);
            return cached;
          }
          return fetch(req).then((resp) => {
            if (resp && resp.status === 200) {
              cache.put(req, resp.clone()).catch(() => {});
            }
            return resp;
          });
        })
      )
    );
  }
});

function sanitizeUrl(raw) {
  if (typeof raw !== "string" || !raw.trim()) return "/";
  try {
    const resolved = new URL(raw, self.location.origin);
    if (resolved.origin !== self.location.origin) return "/";
    return resolved.pathname + resolved.search + resolved.hash;
  } catch {
    return "/";
  }
}

self.addEventListener("push", (event) => {
  let payload = {
    title: "Canban",
    body: "",
    url: "/",
    tag: undefined,
  };
  if (event.data) {
    try {
      const parsed = event.data.json();
      if (parsed && typeof parsed === "object") {
        payload = {
          title: typeof parsed.title === "string" && parsed.title ? parsed.title : "Canban",
          body: typeof parsed.body === "string" ? parsed.body : "",
          url: sanitizeUrl(parsed.url),
          tag: typeof parsed.tag === "string" && parsed.tag ? parsed.tag : undefined,
        };
      }
    } catch {
      try {
        const text = event.data.text();
        if (text) payload.body = text;
      } catch {}
    }
  }

  event.waitUntil(
    self.registration.showNotification(payload.title, {
      body: payload.body,
      tag: payload.tag,
      data: { url: sanitizeUrl(payload.url) },
      icon: "{{ASSET_BASE}}/icon-192.png",
    })
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const targetUrl = sanitizeUrl(
    event.notification && event.notification.data && event.notification.data.url
  );

  event.waitUntil(
    self.clients
      .matchAll({ type: "window", includeUncontrolled: true })
      .then((clients) => {
        for (const client of clients) {
          if ("focus" in client) {
            return client.focus().then((focused) => {
              const target = focused || client;
              try {
                target.postMessage({ type: "canban:navigate", url: targetUrl });
              } catch {}
              return target;
            });
          }
        }
        return self.clients.openWindow(targetUrl);
      })
  );
});

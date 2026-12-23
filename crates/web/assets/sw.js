const ASSET_HASH = "{{ASSET_HASH}}";
const SHELL_CACHE = "canban-shell-{{ASSET_HASH}}";
const WASM_ASSET = "{{ASSET_BASE}}/canban_web.wasm";
// Precache both shell assets and canban_web.wasm so even a single-visit offline
// cold launch has the full runtime cached. First-visit registration in index.html
// runs after WASM finishes loading so this hits the browser HTTP cache without
// double-downloading over slow links.
const PRECACHE_ASSETS = [
  "/",
  "{{ASSET_BASE}}/nsh.js",
  WASM_ASSET,
  "/manifest.webmanifest",
  "{{ASSET_BASE}}/icon.svg",
  "{{ASSET_BASE}}/apple-touch-icon.png",
  "{{ASSET_BASE}}/icon-192.png",
];
const SHELL_ASSETS = [
  "{{ASSET_BASE}}/nsh.js",
  WASM_ASSET,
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
      .then(() => {
        if (!self.registration.active) {
          return self.skipWaiting();
        }
      })
  );
});

self.addEventListener("message", (event) => {
  const msg = event.data;
  if (msg && msg.type === "canban:sw:skip_waiting") {
    self.skipWaiting();
  }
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
      .then(() =>
        caches.open(SHELL_CACHE).then((cache) =>
          cache.match(WASM_ASSET).then((cached) => {
            if (cached) return;
            return fetch(WASM_ASSET)
              .then((resp) => {
                if (resp && resp.status === 200) {
                  return cache.put(WASM_ASSET, resp);
                }
              })
              .catch(() => {});
          })
        )
      )
  );
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith("/api/")) return;

  // Stale-while-revalidate ONLY for the root app shell (`/` or `/index.html`).
  // Never intercept other navigation paths (e.g. `/cdn-cgi/access/authorized`,
  // `/oauth2/callback`, `/.pomerium/...`) so reverse-proxy SSO callbacks always
  // reach the network to complete login and set session cookies.
  if (url.pathname === "/" || url.pathname === "/index.html") {
    event.respondWith(
      caches.open(SHELL_CACHE).then((cache) =>
        cache.match("/").then((cached) => {
          const revalidate = () => {
            const etag = cached ? cached.headers.get("ETag") : null;
            return fetch("/", {
              headers: etag ? { "If-None-Match": etag } : undefined,
              cache: "no-cache",
              redirect: "manual",
            }).then((resp) => {
              if (
                resp &&
                (resp.type === "opaqueredirect" ||
                  (resp.status >= 300 && resp.status < 400))
              ) {
                self.clients
                  .matchAll({ type: "window", includeUncontrolled: true })
                  .then((clients) => {
                    for (const client of clients) {
                      client.postMessage({ type: "canban:auth:proxy_redirect" });
                    }
                  })
                  .catch(() => {});
                return resp;
              }
              if (resp && resp.status === 200) {
                return resp
                  .clone()
                  .text()
                  .then((html) => {
                    if (html.includes(`/assets/${ASSET_HASH}/`)) {
                      return cache.put("/", resp.clone()).then(() => resp);
                    }
                    // Newer server bundle detected; let SW update atomically replace
                    // shell + JS + WASM without poisoning the current cache.
                    self.registration.update().catch(() => {});
                    return resp;
                  });
              }
              return resp;
            });
          };
          if (cached) {
            event.waitUntil(revalidate().catch(() => {}));
            return cached;
          }
          return fetch(req)
            .then((resp) => {
              if (resp && resp.status === 200) {
                return resp
                  .clone()
                  .text()
                  .then((html) => {
                    if (html.includes(`/assets/${ASSET_HASH}/`)) {
                      cache.put("/", resp.clone()).catch(() => {});
                    } else {
                      self.registration.update().catch(() => {});
                    }
                    return resp;
                  })
                  .catch(() => resp);
              }
              return resp;
            })
            .catch(
              () =>
                new Response("Offline", {
                  status: 503,
                  headers: { "Content-Type": "text/plain; charset=utf-8" },
                })
            );
        })
      )
    );
    return;
  }

  if (SHELL_ASSETS.includes(url.pathname)) {
    event.respondWith(
      caches.open(SHELL_CACHE).then((cache) =>
        cache
          .match(req)
          .then((cached) => cached || cache.match(url.pathname))
          .then((cached) => {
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
            return fetch(req)
              .then((resp) => {
                if (resp && resp.status === 200) {
                  cache.put(req, resp.clone()).catch(() => {});
                }
                return resp;
              })
              .catch(() => new Response("Offline", { status: 503 }));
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

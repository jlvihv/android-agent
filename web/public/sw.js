/**
 * PWA Service Worker（零依赖手写版，与 core/src/assets.rs 缓存策略对齐）：
 *
 *   - `/api/*`、`/sandbox/*`、WebSocket、非 GET：完全透传，绝不拦截缓存；
 *   - 页面导航（HTML）：Network-first，保证发版后立刻拿到最新 index.html，
 *     断网时回退到缓存的 App Shell；
 *   - `/assets/*`（Vite 带内容哈希的 JS/CSS）：Cache-first；
 *   - 其它静态文件（图标、manifest）：Stale-while-revalidate。
 */
const CACHE_PREFIX = "agent-pwa-";
const CACHE_NAME = `${CACHE_PREFIX}v1`;
const SHELL_URLS = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/favicon.svg",
  "/icon-192.png",
  "/icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(CACHE_NAME)
      .then((cache) => cache.addAll(SHELL_URLS))
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((k) => k.startsWith(CACHE_PREFIX) && k !== CACHE_NAME)
            .map((k) => caches.delete(k)),
        ),
      )
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") return;

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;

  // 动态接口、沙盒文件、WebSocket 全部直连，不经 SW 缓存
  if (
    url.pathname.startsWith("/api/") ||
    url.pathname.startsWith("/sandbox/") ||
    url.pathname.startsWith("/ws")
  ) {
    return;
  }

  // 页面导航：Network-first，离线回退缓存的 App Shell
  if (request.mode === "navigate") {
    event.respondWith(
      fetch(request)
        .then((res) => {
          if (res.ok && (url.pathname === "/" || url.pathname === "/index.html")) {
            const copy = res.clone();
            caches.open(CACHE_NAME).then((c) => c.put("/", copy));
          }
          return res;
        })
        .catch(() =>
          caches.match("/").then((cached) => cached || caches.match("/index.html")),
        ),
    );
    return;
  }

  // Vite 哈希资源：Cache-first（immutable）
  if (url.pathname.startsWith("/assets/")) {
    event.respondWith(
      caches.match(request).then((cached) => {
        if (cached) return cached;
        return fetch(request).then((res) => {
          if (res.ok) {
            const copy = res.clone();
            caches.open(CACHE_NAME).then((c) => c.put(request, copy));
          }
          return res;
        });
      }),
    );
    return;
  }

  // 其它静态文件（图标、manifest 等）：Stale-while-revalidate
  event.respondWith(
    caches.match(request).then((cached) => {
      const network = fetch(request)
        .then((res) => {
          if (res.ok) {
            const copy = res.clone();
            caches.open(CACHE_NAME).then((c) => c.put(request, copy));
          }
          return res;
        })
        .catch(() => cached);
      return cached || network;
    }),
  );
});

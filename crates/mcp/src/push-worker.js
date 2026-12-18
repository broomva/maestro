"use strict";

function decisionPath(path) {
  return typeof path === "string" &&
    /^\/decisions\/(?:[\w.~\-]|%[\da-f]{2})+\/(?:[\w.~\-]|%[\da-f]{2})+$/i.test(path) &&
    new URL(path, self.location.origin).pathname === path;
}

self.addEventListener("push", (event) => {
  let message;
  try { message = event.data?.json(); } catch { return; }
  if (!decisionPath(message?.path) || !/^[\w-]{24}$/.test(message.tag)) return;
  event.waitUntil(self.registration.showNotification("Maestro", {
    body: "A decision needs your attention.",
    tag: message.tag,
    data: { path: message.path },
  }));
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const path = event.notification.data?.path;
  if (!decisionPath(path)) return;
  event.waitUntil((async () => {
    const url = new URL(path, self.location.origin).href;
    const windows = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    const existing = windows.find((client) => client.url === url);
    if (existing) return existing.focus();
    const app = windows.find((client) => client.url.startsWith(self.location.origin + "/"));
    if (app) {
      const navigated = await app.navigate(url).catch(() => null);
      if (navigated) return navigated.focus();
    }
    return self.clients.openWindow(url);
  })());
});

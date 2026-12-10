/// <reference lib="webworker" />

import { cleanupOutdatedCaches, createHandlerBoundToURL, precacheAndRoute } from "workbox-precaching";
import { NavigationRoute, registerRoute } from "workbox-routing";
import { openSealedPushPayload } from "./storage/pushCrypto";
import { loadHostPushKeyBytes } from "./storage/pushVault";

declare let self: ServiceWorkerGlobalScope & {
  __WB_MANIFEST: Array<{ url: string; revision: string | null }>;
};

precacheAndRoute(self.__WB_MANIFEST);
cleanupOutdatedCaches();

registerRoute(
  new NavigationRoute(createHandlerBoundToURL("/index.html"), {
    denylist: [/^\/api\//],
  }),
);

self.addEventListener("message", (event) => {
  if (event.data && event.data.type === "SKIP_WAITING") {
    void self.skipWaiting();
  }
});

interface IncomingPushPacket {
  h?: string;
  s?: string;
}

self.addEventListener("push", (event) => {
  event.waitUntil(handlePushEvent(event));
});

async function handlePushEvent(event: PushEvent): Promise<void> {
  let title = "NiuMaDev";
  let body = "Agent needs your attention";
  let tag = "nmd-push-fallback";
  let hostId: string | undefined;
  let chatId: string | undefined;

  try {
    const raw = event.data?.text();

    if (raw) {
      const packet = JSON.parse(raw) as IncomingPushPacket;

      if (typeof packet.h === "string" && typeof packet.s === "string") {
        hostId = packet.h;
        const keyBytes = await loadHostPushKeyBytes(packet.h);

        if (keyBytes) {
          const payload = openSealedPushPayload(keyBytes, packet.h, packet.s);
          title = payload.title || "NiuMaDev";
          body = payload.body || "Agent update";
          chatId = payload.chatId;
          tag = `nmd:${payload.host}:${payload.chatId}`;
        }
      }
    }
  } catch {
    // Always fall through to show a generic notification: iOS Safari revokes Web Push
    // permission after silent push events that omit `showNotification()`.
  }

  await self.registration.showNotification(title, {
    body,
    tag,
    icon: "/icons/icon-192.png",
    badge: "/icons/icon-192.png",
    data: {
      hostId,
      chatId,
    },
  });
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();

  const data = (event.notification.data ?? {}) as { hostId?: string; chatId?: string };
  const targetUrl =
    data.hostId && data.chatId
      ? `/#chat=${encodeURIComponent(data.hostId)}:${encodeURIComponent(data.chatId)}`
      : "/";

  event.waitUntil(
    (async () => {
      const windowClients = await self.clients.matchAll({
        type: "window",
        includeUncontrolled: true,
      });

      for (const client of windowClients) {
        if ("focus" in client && client.url.startsWith(self.location.origin)) {
          await client.focus();

          if (data.hostId && data.chatId) {
            client.postMessage({
              type: "nmd:open-chat",
              hostId: data.hostId,
              chatId: data.chatId,
            });
          }

          return;
        }
      }

      if (self.clients.openWindow) {
        await self.clients.openWindow(targetUrl);
      }
    })(),
  );
});

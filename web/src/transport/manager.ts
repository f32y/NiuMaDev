import type {
  NetworkPreference,
  PairedHostRecord,
  PairingUriDto,
  RemoteEvent,
} from "../protocol/types";
import {
  buildHostRecordFromPairing,
  detectBrowserDeviceName,
  webVault,
} from "../storage/vault";
import {
  WasmDeviceKey,
  ensureWasmReady,
  formatDeviceId,
  parsePairingUri,
} from "../wasm/loader";
import { dialForPairing } from "./happyEyeballs";
import { type HostClientCallbacks, WebHostClient } from "./hostClient";
import { type HostConnectionState, logDiagnostic } from "./types";
import { notifyHostsChanged, subscribeVaultSync } from "./vaultSync";

export const WEB_APP_VERSION = "3.0.0-web";

/**
 * Coordinates all paired desktop host clients for the current browser tab.
 */
export class RemoteClientManager {
  private clients = new Map<string, WebHostClient>();
  private deviceKeyBytes: Uint8Array | null = null;
  private deviceId = "";
  private formattedDeviceId = "";
  private deviceName = detectBrowserDeviceName();
  private globalPref: NetworkPreference = "auto";
  private callbacks: HostClientCallbacks | null = null;
  private cleanupFns: Array<() => void> = [];

  async init(
    callbacks: HostClientCallbacks,
    globalPref: NetworkPreference,
    guestMode: boolean,
  ): Promise<{ deviceId: string; formattedDeviceId: string; hosts: PairedHostRecord[] }> {
    await ensureWasmReady();
    this.callbacks = callbacks;
    this.globalPref = globalPref;
    webVault.setGuestMode(guestMode);

    if (!guestMode) {
      void webVault.requestPersistentStorage();
    }

    const key = await webVault.loadOrCreateDeviceKey();
    this.deviceKeyBytes = key.toCombinedBytes();
    this.deviceId = key.deviceId();
    this.formattedDeviceId = formatDeviceId(this.deviceId);
    key.free();

    const hosts = await webVault.listHosts();

    for (const host of hosts) {
      this.ensureClient(host.hostId);
    }

    this.attachBrowserLifecycle();

    return {
      deviceId: this.deviceId,
      formattedDeviceId: this.formattedDeviceId,
      hosts,
    };
  }

  private cloneDeviceKey(): WasmDeviceKey {
    if (!this.deviceKeyBytes) {
      throw new Error("RemoteClientManager not initialized");
    }

    return WasmDeviceKey.fromCombinedBytes(this.deviceKeyBytes);
  }

  getClient(hostId: string): WebHostClient | undefined {
    return this.clients.get(hostId);
  }

  getState(hostId: string): HostConnectionState {
    return this.clients.get(hostId)?.getState() ?? { status: "disconnected" };
  }

  ensureClient(hostId: string): WebHostClient {
    const existing = this.clients.get(hostId);

    if (existing) return existing;

    if (!this.callbacks) {
      throw new Error("RemoteClientManager not initialized");
    }

    const client = new WebHostClient(
      hostId,
      this.cloneDeviceKey(),
      this.deviceName,
      WEB_APP_VERSION,
      this.globalPref,
      this.callbacks,
    );

    this.clients.set(hostId, client);
    client.start();

    return client;
  }

  async pair(rawUri: string): Promise<PairedHostRecord> {
    await ensureWasmReady();
    const parsed = JSON.parse(parsePairingUri(rawUri)) as PairingUriDto;
    const pairingKey = this.cloneDeviceKey();

    try {
      const outcome = await dialForPairing(
        parsed,
        pairingKey,
        this.deviceName,
        WEB_APP_VERSION,
      );

      const now = Date.now();
      const record = buildHostRecordFromPairing(
        parsed.hostPublicKeyB64,
        outcome.hostHello,
        parsed.lanWtCertHashes,
        parsed.lanWssUrls,
        now,
        now,
      );

      // Pairing sockets close immediately after IKpsk1 completes.
      outcome.transport.close(1000, "paired");
      outcome.noise.free();

      await webVault.upsertHost(record);
      notifyHostsChanged();

      // Replace any stale client instance for this host and dial fresh Noise IK channel.
      const prev = this.clients.get(record.hostId);
      if (prev) {
        prev.shutdown();
        this.clients.delete(record.hostId);
      }

      this.ensureClient(record.hostId);
      logDiagnostic("info", "pair", `Paired with host ${record.hostName} (${record.hostId})`);

      return record;
    } finally {
      pairingKey.free();
    }
  }

  async forgetHost(hostId: string): Promise<PairedHostRecord[]> {
    const client = this.clients.get(hostId);

    if (client) {
      client.shutdown();
      this.clients.delete(hostId);
    }

    const remaining = await webVault.removeHost(hostId);
    notifyHostsChanged();

    return remaining;
  }

  async renameHost(hostId: string, name: string): Promise<PairedHostRecord | undefined> {
    const client = this.clients.get(hostId);

    if (client && client.getState().status === "online") {
      await client.request({ op: "host_rename", name });
    }

    const updated = await webVault.updateHost(hostId, (rec) => ({ ...rec, hostName: name }));
    notifyHostsChanged();

    return updated;
  }

  async updateHostEndpoints(
    hostId: string,
    update: {
      manualLanAddresses?: string[];
      lanWssUrls?: string[];
      networkPreference?: NetworkPreference | undefined;
    },
  ): Promise<PairedHostRecord | undefined> {
    const updated = await webVault.updateHost(hostId, (rec) => ({
      ...rec,
      manualLanAddresses: update.manualLanAddresses ?? rec.manualLanAddresses,
      lanWssUrls: update.lanWssUrls ?? rec.lanWssUrls,
      networkPreference:
        "networkPreference" in update ? update.networkPreference : rec.networkPreference,
    }));

    notifyHostsChanged();
    const client = this.clients.get(hostId);
    if (client) {
      await client.enforcePreference();
      client.retryNow();
    }

    return updated;
  }

  setGlobalNetworkPreference(pref: NetworkPreference): void {
    this.globalPref = pref;

    for (const client of this.clients.values()) {
      client.setGlobalNetworkPreference(pref);
    }
  }

  retryHost(hostId: string): void {
    this.clients.get(hostId)?.retryNow();
  }

  retryAll(): void {
    for (const client of this.clients.values()) {
      client.retryNow();
    }
  }

  async syncFromVault(): Promise<PairedHostRecord[]> {
    const hosts = await webVault.listHosts();
    const validIds = new Set(hosts.map((h) => h.hostId));

    for (const [id, client] of this.clients) {
      if (!validIds.has(id)) {
        client.shutdown();
        this.clients.delete(id);
      }
    }

    for (const host of hosts) {
      this.ensureClient(host.hostId);
    }

    return hosts;
  }

  shutdownAll(): void {
    for (const fn of this.cleanupFns) {
      fn();
    }
    this.cleanupFns = [];

    for (const client of this.clients.values()) {
      client.shutdown();
    }
    this.clients.clear();
  }

  private attachBrowserLifecycle(): void {
    const onVisibility = () => {
      const visible = document.visibilityState === "visible";

      for (const client of this.clients.values()) {
        client.onVisibilityChange(visible);
      }
    };

    const onOnline = () => {
      logDiagnostic("info", "network", "Browser online event — probing LAN / reconnecting");

      for (const client of this.clients.values()) {
        client.onNetworkChanged();
      }
    };

    const onPageShow = (ev: PageTransitionEvent) => {
      if (ev.persisted) {
        onVisibility();
      }
    };

    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("online", onOnline);
    window.addEventListener("pageshow", onPageShow);

    const navConn = (navigator as Navigator & { connection?: EventTarget }).connection;
    navConn?.addEventListener?.("change", onOnline);

    const unsubVault = subscribeVaultSync(() => {
      void this.syncFromVault();
    });

    this.cleanupFns.push(() => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("online", onOnline);
      window.removeEventListener("pageshow", onPageShow);
      navConn?.removeEventListener?.("change", onOnline);
      unsubVault();
    });
  }
}

export const remoteManager = new RemoteClientManager();

export type { RemoteEvent };

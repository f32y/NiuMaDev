import init, {
  WasmBackgroundTaskSyncEngine,
  WasmChatReplica,
  WasmChatSyncEngine,
  WasmConnectionRetryPolicy,
  WasmDeviceKey,
  WasmHandshake,
  WasmHandshakeResult,
  WasmHostCatalogSyncEngine,
  WasmSubagentSyncEngine,
  WasmTransport,
  computeToolDiffJson,
  decodeBase64Url32,
  formatDeviceId,
  initSync,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  sha256Hex,
} from "./nmd_web_core.js";

let initPromise: Promise<void> | null = null;

export function ensureWasmReady(): Promise<void> {
  if (!initPromise) {
    initPromise = init().then(() => undefined);
  }

  return initPromise;
}

export {
  WasmBackgroundTaskSyncEngine,
  WasmChatReplica,
  WasmChatSyncEngine,
  WasmConnectionRetryPolicy,
  WasmDeviceKey,
  WasmHandshake,
  WasmHandshakeResult,
  WasmHostCatalogSyncEngine,
  WasmSubagentSyncEngine,
  WasmTransport,
  computeToolDiffJson,
  decodeBase64Url32,
  formatDeviceId,
  initSync,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  sha256Hex,
};

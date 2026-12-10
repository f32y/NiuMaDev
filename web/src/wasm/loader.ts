import init, {
  WasmChatReplica,
  WasmDeviceKey,
  WasmHandshake,
  WasmHandshakeResult,
  WasmTransport,
  computeToolDiffJson,
  decodeBase64Url32,
  formatDeviceId,
  openSealedPushJson,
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
  WasmChatReplica,
  WasmDeviceKey,
  WasmHandshake,
  WasmHandshakeResult,
  WasmTransport,
  computeToolDiffJson,
  decodeBase64Url32,
  formatDeviceId,
  openSealedPushJson,
  parsePairingUri,
  sha256Hex,
};

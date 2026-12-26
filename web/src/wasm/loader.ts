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
  buildQuestionAnswersJson,
  computeToolDiffJson,
  decodeBase64Url32,
  decryptPushPayloadJson,
  formatDeviceId,
  htmlRenderDocumentCsp,
  initSync as rawInitSync,
  isClientMcpApprovalOptionId,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  questionFormDefaultsJson,
  questionOtherOptionSentinel,
  sanitizeExternalHttpUrl,
  sealPushPayloadJson,
  sha256Hex,
  validateQuestionAnswersJson,
  wrapHtmlRenderDocument,
} from "./nmd_web_core.js";

let initPromise: Promise<void> | null = null;
let wasmReady = false;

export function isWasmReady(): boolean {
  return wasmReady;
}

export function ensureWasmReady(): Promise<void> {
  if (!initPromise) {
    initPromise = init().then(() => {
      wasmReady = true;
    });
  }

  return initPromise;
}

export function initSync(...args: Parameters<typeof rawInitSync>): ReturnType<typeof rawInitSync> {
  const result = rawInitSync(...args);
  wasmReady = true;
  return result;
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
  buildQuestionAnswersJson,
  computeToolDiffJson,
  decodeBase64Url32,
  decryptPushPayloadJson,
  formatDeviceId,
  htmlRenderDocumentCsp,
  isClientMcpApprovalOptionId,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  questionFormDefaultsJson,
  questionOtherOptionSentinel,
  sanitizeExternalHttpUrl,
  sealPushPayloadJson,
  sha256Hex,
  validateQuestionAnswersJson,
  wrapHtmlRenderDocument,
};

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
  allocateMonotonicHelloMs,
  buildQuestionAnswersJson,
  classifyWsCloseCodeJson,
  computePushFingerprintJson,
  computeToolDiffJson,
  decodeBase64Url32,
  decryptPushPayloadJson,
  dialErrorPriority,
  formatDeviceId,
  htmlRenderDocumentCsp,
  initSync as rawInitSync,
  isClientMcpApprovalOptionId,
  isInlineSigilBoundary,
  mergeHostHelloEndpointsJson,
  normalizeProviderLogoKey,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  planPushRegistrationJson,
  questionFormDefaultsJson,
  questionOtherOptionSentinel,
  sanitizeExternalHttpUrl,
  sealPushPayloadJson,
  sha256Hex,
  transportConstantsJson,
  validateQuestionAnswersJson,
  wrapHtmlRenderDocument,
} from "./nmd_web_core.js";

let initPromise: Promise<void> | null = null;
let wasmReady = false;

export function isWasmReady(): boolean {
  return wasmReady;
}

export function ensureWasmReady(): Promise<void> {
  if (wasmReady) {
    return Promise.resolve();
  }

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
  allocateMonotonicHelloMs,
  buildQuestionAnswersJson,
  classifyWsCloseCodeJson,
  computePushFingerprintJson,
  computeToolDiffJson,
  decodeBase64Url32,
  decryptPushPayloadJson,
  dialErrorPriority,
  formatDeviceId,
  htmlRenderDocumentCsp,
  isClientMcpApprovalOptionId,
  isInlineSigilBoundary,
  mergeHostHelloEndpointsJson,
  normalizeProviderLogoKey,
  openSealedPushJson,
  orderRelayUrlsJson,
  parsePairingUri,
  planPushRegistrationJson,
  questionFormDefaultsJson,
  questionOtherOptionSentinel,
  sanitizeExternalHttpUrl,
  sealPushPayloadJson,
  sha256Hex,
  transportConstantsJson,
  validateQuestionAnswersJson,
  wrapHtmlRenderDocument,
};

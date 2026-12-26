import {
  isWasmReady,
  sanitizeExternalHttpUrl as wasmSanitizeExternalHttpUrl,
} from "../wasm/loader";

const CONTROL_OR_WHITESPACE_RE = /[\u0000-\u0020\u007f-\u009f\s]/;

function fallbackSanitizeExternalHttpUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed || CONTROL_OR_WHITESPACE_RE.test(trimmed)) {
    return null;
  }

  let scheme: "http" | "https";
  let rest: string;
  const lower = trimmed.toLowerCase();

  if (lower.startsWith("https://")) {
    scheme = "https";
    rest = trimmed.slice(8);
  } else if (lower.startsWith("http://")) {
    scheme = "http";
    rest = trimmed.slice(7);
  } else {
    return null;
  }

  const normalized = `${scheme}://${rest}`;

  try {
    const parsed = new URL(normalized);
    if ((parsed.protocol !== "https:" && parsed.protocol !== "http:") || !parsed.hostname) {
      return null;
    }

    return normalized;
  } catch {
    return null;
  }
}

/**
 * Validates external URLs rendered from untrusted agent/MCP output,
 * restricting clickable links strictly to `http:` and `https:` schemes with a non-empty host.
 */
export function sanitizeExternalHttpUrl(raw: string): string | null {
  if (isWasmReady()) {
    return wasmSanitizeExternalHttpUrl(raw) ?? null;
  }

  return fallbackSanitizeExternalHttpUrl(raw);
}

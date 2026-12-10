/**
 * Validates external URLs rendered from untrusted agent/MCP elicitation prompts,
 * restricting clickable links strictly to `http:` and `https:` schemes.
 */
export function sanitizeExternalHttpUrl(raw: string): string | null {
  try {
    const parsed = new URL(raw.trim());

    if (parsed.protocol === "https:" || parsed.protocol === "http:") {
      return parsed.href;
    }

    return null;
  } catch {
    return null;
  }
}

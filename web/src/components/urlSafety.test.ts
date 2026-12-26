import { describe, expect, it } from "vitest";
import { sanitizeExternalHttpUrl } from "../protocol/urlSafety";

describe("sanitizeExternalHttpUrl", () => {
  it("allows http and https URLs", () => {
    expect(sanitizeExternalHttpUrl("https://nmd.f32.io/auth?code=1")).toBe(
      "https://nmd.f32.io/auth?code=1",
    );
    expect(sanitizeExternalHttpUrl("http://127.0.0.1:8080/callback")).toBe(
      "http://127.0.0.1:8080/callback",
    );
  });

  it("blocks dangerous or malformed URL schemes", () => {
    expect(sanitizeExternalHttpUrl("javascript:alert(1)")).toBeNull();
    expect(sanitizeExternalHttpUrl("JAVASCRIPT:alert(1)")).toBeNull();
    expect(sanitizeExternalHttpUrl("data:text/html,<script>alert(1)</script>")).toBeNull();
    expect(sanitizeExternalHttpUrl("file:///etc/passwd")).toBeNull();
    expect(sanitizeExternalHttpUrl("vbscript:msgbox(1)")).toBeNull();
    expect(sanitizeExternalHttpUrl("tel:+15551234567")).toBeNull();
    expect(sanitizeExternalHttpUrl("https://example.com/with space")).toBeNull();
    expect(sanitizeExternalHttpUrl("https://")).toBeNull();
    expect(sanitizeExternalHttpUrl("not a url")).toBeNull();
  });
});

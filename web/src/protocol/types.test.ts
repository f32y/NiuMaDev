import { describe, expect, it } from "vitest";
import {
  type RemoteChatSummary,
  type RemoteFeedEntry,
  isRemoteVisibleChat,
  isRemoteVisibleFeedEntry,
  resolveToolCallLabel,
} from "./types";

function makeChat(overrides: Partial<RemoteChatSummary> = {}): RemoteChatSummary {
  return {
    chatId: "chat-1",
    workspaceId: "ws-1",
    providerId: "claude",
    title: "Test chat",
    lifecycle: "open",
    chatType: "main",
    phase: "ready",
    isHibernated: false,
    hasPendingPermission: false,
    hasPendingQuestion: false,
    hasPendingUrlElicitation: false,
    hasArtifactReview: false,
    hasUnread: false,
    activeSubagentCount: 0,
    activeBgTaskCount: 0,
    planCompleted: 0,
    planTotal: 0,
    changedFilesCount: 0,
    createdAtMs: 1000,
    updatedAtMs: 1000,
    ...overrides,
  };
}

describe("remote chat visibility filters", () => {
  it("keeps open and archived main chats while excluding closed and side chats", () => {
    expect(isRemoteVisibleChat(makeChat({ lifecycle: "open", chatType: "main" }))).toBe(true);
    expect(isRemoteVisibleChat(makeChat({ lifecycle: "archived", chatType: "main" }))).toBe(true);
    expect(isRemoteVisibleChat(makeChat({ lifecycle: "closed", chatType: "main" }))).toBe(false);
    expect(isRemoteVisibleChat(makeChat({ lifecycle: "open", chatType: "side" }))).toBe(false);
  });

  it("only allows open main chats in feed entries", () => {
    const makeEntry = (chat: RemoteChatSummary): RemoteFeedEntry => ({
      chat,
      workspaceName: "Workspace",
      providerName: "Claude",
      bucket: "earlier",
    });

    expect(isRemoteVisibleFeedEntry(makeEntry(makeChat({ lifecycle: "open", chatType: "main" })))).toBe(
      true,
    );
    expect(
      isRemoteVisibleFeedEntry(makeEntry(makeChat({ lifecycle: "archived", chatType: "main" }))),
    ).toBe(false);
    expect(
      isRemoteVisibleFeedEntry(makeEntry(makeChat({ lifecycle: "closed", chatType: "main" }))),
    ).toBe(false);
    expect(isRemoteVisibleFeedEntry(makeEntry(makeChat({ lifecycle: "open", chatType: "side" })))).toBe(
      false,
    );
  });
});

describe("resolveToolCallLabel", () => {
  it("preserves meaningful titles over inputSummary", () => {
    expect(
      resolveToolCallLabel({
        name: "search",
        title: "Search authentication handlers",
        locations: [],
        inputSummary: "AuthService",
      }),
    ).toBe("Search authentication handlers");
  });

  it("defers generic titles to inputSummary when locations are empty", () => {
    expect(
      resolveToolCallLabel({
        name: "search",
        title: "search",
        locations: [],
        inputSummary: "AuthService",
      }),
    ).toBe("AuthService");
  });

  it("prefers first location path over inputSummary for generic titles", () => {
    expect(
      resolveToolCallLabel({
        name: "read_file",
        title: "read_file",
        locations: [{ path: "/repo/crates/app/main.rs" }],
        inputSummary: "fallback summary",
      }),
    ).toBe("app/main.rs");
  });

  it("falls back to raw title or name when no location or inputSummary exists", () => {
    expect(
      resolveToolCallLabel({
        name: "run_command",
        title: "run_command",
        locations: [],
      }),
    ).toBe("run_command");
    expect(
      resolveToolCallLabel({
        name: "custom_tool",
        title: "   ",
        locations: [],
      }),
    ).toBe("custom_tool");
  });
});

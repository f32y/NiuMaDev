import { describe, expect, it } from "vitest";
import { type RemoteChatSummary, isRemoteVisibleChat, resolveToolCallLabel } from "./types";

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
});

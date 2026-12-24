import { describe, expect, it } from "vitest";
import {
  type RemoteChatSummary,
  type RemoteFeedEntry,
  isRemoteVisibleChat,
  isRemoteVisibleFeedEntry,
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

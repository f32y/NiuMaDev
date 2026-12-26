/// <reference types="node" />
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  type BackgroundTaskOutputSnapshot,
  type ChatPhase,
  type ChatRenderPayload,
  type FileReference,
  type RemoteAttachResult,
  type RemoteBlobPutResult,
  type RemoteChatSummary,
  type RemoteEvent,
  type RemoteFeedEntry,
  type RemoteHostInfo,
  type ToolDiff,
  doesChatSummaryNeedAttention,
  isBackgroundTaskActive,
  isChatPhaseWorking,
  isChatSummaryWorking,
  mergeQuestionAnswers,
  sanitizeToolDiffForCompute,
} from "./types";

const currentDir = dirname(fileURLToPath(import.meta.url));
const fixturesDir = resolve(currentDir, "../../../crates/remote_core/tests/fixtures");

function readGoldenJson<T>(filename: string): T {
  const raw = readFileSync(resolve(fixturesDir, filename), "utf8");
  return JSON.parse(raw) as T;
}

interface RemoteFeedAndHostGolden {
  hostInfo: RemoteHostInfo;
  feed: RemoteFeedEntry[];
  backgroundTaskOutput: BackgroundTaskOutputSnapshot;
}

interface RemoteEventsAndCommandsGolden {
  attachResults: RemoteAttachResult[];
  blobPutResults: RemoteBlobPutResult[];
  events: RemoteEvent[];
  commands: Array<Record<string, unknown>>;
}

describe("cross-platform golden JSON fixtures", () => {
  it("parses chat_render_payload.json with all grouped rows and schema invariants", () => {
    const payload = readGoldenJson<ChatRenderPayload>("chat_render_payload.json");

    expect(payload.chatId).toBe("chat-golden-1");
    expect(payload.slots.phase).toBe("awaiting_permission");
    expect(isChatPhaseWorking(payload.slots.phase)).toBe(true);

    const rowKinds = payload.rows.map((row) => row.kind);
    for (const expectedKind of [
      "user",
      "work_group",
      "assistant",
      "question_answer",
      "notice",
      "subagent_group",
      "background_task_group",
      "artifact",
      "turn_diff_rollup",
      "turn_status",
      "single_thought",
      "single_tool_call",
      "turn_divider",
    ]) {
      expect(rowKinds).toContain(expectedKind);
    }

    // Bug 1: FileReference uses relativePath, absolutePath, and referenceType.
    const userRow = payload.rows.find((row) => row.kind === "user");
    expect(userRow?.kind).toBe("user");
    if (userRow?.kind === "user") {
      expect(userRow.item.references).toEqual([
        {
          relativePath: "crates/protocol/src/chat/transcript.rs",
          absolutePath: "/workspace/demo/crates/protocol/src/chat/transcript.rs",
          referenceType: "file",
        },
        {
          relativePath: "web/src/protocol",
          absolutePath: "/workspace/demo/web/src/protocol",
          referenceType: "directory",
        },
      ]);
    }

    // Bug 2: QuestionField includes otherFieldId and validation bounds without clobbering choice.
    const pendingQuestion = payload.slots.pendingQuestions?.[0];
    expect(pendingQuestion).toBeDefined();
    const targetField = pendingQuestion!.questions[0];
    const platformsField = pendingQuestion!.questions[1];
    expect(targetField.otherFieldId).toBe("target_other");
    expect(targetField.minLength).toBe(3);
    expect(platformsField.otherFieldId).toBe("platforms_other");
    expect(platformsField.minItems).toBe(1);
    expect(platformsField.maxItems).toBe(2);

    const mergedAnswers = mergeQuestionAnswers(
      pendingQuestion!.questions,
      { target: "ios", platforms: ["macos", "ios"] },
      { target: "Need iPad too", platforms: "Linux" },
    );
    expect(mergedAnswers).toEqual({
      target: "ios",
      target_other: "Need iPad too",
      platforms: ["macos", "ios"],
      platforms_other: "Linux",
    });

    // Multi-select without otherFieldId appends free-form text without losing selected options.
    const inlineMultiAnswers = mergeQuestionAnswers(
      [{ ...platformsField, otherFieldId: undefined }],
      { platforms: ["macos"] },
      { platforms: "Linux" },
    );
    expect(inlineMultiAnswers).toEqual({ platforms: ["macos", "Linux"] });

    // Bug 3: PrecomputedToolDiff.contentHash is a JS-safe decimal string preserving u64::MAX.
    const singleTool = payload.rows.find((row) => row.kind === "single_tool_call");
    expect(singleTool?.kind).toBe("single_tool_call");
    if (singleTool?.kind === "single_tool_call") {
      const diff = singleTool.item.diffs?.[0];
      expect(diff).toBeDefined();
      expect(diff!.truncated).toBe(false);
      expect(diff!.precomputed?.contentHash).toBe("18446744073709551615");

      const roundTripped = JSON.parse(JSON.stringify(diff)) as ToolDiff;
      expect(roundTripped.precomputed?.contentHash).toBe("18446744073709551615");
      expect(sanitizeToolDiffForCompute(roundTripped).precomputed?.contentHash).toBe(
        "18446744073709551615",
      );

      // Legacy numeric hashes from older hosts are sanitized safely without overflow.
      const legacyNumericDiff = {
        ...roundTripped,
        precomputed: {
          ...roundTripped.precomputed!,
          contentHash: 1.8446744073709552e19 as unknown as string,
        },
      };
      expect(sanitizeToolDiffForCompute(legacyNumericDiff).precomputed?.contentHash).toBe(
        String(Number.MAX_SAFE_INTEGER),
      );
    }

    // HtmlRenderRef includes numeric height.
    const workGroup = payload.rows.find((row) => row.kind === "work_group");
    expect(workGroup?.kind).toBe("work_group");
    if (workGroup?.kind === "work_group") {
      const toolStep = workGroup.steps.find((step) => step.kind === "tool_call");
      expect(toolStep?.kind).toBe("tool_call");
      if (toolStep?.kind === "tool_call") {
        expect(toolStep.item.htmlRender?.height).toBe(320);
        expect(toolStep.item.inputText).toContain("transcript.rs");
      }
    }

    // Bug 4: ArtifactStatus uses "draft" (not "active") alongside "awaiting_review".
    const artifactStatuses = payload.rows
      .filter((row) => row.kind === "artifact")
      .map((row) => row.item.status);
    expect(artifactStatuses).toEqual(["draft", "awaiting_review"]);

    // Bug 7: ChatConfigOption exposes optionCategory, select metadata, and boolean options.
    const selectOpt = payload.slots.configOptions.find((opt) => opt.id === "model");
    const boolOpt = payload.slots.configOptions.find((opt) => opt.id === "fast_mode");
    expect(selectOpt?.type).toBe("select");
    expect(selectOpt?.optionCategory).toBe("model");
    expect(selectOpt?.options[0]?.isFavorite).toBe(true);
    expect(selectOpt?.options[1]?.isElevatedPermission).toBe(true);
    expect(boolOpt?.type).toBe("boolean");
    expect(boolOpt?.currentValue).toBe("true");
    expect(boolOpt?.options).toEqual([]);

    // Bug 9: SubagentSummary, BackgroundTask stopping status, and ViewSlots extended fields.
    expect(payload.slots.subagents?.[0]?.effort).toBe("high");
    expect(payload.slots.subagents?.[0]?.currentOperation?.toolName).toBe("read_file");
    expect(payload.slots.backgroundTasks?.[0]?.status).toBe("stopping");
    expect(isBackgroundTaskActive("stopping")).toBe(true);
    expect(isBackgroundTaskActive("completed")).toBe(false);
    expect(payload.slots.contextComposition?.usedTokens).toBe(48_000);
    expect(payload.slots.sessionStats?.turns).toBe(3);
    expect(payload.slots.turnMetrics?.tokensPerSec).toBe(400);
    expect(payload.slots.activeTurnStartedAtMs).toBe(1_750_000_008_000);
    expect(payload.slots.lastModelActivityAtMs).toBe(1_750_000_009_000);
    expect(payload.slots.canBackgroundTools).toBe(true);
  });

  it("parses remote_feed_and_host.json and aligns phase/working/attention semantics", () => {
    const golden = readGoldenJson<RemoteFeedAndHostGolden>("remote_feed_and_host.json");

    // RemoteWorkspaceSummary temporary optionality.
    expect(golden.hostInfo.workspaces[0]?.temporary).toBeUndefined();
    expect(golden.hostInfo.workspaces[1]?.temporary).toBe(true);

    // ProviderQuotaSnapshot covers currency and credits extra usage.
    expect(golden.hostInfo.providerQuotas?.length).toBe(2);
    expect(golden.hostInfo.providerQuotas?.[0]?.extraUsage?.unit).toBe("currency");
    expect(golden.hostInfo.providerQuotas?.[1]?.extraUsage?.unit).toBe("credits");

    // Bug 6: RemoteFeedBlocker.permission.toolName preserves snake_case underscores.
    const blockerKinds = golden.feed.map((entry) => entry.blocker?.kind).filter(Boolean);
    expect(blockerKinds).toEqual([
      "permission",
      "question",
      "url_elicitation",
      "artifact_review",
    ]);
    const permEntry = golden.feed[0];
    expect(permEntry?.blocker?.kind).toBe("permission");
    if (permEntry?.blocker?.kind === "permission") {
      expect(permEntry.blocker.toolName).toBe("switch_mode");
    }

    // Bug 8: isWorking and needsAttention match Rust ChatPhase / RemoteChatSummary rules.
    const workingPhases: ChatPhase[] = [
      "starting",
      "replaying",
      "prompting",
      "awaiting_permission",
      "cancelling",
    ];
    const idlePhases: ChatPhase[] = ["idle", "ready", "auth_required", "error", "closed"];
    for (const phase of workingPhases) {
      expect(isChatPhaseWorking(phase)).toBe(true);
    }
    for (const phase of idlePhases) {
      expect(isChatPhaseWorking(phase)).toBe(false);
    }

    const awaitingOnly: RemoteChatSummary = {
      ...golden.hostInfo.chats[0],
      phase: "awaiting_permission",
      hasPendingPermission: false,
      hasPendingQuestion: false,
      hasPendingUrlElicitation: false,
      hasArtifactReview: false,
    };
    expect(doesChatSummaryNeedAttention(awaitingOnly)).toBe(true);
    expect(isChatSummaryWorking(awaitingOnly)).toBe(true);

    const hibernatedWorking: RemoteChatSummary = {
      ...golden.hostInfo.chats[1],
      phase: "replaying",
      isHibernated: true,
      activeSubagentCount: 0,
      activeBgTaskCount: 0,
    };
    expect(isChatSummaryWorking(hibernatedWorking)).toBe(false);

    // Bug 9: BackgroundTaskOutputChunk omits channel when None and includes gapBefore.
    expect(golden.backgroundTaskOutput.summary.status).toBe("stopping");
    expect(golden.backgroundTaskOutput.chunks[0]?.channel).toBeUndefined();
    expect(golden.backgroundTaskOutput.chunks[0]?.gapBefore).toBe(true);
    expect(golden.backgroundTaskOutput.chunks[1]?.channel).toBe("stderr");
  });

  it("parses remote_events_and_commands.json covering all RemoteEvent variants and FileReference", () => {
    const golden = readGoldenJson<RemoteEventsAndCommandsGolden>("remote_events_and_commands.json");

    expect(golden.attachResults.map((res) => res.mode)).toEqual(["snapshot", "catchup"]);
    expect(golden.blobPutResults.map((res) => res.status)).toEqual([
      "already_present",
      "upload_ready",
    ]);

    const eventTypes = golden.events.map((ev) => ev.type);
    expect(eventTypes).toEqual([
      "host_ready",
      "host_renamed",
      "workspaces_changed",
      "providers_changed",
      "provider_status",
      "provider_quotas",
      "chat_snapshot",
      "chat_patch",
      "chat_summary_changed",
      "chat_deleted",
      "subagent_patch",
      "subagent_summary_updated",
      "subagent_rebound",
      "background_task_output",
    ]);

    const bgEvent = golden.events.find((ev) => ev.type === "background_task_output");
    expect(bgEvent?.type).toBe("background_task_output");
    if (bgEvent?.type === "background_task_output") {
      expect(bgEvent.delta.summary?.status).toBe("stopping");
      expect(bgEvent.delta.chunks[0]?.channel).toBeUndefined();
      expect(bgEvent.delta.chunks[0]?.gapBefore).toBe(true);
    }

    const promptCmd = golden.commands.find((cmd) => cmd.op === "prompt_submit");
    expect(promptCmd).toBeDefined();
    const refs = promptCmd!.references as FileReference[];
    expect(refs[0]).toEqual({
      relativePath: "crates/protocol/src/chat/transcript.rs",
      absolutePath: "/workspace/demo/crates/protocol/src/chat/transcript.rs",
      referenceType: "file",
    });
    expect(refs[1]).toEqual({
      relativePath: "web/src/protocol",
      absolutePath: "/workspace/demo/web/src/protocol",
      referenceType: "directory",
    });
  });
});

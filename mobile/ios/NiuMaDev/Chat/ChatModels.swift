import Foundation

import NiuMaDevCore

// Compatibility aliases and SwiftUI helpers layered over `Generated/ProtocolModels.swift`.

typealias MobileGroupedRow = GroupedRow

typealias WorkGroupPayload = WorkGroupRow

typealias WorkStepPayload = WorkStep

typealias TurnDiffRollupPayload = TurnDiffRollup

typealias MobileFileDiffSummary = FileDiffSummary

typealias SubagentGroupPayload = SubagentGroupRow

typealias BackgroundTaskGroupPayload = BackgroundTaskGroupRow

typealias MobileDiffLine = DiffLine

typealias BlobRefPayload = BlobRef

typealias HtmlRenderRefPayload = HtmlRenderRef

typealias FileReferencePayload = FileReference

typealias UserMessagePayload = UserMessageItem

typealias AssistantMessagePayload = AssistantMessageItem

typealias ThoughtPayload = ThoughtItem

typealias ToolLocationPayload = ToolLocation

typealias ToolDiffHunkPayload = ToolDiffHunk

typealias PrecomputedToolDiffPayload = PrecomputedToolDiff

typealias ToolDiffPayload = ToolDiff

typealias ToolCallPayload = ToolCallItem

typealias QuestionAnswerReceiptEntryPayload = QuestionAnswerReceiptEntry

typealias QuestionAnswerPayload = QuestionAnswerItem

typealias NoticePayload = NoticeItem

typealias TurnStatusPayload = TurnStatusItem

typealias SubagentOperationPayload = SubagentOperation

typealias SubagentSummaryPayload = SubagentSummary

typealias SubagentItemPayload = SubagentItem

typealias BackgroundTaskItemPayload = BackgroundTaskItem

typealias BackgroundTaskPayload = BackgroundTask

typealias BackgroundTaskOutputChunkPayload = BackgroundTaskOutputChunk

typealias BackgroundTaskOutputSnapshotPayload = BackgroundTaskOutputSnapshot

typealias ArtifactItemPayload = ArtifactItem

typealias ConfigSelectOptionPayload = ConfigSelectOption

typealias ChatConfigOptionPayload = ChatConfigOption

typealias SlashCommandPayload = SlashCommand

typealias PlanStepPayload = PlanStep

typealias McpPermissionTargetPayload = McpPermissionTarget

typealias PermissionOptionPayload = PermissionOption

typealias PermissionPromptPayload = PermissionPrompt

typealias QuestionOptionPayload = QuestionOption

typealias QuestionFieldPayload = QuestionField

typealias QuestionPromptPayload = QuestionPrompt

typealias UrlPromptPayload = UrlPrompt

typealias ContextUsagePayload = ContextUsage

typealias QueuedPromptPayload = QueuedPromptItem

typealias ChatTurnMetricsPayload = ChatTurnMetrics

typealias RewindCapabilitiesPayload = RewindCapabilities

typealias ViewSlotsPayload = ViewSlots

typealias OutlineEntryPayload = OutlineEntry

typealias ConversationOutlinePayload = ConversationOutline

extension DerivedChatSlots {
    static let empty = DerivedChatSlots(
        isWorking: false,
        needsAttention: false,
        hasActivePlan: false,
        defaultRewindScope: nil,
        modelOptionId: nil,
        effortOptionId: nil,
        canCancel: false
    )
}

extension ChatRenderPayload {
    static let empty = ChatRenderPayload(
        chatId: "",
        revision: 0,
        startIndex: 0,
        endIndex: 0,
        totalItems: 0,
        hasOlder: false,
        isHibernatedPreview: false,
        isLoading: true,
        errorMessage: nil,
        slots: .empty,
        derived: .empty,
        rows: []
    )
}

extension GroupedRow: Identifiable {
    var id: String {
        switch self {
        case .user(let item): item.id
        case .assistant(let item): item.id
        case .workGroup(let group): group.id
        case .singleThought(let item): item.id
        case .singleToolCall(let item): item.id
        case .turnDiffRollup(let rollup): rollup.id
        case .questionAnswer(let item): item.id
        case .notice(let item): item.id
        case .turnStatus(let item): item.id
        case .subagentGroup(let group): group.id
        case .backgroundTaskGroup(let group): group.id
        case .artifact(let item): item.id
        case .turnDivider(let id, _): id
        case .unknown(let id, _): id
        }
    }

    var primaryItemId: String {
        switch self {
        case .user(let item): item.id
        case .assistant(let item): item.id
        case .singleThought(let item): item.id
        case .singleToolCall(let item): item.id
        case .questionAnswer(let item): item.id
        case .notice(let item): item.id
        case .turnStatus(let item): item.id
        case .artifact(let item): item.id
        default: id
        }
    }
}

extension WorkGroupRow: Identifiable {}

extension WorkStep: Identifiable {
    var id: String {
        switch self {
        case .thought(let item): item.id
        case .toolCall(let item): item.id
        case .unknown(let id, _): id
        }
    }
}

extension TurnDiffRollup: Identifiable {}

extension FileDiffSummary: Identifiable {
    var id: String { path }
}

extension SubagentGroupRow: Identifiable {}

extension BackgroundTaskGroupRow: Identifiable {}

extension BlobRef: Identifiable {
    var id: String { blobId }
}

extension HtmlRenderRef: Identifiable {
    var id: String { renderId }
}

extension FileReference: Identifiable {
    var id: String { absolutePath }
}

extension UserMessageItem: Identifiable {}

extension AssistantMessageItem: Identifiable {}

extension ThoughtItem: Identifiable {}

extension ToolDiff: Identifiable {
    var id: String { path }
}

extension ToolCallItem: Identifiable {}

extension QuestionAnswerItem: Identifiable {}

extension NoticeItem: Identifiable {}

extension TurnStatusItem: Identifiable {}

extension SubagentSummary: Identifiable {
    var id: String { subagentId }
}

extension SubagentItem: Identifiable {}

extension SubagentStatus {
    var isActive: Bool {
        switch self {
        case .pending, .running: true
        case .idle, .completed, .failed, .stopped, .unknown: false
        }
    }
}

extension BackgroundTaskStatus {
    var isActive: Bool {
        switch self {
        case .pending, .running, .stopping: true
        case .completed, .failed, .stopped, .unknown: false
        }
    }
}

extension RewindScope {
    var coreScope: NiuMaDevCore.RewindScope? {
        switch self {
        case .conversationOnly: .conversationOnly
        case .filesOnly: .filesOnly
        case .conversationAndFiles: .conversationAndFiles
        case .unknown: nil
        }
    }
}

extension BackgroundTaskItem: Identifiable {}

extension BackgroundTask: Identifiable {
    var id: String { taskId }
}

extension ArtifactItem: Identifiable {}

extension ConfigSelectOption: Identifiable {
    var id: String { value }
}

extension ChatConfigOption: Identifiable {
    var isModelOption: Bool {
        if optionCategory == .model {
            return true
        }
        return category?.lowercased() == "model" || id.lowercased() == "model"
    }

    var isThoughtLevelOption: Bool {
        if optionCategory == .thoughtLevel {
            return true
        }
        if category?.lowercased() == "thought_level" {
            return true
        }

        let loweredId = id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return loweredId == "thought_level"
            || loweredId == "reasoning_effort"
            || loweredId == "effort"
    }

    var currentOptionLabel: String {
        options.first { $0.value == currentValue }?.name ?? currentValue
    }
}

extension SlashCommand: Identifiable {
    var id: String { "\(commandType.rawValue):\(name)" }
}

extension PlanStep: Identifiable {
    var id: String { "\(status.rawValue)-\(content)" }
}

extension PermissionOption: Identifiable {
    var id: String { optionId }
}

extension PermissionPrompt: Identifiable {
    var id: String { permissionRequestId }
}

extension QuestionOption: Identifiable {}

extension QuestionField: Identifiable {}

extension QuestionPrompt: Identifiable {
    var id: String { questionRequestId }

    var blocksTurn: Bool {
        deliveryMode != .async && source != .asyncMessage
    }
}

extension UrlPrompt: Identifiable {
    var id: String { elicitationRequestId }
}

extension ContextUsage {
    var fraction: Double {
        guard windowTokens > 0 else { return 0 }
        return min(1.0, Double(usedTokens) / Double(windowTokens))
    }

    var percentInt: Int {
        Int((fraction * 100.0).rounded())
    }
}

extension QueuedPromptItem: Identifiable {}

extension RewindCapabilities {
    var any: Bool { conversation || files }
}

extension ViewSlots {
    var isWorking: Bool {
        switch phase {
        case .starting, .replaying, .prompting, .awaitingPermission, .cancelling:
            true
        case .idle, .ready, .authRequired, .error, .closed, .unknown:
            false
        }
    }

    var needsAttention: Bool {
        phase == .awaitingPermission
            || !pendingPermissions.isEmpty
            || (pendingQuestions?.contains { $0.blocksTurn } ?? false)
            || !(pendingUrlElicitations?.isEmpty ?? true)
            || (latestPlanArtifact?.requestFeedback == true
                && latestPlanArtifact?.status == .awaitingReview)
    }

    var hasActivePlan: Bool {
        plan.contains { $0.status != .completed }
    }

    static let empty = ViewSlots(
        phase: .idle,
        title: "",
        configOptions: [],
        commands: [],
        plan: [],
        pendingPermissions: []
    )
}

extension OutlineEntry: Identifiable {
    var id: String { itemId }
}

struct DiffSheetInput: Identifiable {
    let id = UUID()
    let title: String
    let diffs: [ToolDiffPayload]
    let initialIndex: Int
    var itemIds: [String?] = []
    var onLoadDiff: (@Sendable (String, String) async throws -> ToolDiffPayload)?

    func itemId(at index: Int) -> String? {
        guard index >= 0, index < itemIds.count else { return nil }
        return itemIds[index]
    }
}

import Foundation

// Swift Codable mirrors for JSON payloads emitted by `nmd_mobile::chat` and `nmd_protocol::chat`.

struct ChatRenderPayload: Decodable {
    let chatId: String
    let revision: UInt64
    let startIndex: Int
    let endIndex: Int
    let totalItems: Int
    let hasOlder: Bool
    let isHibernatedPreview: Bool
    let isLoading: Bool
    let errorMessage: String?
    let slots: ViewSlotsPayload
    let rows: [MobileGroupedRow]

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
        rows: []
    )
}

struct SubagentRenderPayload: Decodable {
    let subagentId: String
    let summary: SubagentSummaryPayload?
    let hasOlder: Bool
    let isLoading: Bool
    let errorMessage: String?
    let rows: [MobileGroupedRow]
}

enum MobileGroupedRow: Decodable, Identifiable {
    case user(UserMessagePayload)
    case assistant(AssistantMessagePayload)
    case workGroup(WorkGroupPayload)
    case singleThought(ThoughtPayload)
    case singleToolCall(ToolCallPayload)
    case turnDiffRollup(TurnDiffRollupPayload)
    case questionAnswer(QuestionAnswerPayload)
    case notice(NoticePayload)
    case turnStatus(TurnStatusPayload)
    case subagentGroup(SubagentGroupPayload)
    case backgroundTaskGroup(BackgroundTaskGroupPayload)
    case artifact(ArtifactItemPayload)
    case turnDivider(id: String, turn: UInt32)
    case unknown(id: String, kind: String)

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

    private enum CodingKeys: String, CodingKey {
        case kind
        case item
        case id
        case turn
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)

        switch kind {
        case "user":
            self = .user(try container.decode(UserMessagePayload.self, forKey: .item))
        case "assistant":
            self = .assistant(try container.decode(AssistantMessagePayload.self, forKey: .item))
        case "work_group":
            self = .workGroup(try WorkGroupPayload(from: decoder))
        case "single_thought":
            self = .singleThought(try container.decode(ThoughtPayload.self, forKey: .item))
        case "single_tool_call":
            self = .singleToolCall(try container.decode(ToolCallPayload.self, forKey: .item))
        case "turn_diff_rollup":
            self = .turnDiffRollup(try TurnDiffRollupPayload(from: decoder))
        case "question_answer":
            self = .questionAnswer(try container.decode(QuestionAnswerPayload.self, forKey: .item))
        case "notice":
            self = .notice(try container.decode(NoticePayload.self, forKey: .item))
        case "turn_status":
            self = .turnStatus(try container.decode(TurnStatusPayload.self, forKey: .item))
        case "subagent_group":
            self = .subagentGroup(try SubagentGroupPayload(from: decoder))
        case "background_task_group":
            self = .backgroundTaskGroup(try BackgroundTaskGroupPayload(from: decoder))
        case "artifact":
            self = .artifact(try container.decode(ArtifactItemPayload.self, forKey: .item))
        case "turn_divider":
            let id = try container.decode(String.self, forKey: .id)
            let turn = try container.decode(UInt32.self, forKey: .turn)
            self = .turnDivider(id: id, turn: turn)
        default:
            let id = (try? container.decode(String.self, forKey: .id)) ?? UUID().uuidString
            self = .unknown(id: id, kind: kind)
        }
    }
}

struct WorkGroupPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let isStreaming: Bool
    let completedCount: Int
    let failedCount: Int
    let activePreview: String?
    let steps: [WorkStepPayload]
}

enum WorkStepPayload: Decodable, Identifiable {
    case thought(ThoughtPayload)
    case toolCall(ToolCallPayload)
    case unknown(id: String, kind: String)

    var id: String {
        switch self {
        case .thought(let item): item.id
        case .toolCall(let item): item.id
        case .unknown(let id, _): id
        }
    }

    private enum CodingKeys: String, CodingKey {
        case kind
        case item
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)

        switch kind {
        case "thought":
            self = .thought(try container.decode(ThoughtPayload.self, forKey: .item))
        case "tool_call":
            self = .toolCall(try container.decode(ToolCallPayload.self, forKey: .item))
        default:
            self = .unknown(id: UUID().uuidString, kind: kind)
        }
    }
}

struct TurnDiffRollupPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let totalAdded: UInt32
    let totalDeleted: UInt32
    let partial: Bool
    let files: [MobileFileDiffSummary]
}

struct MobileFileDiffSummary: Decodable, Identifiable {
    var id: String { path }

    let path: String
    let changeType: String
    let added: UInt32
    let deleted: UInt32
    let truncated: Bool
    let diff: ToolDiffPayload
}

struct SubagentGroupPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let items: [SubagentItemPayload]
}

struct BackgroundTaskGroupPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let items: [BackgroundTaskItemPayload]
}

struct DiffResultPayload: Decodable {
    let lines: [MobileDiffLine]
    let unifiedPatch: String
}

struct MobileDiffLine: Decodable, Identifiable {
    let id = UUID()
    let lineType: String
    let oldLine: UInt32?
    let newLine: UInt32?
    let text: String

    private enum CodingKeys: String, CodingKey {
        case lineType
        case oldLine
        case newLine
        case text
    }
}

struct BlobRefPayload: Codable, Identifiable, Hashable {
    var id: String { blobId }

    let blobId: String
    let mediaType: String
    let byteLength: UInt64
}

struct HtmlRenderRefPayload: Codable, Identifiable, Hashable {
    var id: String { renderId }

    let renderId: String
    let title: String
    let height: UInt32
    let byteLength: UInt64
}

struct FileReferencePayload: Codable, Identifiable, Hashable {
    var id: String { absolutePath }

    let relativePath: String
    let absolutePath: String
    let referenceType: String
}

struct UserMessagePayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let text: String
    let attachments: [BlobRefPayload]
    let references: [FileReferencePayload]?
    let createdAtMs: UInt64
}

struct AssistantMessagePayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let text: String
    let images: [BlobRefPayload]?
    let streaming: Bool
    let createdAtMs: UInt64
}

struct ThoughtPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let text: String
    let streaming: Bool
    let createdAtMs: UInt64
}

struct ToolLocationPayload: Decodable, Hashable {
    let path: String
    let line: UInt32?
}

struct ToolDiffHunkPayload: Codable, Hashable {
    let oldStart: UInt32
    let oldCount: UInt32
    let newStart: UInt32
    let newCount: UInt32
    let omittedBefore: UInt32?
    let lines: [String]
}

struct PrecomputedToolDiffPayload: Codable, Hashable {
    let added: UInt32
    let deleted: UInt32
    let contentHash: String
    let hunks: [ToolDiffHunkPayload]

    private enum CodingKeys: String, CodingKey {
        case added
        case deleted
        case contentHash
        case hunks
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        added = try container.decode(UInt32.self, forKey: .added)
        deleted = try container.decode(UInt32.self, forKey: .deleted)

        if let str = try? container.decode(String.self, forKey: .contentHash) {
            contentHash = str
        } else {
            contentHash = String(try container.decode(UInt64.self, forKey: .contentHash))
        }

        hunks = try container.decode([ToolDiffHunkPayload].self, forKey: .hunks)
    }
}

struct ToolDiffPayload: Codable, Identifiable, Hashable {
    var id: String { path }

    let path: String
    let oldText: String?
    let newText: String
    let changeType: String?
    let truncated: Bool?
    let precomputed: PrecomputedToolDiffPayload?
}

struct ToolCallPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let toolCallId: String
    let name: String
    let title: String
    let toolType: String
    let status: String
    let locations: [ToolLocationPayload]
    let diffs: [ToolDiffPayload]?
    let images: [BlobRefPayload]?
    let htmlRender: HtmlRenderRefPayload?
    let inputText: String?
    let outputText: String?
    let exitCode: Int32?
    let createdAtMs: UInt64
}

struct QuestionAnswerReceiptEntryPayload: Decodable {
    let question: String
    let answer: String
    let skipped: Bool?
}

struct QuestionAnswerPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let requestType: String
    let title: String?
    let entries: [QuestionAnswerReceiptEntryPayload]
    let outcome: String
    let url: String?
    let displayHost: String?
    let createdAtMs: UInt64
}

struct NoticePayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let level: String
    let noticeType: String?
    let message: String
    let createdAtMs: UInt64
}

struct TurnStatusPayload: Decodable, Identifiable {
    let id: String
    let turn: UInt32
    let status: String
    let startedAtMs: UInt64
    let endedAtMs: UInt64
    let durationMs: UInt64
    let plan: [PlanStepPayload]?
    let createdAtMs: UInt64
}

struct SubagentOperationPayload: Decodable, Hashable {
    let toolName: String
    let summary: String?
}

struct SubagentSummaryPayload: Decodable, Identifiable, Hashable {
    var id: String { subagentId }

    let subagentId: String
    let parentSubagentId: String?
    let turn: UInt32
    let label: String
    let agentType: String?
    let model: String?
    let effort: String?
    let status: String
    let startedAtMs: UInt64
    let settledAtMs: UInt64?
    let tokens: UInt64?
    let toolCount: UInt32?
    let currentOperation: SubagentOperationPayload?
    let lastMessage: String?
    let error: String?
    let isBackground: Bool?
    let canStop: Bool?
    let hasTranscript: Bool?
}

struct SubagentItemPayload: Decodable, Identifiable, Hashable {
    let id: String
    let subagentId: String
    let parentSubagentId: String?
    let turn: UInt32
    let label: String
    let agentType: String?
    let model: String?
    let effort: String?
    let status: String
    let startedAtMs: UInt64
    let settledAtMs: UInt64?
    let tokens: UInt64?
    let toolCount: UInt32?
    let currentOperation: SubagentOperationPayload?
    let lastMessage: String?
    let error: String?
    let isBackground: Bool?
    let canStop: Bool?
    let hasTranscript: Bool?
    let createdAtMs: UInt64
}

func isBackgroundTaskActiveStatus(_ status: String) -> Bool {
    status == "pending" || status == "running" || status == "stopping"
}

struct BackgroundTaskItemPayload: Decodable, Identifiable, Hashable {
    let id: String
    let turn: UInt32
    let taskId: String
    let groupId: String
    let taskType: String
    let label: String
    let command: String?
    let cwd: String?
    let status: String
    let startedAtMs: UInt64
    let settledAtMs: UInt64?
    let durationMs: UInt64?
    let exitCode: Int32?
    let progress: String?
    let summary: String?
    let error: String?
    let outputPreview: String?
    let canStop: Bool?
    let hasOutput: Bool?
    let createdAtMs: UInt64
}

struct BackgroundTaskPayload: Decodable, Identifiable, Hashable {
    var id: String { taskId }

    let taskId: String
    let groupId: String
    let turn: UInt32
    let taskType: String
    let label: String
    let command: String?
    let cwd: String?
    let status: String
    let startedAtMs: UInt64
    let settledAtMs: UInt64?
    let durationMs: UInt64?
    let exitCode: Int32?
    let progress: String?
    let summary: String?
    let error: String?
    let outputPreview: String?
    let canStop: Bool?
    let hasOutput: Bool?
    let isDaemon: Bool?
}

struct BackgroundTaskOutputChunkPayload: Decodable, Identifiable {
    let id = UUID()
    let text: String
    let channel: String?
    let atMs: UInt64?
    let gapBefore: Bool?

    private enum CodingKeys: String, CodingKey {
        case text
        case channel
        case atMs
        case gapBefore
    }
}

struct BackgroundTaskOutputSnapshotPayload: Decodable {
    let sessionId: String
    let taskId: String
    let summary: BackgroundTaskPayload
    let chunks: [BackgroundTaskOutputChunkPayload]
    let truncated: Bool
    let streaming: Bool
    let canRefresh: Bool?
}

struct ArtifactItemPayload: Decodable, Identifiable, Hashable {
    let id: String
    let turn: UInt32
    let artifactId: String
    let artifactType: String
    let title: String
    let summary: String?
    let path: String?
    let requestFeedback: Bool
    let status: String
    let createdAtMs: UInt64
}

struct ConfigSelectOptionPayload: Decodable, Identifiable, Hashable {
    var id: String { value }

    let value: String
    let name: String
    let description: String?
    let isCustom: Bool?
    let isFavorite: Bool?
    let isElevatedPermission: Bool?
}

struct ChatConfigOptionPayload: Decodable, Identifiable, Hashable {
    let id: String
    let name: String
    let optionCategory: String?
    let category: String?
    let description: String?
    let type: String
    let currentValue: String
    let options: [ConfigSelectOptionPayload]

    var isModelOption: Bool {
        if optionCategory?.lowercased() == "model" {
            return true
        }
        return category?.lowercased() == "model" || id.lowercased() == "model"
    }

    var isThoughtLevelOption: Bool {
        if optionCategory?.lowercased() == "thought_level" {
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

struct SlashCommandPayload: Decodable, Identifiable, Hashable {
    var id: String { "\(commandType):\(name)" }

    let name: String
    let description: String
    let commandType: String
    let argumentHint: String?
    let path: String?
}

struct PlanStepPayload: Decodable, Identifiable, Hashable {
    var id: String { "\(status)-\(content)" }

    let content: String
    let status: String
    let priority: String?
}

struct McpPermissionTargetPayload: Decodable, Hashable {
    let serverName: String
    let toolName: String?
}

struct PermissionOptionPayload: Decodable, Identifiable, Hashable {
    var id: String { optionId }

    let optionId: String
    let name: String
    let optionType: String
    let warning: String?
}

struct PermissionPromptPayload: Decodable, Identifiable, Hashable {
    var id: String { permissionRequestId }

    let permissionRequestId: String
    let toolCallId: String
    let title: String
    let toolType: String
    let isQuestion: Bool
    let rawInputPreview: String?
    let options: [PermissionOptionPayload]
    let subagentId: String?
    let subagentLabel: String?
    let mcpTarget: McpPermissionTargetPayload?
}

struct QuestionOptionPayload: Decodable, Identifiable, Hashable {
    let id: String
    let label: String
    let description: String?
    let recommended: Bool?
}

struct QuestionFieldPayload: Decodable, Identifiable, Hashable {
    let id: String
    let header: String?
    let prompt: String
    let inputType: String
    let options: [QuestionOptionPayload]
    let required: Bool
    let allowOther: Bool
    let otherFieldId: String?
    let otherPlaceholder: String?
    let defaultValue: String?
    let minLength: UInt32?
    let minItems: UInt32?
    let maxItems: UInt32?
}

struct QuestionPromptPayload: Decodable, Identifiable, Hashable {
    var id: String { questionRequestId }

    let questionRequestId: String
    let source: String
    let deliveryMode: String?
    let sourceMessageId: String?
    let toolCallId: String?
    let message: String?
    let questions: [QuestionFieldPayload]
    let subagentId: String?
    let subagentLabel: String?

    var blocksTurn: Bool {
        deliveryMode != "async" && source != "async_message"
    }
}

struct UrlPromptPayload: Decodable, Identifiable, Hashable {
    var id: String { elicitationRequestId }

    let elicitationRequestId: String
    let elicitationId: String
    let toolCallId: String?
    let message: String
    let url: String
    let displayHost: String
    let subagentId: String?
    let subagentLabel: String?
}

struct ContextUsagePayload: Decodable, Hashable {
    let usedTokens: UInt64
    let windowTokens: UInt64

    var fraction: Double {
        guard windowTokens > 0 else { return 0 }
        return min(1.0, Double(usedTokens) / Double(windowTokens))
    }

    var percentInt: Int {
        Int((fraction * 100.0).rounded())
    }
}

struct QueuedPromptPayload: Decodable, Identifiable, Hashable {
    let id: String
    let text: String
    let attachments: [BlobRefPayload]
    let references: [FileReferencePayload]?
    let createdAtMs: UInt64
    let editing: Bool?
}

struct ChatTurnMetricsPayload: Decodable, Hashable {
    let turn: UInt32
    let ttftMs: UInt64?
    let apiTtftMs: UInt64?
    let cacheHitRate: Double?
    let cachedReadTokens: UInt64?
    let cacheWriteTokens: UInt64?
    let totalInputTokens: UInt64?
    let outputTokens: UInt64?
    let generationMs: UInt64?
    let tokensPerSec: Double?
    let tokensPerSecEstimated: Bool
    let streaming: Bool
    let updatedAtMs: UInt64
}

struct RewindCapabilitiesPayload: Decodable, Hashable {
    let conversation: Bool
    let files: Bool

    var any: Bool { conversation || files }
}

struct ViewSlotsPayload: Decodable {
    let phase: String
    let title: String
    let configOptions: [ChatConfigOptionPayload]
    let commands: [SlashCommandPayload]
    let plan: [PlanStepPayload]
    let pendingPermissions: [PermissionPromptPayload]
    let pendingQuestions: [QuestionPromptPayload]?
    let pendingUrlElicitations: [UrlPromptPayload]?
    let usage: ContextUsagePayload?
    let turnMetrics: ChatTurnMetricsPayload?
    let lastError: String?
    let supportsImages: Bool?
    let queuedPrompts: [QueuedPromptPayload]?
    let queuePausedReason: String?
    let steeringMode: String?
    let activeTurnStartedAtMs: UInt64?
    let lastModelActivityAtMs: UInt64?
    let subagents: [SubagentSummaryPayload]?
    let backgroundTasks: [BackgroundTaskPayload]?
    let latestPlanArtifact: ArtifactItemPayload?
    let canBackgroundTools: Bool?
    let rewindCapabilities: RewindCapabilitiesPayload?

    var isWorking: Bool {
        phase == "starting"
            || phase == "replaying"
            || phase == "prompting"
            || phase == "awaiting_permission"
            || phase == "cancelling"
    }

    var needsAttention: Bool {
        phase == "awaiting_permission"
            || !pendingPermissions.isEmpty
            || (pendingQuestions?.contains { $0.blocksTurn } ?? false)
            || !(pendingUrlElicitations?.isEmpty ?? true)
            || (latestPlanArtifact?.requestFeedback == true
                && latestPlanArtifact?.status == "awaiting_review")
    }

    var hasActivePlan: Bool {
        plan.contains { $0.status != "completed" }
    }

    static let empty = ViewSlotsPayload(
        phase: "idle",
        title: "",
        configOptions: [],
        commands: [],
        plan: [],
        pendingPermissions: [],
        pendingQuestions: nil,
        pendingUrlElicitations: nil,
        usage: nil,
        turnMetrics: nil,
        lastError: nil,
        supportsImages: nil,
        queuedPrompts: nil,
        queuePausedReason: nil,
        steeringMode: nil,
        activeTurnStartedAtMs: nil,
        lastModelActivityAtMs: nil,
        subagents: nil,
        backgroundTasks: nil,
        latestPlanArtifact: nil,
        canBackgroundTools: nil,
        rewindCapabilities: nil
    )
}

struct OutlineEntryPayload: Decodable, Identifiable, Hashable {
    var id: String { itemId }

    let itemId: String
    let seq: Int
    let turn: UInt32
    let userPreview: String
    let assistantPreview: String?
    let createdAtMs: UInt64
}

struct ConversationOutlinePayload: Decodable {
    let sessionId: String
    let totalItems: Int
    let entries: [OutlineEntryPayload]
}

struct DiffSheetInput: Identifiable {
    let id = UUID()
    let title: String
    let diffs: [ToolDiffPayload]
    let initialIndex: Int
}

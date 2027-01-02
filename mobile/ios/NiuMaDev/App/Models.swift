import Foundation
import SwiftUI
import os

import NiuMaDevCore

private let payloadDecodeLogger = Logger(
    subsystem: Bundle.main.bundleIdentifier ?? "io.f32.niumadev",
    category: "ProtocolDecode"
)

func decodeJsonOrLog<T: Decodable>(
    _ type: T.Type,
    from raw: String,
    context: String
) -> T? {
    guard let data = raw.data(using: .utf8) else {
        payloadDecodeLogger.error("UTF-8 conversion failed for \(context, privacy: .public)")
        return nil
    }

    return decodeJsonOrLog(type, from: data, context: context)
}

func decodeJsonOrLog<T: Decodable>(
    _ type: T.Type,
    from data: Data,
    context: String
) -> T? {
    do {
        return try JSONDecoder().decode(type, from: data)
    } catch {
        payloadDecodeLogger.error(
            "JSON decode failed for \(context, privacy: .public) (\(String(describing: type), privacy: .public)): \(error.localizedDescription, privacy: .public)"
        )
        return nil
    }
}

enum RootTab: String, CaseIterable, Identifiable {
    case chats
    case bots

    var id: String { rawValue }
}

enum HomeTitleStatus: Equatable {
    case idle
    case connecting
    case updating

    var label: String? {
        switch self {
        case .idle: nil
        case .connecting: tr("Connecting...")
        case .updating: tr("Updating...")
        }
    }
}

struct ChatRoute: Hashable, Identifiable {
    let hostId: String
    let chatId: String

    var id: String { "\(hostId)/\(chatId)" }
}

enum HostFoldState: Int {
    case expanded = 0
    case collapsed = 1

    var isExpanded: Bool {
        self == .expanded
    }

    func toggled() -> HostFoldState {
        self == .expanded ? .collapsed : .expanded
    }
}

extension WorkspaceRecord: @retroactive Identifiable {}

extension ProviderRecord: @retroactive Identifiable {}

extension ChatSummaryRecord: @retroactive Identifiable {
    public var id: String { "\(hostId)/\(chatId)" }
}

extension BotRecord: @retroactive Identifiable {
    public var id: String { "\(hostId)/\(botId)" }
}

enum HostConnectionKind: Hashable {
    case lan
    case relay
    case offline
}

enum HostStatus: Decodable, Hashable {
    case disconnected
    case connecting
    case reconnecting
    case onlineLan
    case onlineRelay
    case offline
    case refused
    case versionMismatch(hostMajor: UInt8)
    case unreachable(message: String)

    private enum CodingKeys: String, CodingKey {
        case kind
        case hostMajor
        case message
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)

        switch kind {
        case "disconnected": self = .disconnected
        case "connecting": self = .connecting
        case "reconnecting": self = .reconnecting
        case "online_lan": self = .onlineLan
        case "online_relay": self = .onlineRelay
        case "offline": self = .offline
        case "refused": self = .refused
        case "version_mismatch":
            self = .versionMismatch(hostMajor: try container.decode(UInt8.self, forKey: .hostMajor))
        case "unreachable":
            self = .unreachable(message: try container.decode(String.self, forKey: .message))
        default:
            self = .disconnected
        }
    }

    var connectionKind: HostConnectionKind {
        switch self {
        case .onlineLan:
            .lan
        case .onlineRelay:
            .relay
        case .disconnected, .connecting, .reconnecting, .offline, .refused, .versionMismatch, .unreachable:
            .offline
        }
    }

    var isOnline: Bool {
        switch self {
        case .onlineLan, .onlineRelay:
            return true
        default:
            return false
        }
    }

    var isConnecting: Bool {
        switch self {
        case .connecting, .reconnecting:
            return true
        default:
            return false
        }
    }

    var label: String {
        switch self {
        case .onlineLan: tr("LAN")
        case .onlineRelay: tr("Relay")
        case .connecting: tr("Connecting")
        case .reconnecting: tr("Reconnecting")
        case .offline: tr("Offline")
        case .disconnected: tr("Disconnected")
        case .refused: tr("Revoked")
        case .versionMismatch(let major): tr("Incompatible (v%d)", Int(major))
        case .unreachable: tr("Unreachable")
        }
    }

    var color: Color {
        switch self {
        case .onlineLan, .onlineRelay: Theme.online
        case .connecting, .reconnecting: Theme.attention
        case .refused, .versionMismatch, .unreachable: Theme.danger
        case .offline, .disconnected: Theme.offline
        }
    }

    var needsRetry: Bool {
        switch self {
        case .offline, .disconnected, .unreachable, .reconnecting:
            return true
        default:
            return false
        }
    }

    func statusHint(hostName: String) -> String {
        switch self {
        case .refused:
            tr("This device was revoked on the host. Forget and pair again.")
        case .versionMismatch(let major):
            tr("Host uses protocol v%d. Update NiuMaDev to match.", Int(major))
        case .unreachable(let msg):
            msg
        case .connecting, .reconnecting:
            tr("Connecting to %@...", hostName)
        default:
            tr("Host is currently offline.")
        }
    }
}

struct PairedHostRecordView: Decodable, Identifiable, Hashable {
    var id: String { hostId }

    let hostId: String
    let formattedHostId: String
    let hostName: String
    let platform: RemoteDevicePlatform
    let appVersion: String
    let lanAddresses: [String]
    let relayUrl: String?
    let relayFallbackUrls: [String]
    let status: HostStatus
    let isSyncing: Bool
    let botsEnabled: Bool
    let hasMoreChats: Bool
    let pairedAtMs: UInt64
    let lastConnectedAtMs: UInt64

    private enum CodingKeys: String, CodingKey {
        case hostId
        case formattedHostId
        case hostName
        case platform
        case appVersion
        case lanAddresses
        case relayUrl
        case relayFallbackUrls
        case status
        case isSyncing
        case botsEnabled
        case hasMoreChats
        case pairedAtMs
        case lastConnectedAtMs
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.hostId = try container.decode(String.self, forKey: .hostId)
        self.formattedHostId = try container.decode(String.self, forKey: .formattedHostId)
        self.hostName = try container.decode(String.self, forKey: .hostName)
        self.platform = try container.decode(RemoteDevicePlatform.self, forKey: .platform)
        self.appVersion = try container.decode(String.self, forKey: .appVersion)
        self.lanAddresses = try container.decode([String].self, forKey: .lanAddresses)

        self.relayUrl = try container.decodeIfPresent(String.self, forKey: .relayUrl)
        self.relayFallbackUrls = try container.decode([String].self, forKey: .relayFallbackUrls)
        self.status = try container.decode(HostStatus.self, forKey: .status)
        self.isSyncing = try container.decode(Bool.self, forKey: .isSyncing)
        self.botsEnabled = try container.decodeIfPresent(Bool.self, forKey: .botsEnabled) ?? false
        self.hasMoreChats = try container.decodeIfPresent(Bool.self, forKey: .hasMoreChats) ?? false
        self.pairedAtMs = try container.decode(UInt64.self, forKey: .pairedAtMs)
        self.lastConnectedAtMs = try container.decode(UInt64.self, forKey: .lastConnectedAtMs)
    }
}

struct FeedChatSummary: Decodable, Hashable {
    let chatId: String
    let displayTitle: String
    let isWorking: Bool
    let needsAttention: Bool
    let hasUnread: Bool
    let activeSubagentCount: UInt32
    let activeBgTaskCount: UInt32
    let latestPreview: String?
    let updatedAtMs: UInt64
}

typealias FeedBlocker = RemoteFeedBlocker

struct FeedEntryRecord: Decodable, Identifiable, Hashable {
    var id: String { "\(hostId)/\(chat.chatId)" }

    let hostId: String
    let hostName: String
    let workspaceName: String
    let providerName: String
    let bucket: ChatFeedBucket
    let chat: FeedChatSummary
    let blocker: FeedBlocker?
}

struct RemoteFsEntryItem: Decodable, Identifiable, Hashable {
    var id: String { relativePath }

    let name: String
    let relativePath: String
    let kind: String
    let byteLength: UInt64
    let modifiedAtMs: UInt64?
    let readonly: Bool

    var isDirectory: Bool { kind == "directory" }

    private enum CodingKeys: String, CodingKey {
        case name
        case relativePath
        case kind
        case byteLength
        case modifiedAtMs
        case readonly
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.name = try container.decode(String.self, forKey: .name)
        self.relativePath = try container.decode(String.self, forKey: .relativePath)
        self.kind = try container.decode(String.self, forKey: .kind)
        self.byteLength = try container.decode(UInt64.self, forKey: .byteLength)
        self.modifiedAtMs = try container.decodeIfPresent(UInt64.self, forKey: .modifiedAtMs)
        self.readonly = try container.decodeIfPresent(Bool.self, forKey: .readonly) ?? false
    }
}

struct RemoteFsListResponse: Decodable, Hashable {
    let workspaceId: String
    let relativePath: String
    let entries: [RemoteFsEntryItem]
    let truncated: Bool

    private enum CodingKeys: String, CodingKey {
        case workspaceId
        case relativePath
        case entries
        case truncated
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.workspaceId = try container.decode(String.self, forKey: .workspaceId)
        self.relativePath = try container.decode(String.self, forKey: .relativePath)
        self.entries = try container.decode([RemoteFsEntryItem].self, forKey: .entries)
        self.truncated = try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
    }
}

struct RemoteFsReadTextResponse: Decodable, Hashable {
    let relativePath: String
    let text: String
    let byteLength: UInt64
    let sha256: String
    let truncated: Bool
    let nextOffsetBytes: UInt64?

    init(
        relativePath: String,
        text: String,
        byteLength: UInt64,
        sha256: String,
        truncated: Bool,
        nextOffsetBytes: UInt64? = nil
    ) {
        self.relativePath = relativePath
        self.text = text
        self.byteLength = byteLength
        self.sha256 = sha256
        self.truncated = truncated
        self.nextOffsetBytes = nextOffsetBytes
    }

    private enum CodingKeys: String, CodingKey {
        case relativePath
        case text
        case byteLength
        case sha256
        case truncated
        case nextOffsetBytes
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.relativePath = try container.decode(String.self, forKey: .relativePath)
        self.text = try container.decode(String.self, forKey: .text)
        self.byteLength = try container.decode(UInt64.self, forKey: .byteLength)
        self.sha256 = try container.decode(String.self, forKey: .sha256)
        self.truncated = try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
        self.nextOffsetBytes = try container.decodeIfPresent(UInt64.self, forKey: .nextOffsetBytes)
    }
}

struct RemoteFsWriteTextResponse: Decodable, Hashable {
    let relativePath: String
    let byteLength: UInt64
    let sha256: String
}

struct RemoteGitFileStatusItem: Decodable, Identifiable, Hashable {
    var id: String { path }

    let path: String
    let indexStatus: String
    let worktreeStatus: String
    let staged: Bool
    let unstaged: Bool
    let untracked: Bool
}

struct RemoteGitStatusResponse: Decodable, Hashable {
    let workspaceId: String
    let isRepo: Bool
    let branch: String?
    let detached: Bool
    let commitShort: String?
    let ahead: UInt32
    let behind: UInt32
    let files: [RemoteGitFileStatusItem]

    private enum CodingKeys: String, CodingKey {
        case workspaceId
        case isRepo
        case branch
        case detached
        case commitShort
        case ahead
        case behind
        case files
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.workspaceId = try container.decode(String.self, forKey: .workspaceId)
        self.isRepo = try container.decode(Bool.self, forKey: .isRepo)
        self.branch = try container.decodeIfPresent(String.self, forKey: .branch)
        self.detached = try container.decodeIfPresent(Bool.self, forKey: .detached) ?? false
        self.commitShort = try container.decodeIfPresent(String.self, forKey: .commitShort)
        self.ahead = try container.decodeIfPresent(UInt32.self, forKey: .ahead) ?? 0
        self.behind = try container.decodeIfPresent(UInt32.self, forKey: .behind) ?? 0
        self.files = try container.decodeIfPresent([RemoteGitFileStatusItem].self, forKey: .files) ?? []
    }
}

struct RemoteGitDiffResponse: Decodable, Hashable {
    let workspaceId: String
    let path: String?
    let staged: Bool
    let diff: String
    let truncated: Bool
    let totalBytes: UInt64
    let nextOffsetBytes: UInt64?

    private enum CodingKeys: String, CodingKey {
        case workspaceId
        case path
        case staged
        case diff
        case truncated
        case totalBytes
        case nextOffsetBytes
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.workspaceId = try container.decode(String.self, forKey: .workspaceId)
        self.path = try container.decodeIfPresent(String.self, forKey: .path)
        self.staged = try container.decode(Bool.self, forKey: .staged)
        self.diff = try container.decode(String.self, forKey: .diff)
        self.truncated = try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
        self.totalBytes = try container.decodeIfPresent(UInt64.self, forKey: .totalBytes) ?? 0
        self.nextOffsetBytes = try container.decodeIfPresent(UInt64.self, forKey: .nextOffsetBytes)
    }
}

struct RemoteGitBranchItem: Decodable, Identifiable, Hashable {
    var id: String { name }

    let name: String
    let current: Bool
    let upstream: String?
}

struct RemoteGitBranchesResponse: Decodable, Hashable {
    let workspaceId: String
    let branches: [RemoteGitBranchItem]
}

struct RemoteGitActionResponse: Decodable, Hashable {
    let ok: Bool
    let stdout: String
    let stderr: String
}

struct WorkspaceToolsTarget: Identifiable, Hashable {
    var id: String { "\(hostId)/\(workspace.id)" }

    let hostId: String
    let hostName: String
    let workspace: WorkspaceRecord
}

struct HostWorkbenchTarget: Identifiable, Hashable {
    var id: String { hostId }

    let hostId: String
    let hostName: String
}

struct RemoteChatSearchHitItem: Decodable, Identifiable, Hashable {
    var id: String { chatId }

    let chatId: String
    let workspaceId: String
    let workspaceName: String
    let title: String
    let snippet: String?
    let matchedTurn: UInt32?
    let matchCount: UInt32
    let updatedAtMs: UInt64
}

struct RemoteGlobalSearchResponse: Decodable, Hashable {
    let query: String
    let hits: [RemoteChatSearchHitItem]
    let backfillPending: Bool

    private enum CodingKeys: String, CodingKey {
        case query
        case hits
        case backfillPending
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.query = try container.decode(String.self, forKey: .query)
        self.hits = try container.decodeIfPresent([RemoteChatSearchHitItem].self, forKey: .hits) ?? []
        self.backfillPending = try container.decodeIfPresent(Bool.self, forKey: .backfillPending) ?? false
    }
}

struct RemoteMcpServerItem: Decodable, Identifiable, Hashable {
    let id: String
    let name: String
    let scope: String
    let workspaceId: String?
    let transport: String
    let command: String?
    let args: [String]
    let url: String?
    let secretEntryCount: UInt32
    let enabled: Bool

    private enum CodingKeys: String, CodingKey {
        case id
        case name
        case scope
        case workspaceId
        case transport
        case command
        case args
        case url
        case secretEntryCount
        case enabled
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try container.decode(String.self, forKey: .id)
        self.name = try container.decode(String.self, forKey: .name)
        self.scope = try container.decode(String.self, forKey: .scope)
        self.workspaceId = try container.decodeIfPresent(String.self, forKey: .workspaceId)
        self.transport = try container.decode(String.self, forKey: .transport)
        self.command = try container.decodeIfPresent(String.self, forKey: .command)
        self.args = try container.decodeIfPresent([String].self, forKey: .args) ?? []
        self.url = try container.decodeIfPresent(String.self, forKey: .url)
        self.secretEntryCount = try container.decodeIfPresent(UInt32.self, forKey: .secretEntryCount) ?? 0
        self.enabled = try container.decode(Bool.self, forKey: .enabled)
    }
}

struct RemoteWorkbenchDiagnosticsResponse: Decodable, Hashable {
    let hostId: String
    let hostName: String
    let appVersion: String
    let protocolVersion: UInt32
    let workspaceCount: UInt32
    let activeChatCount: UInt32
    let totalChatCount: UInt32
    let providerCount: UInt32
    let mcpServerCount: UInt32
    let botCount: UInt32
    let pairedDeviceCount: UInt32
    let connectedDeviceCount: UInt32
}

struct RemotePairedPeerItem: Decodable, Identifiable, Hashable {
    var id: String { deviceId }

    let deviceId: String
    let deviceName: String
    let scopes: [String]
    let connected: Bool

    var isReadOnly: Bool { scopes.isEmpty }
}

extension MobileError {
    var friendlyMessage: String {
        switch self {
        case .InvalidInput(let message): message
        case .NotConnected(let message): message
        case .PairingFailed(let message): message
        case .RpcFailed(let message): message
        case .Storage(let message): message
        case .Internal(let message): message
        }
    }
}

enum RelativeTime {
    static func format(ms: UInt64) -> String {
        guard ms > 0 else { return "" }
        let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000)
        let diff = max(0, Date().timeIntervalSince(date))

        if diff < 60 {
            return tr("just now")
        }
        if diff < 3600 {
            return tr("%dm ago", Int(diff / 60))
        }
        if diff < 86400 {
            return tr("%dh ago", Int(diff / 3600))
        }

        return tr("%dd ago", Int(diff / 86400))
    }

    static func duration(ms: UInt64) -> String {
        if ms < 1000 {
            return "\(ms)ms"
        }

        let secs = Double(ms) / 1000.0

        if secs < 60 {
            return String(format: "%.1fs", secs)
        }

        let mins = Int(secs / 60)
        let rem = Int(secs) % 60
        return "\(mins)m \(rem)s"
    }
}

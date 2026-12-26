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
}

struct PairedHostRecordView: Decodable, Identifiable, Hashable {
    var id: String { hostId }

    let hostId: String
    let formattedHostId: String
    let hostName: String
    let platform: String
    let appVersion: String
    let lanAddresses: [String]
    let relayUrl: String?
    let relayFallbackUrls: [String]
    let status: HostStatus
    let isSyncing: Bool
    let pairedAtMs: UInt64
    let lastConnectedAtMs: UInt64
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

enum FeedBlocker: Decodable, Hashable {
    case permission(requestId: String, toolName: String, title: String, options: [PermissionOptionPayload])
    case question(requestId: String, title: String)
    case urlElicitation(requestId: String, displayHost: String, message: String)
    case artifactReview(artifactId: String, title: String)
    case unknown

    private enum CodingKeys: String, CodingKey {
        case kind
        case requestId
        case toolName
        case title
        case options
        case displayHost
        case message
        case artifactId
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)

        switch kind {
        case "permission":
            self = .permission(
                requestId: try container.decode(String.self, forKey: .requestId),
                toolName: try container.decode(String.self, forKey: .toolName),
                title: try container.decode(String.self, forKey: .title),
                options: try container.decodeIfPresent([PermissionOptionPayload].self, forKey: .options) ?? []
            )
        case "question":
            self = .question(
                requestId: try container.decode(String.self, forKey: .requestId),
                title: try container.decode(String.self, forKey: .title)
            )
        case "url_elicitation":
            self = .urlElicitation(
                requestId: try container.decode(String.self, forKey: .requestId),
                displayHost: try container.decode(String.self, forKey: .displayHost),
                message: try container.decode(String.self, forKey: .message)
            )
        case "artifact_review":
            self = .artifactReview(
                artifactId: try container.decode(String.self, forKey: .artifactId),
                title: try container.decode(String.self, forKey: .title)
            )
        default:
            self = .unknown
        }
    }
}

struct FeedEntryRecord: Decodable, Identifiable, Hashable {
    var id: String { "\(hostId)/\(chat.chatId)" }

    let hostId: String
    let hostName: String
    let workspaceName: String
    let providerName: String
    let bucket: String
    let chat: FeedChatSummary
    let blocker: FeedBlocker?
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

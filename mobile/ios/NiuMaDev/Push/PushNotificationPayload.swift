import Foundation

import NiuMaDevCore

typealias NotificationPushType = RemotePushType

extension RemotePushType {
    var prefersAutoPrompt: Bool {
        switch self {
        case .approvalNeeded, .questionAsked, .artifactReviewNeeded:
            true
        case .turnFinished, .turnFailed, .unknown:
            false
        }
    }
}

/// Resolved target extracted from an APNs notification's `userInfo`.
struct PushNotificationPayload: Equatable {
    let hostId: String
    let chatId: String
    let kind: NotificationPushType?

    var route: ChatRoute {
        ChatRoute(hostId: hostId, chatId: chatId)
    }

    /// Resolves `(hostId, chatId, kind)` from `NotificationService` fields, falling back to
    /// decrypting the raw sealed APNs payload (`h` / `s`) with the shared keychain key if the
    /// service extension did not run or omitted `kind`.
    static func resolve(from userInfo: [AnyHashable: Any]) -> PushNotificationPayload? {
        let injectedHost = (userInfo["host"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let injectedChatId = (userInfo["chatId"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let injectedKind = parseKnownPushType(userInfo["pushType"] as? String)

        if let host = injectedHost, !host.isEmpty,
           let chatId = injectedChatId, !chatId.isEmpty {
            let resolvedKind: NotificationPushType?

            if let injectedKind {
                resolvedKind = injectedKind
            } else if let sealedHost = userInfo["h"] as? String,
                      let sealed = userInfo["s"] as? String,
                      let opened = SealedPushMessage.open(sealed, host: sealedHost) {
                resolvedKind = knownPushType(opened.pushType)
            } else {
                resolvedKind = nil
            }

            return PushNotificationPayload(hostId: host, chatId: chatId, kind: resolvedKind)
        }

        guard let host = userInfo["h"] as? String, !host.isEmpty,
              let sealed = userInfo["s"] as? String, !sealed.isEmpty,
              let opened = SealedPushMessage.open(sealed, host: host),
              !opened.chatId.isEmpty
        else {
            return nil
        }

        return PushNotificationPayload(
            hostId: host,
            chatId: opened.chatId,
            kind: knownPushType(opened.pushType)
        )
    }

    private static func parseKnownPushType(_ raw: String?) -> NotificationPushType? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }

        return knownPushType(NotificationPushType(rawValue: trimmed))
    }

    private static func knownPushType(_ kind: NotificationPushType) -> NotificationPushType? {
        if case .unknown = kind {
            return nil
        }

        return kind
    }
}

/// One-shot directive consumed by `ChatSessionView` when opened via a push notification tap.
struct ChatNotificationDirective: Equatable {
    let id = UUID()
    let route: ChatRoute
    let kind: NotificationPushType?

    var shouldAutoPresentInteraction: Bool {
        guard let kind else { return true }
        return kind.prefersAutoPrompt
    }
}

private enum SealedPushMessage {
    static func open(_ sealed: String, host: String) -> RemotePushPayload? {
        guard let key = PushKeys.rawKey(for: host),
              let plaintextJson = try? decryptPushPayloadJson(
                  sealedB64: sealed,
                  keyBytes: key,
                  hostId: host
              )
        else {
            return nil
        }

        return decodeJsonOrLog(RemotePushPayload.self, from: plaintextJson, context: "pushPayload")
    }
}

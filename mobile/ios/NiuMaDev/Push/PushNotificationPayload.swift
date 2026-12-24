import CryptoKit
import Foundation

/// Push attention type matching `RemotePushType` (`#[serde(rename_all = "snake_case")]`) in Rust.
enum NotificationPushType: String, Hashable {
    case turnFinished = "turn_finished"
    case turnFailed = "turn_failed"
    case approvalNeeded = "approval_needed"
    case questionAsked = "question_asked"
    case artifactReviewNeeded = "artifact_review_needed"

    var prefersAutoPrompt: Bool {
        switch self {
        case .approvalNeeded, .questionAsked, .artifactReviewNeeded:
            true
        case .turnFinished, .turnFailed:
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
        let injectedKind = (userInfo["pushType"] as? String).flatMap(NotificationPushType.init(rawValue:))

        if let host = injectedHost, !host.isEmpty,
           let chatId = injectedChatId, !chatId.isEmpty {
            let resolvedKind: NotificationPushType?

            if let injectedKind {
                resolvedKind = injectedKind
            } else if let sealedHost = userInfo["h"] as? String,
                      let sealed = userInfo["s"] as? String,
                      let opened = SealedPushMessage.open(sealed, host: sealedHost) {
                resolvedKind = NotificationPushType(rawValue: opened.pushType)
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
            kind: NotificationPushType(rawValue: opened.pushType)
        )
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

private struct SealedPushMessage: Decodable {
    let v: Int
    let host: String
    let chatId: String
    let pushType: String

    static func open(_ sealed: String, host: String) -> SealedPushMessage? {
        guard let data = Data(base64Encoded: sealed),
              let key = PushKeys.rawKey(for: host),
              let box = try? ChaChaPoly.SealedBox(combined: data),
              let plaintext = try? ChaChaPoly.open(
                  box,
                  using: SymmetricKey(data: key),
                  authenticating: Data(host.utf8)
              ),
              let message = try? JSONDecoder().decode(SealedPushMessage.self, from: plaintext),
              message.v == 3,
              message.host == host
        else {
            return nil
        }

        return message
    }
}

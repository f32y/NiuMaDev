import CryptoKit
import Foundation
import Security
import UserNotifications

/// Decrypts v3 ChaCha20-Poly1305 sealed push payloads before iOS displays them.
/// Links only Apple system frameworks (zero Rust dependency) to stay within the
/// 24 MiB notification service extension memory budget.
final class NotificationService: UNNotificationServiceExtension {
    private var handler: ((UNNotificationContent) -> Void)?
    private var content: UNMutableNotificationContent?

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler handler: @escaping (UNNotificationContent) -> Void
    ) {
        let content = (request.content.mutableCopy() as? UNMutableNotificationContent)
            ?? UNMutableNotificationContent()
        self.handler = handler
        self.content = content

        if let host = content.userInfo["h"] as? String,
           let sealed = content.userInfo["s"] as? String,
           let message = SealedPush.open(sealed, host: host) {
            content.title = message.title
            content.body = message.body
            content.threadIdentifier = "\(host)/\(message.chatId)"
            content.userInfo["host"] = host
            content.userInfo["chatId"] = message.chatId
            content.userInfo["pushType"] = message.pushType
        }

        handler(content)
    }

    override func serviceExtensionTimeWillExpire() {
        if let handler, let content {
            handler(content)
        }
    }
}

/// Decrypted v3 push payload matching `RemotePushPayload` in `nmd_protocol::remote`.
struct SealedPush: Decodable {
    let v: Int
    let host: String
    let chatId: String
    let pushType: String
    let title: String
    let body: String
    let at: UInt64

    private static let maxSealedPushBytes = 3072
    private static let payloadVersion = 3

    static func open(_ sealed: String, host: String) -> SealedPush? {
        let trimmed = sealed.trimmingCharacters(in: .whitespacesAndNewlines)

        guard trimmed.utf8.count <= maxSealedPushBytes,
              let data = Data(base64Encoded: trimmed),
              let key = PushKeyReader.key(for: host),
              let box = try? ChaChaPoly.SealedBox(combined: data),
              let plaintext = try? ChaChaPoly.open(
                  box,
                  using: SymmetricKey(data: key),
                  authenticating: Data(host.utf8)
              ),
              let message = try? JSONDecoder().decode(SealedPush.self, from: plaintext),
              message.v == payloadVersion,
              message.host == host
        else { return nil }

        return message
    }
}

enum PushKeyReader {
    static func key(for host: String) -> Data? {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "NMDPushKeyGroup") as? String else {
            return nil
        }

        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "push",
            kSecAttrAccount as String: host,
            kSecAttrAccessGroup as String: group,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]

        var result: CFTypeRef?

        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let key = result as? Data,
              key.count == 32
        else { return nil }

        return key
    }
}

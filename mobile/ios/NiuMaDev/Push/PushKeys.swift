import Foundation
import Security

/// Per-host 32-byte ChaCha20-Poly1305 push decryption keys stored in the shared
/// keychain access group so `NiuMaDevNotifications` can open sealed pushes.
enum PushKeys {
    private static let service = "push"

    private static var group: String? {
        Bundle.main.object(forInfoDictionaryKey: "NMDPushKeyGroup") as? String
    }

    static func rawKey(for host: String) -> Data? {
        read(host)
    }

    static func key(for host: String) -> String? {
        if let existing = read(host) {
            return existing.base64EncodedString()
        }

        var bytes = Data(count: 32)

        let status = bytes.withUnsafeMutableBytes { ptr -> OSStatus in
            guard let base = ptr.baseAddress else { return errSecParam }

            return SecRandomCopyBytes(kSecRandomDefault, 32, base)
        }

        guard status == errSecSuccess, let group else { return nil }

        let item: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: host,
            kSecAttrAccessGroup as String: group,
            kSecValueData as String: bytes,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]

        guard SecItemAdd(item as CFDictionary, nil) == errSecSuccess else { return nil }

        return bytes.base64EncodedString()
    }

    static func remove(for host: String) {
        guard let group else { return }

        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: host,
            kSecAttrAccessGroup as String: group,
        ]

        SecItemDelete(query as CFDictionary)
    }

    private static func read(_ host: String) -> Data? {
        guard let group else { return nil }

        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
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

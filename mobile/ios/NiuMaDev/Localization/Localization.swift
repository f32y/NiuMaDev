import Foundation
import SwiftUI

enum AppLanguage: String, CaseIterable, Identifiable {
    case system
    case en
    case zhHans = "zh-Hans"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .system: tr("System")
        case .en: "English"
        case .zhHans: "简体中文"
        }
    }

    var locale: Locale {
        switch self {
        case .system: .autoupdatingCurrent
        case .en: Locale(identifier: "en")
        case .zhHans: Locale(identifier: "zh-Hans")
        }
    }
}

@MainActor
final class LocalizationStore {
    static let shared = LocalizationStore()

    private let defaultsKey = "nmd.appLanguage"

    var language: AppLanguage {
        didSet {
            UserDefaults.standard.set(language.rawValue, forKey: defaultsKey)

            reloadBundle()
        }
    }

    private var activeBundle: Bundle = .main

    private init() {
        let saved = UserDefaults.standard.string(forKey: defaultsKey) ?? AppLanguage.system.rawValue

        self.language = AppLanguage(rawValue: saved) ?? .system

        reloadBundle()
    }

    private func reloadBundle() {
        switch language {
        case .system:
            activeBundle = .main
        case .en:
            activeBundle = bundle(for: "en") ?? .main
        case .zhHans:
            activeBundle = bundle(for: "zh-Hans") ?? .main
        }
    }

    private func bundle(for code: String) -> Bundle? {
        guard let path = Bundle.main.path(forResource: code, ofType: "lproj") else {
            return nil
        }

        return Bundle(path: path)
    }

    func string(_ key: String) -> String {
        activeBundle.localizedString(forKey: key, value: key, table: nil)
    }
}

func tr(_ key: String) -> String {
    if Thread.isMainThread {
        return MainActor.assumeIsolated {
            LocalizationStore.shared.string(key)
        }
    }

    return Bundle.main.localizedString(forKey: key, value: key, table: nil)
}

func tr(_ key: String, _ args: CVarArg...) -> String {
    String(format: tr(key), arguments: args)
}

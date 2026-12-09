import SwiftUI
import UIKit

/// Warm light and dark color tokens matching the desktop NiuMaDev v3 workspace.
enum Theme {
    static let accent = Color(light: 0x7B5A50, dark: 0xC49A8C)
    static let ink = Color(light: 0x1F1B19, dark: 0xF1ECE9)
    static let ink2 = Color(light: 0x4A433F, dark: 0xCFC7C2)
    static let secondary = Color(light: 0x6F6863, dark: 0xA59D98)
    static let tertiary = Color(light: 0x9A938E, dark: 0x7A736E)

    static let canvas = Color(light: 0xF2ECE9, dark: 0x151312)
    static let sheet = Color(light: 0xFAF8F6, dark: 0x1E1B19)
    static let transcriptBackground = Color(light: 0xEFEDEB, dark: 0x171514)
    static let bubble = Color(light: 0xDEDAD7, dark: 0x2E2A27)
    static let rule = Color(light: 0xD3CDC8, dark: 0x3A3532)
    static let rowBackground = Color(light: 0xFFFFFF, lightOpacity: 0.72, dark: 0x24201E, darkOpacity: 1)

    static let onAccent = Color(light: 0xFFFFFF, dark: 0x1F1B19)
    static let card = Color(light: 0xFFFFFF, dark: 0x262220)
    static let fill = Color(light: 0x000000, lightOpacity: 0.06, dark: 0xFFFFFF, darkOpacity: 0.1)

    static let attention = Color(light: 0xB0632E, dark: 0xE08A50)
    static let danger = Color(light: 0xC63C34, dark: 0xF06E66)
    static let online = Color(light: 0x4F9A62, dark: 0x6CC080)
    static let offline = Color(light: 0xB0A8A2, dark: 0x6E6762)
    static let directory = Color(light: 0x1C6EA4, dark: 0x5AA9E0)

    static let diffAddedBg = Color(light: 0x2E8B57, lightOpacity: 0.14, dark: 0x3FB950, darkOpacity: 0.18)
    static let diffDeletedBg = Color(light: 0xC63C34, lightOpacity: 0.14, dark: 0xF85149, darkOpacity: 0.18)
    static let diffAddedText = Color(light: 0x1E6B40, dark: 0x7EE787)
    static let diffDeletedText = Color(light: 0xA82420, dark: 0xFFA198)

    static let codeBackground = Color(light: 0x1F1B19, dark: 0x0C0B0A)
    static let codeText = Color(hex: 0xEFE9E5)
    static let codePrompt = Color(hex: 0xC9A89C)

    static func mono(_ size: CGFloat, weight: Font.Weight = .regular) -> Font {
        .system(size: size, weight: weight, design: .monospaced)
    }
}

enum AppAppearance: String, CaseIterable, Identifiable {
    case system
    case light
    case dark

    var id: String { rawValue }

    var label: String {
        switch self {
        case .system: tr("System")
        case .light: tr("Light")
        case .dark: tr("Dark")
        }
    }

    @MainActor
    func apply() {
        let style: UIUserInterfaceStyle = switch self {
        case .system: .unspecified
        case .light: .light
        case .dark: .dark
        }

        for case let scene as UIWindowScene in UIApplication.shared.connectedScenes {
            for window in scene.windows {
                window.overrideUserInterfaceStyle = style
            }
        }
    }
}

extension Color {
    init(light: UInt32, lightOpacity: Double = 1, dark: UInt32, darkOpacity: Double = 1) {
        self.init(uiColor: UIColor { traits in
            traits.userInterfaceStyle == .dark
                ? UIColor(hex: dark, alpha: darkOpacity)
                : UIColor(hex: light, alpha: lightOpacity)
        })
    }

    init(hex: UInt32, opacity: Double = 1) {
        self.init(
            .sRGB,
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255,
            opacity: opacity
        )
    }
}

extension UIColor {
    convenience init(hex: UInt32, alpha: Double = 1) {
        self.init(
            red: CGFloat((hex >> 16) & 0xFF) / 255,
            green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255,
            alpha: alpha
        )
    }
}

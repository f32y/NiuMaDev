import SwiftUI
import UIKit

/// Pure-white light and true-black OLED dark color tokens with crisp neutral surfaces.
enum Theme {
    static let accent = Color(light: 0x8C5A3C, dark: 0xB07D56)
    static let ink = Color(light: 0x0F0F12, dark: 0xF5F5F7)
    static let transcriptInk = Color(light: 0x141418, dark: 0xE6E6EB)
    static let ink2 = Color(light: 0x3A3A40, dark: 0xD1D1D6)
    static let secondary = Color(light: 0x6E6E73, dark: 0x8E8E93)
    static let tertiary = Color(light: 0x98989F, dark: 0x636366)

    static let canvas = Color(light: 0xFFFFFF, dark: 0x000000)
    static let sheet = Color(light: 0xF7F7F9, dark: 0x161618)
    static let transcriptBackground = Color(light: 0xFFFFFF, dark: 0x000000)
    static let bubble = Color(light: 0xF2F2F5, dark: 0x1D1D20)
    static let rule = Color(light: 0xE5E5EA, dark: 0x26262A)
    static let rowBackground = Color(light: 0xF5F5F7, dark: 0x111113)

    static let onAccent = Color(light: 0xFFFFFF, dark: 0xFFFFFF)
    static let card = Color(light: 0xF5F5F7, dark: 0x111113)
    static let fill = Color(light: 0x000000, lightOpacity: 0.05, dark: 0xFFFFFF, darkOpacity: 0.09)
    static let inlineCodeBg = Color(light: 0x000000, lightOpacity: 0.06, dark: 0x26262A, darkOpacity: 1.0)

    static let attention = Color(light: 0xD97706, dark: 0xF59E0B)
    static let danger = Color(light: 0xDC2626, dark: 0xFF453A)
    static let online = Color(light: 0x16A34A, dark: 0x32D74B)
    static let offline = Color(light: 0x98989F, dark: 0x52525B)
    static let directory = Color(light: 0x8C5A3C, dark: 0xC4926B)

    static let diffAddedBg = Color(light: 0x16A34A, lightOpacity: 0.12, dark: 0x2EA043, darkOpacity: 0.22)
    static let diffDeletedBg = Color(light: 0xDC2626, lightOpacity: 0.12, dark: 0xF85149, darkOpacity: 0.22)
    static let diffAddedText = Color(light: 0x15803D, dark: 0x56D364)
    static let diffDeletedText = Color(light: 0xB91C1C, dark: 0xFF7B72)

    static let codeBackground = Color(light: 0x161619, dark: 0x17171A)
    static let codeText = Color(hex: 0xE6E6EB)
    static let codePrompt = Color(hex: 0x9A9AA4)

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

import SwiftUI
import UIKit

/// Color tokens aligned with Desktop default neutral surfaces and Cobalt Blue accent.
enum Theme {
    static let accent = Color(light: 0x2F75C3, dark: 0x2F71E3)
    static let ink = Color(light: 0x0A0A0C, dark: 0xFFFFFF)
    static let transcriptInk = Color(light: 0x0A0A0C, dark: 0xF4F4F6)
    static let ink2 = Color(light: 0x3A3A40, dark: 0xD4D4D8)
    static let secondary = Color(light: 0x71717A, dark: 0x87888F)
    static let tertiary = Color(light: 0xA1A1AA, dark: 0x63636B)

    static let canvas = Color(light: 0xF8F8F9, dark: 0x070708)
    static let sheet = Color(light: 0xF8F8F9, dark: 0x0E0E11)
    static let transcriptBackground = Color(light: 0xFFFFFF, dark: 0x131317)
    static let bubble = Color(light: 0xECECEF, dark: 0x232329)
    static let rule = Color(light: 0x0A0A0C, lightOpacity: 0.11, dark: 0xFFFFFF, darkOpacity: 0.11)
    static let rowBackground = Color(light: 0xFFFFFF, dark: 0x1A1A1F)

    static let onAccent = Color(light: 0xFFFFFF, dark: 0xFFFFFF)
    static let card = Color(light: 0xFFFFFF, dark: 0x1A1A1F)
    static let fill = Color(light: 0x0A0A0C, lightOpacity: 0.06, dark: 0xFFFFFF, darkOpacity: 0.075)
    static let inlineCodeBg = Color(light: 0x0A0A0C, lightOpacity: 0.06, dark: 0x232329, darkOpacity: 1.0)

    static let attention = Color(light: 0xD97706, dark: 0xF59E0B)
    static let danger = Color(light: 0xCB3D3D, dark: 0xDE5555)
    static let online = Color(light: 0x16A34A, dark: 0x22C55E)
    static let offline = Color(light: 0xA1A1AA, dark: 0x63636B)
    static let directory = Color(light: 0x2F75C3, dark: 0x2F71E3)

    static let diffAddedBg = Color(light: 0x16A34A, lightOpacity: 0.12, dark: 0x22C55E, darkOpacity: 0.18)
    static let diffDeletedBg = Color(light: 0xCB3D3D, lightOpacity: 0.12, dark: 0xDE5555, darkOpacity: 0.18)
    static let diffAddedText = Color(light: 0x15803D, dark: 0x56D364)
    static let diffDeletedText = Color(light: 0xB91C1C, dark: 0xFF7B72)

    static let codeBackground = Color(light: 0x101014, dark: 0x101014)
    static let codeText = Color(hex: 0xF4F4F6)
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

    init?(hexString: String, opacity: Double = 1) {
        let trimmed = hexString.trimmingCharacters(in: .whitespacesAndNewlines)
        let stripped = trimmed.hasPrefix("#") ? String(trimmed.dropFirst()) : trimmed

        guard stripped.count == 6, let value = UInt32(stripped, radix: 16) else {
            return nil
        }

        self.init(hex: value, opacity: opacity)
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

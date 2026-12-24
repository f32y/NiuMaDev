import SwiftUI

import NiuMaDevCore

/// Renders the embedded vector SVG logo for a Harness / Agent Provider.
struct ProviderLogoView: View {
    let provider: ProviderRecord?
    var size: CGFloat = 16
    var color: Color = Theme.ink

    var body: some View {
        if let assetName = Self.assetName(for: provider) {
            Image(assetName)
                .renderingMode(.template)
                .resizable()
                .scaledToFit()
                .frame(width: size, height: size)
                .foregroundStyle(color)
        } else {
            Image(systemName: "cpu")
                .font(.system(size: size * 0.85, weight: .medium))
                .frame(width: size, height: size)
                .foregroundStyle(color)
        }
    }

    static func assetName(for provider: ProviderRecord?) -> String? {
        guard let provider else { return nil }

        switch provider.providerType.lowercased() {
        case "antigravity":
            return "provider_antigravity"
        case "claude":
            return "provider_claudecode"
        case "codex":
            return "provider_codex"
        case "dsh":
            return "provider_deepseek"
        default:
            break
        }

        if let icon = provider.icon, let resolved = resolveHint(icon) {
            return resolved
        }

        return resolveHint(provider.name)
    }

    private static func resolveHint(_ raw: String) -> String? {
        let lower = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

        guard !lower.isEmpty else { return nil }

        if lower.contains("antigravity") || lower == "agy" {
            return "provider_antigravity"
        } else if lower.contains("claude") {
            return "provider_claudecode"
        } else if lower.contains("codex") || lower.contains("openai") {
            return "provider_codex"
        } else if lower.contains("deepseek") || lower == "dsh" {
            return "provider_deepseek"
        } else if lower.contains("gemini") {
            return "provider_geminicli"
        } else if lower.contains("opencode") {
            return "provider_opencode"
        } else if lower.contains("cursor") {
            return "provider_cursor"
        } else if lower.contains("copilot") {
            return "provider_githubcopilot"
        } else if lower.contains("kiro") {
            return "provider_kiro"
        } else if lower.contains("goose") {
            return "provider_goose"
        } else if lower == "amp" || lower.contains("amp-") {
            return "provider_amp"
        } else if lower.contains("cline") {
            return "provider_cline"
        } else if lower.contains("roo") {
            return "provider_roocode"
        } else if lower.contains("windsurf") {
            return "provider_windsurf"
        }

        return nil
    }
}

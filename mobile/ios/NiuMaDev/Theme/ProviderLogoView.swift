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
        let candidates = [provider.providerType, provider.icon, provider.name].compactMap { $0 }

        for raw in candidates {
            if let key = normalizeProviderLogoKey(raw: raw) {
                return "provider_\(key)"
            }
        }

        return nil
    }
}

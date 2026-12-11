import SwiftUI

struct ScrollToBottomButton: View {
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: "arrow.down")
                .font(.system(size: 17, weight: .semibold))
                .foregroundStyle(Theme.ink)
                .frame(width: 46, height: 46)
                .background(Theme.sheet.opacity(0.72), in: Circle())
                .glassCircle(tint: Theme.sheet.opacity(0.58), interactive: true)
                .shadow(color: Color.black.opacity(0.10), radius: 8, y: 2)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(tr("Scroll to bottom"))
    }
}

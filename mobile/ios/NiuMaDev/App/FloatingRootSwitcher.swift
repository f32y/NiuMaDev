import SwiftUI
import UIKit

/// Floating bottom-left pill switcher inspired by iOS Photos for toggling between Chats and Bots.
struct FloatingRootSwitcher: View {
    @Binding var selection: RootTab
    let chatsAttentionCount: Int
    let botNeedsYouCount: Int

    @Namespace private var activePillNamespace

    var body: some View {
        GlassContainer(spacing: 4) {
            HStack(spacing: 2) {
                tabButton(
                    tab: .chats,
                    title: tr("Chats"),
                    icon: selection == .chats ? "bubble.left.and.bubble.right.fill" : "bubble.left.and.bubble.right",
                    badgeCount: selection == .chats ? 0 : chatsAttentionCount
                )

                tabButton(
                    tab: .bots,
                    title: tr("Bots"),
                    icon: "sparkles",
                    badgeCount: botNeedsYouCount
                )
            }
            .padding(4)
            .glassCapsule(interactive: true)
            .shadow(color: Color.black.opacity(0.14), radius: 12, x: 0, y: 4)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("rootSwitcher")
    }

    private func tabButton(
        tab: RootTab,
        title: String,
        icon: String,
        badgeCount: Int
    ) -> some View {
        let isSelected = selection == tab

        return Button {
            guard selection != tab else { return }
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
            withAnimation(.snappy(duration: 0.24)) {
                selection = tab
            }
        } label: {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .font(.system(size: 14, weight: .semibold))
                Text(title)
                    .font(.system(size: 14, weight: .semibold))

                if badgeCount > 0 {
                    Text(badgeCount > 99 ? "99+" : "\(badgeCount)")
                        .font(.system(size: 11, weight: .bold).monospacedDigit())
                        .foregroundStyle(isSelected ? Theme.accent : Theme.onAccent)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(
                            isSelected ? Theme.onAccent : Theme.attention,
                            in: .capsule
                        )
                }
            }
            .foregroundStyle(isSelected ? Theme.onAccent : Theme.ink2)
            .padding(.horizontal, 14)
            .padding(.vertical, 9)
            .background {
                if isSelected {
                    Capsule()
                        .fill(Theme.accent)
                        .matchedGeometryEffect(id: "floatingRootActiveTab", in: activePillNamespace)
                }
            }
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityIdentifier("rootSwitcher.\(tab.rawValue)")
    }
}

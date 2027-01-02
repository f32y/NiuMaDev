import SwiftUI

// Every iOS 26-only Liquid Glass API is isolated here with an iOS 18 fallback.

struct GlassContainer<Content: View>: View {
    let spacing: CGFloat?
    @ViewBuilder let content: () -> Content

    init(spacing: CGFloat? = nil, @ViewBuilder content: @escaping () -> Content) {
        self.spacing = spacing
        self.content = content
    }

    var body: some View {
        if #available(iOS 26, *) {
            GlassEffectContainer(spacing: spacing) {
                content()
            }
        } else {
            content()
        }
    }
}

extension View {
    @ViewBuilder
    func glassCapsule(tint: Color? = nil, interactive: Bool = false) -> some View {
        if #available(iOS 26, *) {
            let base: Glass = tint.map { .regular.tint($0) } ?? .regular
            self.glassEffect(interactive ? base.interactive() : base, in: .capsule)
        } else {
            if let tint {
                self.background(tint, in: .capsule)
            } else {
                self.background(.ultraThinMaterial, in: .capsule)
            }
        }
    }

    @ViewBuilder
    func glassCircle(tint: Color? = nil, interactive: Bool = false) -> some View {
        if #available(iOS 26, *) {
            let base: Glass = tint.map { .regular.tint($0) } ?? .regular
            self.glassEffect(interactive ? base.interactive() : base, in: .circle)
        } else {
            if let tint {
                self.background(tint, in: Circle())
            } else {
                self.background(.ultraThinMaterial, in: Circle())
            }
        }
    }

    @ViewBuilder
    func glassRounded(_ radius: CGFloat, tint: Color? = nil, interactive: Bool = false) -> some View {
        if #available(iOS 26, *) {
            let base: Glass = tint.map { .regular.tint($0) } ?? .regular
            self.glassEffect(
                interactive ? base.interactive() : base,
                in: .rect(cornerRadius: radius)
            )
        } else {
            if let tint {
                self.background(tint, in: .rect(cornerRadius: radius))
            } else {
                self.background(.ultraThinMaterial, in: .rect(cornerRadius: radius))
            }
        }
    }
}

struct PrimaryButtonStyle: ButtonStyle {
    var tint: Color = Theme.accent

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 16, weight: .semibold))
            .foregroundStyle(Theme.onAccent)
            .frame(maxWidth: .infinity)
            .frame(height: 50)
            .glassCapsule(tint: tint, interactive: true)
            .opacity(configuration.isPressed ? 0.9 : 1)
            .scaleEffect(configuration.isPressed ? 0.985 : 1)
            .animation(.snappy(duration: 0.16), value: configuration.isPressed)
    }
}

struct SecondaryButtonStyle: ButtonStyle {
    var dark = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 16, weight: .semibold))
            .foregroundStyle(dark ? Color.white : Theme.ink)
            .frame(maxWidth: .infinity)
            .frame(height: 50)
            .glassCapsule(
                tint: dark ? Color.white.opacity(0.16) : nil,
                interactive: true
            )
            .opacity(configuration.isPressed ? 0.85 : 1)
            .scaleEffect(configuration.isPressed ? 0.985 : 1)
            .animation(.snappy(duration: 0.16), value: configuration.isPressed)
    }
}

struct GlassActionPillStyle: ButtonStyle {
    var tint: Color? = nil
    var prominent = false

    func makeBody(configuration: Configuration) -> some View {
        let fg: Color = prominent ? Theme.onAccent : (tint ?? Theme.ink)
        let glassTint: Color? = prominent ? (tint ?? Theme.accent) : tint?.opacity(0.14)

        configuration.label
            .font(.caption.weight(.semibold))
            .foregroundStyle(fg)
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .contentShape(Capsule())
            .glassCapsule(tint: glassTint, interactive: true)
            .opacity(configuration.isPressed ? 0.85 : 1)
            .scaleEffect(configuration.isPressed ? 0.97 : 1)
            .animation(.snappy(duration: 0.15), value: configuration.isPressed)
    }
}

struct ApprovalOptionButtonStyle: ButtonStyle {
    var tint: Color? = nil
    var foreground: Color = Theme.ink
    var capsule = false

    func makeBody(configuration: Configuration) -> some View {
        let content = configuration.label
            .foregroundStyle(foreground)
            .frame(maxWidth: .infinity, alignment: capsule ? .center : .leading)

        Group {
            if capsule {
                content
                    .padding(.horizontal, 16)
                    .padding(.vertical, 12)
                    .contentShape(Capsule())
                    .glassCapsule(tint: tint, interactive: true)
            } else {
                content
                    .padding(.horizontal, 16)
                    .padding(.vertical, 14)
                    .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                    .glassRounded(16, tint: tint, interactive: true)
            }
        }
        .opacity(configuration.isPressed ? 0.88 : 1)
        .scaleEffect(configuration.isPressed ? 0.985 : 1)
        .animation(.snappy(duration: 0.15), value: configuration.isPressed)
    }
}

struct SectionLabel: View {
    let text: String

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        Text(text)
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(Theme.secondary)
            .padding(.horizontal, 6)
    }
}

struct HostConnectionIndicator: View {
    let status: HostStatus
    var size: CGFloat = 13

    private var iconName: String {
        switch status.connectionKind {
        case .lan:
            "dot.radiowaves.left.and.right"
        case .relay:
            "cloud"
        case .offline:
            "network.slash"
        }
    }

    private var iconColor: Color {
        switch status.connectionKind {
        case .lan, .relay:
            Theme.secondary
        case .offline:
            Theme.tertiary
        }
    }

    var body: some View {
        Image(systemName: iconName)
            .font(.system(size: size, weight: .medium))
            .foregroundStyle(iconColor)
            .frame(width: size + 6, height: size + 4, alignment: .center)
            .accessibilityLabel(status.label)
            .help(status.label)
    }
}

struct StatusBadge: View {
    let text: String
    let color: Color

    var body: some View {
        HStack(spacing: 5) {
            Circle()
                .fill(color)
                .frame(width: 7, height: 7)
            Text(text)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(color)
        }
        .padding(.horizontal, 9)
        .padding(.vertical, 4)
        .glassCapsule(tint: color.opacity(0.16))
    }
}

/// Telegram-style inline navigation bar title with an animated transient connection/updating subtitle.
struct RootConnectionTitleView: View {
    let title: String
    let status: HomeTitleStatus

    var body: some View {
        VStack(spacing: 1) {
            Text(title)
                .font(.headline)
                .foregroundStyle(Theme.ink)
                .lineLimit(1)

            if let statusText = status.label {
                HStack(spacing: 4) {
                    ProgressView()
                        .controlSize(.mini)
                        .scaleEffect(0.75)
                        .tint(Theme.secondary)

                    Text(statusText)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(Theme.secondary)
                        .lineLimit(1)
                }
                .transition(.opacity.combined(with: .move(edge: .top)))
            }
        }
        .animation(.easeInOut(duration: 0.2), value: status)
        .accessibilityElement(children: .combine)
    }
}

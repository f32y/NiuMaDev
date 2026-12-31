import SwiftUI

@main
struct NiuMaDevApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase

    @State private var model = AppModel.shared

    var body: some Scene {
        WindowGroup {
            RootShellView(model: model)
                .environment(\.locale, model.language.locale)
                .id(model.languageVersion)
                .tint(Theme.accent)
                .onOpenURL { url in
                    model.handleIncomingURL(url)
                }
                .onChange(of: scenePhase) { _, newPhase in
                    model.handleScenePhase(newPhase)
                }
                .onChange(of: model.lockManager.isLocked) { _, isLocked in
                    if !isLocked {
                        model.consumeDeferredNotificationIfUnlocked()
                    }
                }
                .overlay {
                    if model.lockManager.isLocked {
                        AppLockOverlayView(manager: model.lockManager)
                            .transition(.opacity)
                    } else if model.lockManager.isEnabled && scenePhase != .active {
                        Rectangle()
                            .fill(.ultraThinMaterial)
                            .ignoresSafeArea()
                    }
                }
        }
    }
}

struct RootShellView: View {
    @Bindable var model: AppModel
    @Environment(\.horizontalSizeClass) private var sizeClass

    var body: some View {
        Group {
            if let bootError = model.bootError {
                ContentUnavailableView(
                    tr("Unable to Start"),
                    systemImage: "exclamationmark.triangle",
                    description: Text(bootError)
                )
            } else if sizeClass == .regular {
                iPadSplitShell(model: model)
            } else {
                iPhoneRootShell(model: model)
            }
        }
        .sheet(isPresented: $model.showingPairing) {
            PairingView(model: model, initialUri: model.pendingPairingUri)
                .onDisappear {
                    model.pendingPairingUri = nil
                }
        }
        .sheet(isPresented: $model.showingSettings) {
            SettingsView(model: model)
        }
        .sheet(
            isPresented: Binding(
                get: { model.newSessionHostId != nil },
                set: { if !$0 { model.newSessionHostId = nil } }
            )
        ) {
            if let hostId = model.newSessionHostId {
                NewSessionSheet(model: model, hostId: hostId) { route in
                    model.newSessionHostId = nil
                    model.openChat(hostId: route.hostId, chatId: route.chatId)
                }
            }
        }
    }
}

private struct iPhoneRootShell: View {
    @Bindable var model: AppModel
    @State private var path: [ChatRoute]

    init(model: AppModel) {
        self.model = model
        self._path = State(initialValue: model.selectedRoute.map { [$0] } ?? [])
    }

    var body: some View {
        NavigationStack(path: $path) {
            RootPrimaryView(model: model) { route in
                model.openChat(hostId: route.hostId, chatId: route.chatId)
            }
            .navigationDestination(for: ChatRoute.self) { route in
                ChatSessionView(model: model, route: route)
            }
        }
        .onChange(of: model.selectedRoute, initial: true) { _, route in
            syncPath(to: route)
        }
        .onChange(of: model.pendingChatDirective?.id) { _, _ in
            if let route = model.selectedRoute {
                syncPath(to: route)
            }
        }
        .onChange(of: path) { _, newPath in
            if newPath.isEmpty {
                if model.selectedRoute != nil {
                    model.selectedRoute = nil
                }
            } else if let top = newPath.last, model.selectedRoute != top {
                model.selectedRoute = top
            }
        }
    }

    private func syncPath(to route: ChatRoute?) {
        if let route {
            if path.last != route {
                path = [route]
            }
        } else if !path.isEmpty {
            path = []
        }
    }
}

private struct iPadSplitShell: View {
    @Bindable var model: AppModel
    @State private var visibility: NavigationSplitViewVisibility = .all

    var body: some View {
        NavigationSplitView(columnVisibility: $visibility) {
            RootPrimaryView(model: model) { route in
                model.openChat(hostId: route.hostId, chatId: route.chatId)
            }
        } detail: {
            if let route = model.selectedRoute {
                NavigationStack {
                    ChatSessionView(model: model, route: route)
                        .id(route.id)
                }
            } else {
                ContentUnavailableView(
                    tr("Select a Session"),
                    systemImage: "bubble.left.and.bubble.right",
                    description: Text(tr("Choose a session from your paired computers to start chatting."))
                )
                .background(Theme.canvas)
            }
        }
        .navigationSplitViewStyle(.balanced)
    }
}

private struct RootPrimaryView: View {
    @Bindable var model: AppModel
    let onSelectChat: (ChatRoute) -> Void

    var body: some View {
        Group {
            switch model.rootTab {
            case .chats:
                HostListView(model: model, onSelectChat: onSelectChat)
            case .bots:
                BotListView(model: model, onSelectChat: onSelectChat)
            }
        }
        .overlay(alignment: .bottomLeading) {
            if model.hasAnyBotsSupport {
                FloatingRootSwitcher(
                    selection: $model.rootTab,
                    chatsAttentionCount: model.attentionCount,
                    botNeedsYouCount: Int(model.totalBotNeedsYouCount)
                )
                .padding(.leading, 16)
                .padding(.bottom, 12)
                .transition(.scale(scale: 0.92, anchor: .bottomLeading).combined(with: .opacity))
            }
        }
        .animation(.snappy(duration: 0.25), value: model.hasAnyBotsSupport)
    }
}

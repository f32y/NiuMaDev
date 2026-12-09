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
                iPhoneTabShell(model: model)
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

private struct iPhoneTabShell: View {
    @Bindable var model: AppModel
    @State private var feedPath: [ChatRoute] = []
    @State private var hostsPath: [ChatRoute] = []

    var body: some View {
        TabView(selection: $model.selectedTab) {
            NavigationStack(path: $feedPath) {
                FeedView(model: model) { route in
                    model.openChat(hostId: route.hostId, chatId: route.chatId)
                }
                .navigationDestination(for: ChatRoute.self) { route in
                    ChatSessionView(model: model, route: route)
                }
            }
            .tabItem {
                Label(tr("Feed"), systemImage: "tray.full")
            }
            .badge(model.attentionCount)
            .tag(AppTab.feed)

            NavigationStack(path: $hostsPath) {
                HostListView(model: model) { route in
                    model.openChat(hostId: route.hostId, chatId: route.chatId)
                }
                .navigationDestination(for: ChatRoute.self) { route in
                    ChatSessionView(model: model, route: route)
                }
            }
            .tabItem {
                Label(tr("Hosts"), systemImage: "desktopcomputer")
            }
            .tag(AppTab.hosts)
        }
        .onChange(of: model.selectedRoute) { _, route in
            guard let route else { return }

            if model.selectedTab == .feed {
                if feedPath.last != route {
                    feedPath = [route]
                }
            } else {
                if hostsPath.last != route {
                    hostsPath = [route]
                }
            }
        }
    }
}

private struct iPadSplitShell: View {
    @Bindable var model: AppModel
    @State private var visibility: NavigationSplitViewVisibility = .all

    var body: some View {
        NavigationSplitView(columnVisibility: $visibility) {
            VStack(spacing: 0) {
                Picker("", selection: $model.selectedTab) {
                    Text(model.attentionCount > 0 ? "\(tr("Feed")) (\(model.attentionCount))" : tr("Feed"))
                        .tag(AppTab.feed)

                    Text(tr("Hosts"))
                        .tag(AppTab.hosts)
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Theme.canvas)

                if model.selectedTab == .feed {
                    FeedView(model: model) { route in
                        model.openChat(hostId: route.hostId, chatId: route.chatId)
                    }
                } else {
                    HostListView(model: model) { route in
                        model.openChat(hostId: route.hostId, chatId: route.chatId)
                    }
                }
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
                    description: Text(tr("Choose a task from the Feed or pick a workspace session under Hosts."))
                )
                .background(Theme.canvas)
            }
        }
        .navigationSplitViewStyle(.balanced)
    }
}

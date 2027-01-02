import SwiftUI

import NiuMaDevCore

struct BotListView: View {
    @Bindable var model: AppModel
    let onSelectChat: (ChatRoute) -> Void

    @State private var openingBotId: String?
    @State private var busyPauseBotIds: Set<String> = []
    @State private var detailSheetInput: BotDetailSheetInput?
    @State private var actionError: String?

    private var botHosts: [PairedHostRecordView] {
        model.hosts.filter { $0.botsEnabled || !model.bots(for: $0.hostId).isEmpty }
    }

    private var hasAnyBots: Bool {
        botHosts.contains { !model.bots(for: $0.hostId).isEmpty }
    }

    private var allBotHostsReadyAndEmpty: Bool {
        !botHosts.isEmpty
            && !hasAnyBots
            && botHosts.allSatisfy { $0.status.isOnline && !$0.isSyncing }
    }

    var body: some View {
        Group {
            if model.hosts.isEmpty {
                EmptyPairedStateView {
                    model.showingPairing = true
                }
            } else if allBotHostsReadyAndEmpty {
                ScrollView {
                    ContentUnavailableView(
                        tr("No Bots Yet"),
                        systemImage: "sparkles",
                        description: Text(tr("Create a Bot on your paired computer to start chatting with it here."))
                    )
                    .padding(.top, 80)
                }
                .background(Theme.canvas)
                .refreshable {
                    model.refreshAll()
                }
            } else {
                List {
                    if let actionError {
                        Section {
                            HStack {
                                Text(actionError)
                                    .font(.footnote)
                                    .foregroundStyle(Theme.danger)
                                Spacer()
                                Button(tr("Dismiss")) {
                                    self.actionError = nil
                                }
                                .font(.footnote)
                            }
                        }
                    }

                    ForEach(botHosts) { host in
                        BotHostSectionView(
                            model: model,
                            host: host,
                            openingBotId: openingBotId,
                            busyPauseBotIds: busyPauseBotIds,
                            onTapBot: { bot in
                                openBot(bot)
                            },
                            onOpenDetail: { bot, tab in
                                detailSheetInput = BotDetailSheetInput(
                                    hostId: bot.hostId,
                                    botId: bot.botId,
                                    initialTab: tab
                                )
                            },
                            onTogglePause: { bot in
                                togglePause(bot)
                            }
                        )
                    }
                }
                .listStyle(.insetGrouped)
                .scrollContentBackground(.hidden)
                .background(Theme.canvas)
                .contentMargins(.bottom, model.hasAnyBotsSupport ? 76 : 0, for: .scrollContent)
                .refreshable {
                    model.refreshAll()
                }
            }
        }
        .navigationTitle(tr("Bots"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                RootConnectionTitleView(title: tr("Bots"), status: model.homeTitleStatus)
            }

            ToolbarItem(placement: .topBarLeading) {
                Button {
                    model.showingSettings = true
                } label: {
                    Image(systemName: "gearshape")
                }
                .accessibilityLabel(tr("Settings"))
            }

            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    model.showingPairing = true
                } label: {
                    Image(systemName: "qrcode.viewfinder")
                }
                .accessibilityLabel(tr("Pair Computer"))
            }
        }
        .sheet(item: $detailSheetInput) { input in
            BotDetailSheet(model: model, input: input, onOpenChat: onSelectChat)
        }
    }

    private func openBot(_ bot: BotRecord) {
        guard openingBotId == nil else { return }
        actionError = nil

        if let homeChatId = bot.homeChatId, !homeChatId.isEmpty {
            onSelectChat(ChatRoute(hostId: bot.hostId, chatId: homeChatId))
            return
        }

        openingBotId = bot.id

        Task {
            defer { openingBotId = nil }

            do {
                let summary = try await model.openBotHomeChat(hostId: bot.hostId, botId: bot.botId)
                onSelectChat(ChatRoute(hostId: bot.hostId, chatId: summary.chatId))
            } catch let error as MobileError {
                actionError = error.friendlyMessage
            } catch {
                actionError = error.localizedDescription
            }
        }
    }

    private func togglePause(_ bot: BotRecord) {
        guard !busyPauseBotIds.contains(bot.id) else { return }
        busyPauseBotIds.insert(bot.id)
        actionError = nil

        Task {
            defer { busyPauseBotIds.remove(bot.id) }

            do {
                _ = try await model.setBotPaused(
                    hostId: bot.hostId,
                    botId: bot.botId,
                    paused: !bot.paused
                )
            } catch let error as MobileError {
                actionError = error.friendlyMessage
            } catch {
                actionError = error.localizedDescription
            }
        }
    }
}

private struct BotHostSectionView: View {
    @Bindable var model: AppModel
    let host: PairedHostRecordView
    let openingBotId: String?
    let busyPauseBotIds: Set<String>
    let onTapBot: (BotRecord) -> Void
    let onOpenDetail: (BotRecord, BotDetailTab) -> Void
    let onTogglePause: (BotRecord) -> Void

    var body: some View {
        let bots = model.bots(for: host.hostId)

        Section {
            if !host.status.isOnline && bots.isEmpty {
                HStack(spacing: 10) {
                    if host.status.isConnecting {
                        ProgressView()
                            .controlSize(.small)
                            .tint(Theme.accent)
                    }

                    Text(host.status.statusHint(hostName: host.hostName))
                        .font(.subheadline)
                        .foregroundStyle(Theme.secondary)
                    Spacer()

                    if host.status.needsRetry {
                        Button(tr("Retry")) {
                            model.retryHost(host.hostId)
                        }
                        .buttonStyle(GlassActionPillStyle(tint: Theme.accent))
                    }
                }
                .listRowBackground(Theme.card)
            } else if host.status.isOnline && host.isSyncing && bots.isEmpty {
                HStack(spacing: 10) {
                    ProgressView()
                        .controlSize(.small)
                        .tint(Theme.accent)
                    Text(tr("Loading bots..."))
                        .font(.subheadline)
                        .foregroundStyle(Theme.secondary)
                }
                .listRowBackground(Theme.card)
            } else if bots.isEmpty {
                Text(tr("No bots yet on this computer."))
                    .font(.subheadline)
                    .foregroundStyle(Theme.secondary)
                    .listRowBackground(Theme.card)
            } else {
                ForEach(bots) { bot in
                    let provider = model.provider(hostId: host.hostId, providerId: bot.providerId)
                    let workspace = model.workspace(hostId: host.hostId, workspaceId: bot.workspaceId)

                    BotRowView(
                        bot: bot,
                        provider: provider,
                        workspaceName: workspace?.name,
                        isOpening: openingBotId == bot.id,
                        onTap: { onTapBot(bot) },
                        onTapNeedsYou: { onOpenDetail(bot, .items) }
                    )
                    .listRowBackground(Theme.card)
                    .listRowInsets(EdgeInsets(top: 10, leading: 14, bottom: 10, trailing: 14))
                    .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                        Button {
                            onTogglePause(bot)
                        } label: {
                            Label(
                                bot.paused ? tr("Resume") : tr("Pause"),
                                systemImage: bot.paused ? "play.circle" : "pause.circle"
                            )
                        }
                        .tint(bot.paused ? Theme.online : Theme.attention)
                        .disabled(!host.status.isOnline || busyPauseBotIds.contains(bot.id))
                    }
                    .contextMenu {
                        Button {
                            onTapBot(bot)
                        } label: {
                            Label(tr("Open Chat"), systemImage: "bubble.left.and.bubble.right")
                        }

                        if host.status.isOnline {
                            Button {
                                onOpenDetail(bot, bot.needsYouCount > 0 ? .items : .automations)
                            } label: {
                                Label(tr("Items & Automations"), systemImage: "list.bullet.clipboard")
                            }

                            Button {
                                onTogglePause(bot)
                            } label: {
                                Label(
                                    bot.paused ? tr("Resume Bot") : tr("Pause Bot"),
                                    systemImage: bot.paused ? "play.circle" : "pause.circle"
                                )
                            }
                            .disabled(busyPauseBotIds.contains(bot.id))
                        }
                    }
                }
            }
        } header: {
            HStack(spacing: 8) {
                Text(host.hostName)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(Theme.ink)
                    .textCase(nil)
                HostConnectionIndicator(status: host.status)
                    .textCase(nil)

                if host.status.isOnline && host.isSyncing {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(Theme.accent)
                }

                Spacer()

                if host.status.needsRetry {
                    Button {
                        model.retryHost(host.hostId)
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Theme.ink)
                            .frame(width: 26, height: 26)
                            .glassCircle(interactive: true)
                    }
                    .buttonStyle(.plain)
                    .textCase(nil)
                }
            }
        }
    }
}

private struct BotRowView: View {
    let bot: BotRecord
    let provider: ProviderRecord?
    let workspaceName: String?
    let isOpening: Bool
    let onTap: () -> Void
    let onTapNeedsYou: () -> Void

    private var avatarTint: Color {
        if let hex = bot.avatarColor, let parsed = Color(hexString: hex) {
            return parsed
        }
        return Theme.accent
    }

    private var trimmedEmoji: String? {
        guard let raw = bot.avatarEmoji?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty
        else {
            return nil
        }

        return raw
    }

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 12) {
                avatarTile

                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 6) {
                        Text(bot.name)
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(bot.paused ? Theme.secondary : Theme.ink)
                            .lineLimit(1)

                        if bot.paused {
                            Text(tr("Paused"))
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 1)
                                .background(Theme.fill, in: .capsule)
                        } else if bot.activeRunCount > 0 {
                            HStack(spacing: 4) {
                                ProgressView()
                                    .controlSize(.mini)
                                    .tint(Theme.online)
                                Text(tr("Running"))
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.online)
                            }
                        }

                        Spacer(minLength: 4)

                        if bot.updatedAtMs > 0 {
                            Text(RelativeTime.format(ms: bot.updatedAtMs))
                                .font(.caption2)
                                .foregroundStyle(Theme.tertiary)
                        }
                    }

                    if let preview = bot.specialtyPreview, !preview.isEmpty {
                        Text(preview)
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                            .lineLimit(2)
                    }

                    HStack(spacing: 6) {
                        if let provider {
                            HStack(spacing: 4) {
                                ProviderLogoView(provider: provider, size: 11, color: Theme.accent)
                                Text(provider.name)
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.accent)
                            }
                        } else {
                            Text(bot.providerId)
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.accent)
                        }

                        if let workspaceName, !workspaceName.isEmpty {
                            Text("·")
                                .font(.caption2)
                                .foregroundStyle(Theme.tertiary)
                            Text(workspaceName)
                                .font(.caption2)
                                .foregroundStyle(Theme.tertiary)
                                .lineLimit(1)
                        }
                    }
                }

                if bot.needsYouCount > 0 {
                    Button(action: onTapNeedsYou) {
                        Text(bot.needsYouCount > 99 ? "99+" : "\(bot.needsYouCount)")
                            .font(.caption2.weight(.bold).monospacedDigit())
                            .foregroundStyle(Theme.onAccent)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Theme.attention, in: .capsule)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(tr("Needs You"))
                }

                if isOpening {
                    ProgressView()
                        .controlSize(.small)
                        .tint(Theme.accent)
                } else {
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(Theme.tertiary)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private var avatarTile: some View {
        ZStack(alignment: .bottomTrailing) {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(avatarTint.opacity(bot.paused ? 0.09 : 0.16))
                .frame(width: 38, height: 38)
                .overlay {
                    if let emoji = trimmedEmoji {
                        Text(emoji)
                            .font(.system(size: 20))
                            .opacity(bot.paused ? 0.55 : 1)
                    } else {
                        Image(systemName: "sparkles")
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(bot.paused ? Theme.secondary : avatarTint)
                    }
                }

            if !bot.paused && bot.activeRunCount > 0 {
                Circle()
                    .fill(Theme.online)
                    .frame(width: 9, height: 9)
                    .overlay(
                        Circle()
                            .stroke(Theme.card, lineWidth: 1.5)
                    )
                    .offset(x: 2, y: 2)
            }
        }
    }
}

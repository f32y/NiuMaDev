import SwiftUI

import NiuMaDevCore

struct HostListView: View {
    @Bindable var model: AppModel
    let onSelectChat: (ChatRoute) -> Void

    @State private var renamingChat: ChatSummaryRecord?
    @State private var renameDraft: String = ""
    @State private var actionError: String?

    var body: some View {
        Group {
            if model.hosts.isEmpty {
                EmptyPairedStateView {
                    model.showingPairing = true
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

                    ForEach(model.hosts) { host in
                        HostSectionView(
                            model: model,
                            host: host,
                            onSelectChat: onSelectChat,
                            onRenameChat: { chat in
                                renamingChat = chat
                                renameDraft = chat.displayTitle
                            },
                            onHibernateChat: { chat in
                                performChatAction {
                                    try await model.hibernateChat(hostId: chat.hostId, chatId: chat.chatId)
                                }
                            },
                            onCloseChat: { chat in
                                performChatAction {
                                    try await model.closeChat(hostId: chat.hostId, chatId: chat.chatId)
                                }
                            },
                            onQuickCreate: { workspace, provider in
                                performChatAction {
                                    let created = try await model.createChat(
                                        hostId: host.hostId,
                                        workspaceId: workspace.id,
                                        providerId: provider.id
                                    )

                                    onSelectChat(ChatRoute(hostId: host.hostId, chatId: created.chatId))
                                }
                            }
                        )
                    }
                }
                .listStyle(.insetGrouped)
                .scrollContentBackground(.hidden)
                .background(Theme.canvas)
                .refreshable {
                    model.refreshAll()
                }
            }
        }
        .navigationTitle(tr("Hosts"))
        .toolbar {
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
                    Image(systemName: "plus")
                }
                .accessibilityLabel(tr("Pair Computer"))
            }
        }
        .alert(
            tr("Rename Session"),
            isPresented: Binding(
                get: { renamingChat != nil },
                set: { if !$0 { renamingChat = nil } }
            )
        ) {
            TextField(tr("Session Title"), text: $renameDraft)

            Button(tr("Cancel"), role: .cancel) {
                renamingChat = nil
            }

            Button(tr("Save")) {
                if let chat = renamingChat {
                    let title = renameDraft.trimmingCharacters(in: .whitespacesAndNewlines)

                    renamingChat = nil

                    if !title.isEmpty {
                        performChatAction {
                            try await model.renameChat(hostId: chat.hostId, chatId: chat.chatId, title: title)
                        }
                    }
                }
            }
        }
    }

    private func performChatAction(_ work: @escaping () async throws -> Void) {
        actionError = nil

        Task {
            do {
                try await work()
            } catch let error as MobileError {
                actionError = error.friendlyMessage
            } catch {
                actionError = error.localizedDescription
            }
        }
    }
}

private struct HostSectionView: View {
    @Bindable var model: AppModel
    let host: PairedHostRecordView
    let onSelectChat: (ChatRoute) -> Void
    let onRenameChat: (ChatSummaryRecord) -> Void
    let onHibernateChat: (ChatSummaryRecord) -> Void
    let onCloseChat: (ChatSummaryRecord) -> Void
    let onQuickCreate: (WorkspaceRecord, ProviderRecord) -> Void

    var body: some View {
        let workspaces = model.workspacesByHost[host.hostId] ?? []
        let providers = (model.providersByHost[host.hostId] ?? []).filter { $0.enabled }
        let chats = model.chatsByHost[host.hostId] ?? []

        Section {
            if !host.status.isOnline && chats.isEmpty {
                HStack(spacing: 10) {
                    Text(statusHint)
                        .font(.subheadline)
                        .foregroundStyle(Theme.secondary)

                    Spacer()

                    if host.status.needsRetry {
                        Button(tr("Retry")) {
                            model.retryHost(host.hostId)
                        }
                        .font(.subheadline.weight(.medium))
                    }
                }
                .listRowBackground(Theme.card)
            } else if workspaces.isEmpty && chats.isEmpty {
                Text(tr("No workspaces yet on this computer."))
                    .font(.subheadline)
                    .foregroundStyle(Theme.secondary)
                    .listRowBackground(Theme.card)
            } else {
                ForEach(workspaces) { workspace in
                    let wsChats = chats
                        .filter { $0.workspaceId == workspace.id }
                        .sorted { $0.updatedAtMs > $1.updatedAtMs }

                    let foldKey = "\(host.hostId)/\(workspace.id)"
                    let fold = model.foldState(for: foldKey)
                    let visibleChats = filterChats(wsChats, fold: fold)

                    WorkspaceGroupRow(
                        workspace: workspace,
                        providers: providers,
                        fold: fold,
                        totalCount: wsChats.count,
                        awakeCount: wsChats.filter { !$0.isHibernated }.count,
                        onCycleFold: { model.cycleFoldState(for: foldKey) },
                        onQuickCreate: { provider in onQuickCreate(workspace, provider) }
                    )
                    .listRowBackground(Theme.card.opacity(0.65))

                    ForEach(visibleChats) { chat in
                        ChatSummaryRow(
                            chat: chat,
                            providerName: model.provider(hostId: host.hostId, providerId: chat.providerId)?.name
                                ?? chat.providerId
                        ) {
                            onSelectChat(ChatRoute(hostId: host.hostId, chatId: chat.chatId))
                        }
                        .listRowBackground(Theme.card)
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                onCloseChat(chat)
                            } label: {
                                Label(tr("Close"), systemImage: "trash")
                            }

                            if !chat.isHibernated {
                                Button {
                                    onHibernateChat(chat)
                                } label: {
                                    Label(tr("Hibernate"), systemImage: "moon.zzz")
                                }
                                .tint(Theme.attention)
                            }

                            Button {
                                onRenameChat(chat)
                            } label: {
                                Label(tr("Rename"), systemImage: "pencil")
                            }
                            .tint(Theme.accent)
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

                StatusBadge(text: host.status.label, color: host.status.color)
                    .textCase(nil)

                Spacer()

                if host.status.needsRetry {
                    Button {
                        model.retryHost(host.hostId)
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 13, weight: .semibold))
                    }
                    .textCase(nil)
                }

                if host.status.isOnline {
                    Button {
                        model.newSessionHostId = host.hostId
                    } label: {
                        Image(systemName: "plus.circle.fill")
                            .font(.system(size: 16))
                            .foregroundStyle(Theme.accent)
                    }
                    .textCase(nil)
                    .accessibilityLabel(tr("New Session"))
                }
            }
        }
    }

    private var statusHint: String {
        switch host.status {
        case .refused:
            tr("This device was revoked on the host. Forget and pair again.")
        case .versionMismatch(let major):
            tr("Host uses protocol v%d. Update NiuMaDev to match.", Int(major))
        case .unreachable(let msg):
            msg
        case .connecting, .reconnecting:
            tr("Connecting to %@...", host.hostName)
        default:
            tr("Host is currently offline.")
        }
    }

    private func filterChats(_ chats: [ChatSummaryRecord], fold: HostFoldState) -> [ChatSummaryRecord] {
        switch fold {
        case .all:
            return chats
        case .collapsed:
            return []
        case .awakeOnly:
            return chats.filter { !$0.isHibernated }
        }
    }
}

private struct WorkspaceGroupRow: View {
    let workspace: WorkspaceRecord
    let providers: [ProviderRecord]
    let fold: HostFoldState
    let totalCount: Int
    let awakeCount: Int
    let onCycleFold: () -> Void
    let onQuickCreate: (ProviderRecord) -> Void

    var body: some View {
        HStack(spacing: 8) {
            Button(action: onCycleFold) {
                HStack(spacing: 6) {
                    Image(systemName: foldIcon)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.secondary)
                        .frame(width: 14)

                    Image(systemName: "folder.fill")
                        .font(.caption)
                        .foregroundStyle(Theme.directory)

                    Text(workspace.name)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(1)

                    if let branch = workspace.gitBranch, !branch.isEmpty {
                        Text(branch)
                            .font(.caption2)
                            .foregroundStyle(Theme.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.fill, in: .capsule)
                    }

                    Text(foldBadge)
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            Spacer()

            if !providers.isEmpty {
                Menu {
                    ForEach(providers) { provider in
                        Button(provider.name) {
                            onQuickCreate(provider)
                        }
                    }
                } label: {
                    Image(systemName: "plus")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.accent)
                        .frame(width: 26, height: 26)
                        .background(Theme.fill, in: Circle())
                }
                .accessibilityLabel(tr("New Session in %@", workspace.name))
            }
        }
    }

    private var foldIcon: String {
        switch fold {
        case .all: "chevron.down"
        case .collapsed: "chevron.right"
        case .awakeOnly: "bolt.fill"
        }
    }

    private var foldBadge: String {
        switch fold {
        case .all: "(\(totalCount))"
        case .collapsed: "(\(totalCount))"
        case .awakeOnly: tr("Awake %d/%d", awakeCount, totalCount)
        }
    }
}

private struct ChatSummaryRow: View {
    let chat: ChatSummaryRecord
    let providerName: String
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 10) {
                indicatorView
                    .frame(width: 16)

                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 6) {
                        Text(chat.displayTitle)
                            .font(.system(size: 15, weight: chat.hasUnread ? .semibold : .medium))
                            .foregroundStyle(chat.isHibernated ? Theme.secondary : Theme.ink)
                            .lineLimit(1)

                        Spacer()

                        Text(RelativeTime.format(ms: chat.updatedAtMs))
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }

                    HStack(spacing: 6) {
                        Text(providerName)
                            .font(.caption)
                            .foregroundStyle(Theme.accent)

                        if chat.isHibernated {
                            Text(tr("Hibernated"))
                                .font(.caption2)
                                .foregroundStyle(Theme.tertiary)
                        } else if let preview = chat.latestPreview, !preview.isEmpty {
                            Text(preview)
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                                .lineLimit(1)
                        }

                        Spacer()

                        if chat.changedFilesCount > 0 {
                            Label("\(chat.changedFilesCount)", systemImage: "doc.badge.plus")
                                .font(.caption2)
                                .foregroundStyle(Theme.secondary)
                        }
                    }
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    @ViewBuilder
    private var indicatorView: some View {
        if chat.needsAttention {
            Circle()
                .fill(Theme.attention)
                .frame(width: 9, height: 9)
        } else if chat.isWorking {
            ProgressView()
                .controlSize(.mini)
                .tint(Theme.accent)
        } else if chat.isHibernated {
            Image(systemName: "moon.zzz")
                .font(.caption)
                .foregroundStyle(Theme.tertiary)
        } else if chat.hasUnread {
            Circle()
                .fill(Theme.accent)
                .frame(width: 8, height: 8)
        } else {
            Circle()
                .fill(Theme.online.opacity(0.6))
                .frame(width: 7, height: 7)
        }
    }
}

import SwiftUI

import NiuMaDevCore

struct HostListView: View {
    @Bindable var model: AppModel
    let onSelectChat: (ChatRoute) -> Void

    @State private var renamingChat: ChatSummaryRecord?
    @State private var renameDraft: String = ""
    @State private var deletingChat: ChatSummaryRecord?
    @State private var toolsTarget: WorkspaceToolsTarget?
    @State private var workbenchTarget: HostWorkbenchTarget?
    @State private var busyEntryIds: Set<String> = []
    @State private var actionError: String?

    private var hasAnyArchivedChats: Bool {
        model.chatsByHost.values.contains { list in
            list.contains { $0.isArchived }
        }
    }

    private var attentionEntries: [FeedEntryRecord] {
        model.feedEntries.filter { $0.bucket == .needsYou }
    }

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

                    if !attentionEntries.isEmpty {
                        Section {
                            ForEach(attentionEntries) { entry in
                                FeedEntryRow(
                                    entry: entry,
                                    isBusy: busyEntryIds.contains(entry.id),
                                    onTap: {
                                        onSelectChat(ChatRoute(hostId: entry.hostId, chatId: entry.chat.chatId))
                                    },
                                    onPermissionRespond: { requestId, optionId in
                                        respondPermission(entry: entry, requestId: requestId, optionId: optionId)
                                    },
                                    onArtifactReview: { artifactId, action in
                                        reviewArtifact(entry: entry, artifactId: artifactId, action: action)
                                    }
                                )
                                .listRowBackground(Theme.card)
                                .listRowInsets(EdgeInsets(top: 10, leading: 14, bottom: 10, trailing: 14))
                            }
                        } header: {
                            HStack(spacing: 6) {
                                SectionLabel(tr("Needs You"))

                                Text("\(attentionEntries.count)")
                                    .font(.caption2.weight(.bold))
                                    .foregroundStyle(Theme.onAccent)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(Theme.attention, in: .capsule)
                                    .textCase(nil)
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
                            onArchiveChat: { chat in
                                performChatAction {
                                    try await model.archiveChat(hostId: chat.hostId, chatId: chat.chatId)
                                }
                            },
                            onUnarchiveChat: { chat in
                                performChatAction {
                                    try await model.unarchiveChat(hostId: chat.hostId, chatId: chat.chatId)
                                }
                            },
                            onCloseChat: { chat in
                                performChatAction {
                                    try await model.closeChat(hostId: chat.hostId, chatId: chat.chatId)
                                }
                            },
                            onRequestDeleteChat: { chat in
                                deletingChat = chat
                            },
                            onOpenWorkspaceTools: { workspace in
                                toolsTarget = WorkspaceToolsTarget(
                                    hostId: host.hostId,
                                    hostName: host.hostName,
                                    workspace: workspace
                                )
                            },
                            onOpenHostWorkbench: {
                                workbenchTarget = HostWorkbenchTarget(
                                    hostId: host.hostId,
                                    hostName: host.hostName
                                )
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
        .navigationTitle("NiuMaDev")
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
                HStack(spacing: 12) {
                    if hasAnyArchivedChats || model.showArchivedChats {
                        Button {
                            withAnimation(.snappy(duration: 0.2)) {
                                model.showArchivedChats.toggle()
                            }
                        } label: {
                            Image(systemName: model.showArchivedChats ? "archivebox.fill" : "archivebox")
                        }
                        .accessibilityLabel(tr("Toggle Archived Sessions"))
                        .accessibilityIdentifier("hosts.archiveToggle")
                    }

                    if let firstOnline = model.hosts.first(where: { $0.status.isOnline }) {
                        Button {
                            model.newSessionHostId = firstOnline.hostId
                        } label: {
                            Image(systemName: "square.and.pencil")
                        }
                        .accessibilityLabel(tr("New Session"))
                    }

                    Button {
                        model.showingPairing = true
                    } label: {
                        Image(systemName: "qrcode.viewfinder")
                    }
                    .accessibilityLabel(tr("Pair Computer"))
                }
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
        .confirmationDialog(
            tr("Delete Session?"),
            isPresented: Binding(
                get: { deletingChat != nil },
                set: { if !$0 { deletingChat = nil } }
            ),
            titleVisibility: .visible
        ) {
            if let chat = deletingChat {
                Button(tr("Delete"), role: .destructive) {
                    deletingChat = nil
                    performChatAction {
                        try await model.deleteChat(hostId: chat.hostId, chatId: chat.chatId)
                    }
                }
            }

            Button(tr("Cancel"), role: .cancel) {
                deletingChat = nil
            }
        } message: {
            Text(tr("This permanently removes the session and its conversation history on the host."))
        }
        .sheet(item: $toolsTarget) { target in
            WorkspaceToolsSheet(model: model, target: target)
        }
        .sheet(item: $workbenchTarget) { target in
            HostWorkbenchSheet(model: model, target: target, onOpenChat: onSelectChat)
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

    private func respondPermission(entry: FeedEntryRecord, requestId: String, optionId: String?) {
        busyEntryIds.insert(entry.id)
        actionError = nil

        Task {
            defer { busyEntryIds.remove(entry.id) }

            do {
                try await model.quickRespondPermission(
                    hostId: entry.hostId,
                    chatId: entry.chat.chatId,
                    requestId: requestId,
                    optionId: optionId
                )
            } catch let error as MobileError {
                actionError = error.friendlyMessage
            } catch {
                actionError = error.localizedDescription
            }
        }
    }

    private func reviewArtifact(entry: FeedEntryRecord, artifactId: String, action: ArtifactAction) {
        busyEntryIds.insert(entry.id)
        actionError = nil

        Task {
            defer { busyEntryIds.remove(entry.id) }

            do {
                try await model.quickReviewArtifact(
                    hostId: entry.hostId,
                    chatId: entry.chat.chatId,
                    artifactId: artifactId,
                    action: action
                )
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
    let onArchiveChat: (ChatSummaryRecord) -> Void
    let onUnarchiveChat: (ChatSummaryRecord) -> Void
    let onCloseChat: (ChatSummaryRecord) -> Void
    let onRequestDeleteChat: (ChatSummaryRecord) -> Void
    let onOpenWorkspaceTools: (WorkspaceRecord) -> Void
    let onOpenHostWorkbench: () -> Void

    var body: some View {
        let workspaces = model.workspacesByHost[host.hostId] ?? []
        let chats = model.chatsByHost[host.hostId] ?? []

        Section {
            if !host.status.isOnline && chats.isEmpty {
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
            } else if host.status.isOnline && host.isSyncing && workspaces.isEmpty && chats.isEmpty {
                HStack(spacing: 10) {
                    ProgressView()
                        .controlSize(.small)
                        .tint(Theme.accent)
                    Text(tr("Loading workspaces..."))
                        .font(.subheadline)
                        .foregroundStyle(Theme.secondary)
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
                        .filter {
                            $0.workspaceId == workspace.id
                                && (ChatLifecycle(rawValue: $0.lifecycle) == .open
                                    || (model.showArchivedChats && $0.isArchived))
                        }
                        .sorted { $0.updatedAtMs > $1.updatedAtMs }

                    let foldKey = "\(host.hostId)/\(workspace.id)"
                    let isExpanded = model.isWorkspaceExpanded(for: foldKey)
                    let visibleChats = isExpanded ? wsChats : []

                    WorkspaceGroupRow(
                        workspace: workspace,
                        isExpanded: isExpanded,
                        totalCount: wsChats.count,
                        canOpenTools: host.status.isOnline,
                        onToggleExpand: {
                            withAnimation(.snappy(duration: 0.28)) {
                                model.toggleWorkspaceExpanded(for: foldKey)
                            }
                        },
                        onOpenTools: {
                            onOpenWorkspaceTools(workspace)
                        }
                    )
                    .listRowBackground(Theme.card.opacity(0.65))

                    ForEach(visibleChats) { chat in
                        ChatSummaryRow(chat: chat) {
                            onSelectChat(ChatRoute(hostId: host.hostId, chatId: chat.chatId))
                        }
                        .listRowBackground(Theme.card)
                        .transition(.opacity.combined(with: .move(edge: .top)))
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                onRequestDeleteChat(chat)
                            } label: {
                                Label(tr("Delete"), systemImage: "trash")
                            }

                            if chat.isArchived {
                                Button {
                                    onUnarchiveChat(chat)
                                } label: {
                                    Label(tr("Unarchive"), systemImage: "tray.and.arrow.up")
                                }
                                .tint(Theme.accent)
                            } else {
                                Button {
                                    onArchiveChat(chat)
                                } label: {
                                    Label(tr("Archive"), systemImage: "archivebox")
                                }
                                .tint(Theme.secondary)

                                if !chat.isHibernated {
                                    Button {
                                        onHibernateChat(chat)
                                    } label: {
                                        Label(tr("Hibernate"), systemImage: "moon.zzz")
                                    }
                                    .tint(Theme.attention)
                                }
                            }

                            Button {
                                onRenameChat(chat)
                            } label: {
                                Label(tr("Rename"), systemImage: "pencil")
                            }
                            .tint(Theme.accent)
                        }
                        .contextMenu {
                            Button {
                                onRenameChat(chat)
                            } label: {
                                Label(tr("Rename"), systemImage: "pencil")
                            }

                            if chat.isArchived {
                                Button {
                                    onUnarchiveChat(chat)
                                } label: {
                                    Label(tr("Unarchive"), systemImage: "tray.and.arrow.up")
                                }
                            } else {
                                if !chat.isHibernated {
                                    Button {
                                        onHibernateChat(chat)
                                    } label: {
                                        Label(tr("Hibernate"), systemImage: "moon.zzz")
                                    }
                                }

                                Button {
                                    onArchiveChat(chat)
                                } label: {
                                    Label(tr("Archive"), systemImage: "archivebox")
                                }

                                Button {
                                    onCloseChat(chat)
                                } label: {
                                    Label(tr("Close"), systemImage: "xmark.circle")
                                }
                            }

                            Divider()

                            Button(role: .destructive) {
                                onRequestDeleteChat(chat)
                            } label: {
                                Label(tr("Delete"), systemImage: "trash")
                            }
                        }
                    }
                }

                if host.hasMoreChats && host.status.isOnline {
                    Button {
                        Task {
                            _ = try? await model.loadMoreChats(hostId: host.hostId)
                        }
                    } label: {
                        HStack {
                            Spacer()
                            Text(tr("Load More Sessions"))
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.accent)
                            Spacer()
                        }
                        .padding(.vertical, 4)
                    }
                    .listRowBackground(Theme.card.opacity(0.65))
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

                if host.status.isOnline {
                    Button(action: onOpenHostWorkbench) {
                        Image(systemName: "slider.horizontal.3")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Theme.ink)
                            .frame(width: 26, height: 26)
                            .glassCircle(interactive: true)
                    }
                    .buttonStyle(.plain)
                    .textCase(nil)
                    .accessibilityLabel(tr("Host Workbench"))

                    Button {
                        model.newSessionHostId = host.hostId
                    } label: {
                        Image(systemName: "plus")
                            .font(.system(size: 12, weight: .bold))
                            .foregroundStyle(Theme.onAccent)
                            .frame(width: 26, height: 26)
                            .glassCircle(tint: Theme.accent, interactive: true)
                    }
                    .buttonStyle(.plain)
                    .textCase(nil)
                    .accessibilityLabel(tr("New Session"))
                }
            }
        }
    }
}

private struct WorkspaceGroupRow: View {
    let workspace: WorkspaceRecord
    let isExpanded: Bool
    let totalCount: Int
    let canOpenTools: Bool
    let onToggleExpand: () -> Void
    let onOpenTools: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            Button(action: onToggleExpand) {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.down")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.secondary)
                        .frame(width: 14)
                        .rotationEffect(.degrees(isExpanded ? 0 : -90))
                        .animation(.snappy(duration: 0.25), value: isExpanded)

                    Image(systemName: workspace.temporary ? "clock.arrow.circlepath" : "folder.fill")
                        .font(.caption)
                        .foregroundStyle(workspace.temporary ? Theme.attention : Theme.directory)
                    Text(workspace.name)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(1)

                    if workspace.temporary {
                        Text(tr("Temporary"))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Theme.attention)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.attention.opacity(0.14), in: .capsule)
                    }

                    if let branch = workspace.gitBranch, !branch.isEmpty {
                        Text(branch)
                            .font(.caption2)
                            .foregroundStyle(Theme.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.fill, in: .capsule)
                    }

                    Text("\(totalCount)")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(Theme.tertiary)
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if canOpenTools {
                Button(action: onOpenTools) {
                    Image(systemName: "folder.badge.gearshape")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.accent)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 4)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(tr("Workspace Files & Git"))
            }
        }
    }
}

private struct ChatSummaryRow: View {
    let chat: ChatSummaryRecord
    let onTap: () -> Void

    private var hasIndicator: Bool {
        chat.needsAttention
            || chat.isWorking
            || chat.isArchived
            || chat.isHibernated
            || chat.hasUnread
    }

    private var hasSubtitleContent: Bool {
        chat.isArchived
            || chat.isHibernated
            || !(chat.latestPreview ?? "").isEmpty
            || chat.activeSubagentCount > 0
            || chat.activeBgTaskCount > 0
            || chat.changedFilesCount > 0
    }

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 10) {
                if hasIndicator {
                    indicatorView
                        .frame(width: 16)
                }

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

                    if hasSubtitleContent {
                        HStack(spacing: 6) {
                            if chat.isArchived {
                                Text(tr("Archived"))
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.secondary)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(Theme.fill, in: .capsule)
                            } else if chat.isHibernated {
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

                            if chat.activeSubagentCount > 0 {
                                Label("\(chat.activeSubagentCount)", systemImage: "person.2")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                            }

                            if chat.activeBgTaskCount > 0 {
                                Label("\(chat.activeBgTaskCount)", systemImage: "terminal")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                            }

                            if chat.changedFilesCount > 0 {
                                Label("\(chat.changedFilesCount)", systemImage: "doc.badge.plus")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                            }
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
        } else if chat.isArchived {
            Image(systemName: "archivebox")
                .font(.caption)
                .foregroundStyle(Theme.tertiary)
        } else if chat.isHibernated {
            Image(systemName: "moon.zzz")
                .font(.caption)
                .foregroundStyle(Theme.tertiary)
        } else if chat.hasUnread {
            Circle()
                .fill(Theme.accent)
                .frame(width: 8, height: 8)
        }
    }
}

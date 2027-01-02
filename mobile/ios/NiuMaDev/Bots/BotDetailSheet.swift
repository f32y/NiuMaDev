import SwiftUI

import NiuMaDevCore

enum BotDetailTab: String, CaseIterable, Identifiable {
    case items
    case automations

    var id: String { rawValue }
}

struct BotDetailSheetInput: Identifiable, Hashable {
    let hostId: String
    let botId: String
    let initialTab: BotDetailTab

    var id: String { "\(hostId)/\(botId)/\(initialTab.rawValue)" }
}

private enum BotRunDisplayEntry: Identifiable {
    case single(RemoteBotAutomationRunSummary)
    case skippedGroup(id: String, runs: [RemoteBotAutomationRunSummary])

    var id: String {
        switch self {
        case .single(let run): run.runId
        case .skippedGroup(let id, _): id
        }
    }
}

private struct BotDetailDerivedModel {
    static let empty = BotDetailDerivedModel(
        items: [],
        needsYouItems: [],
        activeItems: [],
        completedItems: [],
        automations: [],
        recentRuns: [],
        automationNamesById: [:],
        groupedRuns: [],
        activeRunCount: 0
    )

    let items: [RemoteBotItemSummary]
    let needsYouItems: [RemoteBotItemSummary]
    let activeItems: [RemoteBotItemSummary]
    let completedItems: [RemoteBotItemSummary]
    let automations: [RemoteBotAutomationSummary]
    let recentRuns: [RemoteBotAutomationRunSummary]
    let automationNamesById: [String: String]
    let groupedRuns: [BotRunDisplayEntry]
    let activeRunCount: Int

    static func build(from payload: RemoteBotDetailPayload) -> BotDetailDerivedModel {
        let items = payload.items ?? []
        var needsYou: [RemoteBotItemSummary] = []
        var active: [RemoteBotItemSummary] = []
        var completed: [RemoteBotItemSummary] = []

        for item in items {
            switch item.status {
            case .needsYou:
                needsYou.append(item)
            case .working, .waiting, .planned:
                active.append(item)
            case .done, .canceled:
                completed.append(item)
            case .unknown:
                active.append(item)
            }
        }

        let automations = payload.automations ?? []
        let recentRuns = payload.recentRuns ?? []
        let namesById = Dictionary(uniqueKeysWithValues: automations.map { ($0.automationId, $0.name) })

        var entries: [BotRunDisplayEntry] = []
        var skippedBatch: [RemoteBotAutomationRunSummary] = []
        var activeRunCount = 0

        func flushSkipped() {
            guard !skippedBatch.isEmpty else { return }

            if skippedBatch.count == 1, let only = skippedBatch.first {
                entries.append(.single(only))
            } else if let first = skippedBatch.first {
                entries.append(.skippedGroup(id: "skipped-\(first.runId)", runs: skippedBatch))
            }

            skippedBatch.removeAll(keepingCapacity: true)
        }

        for run in recentRuns {
            if run.status.isActive {
                activeRunCount += 1
            }

            if run.status.isSkipped {
                skippedBatch.append(run)
            } else {
                flushSkipped()
                entries.append(.single(run))
            }
        }

        flushSkipped()

        return BotDetailDerivedModel(
            items: items,
            needsYouItems: needsYou,
            activeItems: active,
            completedItems: completed,
            automations: automations,
            recentRuns: recentRuns,
            automationNamesById: namesById,
            groupedRuns: entries,
            activeRunCount: activeRunCount
        )
    }
}

/// Sheet showing a Bot's work items (including interactive Needs You cards), scheduled
/// automations, and recent execution history with collapsible consecutive skipped runs.
struct BotDetailSheet: View {
    @Bindable var model: AppModel
    let input: BotDetailSheetInput
    let onOpenChat: (ChatRoute) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var selectedTab: BotDetailTab
    @State private var detail: RemoteBotDetailPayload?
    @State private var derived: BotDetailDerivedModel = .empty
    @State private var isLoading = false
    @State private var inFlightLoad = false
    @State private var pendingSilentReload = false
    @State private var errorMessage: String?
    @State private var busyIds: Set<String> = []
    @State private var answerDrafts: [String: String] = [:]
    @State private var showCompletedItems = false
    @State private var expandedSkippedGroupIds: Set<String> = []
    @State private var loadedItems: [String: RemoteBotItemDetailPayload] = [:]
    @State private var loadedAutomations: [String: RemoteBotAutomationSummary] = [:]
    @State private var loadedRuns: [String: RemoteBotAutomationRunSummary] = [:]
    @State private var expandedDetailKeys: Set<String> = []
    @State private var loadingDetailKeys: Set<String> = []

    init(
        model: AppModel,
        input: BotDetailSheetInput,
        onOpenChat: @escaping (ChatRoute) -> Void
    ) {
        self.model = model
        self.input = input
        self.onOpenChat = onOpenChat
        self._selectedTab = State(initialValue: input.initialTab)
    }

    private var liveBot: BotRecord? {
        model.bot(hostId: input.hostId, botId: input.botId)
    }

    private var isHostOnline: Bool {
        model.host(for: input.hostId)?.status.isOnline == true
    }

    private var isBotPaused: Bool {
        liveBot?.paused ?? (detail?.bot.paused == true)
    }

    private var botDisplayName: String {
        liveBot?.name ?? detail?.bot.name ?? tr("Bot")
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("", selection: $selectedTab) {
                    Text(itemsTabLabel).tag(BotDetailTab.items)
                    Text(automationsTabLabel).tag(BotDetailTab.automations)
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .background(Theme.canvas)

                contentBody
            }
            .background(Theme.canvas)
            .navigationTitle(botDisplayName)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }

                ToolbarItem(placement: .topBarTrailing) {
                    HStack(spacing: 12) {
                        if isHostOnline {
                            Button {
                                toggleBotPaused()
                            } label: {
                                Image(systemName: isBotPaused ? "play.circle" : "pause.circle")
                            }
                            .disabled(busyIds.contains("pause-bot"))
                            .accessibilityLabel(isBotPaused ? tr("Resume Bot") : tr("Pause Bot"))

                            Button {
                                Task { await loadDetail() }
                            } label: {
                                Image(systemName: "arrow.clockwise")
                            }
                            .disabled(isLoading)
                            .accessibilityLabel(tr("Refresh"))
                        }
                    }
                }
            }
            .task {
                await loadDetail()
            }
            .onChange(of: liveBot) { _, _ in
                Task { await loadDetail(silent: true) }
            }
        }
        .presentationDetents([.large, .medium])
        .presentationDragIndicator(.visible)
    }

    private var itemsTabLabel: String {
        let count = derived.needsYouItems.count
        return count > 0 ? "\(tr("Items")) (\(count))" : tr("Items")
    }

    private var automationsTabLabel: String {
        let activeCount = derived.activeRunCount
        return activeCount > 0 ? "\(tr("Automations")) (\(activeCount))" : tr("Automations")
    }

    @ViewBuilder
    private var contentBody: some View {
        if isLoading && detail == nil {
            VStack(spacing: 12) {
                ProgressView()
                    .tint(Theme.accent)
                Text(tr("Loading..."))
                    .font(.subheadline)
                    .foregroundStyle(Theme.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            List {
                if let errorMessage {
                    Section {
                        HStack {
                            Text(errorMessage)
                                .font(.footnote)
                                .foregroundStyle(Theme.danger)
                            Spacer()
                            Button(tr("Dismiss")) {
                                self.errorMessage = nil
                            }
                            .font(.footnote)
                        }
                        .listRowBackground(Theme.card)
                    }
                }

                if isBotPaused {
                    Section {
                        HStack(spacing: 8) {
                            Image(systemName: "pause.circle.fill")
                                .foregroundStyle(Theme.attention)
                            Text(tr("This Bot is paused. Scheduled automations will not run until resumed."))
                                .font(.footnote)
                                .foregroundStyle(Theme.secondary)
                        }
                        .listRowBackground(Theme.card)
                    }
                }

                switch selectedTab {
                case .items:
                    itemsSections
                case .automations:
                    automationsSections
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .refreshable {
                await loadDetail()
            }
        }
    }

    @ViewBuilder
    private var itemsSections: some View {
        if derived.items.isEmpty {
            Section {
                ContentUnavailableView(
                    tr("No Work Items"),
                    systemImage: "checklist",
                    description: Text(tr("Tasks and questions tracked by this Bot will appear here."))
                )
                .listRowBackground(Color.clear)
            }
        } else {
            if !derived.needsYouItems.isEmpty {
                Section {
                    ForEach(derived.needsYouItems, id: \.itemId) { item in
                        NeedsYouItemCard(
                            item: item,
                            draft: Binding(
                                get: { answerDrafts[item.itemId] ?? "" },
                                set: { answerDrafts[item.itemId] = $0 }
                            ),
                            isBusy: busyIds.contains(item.itemId),
                            isOnline: isHostOnline,
                            onAnswer: { answer in
                                submitItemAnswer(item: item, answerText: answer)
                            },
                            onOpenChat: item.originChatId.map { chatId in
                                { openLinkedChat(chatId: chatId) }
                            }
                        )
                        .listRowBackground(Theme.card)
                        .listRowInsets(EdgeInsets(top: 12, leading: 14, bottom: 12, trailing: 14))
                    }
                } header: {
                    HStack(spacing: 6) {
                        SectionLabel(tr("Needs You"))

                        Text("\(derived.needsYouItems.count)")
                            .font(.caption2.weight(.bold).monospacedDigit())
                            .foregroundStyle(Theme.onAccent)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Theme.attention, in: .capsule)
                            .textCase(nil)
                    }
                }
            }

            if !derived.activeItems.isEmpty {
                Section {
                    ForEach(derived.activeItems, id: \.itemId) { item in
                        let resolvedItem = loadedItems[item.itemId]?.item ?? item
                        let detailKey = "item-\(item.itemId)"

                        BotItemRowView(
                            item: resolvedItem,
                            isBusy: busyIds.contains(item.itemId),
                            isOnline: isHostOnline,
                            isDetailExpanded: expandedDetailKeys.contains(detailKey),
                            isLoadingDetail: loadingDetailKeys.contains(detailKey),
                            onToggleDetail: {
                                toggleItemDetail(item)
                            },
                            onMarkDone: { updateItemStatus(item: item, status: .done) },
                            onCancel: { updateItemStatus(item: item, status: .canceled) },
                            onOpenChat: item.originChatId.map { chatId in
                                { openLinkedChat(chatId: chatId) }
                            }
                        )
                        .listRowBackground(Theme.card)
                    }
                } header: {
                    SectionLabel(tr("Active"))
                }
            }

            if !derived.completedItems.isEmpty {
                Section {
                    DisclosureGroup(isExpanded: $showCompletedItems) {
                        ForEach(derived.completedItems, id: \.itemId) { item in
                            let resolvedItem = loadedItems[item.itemId]?.item ?? item
                            let detailKey = "item-\(item.itemId)"

                            BotItemRowView(
                                item: resolvedItem,
                                isBusy: false,
                                isOnline: isHostOnline,
                                isDetailExpanded: expandedDetailKeys.contains(detailKey),
                                isLoadingDetail: loadingDetailKeys.contains(detailKey),
                                onToggleDetail: {
                                    toggleItemDetail(item)
                                },
                                onMarkDone: nil,
                                onCancel: nil,
                                onOpenChat: item.originChatId.map { chatId in
                                    { openLinkedChat(chatId: chatId) }
                                }
                            )
                        }
                    } label: {
                        HStack(spacing: 6) {
                            Text(tr("Completed"))
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                            Text("\(derived.completedItems.count)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(Theme.tertiary)
                        }
                    }
                    .listRowBackground(Theme.card)
                }
            }
        }
    }

    @ViewBuilder
    private var automationsSections: some View {
        if derived.automations.isEmpty && derived.recentRuns.isEmpty {
            Section {
                ContentUnavailableView(
                    tr("No Automations"),
                    systemImage: "clock.arrow.2.circlepath",
                    description: Text(tr("Scheduled tasks configured on your paired computer will appear here."))
                )
                .listRowBackground(Color.clear)
            }
        } else {
            if !derived.automations.isEmpty {
                Section {
                    ForEach(derived.automations, id: \.automationId) { auto in
                        let resolvedAuto = loadedAutomations[auto.automationId] ?? auto
                        let detailKey = "auto-\(auto.automationId)"

                        BotAutomationRowView(
                            automation: resolvedAuto,
                            isBotPaused: isBotPaused,
                            isOnline: isHostOnline,
                            isBusy: busyIds.contains(auto.automationId),
                            isDetailExpanded: expandedDetailKeys.contains(detailKey),
                            isLoadingDetail: loadingDetailKeys.contains(detailKey),
                            onToggleDetail: {
                                toggleAutomationDetail(auto)
                            },
                            onToggleEnabled: { nextEnabled in
                                setAutomationEnabled(auto: auto, enabled: nextEnabled)
                            },
                            onRunNow: {
                                runAutomationNow(auto: auto)
                            }
                        )
                        .listRowBackground(Theme.card)
                    }
                } header: {
                    SectionLabel(tr("Schedules"))
                }
            }

            if !derived.groupedRuns.isEmpty {
                Section {
                    ForEach(derived.groupedRuns) { entry in
                        switch entry {
                        case .single(let run):
                            let resolvedRun = loadedRuns[run.runId] ?? run
                            let detailKey = "run-\(run.runId)"

                            BotAutomationRunRowView(
                                run: resolvedRun,
                                automationName: derived.automationNamesById[run.automationId]
                                    ?? tr("Automation"),
                                isBusy: busyIds.contains(run.runId),
                                isOnline: isHostOnline,
                                isDetailExpanded: expandedDetailKeys.contains(detailKey),
                                isLoadingDetail: loadingDetailKeys.contains(detailKey),
                                onToggleDetail: {
                                    toggleRunDetail(run)
                                },
                                onOpenChat: run.chatId.map { chatId in
                                    { openLinkedChat(chatId: chatId) }
                                },
                                onCancel: run.status.isActive
                                    ? { cancelAutomationRun(run: run) }
                                    : nil
                            )
                            .listRowBackground(Theme.card)

                        case .skippedGroup(let groupId, let runs):
                            let isExpanded = expandedSkippedGroupIds.contains(groupId)

                            VStack(alignment: .leading, spacing: 8) {
                                Button {
                                    withAnimation(.snappy(duration: 0.24)) {
                                        if isExpanded {
                                            expandedSkippedGroupIds.remove(groupId)
                                        } else {
                                            expandedSkippedGroupIds.insert(groupId)
                                        }
                                    }
                                } label: {
                                    HStack(spacing: 8) {
                                        Image(systemName: "chevron.right")
                                            .font(.caption2.weight(.semibold))
                                            .foregroundStyle(Theme.secondary)
                                            .rotationEffect(.degrees(isExpanded ? 90 : 0))
                                        Image(systemName: "forward.end.circle")
                                            .font(.subheadline)
                                            .foregroundStyle(Theme.secondary)
                                        Text(tr("Skipped (%d runs)", runs.count))
                                            .font(.subheadline.weight(.medium))
                                            .foregroundStyle(Theme.secondary)
                                        Spacer()

                                        if let latest = runs.first {
                                            Text(RelativeTime.format(ms: latest.createdAtMs))
                                                .font(.caption2)
                                                .foregroundStyle(Theme.tertiary)
                                        }
                                    }
                                    .contentShape(Rectangle())
                                }
                                .buttonStyle(.plain)

                                if isExpanded {
                                    VStack(spacing: 10) {
                                        ForEach(runs, id: \.runId) { run in
                                            Divider()

                                            let resolvedRun = loadedRuns[run.runId] ?? run
                                            let detailKey = "run-\(run.runId)"

                                            BotAutomationRunRowView(
                                                run: resolvedRun,
                                                automationName: derived.automationNamesById[run.automationId]
                                                    ?? tr("Automation"),
                                                isBusy: false,
                                                isOnline: isHostOnline,
                                                isDetailExpanded: expandedDetailKeys.contains(detailKey),
                                                isLoadingDetail: loadingDetailKeys.contains(detailKey),
                                                onToggleDetail: {
                                                    toggleRunDetail(run)
                                                },
                                                onOpenChat: run.chatId.map { chatId in
                                                    { openLinkedChat(chatId: chatId) }
                                                },
                                                onCancel: nil
                                            )
                                        }
                                    }
                                    .transition(.opacity.combined(with: .move(edge: .top)))
                                }
                            }
                            .listRowBackground(Theme.card.opacity(0.8))
                        }
                    }
                } header: {
                    SectionLabel(tr("Recent Runs"))
                }
            }
        }
    }

    private func openLinkedChat(chatId: String) {
        model.registerBotChat(hostId: input.hostId, chatId: chatId, botId: input.botId)
        dismiss()
        onOpenChat(ChatRoute(hostId: input.hostId, chatId: chatId))
    }

    private func applyDetail(_ fetched: RemoteBotDetailPayload) {
        guard detail != fetched else { return }
        detail = fetched
        derived = BotDetailDerivedModel.build(from: fetched)
    }

    private func loadDetail(silent: Bool = false) async {
        if inFlightLoad {
            pendingSilentReload = true
            return
        }

        inFlightLoad = true

        if !silent {
            isLoading = true
            errorMessage = nil
        }

        defer {
            inFlightLoad = false

            if !silent {
                isLoading = false
            }

            if pendingSilentReload {
                pendingSilentReload = false
                Task { await loadDetail(silent: true) }
            }
        }

        do {
            let fetched = try await model.fetchBotDetail(hostId: input.hostId, botId: input.botId)
            applyDetail(fetched)
        } catch let error as MobileError {
            if !silent {
                errorMessage = error.friendlyMessage
            }
        } catch {
            if !silent {
                errorMessage = error.localizedDescription
            }
        }
    }

    private func performAction(
        key: String,
        refreshAfter: Bool = true,
        _ work: @escaping () async throws -> Void
    ) {
        guard !busyIds.contains(key) else { return }
        busyIds.insert(key)
        errorMessage = nil

        Task {
            defer { busyIds.remove(key) }

            do {
                try await work()
                if refreshAfter {
                    await loadDetail(silent: true)
                }
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }

    private func toggleBotPaused() {
        let nextPaused = !isBotPaused

        performAction(key: "pause-bot", refreshAfter: false) {
            _ = try await model.setBotPaused(
                hostId: input.hostId,
                botId: input.botId,
                paused: nextPaused
            )
        }
    }

    private func submitItemAnswer(item: RemoteBotItemSummary, answerText: String) {
        let trimmed = answerText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }

        performAction(key: item.itemId) {
            _ = try await model.answerBotItem(
                hostId: input.hostId,
                itemId: item.itemId,
                answerText: trimmed,
                expectedVersion: item.version
            )

            answerDrafts.removeValue(forKey: item.itemId)
        }
    }

    private func updateItemStatus(item: RemoteBotItemSummary, status: BotItemStatus) {
        performAction(key: item.itemId) {
            _ = try await model.updateBotItemStatus(
                hostId: input.hostId,
                itemId: item.itemId,
                status: status,
                expectedVersion: item.version
            )
        }
    }

    private func setAutomationEnabled(auto: RemoteBotAutomationSummary, enabled: Bool) {
        performAction(key: auto.automationId) {
            _ = try await model.setBotAutomationEnabled(
                hostId: input.hostId,
                automationId: auto.automationId,
                enabled: enabled
            )
        }
    }

    private func runAutomationNow(auto: RemoteBotAutomationSummary) {
        performAction(key: auto.automationId) {
            _ = try await model.runBotAutomationNow(
                hostId: input.hostId,
                automationId: auto.automationId
            )
        }
    }

    private func cancelAutomationRun(run: RemoteBotAutomationRunSummary) {
        performAction(key: run.runId) {
            _ = try await model.cancelBotAutomationRun(hostId: input.hostId, runId: run.runId)
        }
    }

    private func toggleItemDetail(_ item: RemoteBotItemSummary) {
        let key = "item-\(item.itemId)"

        if expandedDetailKeys.contains(key) {
            expandedDetailKeys.remove(key)
            return
        }

        expandedDetailKeys.insert(key)

        guard item.detailOmitted == true, loadedItems[item.itemId] == nil, !loadingDetailKeys.contains(key) else {
            return
        }

        loadingDetailKeys.insert(key)

        Task {
            defer { loadingDetailKeys.remove(key) }
            if let loaded = try? await model.fetchBotItemDetail(hostId: input.hostId, itemId: item.itemId) {
                loadedItems[item.itemId] = loaded
            }
        }
    }

    private func toggleAutomationDetail(_ auto: RemoteBotAutomationSummary) {
        let key = "auto-\(auto.automationId)"

        if expandedDetailKeys.contains(key) {
            expandedDetailKeys.remove(key)
            return
        }

        expandedDetailKeys.insert(key)

        guard auto.detailOmitted == true, loadedAutomations[auto.automationId] == nil, !loadingDetailKeys.contains(key) else {
            return
        }

        loadingDetailKeys.insert(key)

        Task {
            defer { loadingDetailKeys.remove(key) }
            if let loaded = try? await model.fetchBotAutomationDetail(hostId: input.hostId, automationId: auto.automationId) {
                loadedAutomations[auto.automationId] = loaded
            }
        }
    }

    private func toggleRunDetail(_ run: RemoteBotAutomationRunSummary) {
        let key = "run-\(run.runId)"

        if expandedDetailKeys.contains(key) {
            expandedDetailKeys.remove(key)
            return
        }

        expandedDetailKeys.insert(key)

        guard run.detailOmitted == true, loadedRuns[run.runId] == nil, !loadingDetailKeys.contains(key) else {
            return
        }

        loadingDetailKeys.insert(key)

        Task {
            defer { loadingDetailKeys.remove(key) }
            if let loaded = try? await model.fetchBotRunDetail(hostId: input.hostId, runId: run.runId) {
                loadedRuns[run.runId] = loaded
            }
        }
    }
}

private struct NeedsYouItemCard: View {
    let item: RemoteBotItemSummary
    @Binding var draft: String
    let isBusy: Bool
    let isOnline: Bool
    let onAnswer: (String) -> Void
    let onOpenChat: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("#\(item.number)")
                    .font(Theme.mono(12, weight: .semibold))
                    .foregroundStyle(Theme.attention)
                Text(item.title)
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(Theme.ink)
                Spacer(minLength: 4)
                Text(RelativeTime.format(ms: item.updatedAtMs))
                    .font(.caption2)
                    .foregroundStyle(Theme.tertiary)
            }

            if let ask = item.question?.ask, !ask.isEmpty {
                Text(ask)
                    .font(.subheadline)
                    .foregroundStyle(Theme.ink2)
            }

            if let options = item.question?.options, !options.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(options, id: \.self) { option in
                        Button {
                            onAnswer(option)
                        } label: {
                            HStack {
                                Text(option)
                                    .font(.subheadline.weight(.medium))
                                    .multilineTextAlignment(.leading)
                                Spacer()
                                Image(systemName: "arrow.up.circle.fill")
                                    .font(.subheadline)
                            }
                        }
                        .buttonStyle(
                            ApprovalOptionButtonStyle(
                                tint: Theme.accent.opacity(0.14),
                                foreground: Theme.accent,
                                capsule: true
                            )
                        )
                        .disabled(!isOnline || isBusy)
                    }
                }
            }

            HStack(spacing: 8) {
                TextField(tr("Reply to Bot..."), text: $draft, axis: .vertical)
                    .lineLimit(1...3)
                    .font(.subheadline)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .background(Theme.fill, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .disabled(!isOnline || isBusy)

                Button {
                    onAnswer(draft)
                } label: {
                    if isBusy {
                        ProgressView()
                            .controlSize(.small)
                            .tint(Theme.onAccent)
                    } else {
                        Image(systemName: "paperplane.fill")
                            .font(.system(size: 13, weight: .semibold))
                    }
                }
                .buttonStyle(GlassActionPillStyle(tint: Theme.accent, prominent: true))
                .disabled(
                    !isOnline
                        || isBusy
                        || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                )
            }

            if let onOpenChat {
                Button(action: onOpenChat) {
                    Label(tr("Open Chat"), systemImage: "bubble.left.and.bubble.right")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.accent)
                }
                .buttonStyle(.plain)
            }
        }
    }
}

private struct BotItemRowView: View {
    let item: RemoteBotItemSummary
    let isBusy: Bool
    let isOnline: Bool
    let isDetailExpanded: Bool
    let isLoadingDetail: Bool
    let onToggleDetail: () -> Void
    let onMarkDone: (() -> Void)?
    let onCancel: (() -> Void)?
    let onOpenChat: (() -> Void)?

    private var hasExpandableDetail: Bool {
        item.detailOmitted == true
            || !(item.description ?? "").isEmpty
            || !(item.doneMeans ?? "").isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("#\(item.number)")
                    .font(Theme.mono(12, weight: .semibold))
                    .foregroundStyle(Theme.tertiary)
                Text(item.title)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Theme.ink)
                    .lineLimit(2)
                Spacer(minLength: 4)

                Text(item.status.label)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(item.status.color)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(item.status.color.opacity(0.14), in: .capsule)
            }

            if let waitNote = item.waitNote, !waitNote.isEmpty {
                Text(waitNote)
                    .font(.caption)
                    .foregroundStyle(Theme.attention)
                    .lineLimit(isDetailExpanded ? nil : 2)
            } else if let desc = item.description, !desc.isEmpty {
                Text(desc)
                    .font(.caption)
                    .foregroundStyle(Theme.secondary)
                    .lineLimit(isDetailExpanded ? nil : 2)
            }

            if isDetailExpanded {
                if isLoadingDetail {
                    HStack(spacing: 6) {
                        ProgressView()
                            .controlSize(.mini)
                        Text(tr("Loading details..."))
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                } else if let doneMeans = item.doneMeans, !doneMeans.isEmpty {
                    Text(doneMeans)
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
            }

            HStack(spacing: 12) {
                Text(RelativeTime.format(ms: item.updatedAtMs))
                    .font(.caption2)
                    .foregroundStyle(Theme.tertiary)

                if hasExpandableDetail {
                    Button(action: onToggleDetail) {
                        Text(isDetailExpanded ? tr("Hide") : tr("Details"))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Theme.accent)
                    }
                    .buttonStyle(.plain)
                }

                Spacer()

                if let onOpenChat {
                    Button(action: onOpenChat) {
                        Label(tr("Open Chat"), systemImage: "bubble.left.and.bubble.right")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.accent)
                    }
                    .buttonStyle(.plain)
                }

                if let onMarkDone, isOnline {
                    Button(action: onMarkDone) {
                        Text(tr("Mark Done"))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.online)
                    }
                    .buttonStyle(.plain)
                    .disabled(isBusy)
                }

                if let onCancel, isOnline {
                    Button(action: onCancel) {
                        Text(tr("Cancel"))
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.secondary)
                    }
                    .buttonStyle(.plain)
                    .disabled(isBusy)
                }
            }
        }
        .padding(.vertical, 2)
    }
}

private struct BotAutomationRowView: View {
    let automation: RemoteBotAutomationSummary
    let isBotPaused: Bool
    let isOnline: Bool
    let isBusy: Bool
    let isDetailExpanded: Bool
    let isLoadingDetail: Bool
    let onToggleDetail: () -> Void
    let onToggleEnabled: (Bool) -> Void
    let onRunNow: () -> Void

    private var hasExpandableDetail: Bool {
        automation.detailOmitted == true || !(automation.prompt ?? "").isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(automation.name)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(automation.enabled ? Theme.ink : Theme.secondary)
                        .lineLimit(1)

                    HStack(spacing: 6) {
                        Text(automation.schedule.humanLabel)
                            .font(.caption)
                            .foregroundStyle(Theme.accent)

                        if automation.hasPipeline == true {
                            Text(tr("Pipeline"))
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Theme.fill, in: .capsule)
                        } else if automation.hasPrecheck == true {
                            Text(tr("Precheck"))
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Theme.fill, in: .capsule)
                        }
                    }
                }

                Spacer(minLength: 8)

                Toggle(
                    "",
                    isOn: Binding(
                        get: { automation.enabled },
                        set: { onToggleEnabled($0) }
                    )
                )
                .labelsHidden()
                .disabled(!isOnline || isBusy)
            }

            if isDetailExpanded {
                if isLoadingDetail {
                    HStack(spacing: 6) {
                        ProgressView()
                            .controlSize(.mini)
                        Text(tr("Loading details..."))
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                } else if let prompt = automation.prompt, !prompt.isEmpty {
                    Text(prompt)
                        .font(.caption)
                        .foregroundStyle(Theme.secondary)
                        .textSelection(.enabled)
                }
            }

            HStack(spacing: 8) {
                if let nextMs = automation.nextRunAtMs, automation.enabled, !isBotPaused {
                    Label(formatShortDateTime(ms: nextMs), systemImage: "clock")
                        .font(.caption2)
                        .foregroundStyle(Theme.secondary)
                } else if let lastMs = automation.lastRunAtMs {
                    Label(RelativeTime.format(ms: lastMs), systemImage: "clock.arrow.circlepath")
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }

                if hasExpandableDetail {
                    Button(action: onToggleDetail) {
                        Text(isDetailExpanded ? tr("Hide") : tr("Details"))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Theme.accent)
                    }
                    .buttonStyle(.plain)
                }

                Spacer()

                Button(action: onRunNow) {
                    HStack(spacing: 4) {
                        if isBusy {
                            ProgressView()
                                .controlSize(.mini)
                        } else {
                            Image(systemName: "play.fill")
                                .font(.caption2)
                        }

                        Text(tr("Run Now"))
                    }
                }
                .buttonStyle(GlassActionPillStyle(tint: Theme.accent))
                .disabled(!isOnline || isBotPaused || isBusy)
            }
        }
        .padding(.vertical, 2)
    }
}

private struct BotAutomationRunRowView: View {
    let run: RemoteBotAutomationRunSummary
    let automationName: String
    let isBusy: Bool
    let isOnline: Bool
    let isDetailExpanded: Bool
    let isLoadingDetail: Bool
    let onToggleDetail: () -> Void
    let onOpenChat: (() -> Void)?
    let onCancel: (() -> Void)?

    private var hasExpandableDetail: Bool {
        run.detailOmitted == true
            || !(run.scriptErrors ?? []).isEmpty
            || !(run.itemRuns ?? []).isEmpty
    }

    private var durationText: String? {
        guard let start = run.startedAtMs, let finish = run.finishedAtMs, finish >= start else {
            return nil
        }
        return RelativeTime.duration(ms: finish - start)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                if run.status.isActive {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(run.status.color)
                } else {
                    Circle()
                        .fill(run.status.color)
                        .frame(width: 7, height: 7)
                }

                Text(automationName)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Theme.ink)
                    .lineLimit(1)

                Text(run.status.label)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(run.status.color)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(run.status.color.opacity(0.14), in: .capsule)

                Spacer(minLength: 4)

                Text(RelativeTime.format(ms: run.startedAtMs ?? run.createdAtMs))
                    .font(.caption2)
                    .foregroundStyle(Theme.tertiary)
            }

            if let errorText = run.errorText, !errorText.isEmpty {
                Text(errorText)
                    .font(.caption)
                    .foregroundStyle(Theme.danger)
                    .lineLimit(isDetailExpanded ? nil : 3)
            } else if let summary = run.summaryText, !summary.isEmpty {
                Text(summary)
                    .font(.caption)
                    .foregroundStyle(Theme.secondary)
                    .lineLimit(isDetailExpanded ? nil : 3)
            }

            if isDetailExpanded {
                if isLoadingDetail {
                    HStack(spacing: 6) {
                        ProgressView()
                            .controlSize(.mini)
                        Text(tr("Loading details..."))
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                } else if let errors = run.scriptErrors, !errors.isEmpty {
                    VStack(alignment: .leading, spacing: 2) {
                        ForEach(Array(errors.enumerated()), id: \.offset) { _, err in
                            Text(err)
                                .font(Theme.mono(11))
                                .foregroundStyle(Theme.danger)
                        }
                    }
                }
            }

            HStack(spacing: 10) {
                Text(run.triggerType.label)
                    .font(.caption2)
                    .foregroundStyle(Theme.tertiary)

                if let durationText {
                    Text("· \(durationText)")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(Theme.tertiary)
                }

                if hasExpandableDetail {
                    Button(action: onToggleDetail) {
                        Text(isDetailExpanded ? tr("Hide") : tr("Details"))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Theme.accent)
                    }
                    .buttonStyle(.plain)
                }

                Spacer()

                if let onOpenChat {
                    Button(action: onOpenChat) {
                        Label(tr("Open Chat"), systemImage: "bubble.left.and.bubble.right")
                            .font(.caption.weight(.semibold))
                    }
                    .buttonStyle(GlassActionPillStyle(tint: Theme.accent))
                }

                if let onCancel, isOnline {
                    Button(action: onCancel) {
                        Text(tr("Cancel"))
                            .font(.caption.weight(.semibold))
                    }
                    .buttonStyle(GlassActionPillStyle(tint: Theme.danger))
                    .disabled(isBusy)
                }
            }
        }
        .padding(.vertical, 2)
    }
}

private func formatShortDateTime(ms: UInt64) -> String {
    let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000)
    return date.formatted(date: .abbreviated, time: .shortened)
}

private extension BotItemStatus {
    var label: String {
        switch self {
        case .planned: tr("Planned")
        case .working: tr("Working")
        case .waiting: tr("Waiting")
        case .needsYou: tr("Needs You")
        case .done: tr("Done")
        case .canceled: tr("Canceled")
        case .unknown(let raw): raw
        }
    }

    var color: Color {
        switch self {
        case .planned: Theme.secondary
        case .working: Theme.accent
        case .waiting: Theme.attention
        case .needsYou: Theme.attention
        case .done: Theme.online
        case .canceled: Theme.tertiary
        case .unknown: Theme.secondary
        }
    }
}

private extension BotAutomationRunStatus {
    var isActive: Bool {
        switch self {
        case .pending, .prechecking, .running:
            true
        default:
            false
        }
    }

    var isSkipped: Bool {
        switch self {
        case .skippedPrecheck, .skippedUnavailable:
            true
        default:
            false
        }
    }

    var label: String {
        switch self {
        case .pending: tr("Pending")
        case .prechecking: tr("Prechecking")
        case .skippedPrecheck, .skippedUnavailable: tr("Skipped")
        case .running: tr("Running")
        case .succeeded: tr("Succeeded")
        case .partialSucceeded: tr("Partial")
        case .failed: tr("Failed")
        case .cancelled: tr("Cancelled")
        case .unknown(let raw): raw
        }
    }

    var color: Color {
        switch self {
        case .pending, .prechecking, .running: Theme.accent
        case .succeeded: Theme.online
        case .partialSucceeded: Theme.attention
        case .failed: Theme.danger
        case .skippedPrecheck, .skippedUnavailable, .cancelled, .unknown: Theme.secondary
        }
    }
}

private extension BotAutomationTriggerType {
    var label: String {
        switch self {
        case .scheduled: tr("Scheduled")
        case .manual: tr("Manual")
        case .catchUp: tr("Catch-up")
        case .unknown(let raw): raw
        }
    }
}

private extension BotAutomationSchedule {
    var humanLabel: String {
        switch self {
        case .hourly(let minute):
            tr("Hourly :%02d", Int(minute))
        case .daily(let hour, let minute):
            tr("Daily %02d:%02d", Int(hour), Int(minute))
        case .weekdays(let hour, let minute):
            tr("Weekdays %02d:%02d", Int(hour), Int(minute))
        case .weekly(let dayOfWeek, let hour, let minute):
            tr("Weekly %@ %02d:%02d", weekdayShortName(dayOfWeek), Int(hour), Int(minute))
        case .cron(let expression):
            expression
        case .once(let runAtMs):
            formatShortDateTime(ms: runAtMs)
        case .unknown(let raw):
            raw
        }
    }

    private func weekdayShortName(_ day: UInt8) -> String {
        let symbols = Calendar.current.shortWeekdaySymbols
        let index = Int(day)
        if index >= 0 && index < symbols.count {
            return symbols[index]
        }
        return "\(day)"
    }
}

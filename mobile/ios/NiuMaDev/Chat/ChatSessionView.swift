import SwiftUI
import UIKit

import NiuMaDevCore

struct ChatSessionView: View {
    @Bindable var model: AppModel
    let route: ChatRoute

    @State private var session: ChatSessionModel
    @State private var draftText: String = ""
    @State private var planExpanded = false
    @State private var isNearBottom = true
    @State private var hasUserScrolledUp = false
    @State private var isUserScrolling = false

    @State private var previewImage: PreviewImageItem?
    @State private var diffInput: DiffSheetInput?
    @State private var activeSubagent: SubagentItemPayload?
    @State private var activeBackgroundTask: BackgroundTaskItemPayload?
    @State private var activeArtifact: ArtifactItemPayload?
    @State private var activeHtmlRender: HtmlRenderRefPayload?
    @State private var activePermission: PermissionPromptPayload?
    @State private var activeQuestion: QuestionPromptPayload?
    @State private var activeUrlPrompt: UrlPromptPayload?

    @State private var showingOutline = false
    @State private var showingRewindFork = false
    @State private var showingChatInfo = false
    @State private var botDetailInput: BotDetailSheetInput?
    @State private var showingRenameAlert = false
    @State private var showingDeleteConfirm = false
    @State private var renameDraft = ""
    @State private var scrollTargetId: String?
    @State private var scrollToBottomToken = 0
    @State private var scrollTask: Task<Void, Never>?
    @State private var pendingExternalURL: URL?
    @State private var pendingAutoPrompt: ChatNotificationDirective?
    @State private var awaitingPostConnectRefresh = false
    @State private var autoPromptTimeoutTask: Task<Void, Never>?
    @State private var pendingSheetPresentTask: Task<Void, Never>?

    init(model: AppModel, route: ChatRoute) {
        self.model = model
        self.route = route
        self._session = State(initialValue: ChatSessionModel(appModel: model, route: route))
    }

    private var slots: ViewSlotsPayload {
        session.state.slots
    }

    private var derived: DerivedChatSlots {
        session.state.derived
    }

    var body: some View {
        transcriptArea
            .background(Theme.transcriptBackground)
            .environment(\.onOpenExternalURL) { url in
                pendingExternalURL = url
            }
            .safeAreaInset(edge: .top, spacing: 0) {
                if session.state.isHibernatedPreview || derived.hasActivePlan {
                    VStack(spacing: 8) {
                        if session.state.isHibernatedPreview {
                            hibernatedBanner
                        }
                        if derived.hasActivePlan {
                            dockedPlanBar
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.top, 6)
                    .padding(.bottom, 4)
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                VStack(spacing: 8) {
                    if hasPendingInteractions {
                        pendingInteractionsBar
                    }

                    ComposerView(
                        session: session,
                        draftText: $draftText
                    )
                }
            }
        .navigationTitle(session.displayTitle)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                HStack(spacing: 6) {
                    if let bot = session.bot {
                        if let emoji = bot.avatarEmoji?.trimmingCharacters(in: .whitespacesAndNewlines),
                           !emoji.isEmpty {
                            Text(emoji)
                                .font(.system(size: 15))
                                .accessibilityHidden(true)
                        } else {
                            Image(systemName: "sparkles")
                                .font(.system(size: 14, weight: .semibold))
                                .foregroundStyle(Theme.accent)
                                .accessibilityHidden(true)
                        }
                    }

                    Text(session.displayTitle)
                        .font(.headline)
                        .foregroundStyle(Theme.ink)
                        .lineLimit(1)
                        .truncationMode(.tail)

                    if session.bot?.paused == true {
                        Text(tr("Paused"))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(Theme.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.fill, in: .capsule)
                    }
                }
            }

            ToolbarItem(placement: .topBarTrailing) {
                HStack(spacing: 10) {
                    if let bot = session.bot {
                        Button {
                            botDetailInput = BotDetailSheetInput(
                                hostId: bot.hostId,
                                botId: bot.botId,
                                initialTab: bot.needsYouCount > 0 ? .items : .automations
                            )
                        } label: {
                            ZStack(alignment: .topTrailing) {
                                Image(systemName: "list.bullet.clipboard")

                                if bot.needsYouCount > 0 {
                                    Circle()
                                        .fill(Theme.attention)
                                        .frame(width: 8, height: 8)
                                        .offset(x: 4, y: -3)
                                }
                            }
                        }
                        .accessibilityLabel(tr("Items & Automations"))
                    }

                    Menu {
                    Button {
                        showingOutline = true
                    } label: {
                        Label(tr("Conversation Outline"), systemImage: "list.bullet.indent")
                    }

                    Button {
                        showingRewindFork = true
                    } label: {
                        Label(tr("Rewind or Fork"), systemImage: "arrow.uturn.backward.circle")
                    }

                    Button {
                        showingChatInfo = true
                    } label: {
                        Label(tr("Chat Info"), systemImage: "info.circle")
                    }

                    Divider()

                    if let bot = session.bot {
                        Button {
                            Task {
                                _ = try? await model.setBotPaused(
                                    hostId: bot.hostId,
                                    botId: bot.botId,
                                    paused: !bot.paused
                                )
                            }
                        } label: {
                            Label(
                                bot.paused ? tr("Resume Bot") : tr("Pause Bot"),
                                systemImage: bot.paused ? "play.circle" : "pause.circle"
                            )
                        }

                        if !session.state.isHibernatedPreview {
                            Button {
                                Task {
                                    try? await model.hibernateChat(hostId: route.hostId, chatId: route.chatId)
                                }
                            } label: {
                                Label(tr("Hibernate"), systemImage: "moon.zzz")
                            }
                        }
                    } else {
                        Button {
                            renameDraft = session.displayTitle
                            showingRenameAlert = true
                        } label: {
                            Label(tr("Rename Session"), systemImage: "pencil")
                        }

                        if !session.state.isHibernatedPreview {
                            Button {
                                Task {
                                    try? await model.hibernateChat(hostId: route.hostId, chatId: route.chatId)
                                }
                            } label: {
                                Label(tr("Hibernate"), systemImage: "moon.zzz")
                            }
                        }

                        if session.summary?.isArchived == true {
                            Button {
                                Task {
                                    try? await model.unarchiveChat(hostId: route.hostId, chatId: route.chatId)
                                }
                            } label: {
                                Label(tr("Unarchive"), systemImage: "tray.and.arrow.up")
                            }
                        } else {
                            Button {
                                Task {
                                    try? await model.archiveChat(hostId: route.hostId, chatId: route.chatId)
                                }
                            } label: {
                                Label(tr("Archive"), systemImage: "archivebox")
                            }
                        }

                        Button {
                            Task {
                                try? await model.closeChat(hostId: route.hostId, chatId: route.chatId)
                            }
                        } label: {
                            Label(tr("Close Session"), systemImage: "xmark.circle")
                        }

                        Button(role: .destructive) {
                            showingDeleteConfirm = true
                        } label: {
                            Label(tr("Delete Session"), systemImage: "trash")
                        }
                    }
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
                }
            }
        }
        .onAppear {
            session.attach()
            adoptNotificationDirectiveIfNeeded()
        }
        .onDisappear {
            scrollTask?.cancel()
            scrollTask = nil
            autoPromptTimeoutTask?.cancel()
            autoPromptTimeoutTask = nil
            pendingSheetPresentTask?.cancel()
            pendingSheetPresentTask = nil
            pendingAutoPrompt = nil
            awaitingPostConnectRefresh = false
            session.detach()
        }
        .onChange(of: model.pendingChatDirective?.id) { _, _ in
            adoptNotificationDirectiveIfNeeded()
        }
        .onChange(of: session.refreshTick) { _, _ in
            tryFulfillPendingAutoPrompt()
        }
        .onChange(of: session.state.isLoading) { _, _ in
            tryFulfillPendingAutoPrompt()
        }
        .onChange(of: session.isHostOnline) { _, _ in
            tryFulfillPendingAutoPrompt()
        }
        .sheet(item: $previewImage) { item in
            ImagePreviewSheet(item: item)
        }
        .sheet(item: $diffInput) { input in
            DiffViewerSheet(input: input)
        }
        .sheet(item: $activeSubagent) { sub in
            SubagentSheet(
                core: model.core,
                hostId: route.hostId,
                chatId: route.chatId,
                subagent: sub,
                monospaced: model.monospacedTranscript,
                fontSize: CGFloat(model.transcriptFontSize),
                callbacks: callbacks
            )
        }
        .sheet(item: $activeBackgroundTask) { task in
            BackgroundTaskSheet(
                core: model.core,
                hostId: route.hostId,
                chatId: route.chatId,
                task: task
            )
        }
        .sheet(item: $activeArtifact) { artifact in
            ArtifactSheet(
                artifact: artifact,
                onReview: { action in
                    try await session.reviewArtifact(artifactId: artifact.artifactId, action: action)
                }
            )
        }
        .sheet(item: $activeHtmlRender) { render in
            HtmlRenderSheet(
                core: model.core,
                hostId: route.hostId,
                renderRef: render
            )
        }
        .sheet(item: $botDetailInput) { input in
            BotDetailSheet(model: model, input: input) { targetRoute in
                model.openChat(hostId: targetRoute.hostId, chatId: targetRoute.chatId)
            }
        }
        .sheet(item: $activePermission) { prompt in
            ApprovalSheet(prompt: prompt) { optionId in
                try await session.respondPermission(
                    requestId: prompt.permissionRequestId,
                    optionId: optionId
                )
            }
        }
        .sheet(item: $activeQuestion) { prompt in
            QuestionSheet(
                prompt: prompt,
                stepByStep: model.stepByStepQuestions
            ) { answers in
                session.respondQuestion(requestId: prompt.questionRequestId, answers: answers)
                activeQuestion = nil
            }
        }
        .sheet(item: $activeUrlPrompt) { prompt in
            UrlElicitationSheet(prompt: prompt) { action in
                session.respondUrl(requestId: prompt.elicitationRequestId, action: action)
                activeUrlPrompt = nil
            }
        }
        .sheet(isPresented: $showingOutline) {
            OutlineSheet(session: session) { itemId in
                showingOutline = false

                Task {
                    let found = await session.loadHistoryUntil(itemId: itemId)
                    if found {
                        scrollTargetId = itemId
                    }
                }
            }
        }
        .sheet(isPresented: $showingRewindFork) {
            RewindForkSheet(session: session) { restoredText in
                if let restoredText, !restoredText.isEmpty {
                    draftText = restoredText
                }
            } onForked: { newRoute in
                showingRewindFork = false
                model.openChat(hostId: newRoute.hostId, chatId: newRoute.chatId)
            }
        }
        .sheet(isPresented: $showingChatInfo) {
            ChatInfoSheet(
                provider: session.provider,
                fallbackProviderName: session.summary?.providerId ?? session.bot?.providerId,
                usage: slots.usage,
                metrics: slots.turnMetrics
            )
        }
        .alert(
            tr("Open External Link?"),
            isPresented: Binding(
                get: { pendingExternalURL != nil },
                set: { if !$0 { pendingExternalURL = nil } }
            )
        ) {
            Button(tr("Cancel"), role: .cancel) {
                pendingExternalURL = nil
            }

            Button(tr("Open")) {
                if let url = pendingExternalURL, isSafeExternalHttpURL(url) {
                    UIApplication.shared.open(url)
                }
                pendingExternalURL = nil
            }
        } message: {
            if let url = pendingExternalURL {
                Text(url.host ?? url.absoluteString)
            }
        }
        .alert(tr("Rename Session"), isPresented: $showingRenameAlert) {
            TextField(tr("Session Title"), text: $renameDraft)

            Button(tr("Cancel"), role: .cancel) {}

            Button(tr("Save")) {
                let title = renameDraft.trimmingCharacters(in: .whitespacesAndNewlines)

                if !title.isEmpty {
                    Task {
                        try? await model.renameChat(hostId: route.hostId, chatId: route.chatId, title: title)
                    }
                }
            }
        }
        .confirmationDialog(
            tr("Delete Session?"),
            isPresented: $showingDeleteConfirm,
            titleVisibility: .visible
        ) {
            Button(tr("Delete"), role: .destructive) {
                Task {
                    try? await model.deleteChat(hostId: route.hostId, chatId: route.chatId)
                }
            }
            Button(tr("Cancel"), role: .cancel) {}
        } message: {
            Text(tr("This permanently removes the session and its conversation history on the host."))
        }
    }

    private var callbacks: TranscriptCallbacks {
        TranscriptCallbacks(
            onOpenImage: { img in previewImage = PreviewImageItem(image: img) },
            onOpenDiff: { input in
                var enriched = input

                if enriched.onLoadDiff == nil {
                    let activeSession = session
                    enriched.onLoadDiff = { itemId, path in
                        try await activeSession.loadToolDiff(itemId: itemId, path: path)
                    }
                }

                diffInput = enriched
            },
            onOpenSubagent: { sub in activeSubagent = sub },
            onOpenBackgroundTask: { task in activeBackgroundTask = task },
            onOpenArtifact: { art in activeArtifact = art },
            onReviewArtifact: { artifactId, action in
                Task {
                    try? await session.reviewArtifact(artifactId: artifactId, action: action)
                }
            },
            onOpenHtmlRender: { render in activeHtmlRender = render },
            onLoadItems: { itemIds, fields in
                session.loadItemDetails(itemIds: itemIds, fields: fields)
            }
        )
    }

    private var hasPendingInteractions: Bool {
        !slots.pendingPermissions.isEmpty
            || !(slots.pendingQuestions ?? []).isEmpty
            || !(slots.pendingUrlElicitations ?? []).isEmpty
    }

    private var hibernatedBanner: some View {
        HStack(spacing: 10) {
            Image(systemName: "moon.zzz.fill")
                .foregroundStyle(Theme.attention)
            Text(tr("Hibernated preview. Wake session to send messages or stream updates."))
                .font(.caption)
                .foregroundStyle(Theme.ink)
            Spacer()
            Button(tr("Wake")) {
                session.wakeAndAttach()
            }
            .buttonStyle(GlassActionPillStyle(tint: Theme.accent, prominent: true))
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .glassRounded(16, tint: Theme.attention.opacity(0.14))
    }

    private var dockedPlanBar: some View {
        let completed = slots.plan.filter { $0.status == .completed }.count
        let activeStep = slots.plan.first { $0.status == .inProgress }
            ?? slots.plan.first { $0.status != .completed }

        return VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    planExpanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    if derived.isWorking {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(Theme.accent)
                    } else {
                        Image(systemName: "checklist")
                            .font(.caption)
                            .foregroundStyle(Theme.accent)
                    }

                    VStack(alignment: .leading, spacing: 1) {
                        Text(tr("Plan: %d/%d completed", completed, slots.plan.count))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.ink)

                        if !planExpanded, let activeStep {
                            Text(activeStep.content)
                                .font(.caption2)
                                .foregroundStyle(Theme.secondary)
                                .lineLimit(1)
                        }
                    }

                    Spacer()

                    Text("\(completed)/\(slots.plan.count)")
                        .font(Theme.mono(10.5, weight: .semibold))
                        .foregroundStyle(Theme.accent)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2)
                        .background(Theme.accent.opacity(0.14), in: .capsule)

                    Image(systemName: "chevron.down")
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                        .rotationEffect(.degrees(planExpanded ? 180 : 0))
                        .animation(.snappy(duration: 0.2), value: planExpanded)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if planExpanded {
                VStack(alignment: .leading, spacing: 5) {
                    ForEach(slots.plan) { step in
                        HStack(alignment: .top, spacing: 7) {
                            Image(systemName: planIcon(step.status))
                                .font(.caption2)
                                .foregroundStyle(planColor(step.status))
                                .padding(.top, 2)

                            Text(step.content)
                                .font(.caption)
                                .foregroundStyle(step.status == .completed ? Theme.secondary : Theme.ink)
                                .strikethrough(step.status == .completed)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .glassRounded(18, interactive: true)
    }

    private var transcriptArea: some View {
        ScrollViewReader { proxy in
            ZStack(alignment: .bottom) {
                ScrollView {
                    let firstRowId = session.state.rows.first?.primaryItemId

                    LazyVStack(alignment: .leading, spacing: 14) {
                        if session.state.hasOlder {
                            Button {
                                loadOlder(proxy: proxy)
                            } label: {
                                HStack(spacing: 6) {
                                    if session.isLoadingOlder {
                                        ProgressView()
                                            .controlSize(.mini)
                                    } else {
                                        Image(systemName: "clock.arrow.circlepath")
                                    }

                                    Text(tr("Load earlier messages"))
                                }
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Theme.accent)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 8)
                                .glassCapsule(interactive: true)
                            }
                            .buttonStyle(.plain)
                            .frame(maxWidth: .infinity)
                            .disabled(session.isLoadingOlder)
                        }

                        ForEach(session.state.rows, id: \.primaryItemId) { row in
                            TranscriptRowView(
                                row: row,
                                hostId: route.hostId,
                                core: model.core,
                                monospaced: model.monospacedTranscript,
                                fontSize: CGFloat(model.transcriptFontSize),
                                isFirstRow: row.primaryItemId == firstRowId,
                                callbacks: callbacks
                            )
                        }

                        ForEach(session.pendingMessages) { pending in
                            PendingUserMessageRow(
                                message: pending,
                                hostId: route.hostId,
                                core: model.core,
                                fontSize: CGFloat(model.transcriptFontSize),
                                isFirstRow: session.state.rows.isEmpty && pending.id == session.pendingMessages.first?.id,
                                onOpenImage: { img in previewImage = PreviewImageItem(image: img) },
                                onRetry: { session.retryPendingMessage(id: pending.id) },
                                onEdit: {
                                    if draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                        draftText = pending.text
                                    } else if !pending.text.isEmpty {
                                        draftText = "\(draftText)\n\(pending.text)"
                                    }

                                    session.removePendingMessage(id: pending.id)
                                },
                                onDelete: { session.removePendingMessage(id: pending.id) }
                            )
                            .id(pending.id)
                        }
                    }
                    .frame(maxWidth: 760, alignment: .leading)
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, 20)
                    .padding(.top, 16)
                    .padding(.bottom, 28)
                }
                .defaultScrollAnchor(.bottom)
                .scrollDismissesKeyboard(.interactively)
                .onScrollPhaseChange { _, newPhase in
                    isUserScrolling = (newPhase == .interacting || newPhase == .decelerating)
                }
                .onScrollGeometryChange(for: ScrollEdgeState.self) { geo in
                    let contentHeight = geo.contentSize.height
                    let visibleHeight = geo.visibleRect.height
                    let scrollable = contentHeight > visibleHeight + 24
                    let distanceFromBottom = contentHeight - geo.visibleRect.maxY
                    let nearBottom = !scrollable || distanceFromBottom <= 80
                    let nearTop = scrollable && geo.visibleRect.minY <= 120
                    return ScrollEdgeState(nearBottom: nearBottom, nearTop: nearTop)
                } action: { oldValue, newValue in
                    if newValue.nearBottom {
                        if !isNearBottom {
                            isNearBottom = true
                        }
                    } else if isUserScrolling {
                        if isNearBottom {
                            isNearBottom = false
                        }
                        hasUserScrolledUp = true
                    }

                    if !oldValue.nearTop && newValue.nearTop
                        && hasUserScrolledUp && !newValue.nearBottom {
                        loadOlder(proxy: proxy)
                    }
                }
                .onChange(of: session.state.rows.last?.primaryItemId) { _, lastId in
                    guard lastId != nil, isNearBottom else { return }
                    scheduleScrollToBottom(proxy: proxy, animated: false)
                }
                .onChange(of: session.pendingMessages.last?.id) { _, lastPendingId in
                    guard lastPendingId != nil else { return }
                    isNearBottom = true
                    hasUserScrolledUp = false
                    scheduleScrollToBottom(proxy: proxy, animated: true)
                }
                .onChange(of: session.state.endIndex) { oldValue, newValue in
                    guard isNearBottom, newValue > 0 else { return }
                    scheduleScrollToBottom(proxy: proxy, animated: oldValue > 0)
                }
                .onChange(of: scrollToBottomToken) { _, _ in
                    isNearBottom = true
                    hasUserScrolledUp = false
                    scheduleScrollToBottom(proxy: proxy, animated: false)
                }
                .onChange(of: scrollTargetId) { _, target in
                    guard let target else { return }
                    scrollTask?.cancel()
                    scrollTask = nil
                    isNearBottom = false
                    hasUserScrolledUp = true
                    withAnimation(.easeInOut(duration: 0.25)) {
                        proxy.scrollTo(target, anchor: .center)
                    }
                    scrollTargetId = nil
                }
                .overlay {
                    if session.state.rows.isEmpty && session.pendingMessages.isEmpty {
                        if session.state.isLoading {
                            VStack(spacing: 12) {
                                ProgressView()
                                Text(tr("Loading conversation..."))
                                    .font(.caption)
                                    .foregroundStyle(Theme.secondary)
                            }
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                        } else {
                            VStack(spacing: 8) {
                                Image(systemName: "bubble.left.and.bubble.right")
                                    .font(.largeTitle)
                                    .foregroundStyle(Theme.tertiary)
                                Text(tr("Start a conversation"))
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Theme.secondary)
                            }
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                        }
                    }
                }

                Group {
                    if !isNearBottom && (!session.state.rows.isEmpty || !session.pendingMessages.isEmpty) {
                        ScrollToBottomButton {
                            isNearBottom = true
                            scheduleScrollToBottom(proxy: proxy, animated: true)
                        }
                        .padding(.bottom, 12)
                        .transition(.opacity.combined(with: .scale(scale: 0.85)))
                    }
                }
                .animation(.snappy(duration: 0.2), value: isNearBottom)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func scheduleScrollToBottom(proxy: ScrollViewProxy, animated: Bool) {
        guard let targetId = session.pendingMessages.last?.id ?? session.state.rows.last?.primaryItemId else { return }
        scrollTask?.cancel()

        scrollTask = Task { @MainActor in
            await Task.yield()
            guard !Task.isCancelled, isNearBottom else { return }

            if animated {
                withAnimation(.easeOut(duration: 0.16)) {
                    proxy.scrollTo(targetId, anchor: .bottom)
                }
            } else {
                proxy.scrollTo(targetId, anchor: .bottom)
            }

            scrollTask = nil
        }
    }

    private func loadOlder(proxy: ScrollViewProxy) {
        guard session.state.hasOlder, !session.isLoadingOlder else { return }
        let anchor = session.state.rows.first?.primaryItemId

        Task { @MainActor in
            let loaded = await session.loadOlderPage()
            if loaded, let anchor {
                await Task.yield()
                proxy.scrollTo(anchor, anchor: .top)
            }
        }
    }

    private var pendingInteractionsBar: some View {
        GlassContainer(spacing: 8) {
            VStack(spacing: 6) {
                ForEach(slots.pendingPermissions) { perm in
                    Button {
                        activePermission = perm
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "hand.raised.fill")
                                .foregroundStyle(Theme.attention)

                            VStack(alignment: .leading, spacing: 1) {
                                Text(tr("Approval Required"))
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(Theme.ink)
                                Text(perm.title)
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Text(tr("Review"))
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.onAccent)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .glassCapsule(tint: Theme.attention)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .glassRounded(16, tint: Theme.attention.opacity(0.12), interactive: true)
                    }
                    .buttonStyle(.plain)
                }

                ForEach(slots.pendingQuestions ?? []) { q in
                    Button {
                        activeQuestion = q
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "questionmark.circle.fill")
                                .foregroundStyle(Theme.attention)

                            VStack(alignment: .leading, spacing: 1) {
                                Text(tr("Question from Agent"))
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(Theme.ink)
                                Text(q.message ?? q.questions.first?.prompt ?? "")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Text(tr("Answer"))
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.onAccent)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .glassCapsule(tint: Theme.accent)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .glassRounded(16, tint: Theme.accent.opacity(0.1), interactive: true)
                    }
                    .buttonStyle(.plain)
                }

                ForEach(slots.pendingUrlElicitations ?? []) { urlPrompt in
                    Button {
                        activeUrlPrompt = urlPrompt
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "link.circle.fill")
                                .foregroundStyle(Theme.attention)

                            VStack(alignment: .leading, spacing: 1) {
                                Text(urlPrompt.displayHost)
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(Theme.ink)
                                Text(urlPrompt.message)
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Text(tr("Open"))
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.onAccent)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .glassCapsule(tint: Theme.accent)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .glassRounded(16, tint: Theme.accent.opacity(0.1), interactive: true)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(.horizontal, 12)
    }

    private func planIcon(_ status: PlanStepStatus) -> String {
        switch status {
        case .completed: "checkmark.circle.fill"
        case .inProgress: "circle.inset.filled"
        case .pending, .unknown: "circle"
        }
    }

    private func planColor(_ status: PlanStepStatus) -> Color {
        switch status {
        case .completed: Theme.online
        case .inProgress: Theme.accent
        case .pending, .unknown: Theme.tertiary
        }
    }

    private enum AutoPromptTarget {
        case permission(PermissionPromptPayload)
        case question(QuestionPromptPayload)
        case url(UrlPromptPayload)
        case artifact(ArtifactItemPayload)
        case botNeedsYou(BotRecord)
    }

    private var awaitingReviewArtifact: ArtifactItemPayload? {
        if let plan = slots.latestPlanArtifact, plan.status == .awaitingReview {
            return plan
        }

        for row in session.state.rows.reversed() {
            if case .artifact(let item) = row, item.status == .awaitingReview {
                return item
            }
        }

        return nil
    }

    private var hasAnyPresentedSheet: Bool {
        previewImage != nil
            || diffInput != nil
            || activeSubagent != nil
            || activeBackgroundTask != nil
            || activeArtifact != nil
            || activeHtmlRender != nil
            || activePermission != nil
            || activeQuestion != nil
            || activeUrlPrompt != nil
            || showingOutline
            || showingRewindFork
            || showingChatInfo
            || botDetailInput != nil
    }

    private func adoptNotificationDirectiveIfNeeded() {
        guard let directive = model.pendingChatDirective, directive.route == route else {
            return
        }

        model.consumeChatDirective(id: directive.id)
        isNearBottom = true
        hasUserScrolledUp = false
        scrollToBottomToken &+= 1

        guard directive.shouldAutoPresentInteraction else {
            return
        }

        pendingAutoPrompt = directive
        awaitingPostConnectRefresh = session.state.isLoading || !session.isHostOnline
        scheduleAutoPromptTimeout(seconds: awaitingPostConnectRefresh ? 12.0 : 3.0)
        tryFulfillPendingAutoPrompt()
    }

    private func tryFulfillPendingAutoPrompt() {
        guard let directive = pendingAutoPrompt else {
            return
        }

        if awaitingPostConnectRefresh {
            guard session.isHostOnline && !session.state.isLoading else {
                return
            }
            awaitingPostConnectRefresh = false
            scheduleAutoPromptTimeout(seconds: 1.5)
        }

        if let target = resolveAutoPromptTarget(for: directive.kind) {
            pendingAutoPrompt = nil
            awaitingPostConnectRefresh = false
            autoPromptTimeoutTask?.cancel()
            autoPromptTimeoutTask = nil
            presentAutoPrompt(target)
        }
    }

    private func scheduleAutoPromptTimeout(seconds: Double) {
        autoPromptTimeoutTask?.cancel()

        autoPromptTimeoutTask = Task { @MainActor in
            try? await Task.sleep(for: .seconds(seconds))
            guard !Task.isCancelled else { return }
            pendingAutoPrompt = nil
            awaitingPostConnectRefresh = false
            autoPromptTimeoutTask = nil
        }
    }

    private func resolveAutoPromptTarget(for kind: NotificationPushType?) -> AutoPromptTarget? {
        let permissions = slots.pendingPermissions
        let questions = slots.pendingQuestions ?? []
        let urls = slots.pendingUrlElicitations ?? []

        switch kind {
        case .approvalNeeded:
            if let perm = permissions.first(where: { !$0.isQuestion }) ?? permissions.first {
                return .permission(perm)
            }
            return nil
        case .questionAsked:
            if let question = questions.first {
                return .question(question)
            }
            if let perm = permissions.first(where: { $0.isQuestion }) {
                return .permission(perm)
            }
            if let url = urls.first {
                return .url(url)
            }
            if let bot = session.bot, bot.needsYouCount > 0 {
                return .botNeedsYou(bot)
            }

            return nil
        case .artifactReviewNeeded:
            if let artifact = awaitingReviewArtifact {
                return .artifact(artifact)
            }
            return nil
        case .none:
            if let perm = permissions.first {
                return .permission(perm)
            }
            if let question = questions.first {
                return .question(question)
            }
            if let url = urls.first {
                return .url(url)
            }
            if let artifact = awaitingReviewArtifact {
                return .artifact(artifact)
            }
            if let bot = session.bot, bot.needsYouCount > 0 {
                return .botNeedsYou(bot)
            }

            return nil
        case .turnFinished, .turnFailed, .unknown:
            return nil
        }
    }

    private func isAlreadyPresenting(_ target: AutoPromptTarget) -> Bool {
        switch target {
        case .permission(let prompt):
            activePermission?.id == prompt.id
        case .question(let prompt):
            activeQuestion?.id == prompt.id
        case .url(let prompt):
            activeUrlPrompt?.id == prompt.id
        case .artifact(let artifact):
            activeArtifact?.id == artifact.id
        case .botNeedsYou(let bot):
            botDetailInput?.botId == bot.botId && botDetailInput?.hostId == bot.hostId
        }
    }

    private func isTargetStillPending(_ target: AutoPromptTarget) -> Bool {
        switch target {
        case .permission(let prompt):
            slots.pendingPermissions.contains { $0.id == prompt.id }
        case .question(let prompt):
            (slots.pendingQuestions ?? []).contains { $0.id == prompt.id }
        case .url(let prompt):
            (slots.pendingUrlElicitations ?? []).contains { $0.id == prompt.id }
        case .artifact(let artifact):
            awaitingReviewArtifact?.id == artifact.id
        case .botNeedsYou(let bot):
            model.bot(hostId: bot.hostId, botId: bot.botId)?.needsYouCount ?? 0 > 0
        }
    }

    private func dismissLocalSheets() {
        previewImage = nil
        diffInput = nil
        activeSubagent = nil
        activeBackgroundTask = nil
        activeArtifact = nil
        activeHtmlRender = nil
        activePermission = nil
        activeQuestion = nil
        activeUrlPrompt = nil
        showingOutline = false
        showingRewindFork = false
        showingChatInfo = false
        botDetailInput = nil
    }

    private func presentAutoPrompt(_ target: AutoPromptTarget) {
        if isAlreadyPresenting(target) {
            return
        }

        if hasAnyPresentedSheet {
            dismissLocalSheets()
            pendingSheetPresentTask?.cancel()

            pendingSheetPresentTask = Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(350))
                guard !Task.isCancelled, isTargetStillPending(target) else { return }
                applyAutoPrompt(target)
                pendingSheetPresentTask = nil
            }
        } else {
            applyAutoPrompt(target)
        }
    }

    private func applyAutoPrompt(_ target: AutoPromptTarget) {
        switch target {
        case .permission(let prompt):
            activePermission = prompt
        case .question(let prompt):
            activeQuestion = prompt
        case .url(let prompt):
            activeUrlPrompt = prompt
        case .artifact(let artifact):
            activeArtifact = artifact
        case .botNeedsYou(let bot):
            botDetailInput = BotDetailSheetInput(
                hostId: bot.hostId,
                botId: bot.botId,
                initialTab: .items
            )
        }
    }
}

private struct ScrollEdgeState: Equatable {
    let nearBottom: Bool
    let nearTop: Bool
}

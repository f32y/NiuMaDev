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
    @State private var showingMetrics = false
    @State private var showingRenameAlert = false
    @State private var renameDraft = ""
    @State private var scrollTargetId: String?

    init(model: AppModel, route: ChatRoute) {
        self.model = model
        self.route = route
        self._session = State(initialValue: ChatSessionModel(appModel: model, route: route))
    }

    private var slots: ViewSlotsPayload {
        session.state.slots
    }

    var body: some View {
        VStack(spacing: 0) {
            if session.state.isHibernatedPreview {
                hibernatedBanner
            }

            if slots.hasActivePlan {
                dockedPlanBar
            }

            if let err = session.bannerError ?? session.state.errorMessage ?? slots.lastError {
                errorBanner(err)
            }

            transcriptArea

            if hasPendingInteractions {
                pendingInteractionsBar
            }

            ComposerView(
                session: session,
                draftText: $draftText,
                onOpenMetrics: { showingMetrics = true }
            )
        }
        .background(Theme.transcriptBackground)
        .navigationTitle(session.displayTitle)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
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

                    if slots.turnMetrics != nil || slots.usage != nil {
                        Button {
                            showingMetrics = true
                        } label: {
                            Label(tr("Turn Metrics"), systemImage: "chart.bar")
                        }
                    }

                    Divider()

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

                    Button(role: .destructive) {
                        Task {
                            try? await model.closeChat(hostId: route.hostId, chatId: route.chatId)
                        }
                    } label: {
                        Label(tr("Close Session"), systemImage: "trash")
                    }
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
            }
        }
        .onAppear {
            session.attach()
        }
        .onDisappear {
            session.detach()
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
                    session.reviewArtifact(artifactId: artifact.artifactId, action: action)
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
        .sheet(item: $activePermission) { prompt in
            ApprovalSheet(prompt: prompt) { optionId in
                session.respondPermission(requestId: prompt.permissionRequestId, optionId: optionId)

                activePermission = nil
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
        .sheet(isPresented: $showingMetrics) {
            TurnMetricsSheet(usage: slots.usage, metrics: slots.turnMetrics)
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
    }

    private var callbacks: TranscriptCallbacks {
        TranscriptCallbacks(
            onOpenImage: { img in previewImage = PreviewImageItem(image: img) },
            onOpenDiff: { input in diffInput = input },
            onOpenSubagent: { sub in activeSubagent = sub },
            onOpenBackgroundTask: { task in activeBackgroundTask = task },
            onOpenArtifact: { art in activeArtifact = art },
            onReviewArtifact: { artifactId, action in
                session.reviewArtifact(artifactId: artifactId, action: action)
            },
            onOpenHtmlRender: { render in activeHtmlRender = render }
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
            .font(.caption.weight(.semibold))
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .foregroundStyle(Theme.onAccent)
            .background(Theme.accent, in: .capsule)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(Theme.attention.opacity(0.12))
    }

    private var dockedPlanBar: some View {
        let completed = slots.plan.filter { $0.status == "completed" }.count

        return VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    planExpanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "checklist")
                        .font(.caption)
                        .foregroundStyle(Theme.accent)

                    Text(tr("Plan: %d/%d completed", completed, slots.plan.count))
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.ink)

                    Spacer()

                    Image(systemName: planExpanded ? "chevron.up" : "chevron.down")
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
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
                                .foregroundStyle(step.status == "completed" ? Theme.secondary : Theme.ink)
                                .strikethrough(step.status == "completed")
                        }
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(Theme.sheet)
        .overlay(alignment: .bottom) {
            Divider().overlay(Theme.rule)
        }
    }

    private func errorBanner(_ message: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(Theme.danger)

            Text(message)
                .font(.caption)
                .foregroundStyle(Theme.danger)
                .lineLimit(3)

            Spacer()

            Button(tr("Retry")) {
                session.reload()
            }
            .font(.caption.weight(.semibold))
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(Theme.danger.opacity(0.1))
    }

    private var transcriptArea: some View {
        ScrollViewReader { proxy in
            ZStack(alignment: .bottomTrailing) {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 12) {
                        if session.state.hasOlder {
                            Button {
                                let anchor = session.state.rows.first?.id

                                Task {
                                    let loaded = await session.loadOlderPage()

                                    if loaded, let anchor {
                                        proxy.scrollTo(anchor, anchor: .top)
                                    }
                                }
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
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 8)
                                .background(Theme.card, in: RoundedRectangle(cornerRadius: 10))
                            }
                            .buttonStyle(.plain)
                            .disabled(session.isLoadingOlder)
                        }

                        if session.state.isLoading && session.state.rows.isEmpty {
                            VStack(spacing: 12) {
                                ProgressView()

                                Text(tr("Loading conversation..."))
                                    .font(.caption)
                                    .foregroundStyle(Theme.secondary)
                            }
                            .frame(maxWidth: .infinity)
                            .padding(.top, 60)
                        } else if session.state.rows.isEmpty {
                            VStack(spacing: 8) {
                                Image(systemName: "sparkles")
                                    .font(.largeTitle)
                                    .foregroundStyle(Theme.accent.opacity(0.6))

                                Text(tr("Start a conversation"))
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Theme.secondary)
                            }
                            .frame(maxWidth: .infinity)
                            .padding(.top, 80)
                        } else {
                            ForEach(session.state.rows) { row in
                                TranscriptRowView(
                                    row: row,
                                    hostId: route.hostId,
                                    core: model.core,
                                    monospaced: model.monospacedTranscript,
                                    callbacks: callbacks
                                )
                                .id(row.primaryItemId)
                            }
                        }

                        Color.clear
                            .frame(height: 1)
                            .id("transcript-bottom")
                            .onAppear { isNearBottom = true }
                            .onDisappear { isNearBottom = false }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                }
                .scrollDismissesKeyboard(.interactively)
                .onChange(of: session.state.revision) { _, _ in
                    if isNearBottom {
                        withAnimation(.easeOut(duration: 0.16)) {
                            proxy.scrollTo("transcript-bottom", anchor: .bottom)
                        }
                    }
                }
                .onChange(of: scrollTargetId) { _, target in
                    guard let target else { return }

                    withAnimation(.easeInOut(duration: 0.25)) {
                        proxy.scrollTo(target, anchor: .center)
                    }

                    scrollTargetId = nil
                }

                if !isNearBottom {
                    ScrollToBottomButton {
                        withAnimation(.snappy) {
                            proxy.scrollTo("transcript-bottom", anchor: .bottom)
                        }
                    }
                    .padding(.trailing, 14)
                    .padding(.bottom, 12)
                }
            }
        }
    }

    private var pendingInteractionsBar: some View {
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
                            .background(Theme.attention, in: .capsule)
                    }
                    .padding(10)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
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
                            .background(Theme.accent, in: .capsule)
                    }
                    .padding(10)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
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
                            .background(Theme.accent, in: .capsule)
                    }
                    .padding(10)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Theme.attention.opacity(0.08))
    }

    private func planIcon(_ status: String) -> String {
        switch status {
        case "completed": "checkmark.circle.fill"
        case "in_progress": "circle.inset.filled"
        default: "circle"
        }
    }

    private func planColor(_ status: String) -> Color {
        switch status {
        case "completed": Theme.online
        case "in_progress": Theme.accent
        default: Theme.tertiary
        }
    }
}

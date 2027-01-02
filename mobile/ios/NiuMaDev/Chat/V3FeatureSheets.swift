import Observation
import SwiftUI
import WebKit

import NiuMaDevCore

// MARK: - Subagent Live Sheet

@MainActor
@Observable
private final class SubagentSheetModel {
    private(set) var payload: SubagentRenderPayload?
    var errorMessage: String?

    private var handle: SubagentSessionHandle?
    private var bridge: StateObserverBridge?
    private var loadingItemIds: Set<String> = []

    func attach(core: MobileCore?, hostId: String, chatId: String, subagentId: String) {
        guard handle == nil, let core else { return }
        let observer = StateObserverBridge { [weak self] in
            self?.refresh()
        }
        self.bridge = observer

        do {
            let opened = try core.openSubagent(
                hostId: hostId,
                chatId: chatId,
                subagentId: subagentId,
                observer: observer
            )
            handle = opened
            refresh()
        } catch let err as MobileError {
            errorMessage = err.friendlyMessage
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func detach() {
        handle?.detach()
        handle = nil
        bridge = nil
        loadingItemIds.removeAll()
    }

    func refresh() {
        guard let handle else { return }
        let json = handle.renderStateJson()
        guard !json.isEmpty, json != "{}" else { return }

        guard let decoded = decodeJsonOrLog(
            SubagentRenderPayload.self,
            from: json,
            context: "subagentRenderState"
        ) else { return }

        payload = decoded
    }

    func loadOlder() {
        guard let handle else { return }
        Task.detached(priority: .userInitiated) {
            _ = try? handle.loadOlderPage()
        }
    }

    func loadItemDetails(itemIds: [String], fields: [String]) {
        guard let handle else { return }

        let pending = itemIds.filter { !loadingItemIds.contains($0) }
        guard !pending.isEmpty else { return }

        loadingItemIds.formUnion(pending)

        Task { [weak self] in
            let updated = await Task.detached(priority: .userInitiated) {
                (try? handle.loadItemDetails(itemIds: pending, fields: fields)) ?? false
            }.value

            guard let self else { return }
            self.loadingItemIds.subtract(pending)

            if updated {
                self.refresh()
            }
        }
    }

    func stop() {
        guard let handle else { return }
        Task.detached(priority: .userInitiated) {
            try? handle.stop()
        }
    }
}

struct SubagentSheet: View {
    let core: MobileCore?
    let hostId: String
    let chatId: String
    let subagent: SubagentItemPayload
    let monospaced: Bool
    var fontSize: CGFloat = 17
    let callbacks: TranscriptCallbacks

    @Environment(\.dismiss) private var dismiss
    @State private var model = SubagentSheetModel()

    var body: some View {
        let summary = model.payload?.summary
        let status = summary?.status ?? subagent.status
        let canStop = (summary?.canStop ?? subagent.canStop) && status.isActive

        NavigationStack {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    HStack(spacing: 8) {
                        let statusColor: Color = switch status {
                        case .pending, .running: Theme.attention
                        case .completed: Theme.online
                        case .failed: Theme.danger
                        case .idle, .stopped, .unknown: Theme.secondary
                        }

                        StatusBadge(
                            text: status.rawValue.capitalized,
                            color: statusColor
                        )

                        if let agentType = summary?.agentType ?? subagent.agentType {
                            Text(agentType)
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                        }

                        if let modelName = summary?.model ?? subagent.model {
                            Text(modelName)
                                .font(Theme.mono(11))
                                .foregroundStyle(Theme.tertiary)
                        }

                        Spacer()
                    }
                    .padding(12)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))

                    if let err = model.errorMessage ?? model.payload?.errorMessage ?? summary?.error {
                        Text(err)
                            .font(.caption)
                            .foregroundStyle(Theme.danger)
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Theme.danger.opacity(0.1), in: RoundedRectangle(cornerRadius: 10))
                    }

                    if model.payload?.hasOlder == true {
                        Button {
                            model.loadOlder()
                        } label: {
                            Text(tr("Load earlier messages"))
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Theme.accent)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 8)
                                .glassCapsule(interactive: true)
                        }
                        .buttonStyle(.plain)
                        .frame(maxWidth: .infinity)
                    }

                    if let rows = model.payload?.rows, !rows.isEmpty {
                        let firstRowId = rows.first?.id

                        let subagentCallbacks = TranscriptCallbacks(
                            onOpenImage: callbacks.onOpenImage,
                            onOpenDiff: callbacks.onOpenDiff,
                            onOpenSubagent: callbacks.onOpenSubagent,
                            onOpenBackgroundTask: callbacks.onOpenBackgroundTask,
                            onOpenArtifact: callbacks.onOpenArtifact,
                            onReviewArtifact: callbacks.onReviewArtifact,
                            onOpenHtmlRender: callbacks.onOpenHtmlRender,
                            onLoadItems: { itemIds, fields in
                                model.loadItemDetails(itemIds: itemIds, fields: fields)
                            }
                        )

                        ForEach(rows) { row in
                            TranscriptRowView(
                                row: row,
                                hostId: hostId,
                                core: core,
                                monospaced: monospaced,
                                fontSize: fontSize,
                                isFirstRow: row.id == firstRowId,
                                callbacks: subagentCallbacks
                            )
                        }
                    } else if model.payload?.isLoading != false {
                        ProgressView()
                            .frame(maxWidth: .infinity)
                            .padding(.top, 40)
                    } else {
                        Text(tr("No subagent transcript messages yet."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 40)
                    }
                }
                .padding(.horizontal, 18)
                .padding(.vertical, 16)
            }
            .background(Theme.transcriptBackground)
            .navigationTitle(summary?.label ?? subagent.label)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                if canStop {
                    ToolbarItem(placement: .topBarLeading) {
                        Button(tr("Stop"), role: .destructive) {
                            model.stop()
                        }
                    }
                }

                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .onAppear {
                model.attach(
                    core: core,
                    hostId: hostId,
                    chatId: chatId,
                    subagentId: subagent.subagentId
                )
            }
            .onDisappear {
                model.detach()
            }
        }
    }
}

// MARK: - Background Task Output Sheet

@MainActor
@Observable
private final class BackgroundTaskSheetModel {
    private(set) var snapshot: BackgroundTaskOutputSnapshotPayload?
    var errorMessage: String?

    private var handle: BackgroundTaskHandle?
    private var bridge: StateObserverBridge?

    func attach(core: MobileCore?, hostId: String, chatId: String, taskId: String) {
        guard handle == nil, let core else { return }
        let observer = StateObserverBridge { [weak self] in
            self?.refreshFromHandle()
        }
        self.bridge = observer

        do {
            let opened = try core.openBackgroundTask(
                hostId: hostId,
                chatId: chatId,
                taskId: taskId,
                observer: observer
            )
            handle = opened
            refreshFromHandle()
        } catch let err as MobileError {
            errorMessage = err.friendlyMessage
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func detach() {
        handle?.detach()
        handle = nil
        bridge = nil
        loadingItemIds.removeAll()
    }

    func refreshFromHandle() {
        guard let handle else { return }
        let json = handle.snapshotJson()
        guard !json.isEmpty, json != "{}" else { return }

        guard let decoded = decodeJsonOrLog(
            BackgroundTaskOutputSnapshotPayload.self,
            from: json,
            context: "backgroundTaskSnapshot"
        ) else { return }

        snapshot = decoded
    }

    func reload() {
        guard let handle else { return }
        Task.detached(priority: .userInitiated) {
            try? handle.refresh()
        }
    }

    func stop() {
        guard let handle else { return }
        Task.detached(priority: .userInitiated) {
            try? handle.stop()
        }
    }
}

struct BackgroundTaskSheet: View {
    let core: MobileCore?
    let hostId: String
    let chatId: String
    let task: BackgroundTaskItemPayload

    @Environment(\.dismiss) private var dismiss
    @State private var model = BackgroundTaskSheetModel()

    var body: some View {
        let summary = model.snapshot?.summary
        let status = summary?.status ?? task.status
        let isActive = status.isActive
        let canStop = (summary?.canStop ?? task.canStop ?? false)
            && (status == .running || status == .pending)

        let statusColor: Color = switch status {
        case .pending, .running, .stopping: Theme.attention
        case .completed: Theme.online
        case .failed: Theme.danger
        case .stopped, .unknown: Theme.secondary
        }

        NavigationStack {
            VStack(spacing: 0) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        if isActive {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(Theme.accent)
                        }

                        StatusBadge(
                            text: status.rawValue.capitalized,
                            color: statusColor
                        )

                        if let exitCode = summary?.exitCode ?? task.exitCode {
                            Text("exit \(exitCode)")
                                .font(Theme.mono(11))
                                .foregroundStyle(exitCode == 0 ? Theme.online : Theme.danger)
                        }

                        Spacer()

                        Button {
                            model.reload()
                        } label: {
                            Image(systemName: "arrow.clockwise")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                                .frame(width: 28, height: 28)
                                .glassCircle(interactive: true)
                        }
                        .buttonStyle(.plain)
                    }

                    if let cmd = summary?.command ?? task.command {
                        Text(cmd)
                            .font(Theme.mono(11.5))
                            .foregroundStyle(Theme.ink)
                            .textSelection(.enabled)
                    }

                    if let cwd = summary?.cwd ?? task.cwd {
                        Text(cwd)
                            .font(Theme.mono(10.5))
                            .foregroundStyle(Theme.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                .padding(14)
                .background(Theme.sheet)

                Divider().overlay(Theme.rule)

                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 4) {
                        if let err = model.errorMessage {
                            Text(err)
                                .font(.caption)
                                .foregroundStyle(Theme.danger)
                        }

                        if let chunks = model.snapshot?.chunks, !chunks.isEmpty {
                            ForEach(Array(chunks.enumerated()), id: \.offset) { _, chunk in
                                Text(chunk.text)
                                    .font(Theme.mono(11.5))
                                    .foregroundStyle(
                                        chunk.channel == .stderr ? Theme.diffDeletedText : Theme.codeText
                                    )
                                    .textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        } else if let preview = task.outputPreview, !preview.isEmpty {
                            Text(preview)
                                .font(Theme.mono(11.5))
                                .foregroundStyle(Theme.codeText)
                                .textSelection(.enabled)
                        } else {
                            Text(tr("Waiting for task output..."))
                                .font(Theme.mono(12))
                                .foregroundStyle(Theme.tertiary)
                                .padding(.top, 24)
                        }
                    }
                    .padding(12)
                }
                .background(Theme.codeBackground)
            }
            .navigationTitle(summary?.label ?? task.label)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                if canStop {
                    ToolbarItem(placement: .topBarLeading) {
                        Button(tr("Stop"), role: .destructive) {
                            model.stop()
                        }
                    }
                }

                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .onAppear {
                model.attach(
                    core: core,
                    hostId: hostId,
                    chatId: chatId,
                    taskId: task.taskId
                )
            }
            .onDisappear {
                model.detach()
            }
        }
    }
}

// MARK: - Artifact Review Sheet

struct ArtifactSheet: View {
    let artifact: ArtifactItemPayload
    let onReview: (ArtifactAction) async throws -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var isSubmitting = false
    @State private var submitError: String?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    HStack {
                        Label(artifact.artifactType.rawValue.capitalized, systemImage: "doc.richtext")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.accent)
                        Spacer()
                        StatusBadge(
                            text: artifact.status.rawValue.replacingOccurrences(of: "_", with: " ").capitalized,
                            color: artifact.status == .awaitingReview ? Theme.attention : Theme.online
                        )
                    }

                    if let path = artifact.path, !path.isEmpty {
                        Text(path)
                            .font(Theme.mono(11.5))
                            .foregroundStyle(Theme.secondary)
                            .textSelection(.enabled)
                    }

                    if let submitError {
                        HStack(spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .font(.caption)
                                .foregroundStyle(Theme.danger)
                            Text(submitError)
                                .font(.footnote)
                                .foregroundStyle(Theme.danger)
                        }
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.danger.opacity(0.1), in: RoundedRectangle(cornerRadius: 12))
                    }

                    if let summary = artifact.summary, !summary.isEmpty {
                        MarkdownContentView(text: summary)
                    } else {
                        Text(tr("No summary provided for this artifact."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                    }
                }
                .padding(16)
            }
            .background(Theme.canvas)
            .safeAreaInset(edge: .bottom) {
                if artifact.status == .awaitingReview {
                    GlassContainer(spacing: 10) {
                        HStack(spacing: 10) {
                            Button(tr("Dismiss")) {
                                submit(.dismiss)
                            }
                            .buttonStyle(SecondaryButtonStyle())
                            .disabled(isSubmitting)

                            Button {
                                submit(.approve)
                            } label: {
                                if isSubmitting {
                                    ProgressView()
                                        .tint(Theme.onAccent)
                                } else {
                                    Text(tr("Approve"))
                                }
                            }
                            .buttonStyle(PrimaryButtonStyle())
                            .disabled(isSubmitting)
                        }
                    }
                    .padding(.horizontal, 16)
                    .padding(.vertical, 10)
                }
            }
            .navigationTitle(artifact.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                    .disabled(isSubmitting)
                }
            }
        }
    }

    private func submit(_ action: ArtifactAction) {
        guard !isSubmitting else { return }
        isSubmitting = true
        submitError = nil

        Task {
            do {
                try await onReview(action)
                dismiss()
            } catch let error as MobileError {
                submitError = error.friendlyMessage
            } catch {
                submitError = error.localizedDescription
            }

            isSubmitting = false
        }
    }
}

// MARK: - Sandboxed HTML Render Sheet

struct HtmlRenderSheet: View {
    let core: MobileCore?
    let hostId: String
    let renderRef: HtmlRenderRefPayload

    @Environment(\.dismiss) private var dismiss
    @State private var htmlDocument: String?
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            Group {
                if let errorMessage {
                    ContentUnavailableView(
                        tr("Preview Unavailable"),
                        systemImage: "exclamationmark.triangle",
                        description: Text(errorMessage)
                    )
                } else if let htmlDocument {
                    SandboxedHTMLWebView(html: htmlDocument)
                } else {
                    VStack(spacing: 10) {
                        ProgressView()
                        Text(tr("Loading HTML preview..."))
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                    }
                }
            }
            .background(Theme.canvas)
            .navigationTitle(renderRef.title.isEmpty ? tr("Interactive Preview") : renderRef.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .task(id: renderRef.renderId) {
                guard let core else {
                    errorMessage = tr("Host is not connected.")
                    return
                }

                do {
                    htmlDocument = try await Task.detached(priority: .userInitiated) {
                        try core.downloadHtmlRender(hostId: hostId, renderId: renderRef.renderId)
                    }.value
                } catch let err as MobileError {
                    errorMessage = err.friendlyMessage
                } catch {
                    errorMessage = error.localizedDescription
                }
            }
        }
    }
}

private struct SandboxedHTMLWebView: UIViewRepresentable {
    let html: String

    func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        let prefs = WKWebpagePreferences()
        prefs.allowsContentJavaScript = true
        config.defaultWebpagePreferences = prefs
        config.websiteDataStore = .nonPersistent()
        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = context.coordinator
        webView.isOpaque = false
        webView.backgroundColor = .clear
        webView.loadHTMLString(injectSandboxCSP(into: html), baseURL: nil)

        return webView
    }

    func updateUIView(_ uiView: WKWebView, context: Context) {}

    private static let canonicalMetaCsp: String = ProtocolConstants.htmlRenderDocumentCsp
        .split(separator: ";")
        .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
        .filter { !$0.isEmpty && !$0.lowercased().hasPrefix("sandbox") }
        .joined(separator: "; ")

    private func injectSandboxCSP(into rawHtml: String) -> String {
        let cspMeta = "<meta http-equiv=\"Content-Security-Policy\" content=\"\(Self.canonicalMetaCsp)\">"
        let needsCsp = !rawHtml.contains(cspMeta)
        let needsViewport = rawHtml.range(of: "name=\"viewport\"", options: .caseInsensitive) == nil
            && rawHtml.range(of: "name='viewport'", options: .caseInsensitive) == nil

        var injected = ""

        if needsCsp {
            injected += cspMeta
        }
        if needsViewport {
            injected += "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0, maximum-scale=3.0\">"
        }

        if injected.isEmpty {
            return rawHtml
        }

        if let headRange = rawHtml.range(of: "<head[^>]*>", options: [.regularExpression, .caseInsensitive]) {
            var copy = rawHtml
            copy.insert(contentsOf: injected, at: headRange.upperBound)
            return copy
        }

        return "<!doctype html><html><head>\(injected)</head><body>\(rawHtml)</body></html>"
    }

    final class Coordinator: NSObject, WKNavigationDelegate {
        func webView(
            _ webView: WKWebView,
            decidePolicyFor navigationAction: WKNavigationAction,
            decisionHandler: @escaping @MainActor @Sendable (WKNavigationActionPolicy) -> Void
        ) {
            if navigationAction.navigationType == .other {
                decisionHandler(.allow)
            } else {
                decisionHandler(.cancel)
            }
        }
    }
}

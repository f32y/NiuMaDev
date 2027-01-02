import SwiftUI
import UIKit

import NiuMaDevCore

private struct TranscriptExpansionStateKey: EnvironmentKey {
    static let defaultValue: TranscriptExpansionState? = nil
}

extension EnvironmentValues {
    var transcriptExpansionState: TranscriptExpansionState? {
        get { self[TranscriptExpansionStateKey.self] }
        set { self[TranscriptExpansionStateKey.self] = newValue }
    }
}

struct TranscriptCallbacks {
    let onOpenImage: (UIImage) -> Void
    let onOpenDiff: (DiffSheetInput) -> Void
    let onOpenSubagent: (SubagentItemPayload) -> Void
    let onOpenBackgroundTask: (BackgroundTaskItemPayload) -> Void
    let onOpenArtifact: (ArtifactItemPayload) -> Void
    let onReviewArtifact: (String, ArtifactAction) -> Void
    let onOpenHtmlRender: (HtmlRenderRefPayload) -> Void
    var onLoadItems: (([String], [String]) -> Void)?
}

struct TranscriptRowView: View {
    let row: MobileGroupedRow
    let hostId: String
    let core: MobileCore?
    let monospaced: Bool
    var fontSize: CGFloat = 16
    var isFirstRow: Bool = false
    let callbacks: TranscriptCallbacks

    var body: some View {
        switch row {
        case .user(let item):
            UserMessageRow(
                item: item,
                hostId: hostId,
                core: core,
                fontSize: fontSize,
                isFirstRow: isFirstRow,
                onOpenImage: callbacks.onOpenImage,
                onLoadText: {
                    callbacks.onLoadItems?([item.id], ["text"])
                }
            )
        case .assistant(let item):
            AssistantMessageRow(
                item: item,
                hostId: hostId,
                core: core,
                monospaced: monospaced,
                fontSize: fontSize,
                onOpenImage: callbacks.onOpenImage,
                onLoadText: {
                    callbacks.onLoadItems?([item.id], ["text"])
                }
            )
        case .workGroup(let group):
            WorkGroupCard(
                group: group,
                hostId: hostId,
                core: core,
                fontSize: fontSize,
                callbacks: callbacks
            )
        case .singleThought(let thought):
            ThoughtRowCard(
                thought: thought,
                fontSize: fontSize,
                onLoadDetail: {
                    callbacks.onLoadItems?([thought.id], ["thought"])
                }
            )
        case .singleToolCall(let tool):
            ToolCallCard(
                tool: tool,
                hostId: hostId,
                core: core,
                fontSize: fontSize,
                callbacks: callbacks
            )
        case .turnDiffRollup(let rollup):
            TurnDiffRollupCard(rollup: rollup, onOpenDiff: callbacks.onOpenDiff)
        case .questionAnswer(let receipt):
            QuestionAnswerReceiptRow(receipt: receipt)
        case .notice(let notice):
            NoticeRowCard(notice: notice)
        case .turnStatus(let status):
            TurnStatusRow(status: status)
        case .subagentGroup(let group):
            SubagentGroupCard(group: group, onSelect: callbacks.onOpenSubagent)
        case .backgroundTaskGroup(let group):
            BackgroundTaskGroupCard(group: group, onSelect: callbacks.onOpenBackgroundTask)
        case .artifact(let artifact):
            ArtifactCard(
                artifact: artifact,
                onInspect: { callbacks.onOpenArtifact(artifact) },
                onReview: { action in callbacks.onReviewArtifact(artifact.artifactId, action) }
            )
        case .turnDivider(_, let turn):
            HStack(spacing: 10) {
                Rectangle().fill(Theme.rule).frame(height: 0.5)
                Text(tr("Turn %d", Int(turn)))
                    .font(.caption2)
                    .foregroundStyle(Theme.tertiary)
                Rectangle().fill(Theme.rule).frame(height: 0.5)
            }
            .padding(.vertical, 10)
        case .unknown:
            EmptyView()
        }
    }
}

private struct UserMessageRow: View {
    let item: UserMessagePayload
    let hostId: String
    let core: MobileCore?
    let fontSize: CGFloat
    let isFirstRow: Bool
    let onOpenImage: (UIImage) -> Void
    let onLoadText: () -> Void

    @State private var isLoadingText = false

    private var bodyLineSpacing: CGFloat {
        max(4, (fontSize * 0.32).rounded())
    }

    var body: some View {
        HStack {
            Spacer(minLength: 56)

            VStack(alignment: .trailing, spacing: 8) {
                if !item.attachments.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(item.attachments) { blob in
                                RemoteBlobImageView(
                                    hostId: hostId,
                                    blob: blob,
                                    core: core,
                                    onTap: onOpenImage
                                )
                            }
                        }
                    }
                }

                if let refs = item.references, !refs.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(refs) { ref in
                                Label(ref.relativePath, systemImage: ref.referenceType == .directory ? "folder" : "doc")
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.accent)
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 4)
                                    .background(Theme.card, in: .capsule)
                            }
                        }
                    }
                }

                if !item.text.isEmpty {
                    Text(item.text)
                        .font(.system(size: fontSize))
                        .foregroundStyle(Theme.ink)
                        .lineSpacing(bodyLineSpacing)
                        .textSelection(.enabled)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 11)
                        .background(
                            Theme.bubble,
                            in: RoundedRectangle(cornerRadius: 20, style: .continuous)
                        )
                }

                if item.textOmitted == true {
                    Button {
                        guard !isLoadingText else { return }
                        isLoadingText = true
                        onLoadText()
                    } label: {
                        HStack(spacing: 6) {
                            if isLoadingText {
                                ProgressView().controlSize(.mini)
                            }

                            Text(
                                isLoadingText
                                    ? tr("Loading full message…")
                                    : item.textBytes.map {
                                        tr("Load full message (%@)", ByteCountFormatter.string(fromByteCount: Int64($0), countStyle: .file))
                                    } ?? tr("Load full message")
                            )
                            .font(.caption.weight(.medium))
                        }
                        .foregroundStyle(Theme.accent)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(.top, isFirstRow ? 0 : 12)
        .padding(.bottom, 4)
    }
}

struct PendingUserMessageRow: View {
    let message: PendingOutgoingMessage
    let hostId: String
    let core: MobileCore?
    let fontSize: CGFloat
    let isFirstRow: Bool
    let onOpenImage: (UIImage) -> Void
    let onRetry: () -> Void
    let onEdit: () -> Void
    let onDelete: () -> Void

    private var bodyLineSpacing: CGFloat {
        max(4, (fontSize * 0.32).rounded())
    }

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            Spacer(minLength: 32)

            statusAccessory

            VStack(alignment: .trailing, spacing: 8) {
                if !message.attachments.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(message.attachments) { blob in
                                if let thumb = message.attachmentThumbs[blob.blobId] {
                                    Button {
                                        onOpenImage(thumb)
                                    } label: {
                                        Image(uiImage: thumb)
                                            .resizable()
                                            .scaledToFit()
                                            .frame(width: 92, height: 92)
                                            .background(Theme.fill)
                                            .clipShape(RoundedRectangle(cornerRadius: 10))
                                            .overlay(
                                                RoundedRectangle(cornerRadius: 10)
                                                    .stroke(Theme.rule, lineWidth: 0.5)
                                            )
                                    }
                                    .buttonStyle(.plain)
                                } else {
                                    RemoteBlobImageView(
                                        hostId: hostId,
                                        blob: blob,
                                        core: core,
                                        onTap: onOpenImage
                                    )
                                }
                            }
                        }
                    }
                }

                if !message.references.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(message.references) { ref in
                                Label(ref.relativePath, systemImage: ref.referenceType == .directory ? "folder" : "doc")
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.accent)
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 4)
                                    .background(Theme.card, in: .capsule)
                            }
                        }
                    }
                }

                if !message.text.isEmpty {
                    Text(message.text)
                        .font(.system(size: fontSize))
                        .foregroundStyle(Theme.ink)
                        .lineSpacing(bodyLineSpacing)
                        .textSelection(.enabled)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 11)
                        .background(
                            Theme.bubble,
                            in: RoundedRectangle(cornerRadius: 20, style: .continuous)
                        )
                }
            }
        }
        .padding(.top, isFirstRow ? 0 : 12)
        .padding(.bottom, 4)
    }

    @ViewBuilder
    private var statusAccessory: some View {
        switch message.delivery {
        case .sending, .awaitingEcho:
            ProgressView()
                .controlSize(.mini)
                .tint(Theme.secondary)
                .accessibilityLabel(tr("Sending"))
        case .failed(let errorMessage):
            Menu {
                if let errorMessage, !errorMessage.isEmpty {
                    Text(errorMessage)
                }

                Button {
                    onRetry()
                } label: {
                    Label(tr("Retry"), systemImage: "arrow.clockwise")
                }

                Button {
                    onEdit()
                } label: {
                    Label(tr("Edit in Input"), systemImage: "pencil")
                }

                Button(role: .destructive) {
                    onDelete()
                } label: {
                    Label(tr("Delete"), systemImage: "trash")
                }
            } label: {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.system(size: 18))
                    .foregroundStyle(Theme.danger)
            }
            .accessibilityLabel(tr("Message failed to send"))
        }
    }
}

private struct AssistantMessageRow: View {
    let item: AssistantMessagePayload
    let hostId: String
    let core: MobileCore?
    let monospaced: Bool
    let fontSize: CGFloat
    let onOpenImage: (UIImage) -> Void
    let onLoadText: () -> Void

    @State private var isLoadingText = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !item.text.isEmpty {
                MarkdownContentView(text: item.text, monospaced: monospaced, fontSize: fontSize)
            }

            if item.textOmitted == true {
                Button {
                    guard !isLoadingText else { return }
                    isLoadingText = true
                    onLoadText()
                } label: {
                    HStack(spacing: 6) {
                        if isLoadingText {
                            ProgressView().controlSize(.mini)
                        }

                        Text(
                            isLoadingText
                                ? tr("Loading full message…")
                                : item.textBytes.map {
                                    tr("Load full message (%@)", ByteCountFormatter.string(fromByteCount: Int64($0), countStyle: .file))
                                } ?? tr("Load full message")
                        )
                        .font(.caption.weight(.medium))
                    }
                    .foregroundStyle(Theme.accent)
                }
                .buttonStyle(.plain)
            }

            if let images = item.images, !images.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(images) { blob in
                            RemoteBlobImageView(
                                hostId: hostId,
                                blob: blob,
                                core: core,
                                onTap: onOpenImage
                            )
                        }
                    }
                }
            }

            if item.streaming {
                HStack(spacing: 6) {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(Theme.accent)
                    Text(tr("Generating..."))
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.vertical, 4)
    }
}

private struct WorkGroupCard: View {
    let group: WorkGroupPayload
    let hostId: String
    let core: MobileCore?
    let fontSize: CGFloat
    let callbacks: TranscriptCallbacks

    @Environment(\.transcriptExpansionState) private var expansionState
    @State private var localExpanded = false

    private var disclosureKey: String {
        "wg:\(group.id)"
    }

    private var expanded: Bool {
        expansionState?.isExpanded(disclosureKey) ?? localExpanded
    }

    private var captionSize: CGFloat {
        max(11, fontSize - 2)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                let willExpand = !expanded

                withAnimation(.snappy(duration: 0.22)) {
                    if let expansionState {
                        expansionState.toggle(disclosureKey)
                    } else {
                        localExpanded.toggle()
                    }
                }

                if willExpand {
                    let omittedIds: [String] = group.steps.compactMap { step in
                        switch step {
                        case .thought(let thought) where thought.textOmitted == true:
                            thought.id
                        case .toolCall(let tool) where tool.inputOmitted == true || tool.outputOmitted == true:
                            tool.id
                        default:
                            nil
                        }
                    }

                    if !omittedIds.isEmpty {
                        callbacks.onLoadItems?(omittedIds, [])
                    }
                }
            } label: {
                HStack(spacing: 6) {
                    if group.isStreaming {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(Theme.accent)
                    }

                    Text(headerTitle)
                        .font(.system(size: captionSize, weight: .medium))
                        .foregroundStyle(Theme.secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)

                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Theme.tertiary)
                        .rotationEffect(.degrees(expanded ? 0 : -90))
                        .animation(.snappy(duration: 0.2), value: expanded)

                    Spacer(minLength: 0)
                }
                .padding(.vertical, 3)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if expanded {
                HStack(alignment: .top, spacing: 10) {
                    RoundedRectangle(cornerRadius: 1)
                        .fill(Theme.rule.opacity(0.8))
                        .frame(width: 1.5)
                        .padding(.vertical, 2)

                    VStack(alignment: .leading, spacing: 10) {
                        ForEach(group.steps) { step in
                            switch step {
                            case .thought(let thought):
                                ThoughtRowCard(
                                    thought: thought,
                                    fontSize: fontSize,
                                    onLoadDetail: {
                                        callbacks.onLoadItems?([thought.id], ["thought"])
                                    }
                                )
                            case .toolCall(let tool):
                                ToolCallCard(
                                    tool: tool,
                                    hostId: hostId,
                                    core: core,
                                    fontSize: fontSize,
                                    callbacks: callbacks
                                )
                            case .unknown:
                                EmptyView()
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(.leading, 4)
                .transition(.opacity)
            }
        }
        .padding(.vertical, 2)
    }

    private var headerTitle: String {
        let summary = group.semanticSummary?.trimmingCharacters(in: .whitespacesAndNewlines)

        if group.isStreaming {
            if let preview = group.activePreview?.trimmingCharacters(in: .whitespacesAndNewlines),
               !preview.isEmpty {
                return preview
            }
            if let summary, !summary.isEmpty {
                return summary
            }

            return tr("Working...")
        }

        let baseSummary: String = if let summary, !summary.isEmpty {
            summary
        } else {
            tr("Completed %d steps", group.steps.count)
        }

        if group.failedCount > 0 {
            return baseSummary + tr(" (%d failed)", group.failedCount)
        }

        return baseSummary
    }
}

private struct ThoughtRowCard: View {
    let thought: ThoughtPayload
    let fontSize: CGFloat
    var onLoadDetail: (() -> Void)?

    @Environment(\.transcriptExpansionState) private var expansionState
    @State private var localExpanded = false

    private var disclosureKey: String {
        "th:\(thought.id)"
    }

    private var expanded: Bool {
        expansionState?.isExpanded(disclosureKey) ?? localExpanded
    }

    private var captionSize: CGFloat {
        max(11, fontSize - 2)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Button {
                let willExpand = !expanded

                withAnimation(.snappy(duration: 0.18)) {
                    if let expansionState {
                        expansionState.toggle(disclosureKey)
                    } else {
                        localExpanded.toggle()
                    }
                }

                if willExpand && thought.textOmitted == true {
                    onLoadDetail?()
                }
            } label: {
                HStack(spacing: 5) {
                    if thought.streaming {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(Theme.accent)
                    }

                    Text(thought.streaming ? tr("Thinking...") : tr("Thought"))
                        .font(.system(size: captionSize, weight: .medium))
                        .foregroundStyle(Theme.secondary)

                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Theme.tertiary)
                        .rotationEffect(.degrees(expanded ? 0 : -90))
                        .animation(.snappy(duration: 0.18), value: expanded)

                    Spacer(minLength: 0)
                }
                .padding(.vertical, 2)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if expanded && (!thought.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || thought.textOmitted == true) {
                HStack(alignment: .top, spacing: 8) {
                    RoundedRectangle(cornerRadius: 1)
                        .fill(Theme.rule)
                        .frame(width: 1.5)
                        .padding(.vertical, 2)

                    VStack(alignment: .leading, spacing: 6) {
                        if !thought.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            Text(thought.text)
                                .font(.system(size: max(11, fontSize - 2)))
                                .foregroundStyle(Theme.secondary)
                                .lineSpacing(max(3, ((fontSize - 2) * 0.28).rounded()))
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }

                        if thought.textOmitted == true {
                            HStack(spacing: 6) {
                                ProgressView()
                                    .controlSize(.mini)
                                Text(tr("Loading full reasoning..."))
                                    .font(.caption2)
                                    .foregroundStyle(Theme.tertiary)
                            }
                        }
                    }
                }
                .padding(.leading, 3)
                .transition(.opacity)
            }
        }
    }
}

private struct ToolCallCard: View {
    let tool: ToolCallPayload
    let hostId: String
    let core: MobileCore?
    let fontSize: CGFloat
    let callbacks: TranscriptCallbacks

    @Environment(\.transcriptExpansionState) private var expansionState
    @State private var localExpanded = false

    private var disclosureKey: String {
        "tc:\(tool.id)"
    }

    private var expanded: Bool {
        expansionState?.isExpanded(disclosureKey) ?? localExpanded
    }

    private var captionSize: CGFloat {
        max(11, fontSize - 2)
    }

    private var monoSize: CGFloat {
        max(11, fontSize - 3)
    }

    private var cleanedInput: String? {
        guard let raw = tool.inputText?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        return raw
    }

    private var cleanedOutput: String? {
        guard let raw = tool.outputText, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return raw
    }

    private var needsDetailLoad: Bool {
        tool.inputOmitted == true || tool.outputOmitted == true
    }

    private var hasInputOrOutput: Bool {
        cleanedInput != nil || cleanedOutput != nil || needsDetailLoad
    }

    private var inputLabel: String {
        tool.toolType == .execute ? tr("Command") : tr("Input")
    }

    private var isRunning: Bool {
        tool.status == .pending || tool.status == .inProgress
    }

    private var presentation: ToolDisplayPresentation {
        tool.displayPresentation
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                guard hasInputOrOutput else { return }
                let willExpand = !expanded

                withAnimation(.snappy(duration: 0.2)) {
                    if let expansionState {
                        expansionState.toggle(disclosureKey)
                    } else {
                        localExpanded.toggle()
                    }
                }

                if willExpand && needsDetailLoad {
                    var fields: [String] = []

                    if tool.inputOmitted == true {
                        fields.append("input")
                    }
                    if tool.outputOmitted == true {
                        fields.append("output")
                    }

                    callbacks.onLoadItems?([tool.id], fields)
                }
            } label: {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    if isRunning {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(Theme.accent)
                    }

                    (
                        Text(presentation.verb)
                            .foregroundStyle(Theme.secondary)
                        + Text(" ")
                        + Text(presentation.target)
                            .foregroundStyle(Theme.ink2)
                    )
                    .font(.system(size: captionSize, weight: .medium))
                    .lineLimit(expanded ? nil : 1)
                    .truncationMode(.tail)

                    if let lineHint = presentation.lineHint {
                        Text(lineHint)
                            .font(Theme.mono(max(10, monoSize - 0.5)))
                            .foregroundStyle(Theme.tertiary)
                            .fixedSize()
                    }

                    if let code = tool.exitCode, code != 0 {
                        Text("exit \(code)")
                            .font(Theme.mono(10))
                            .foregroundStyle(Theme.secondary)
                            .fixedSize()
                    }

                    if hasInputOrOutput {
                        Image(systemName: "chevron.down")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(Theme.tertiary)
                            .rotationEffect(.degrees(expanded ? 0 : -90))
                            .animation(.snappy(duration: 0.18), value: expanded)
                    }

                    Spacer(minLength: 0)
                }
                .padding(.vertical, 2)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if let diffs = tool.diffs, !diffs.isEmpty {
                Button {
                    callbacks.onOpenDiff(
                        DiffSheetInput(
                            title: "\(presentation.verb) \(presentation.target)",
                            diffs: diffs,
                            initialIndex: 0,
                            itemIds: Array(repeating: tool.id, count: diffs.count)
                        )
                    )
                } label: {
                    HStack(spacing: 8) {
                        Text(tr("View Diff (%d %@)", diffs.count, diffs.count == 1 ? tr("file") : tr("files")))
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.ink)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(Theme.tertiary)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .background(Theme.card.opacity(0.78), in: RoundedRectangle(cornerRadius: 10))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10)
                            .stroke(Theme.rule.opacity(0.8), lineWidth: 0.5)
                    )
                }
                .buttonStyle(.plain)
            }

            if let htmlRender = tool.htmlRender {
                Button {
                    callbacks.onOpenHtmlRender(htmlRender)
                } label: {
                    HStack(spacing: 8) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(htmlRender.title.isEmpty ? tr("Interactive Preview") : htmlRender.title)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Theme.ink)
                                .lineLimit(1)
                            Text(tr("Open sandboxed HTML preview"))
                                .font(.caption2)
                                .foregroundStyle(Theme.secondary)
                        }

                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .background(Theme.card.opacity(0.78), in: RoundedRectangle(cornerRadius: 10))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10)
                            .stroke(Theme.rule.opacity(0.8), lineWidth: 0.5)
                    )
                }
                .buttonStyle(.plain)
            }

            if let images = tool.images, !images.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(images) { blob in
                            RemoteBlobImageView(
                                hostId: hostId,
                                blob: blob,
                                core: core,
                                onTap: callbacks.onOpenImage
                            )
                        }
                    }
                }
            }

            if expanded, hasInputOrOutput {
                VStack(alignment: .leading, spacing: 0) {
                    if let input = cleanedInput {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(inputLabel)
                                .font(.system(size: 11, weight: .medium))
                                .foregroundStyle(Theme.codePrompt)
                                .padding(.horizontal, 12)
                                .padding(.top, 9)

                            ScrollView(.horizontal, showsIndicators: false) {
                                Text(input.prefix(4000))
                                    .font(Theme.mono(monoSize))
                                    .foregroundStyle(Theme.codeText)
                                    .lineSpacing(4)
                                    .fixedSize(horizontal: true, vertical: false)
                                    .textSelection(.enabled)
                                    .padding(.horizontal, 14)
                                    .padding(.bottom, 12)
                            }
                        }
                    }

                    if cleanedInput != nil && cleanedOutput != nil {
                        Rectangle()
                            .fill(Color.white.opacity(0.08))
                            .frame(height: 0.5)
                    }

                    if let output = cleanedOutput {
                        VStack(alignment: .leading, spacing: 4) {
                            if cleanedInput != nil {
                                Text(tr("Output"))
                                    .font(.system(size: 11, weight: .medium))
                                    .foregroundStyle(Theme.codePrompt)
                                    .padding(.horizontal, 14)
                                    .padding(.top, 10)
                            }

                            ScrollView(.horizontal, showsIndicators: false) {
                                Text(output.prefix(6000))
                                    .font(Theme.mono(monoSize))
                                    .foregroundStyle(Theme.codeText)
                                    .lineSpacing(4)
                                    .fixedSize(horizontal: true, vertical: false)
                                    .textSelection(.enabled)
                                    .padding(.horizontal, 14)
                                    .padding(.top, cleanedInput == nil ? 12 : 0)
                                    .padding(.bottom, 12)
                            }
                        }
                    }

                    if needsDetailLoad {
                        HStack(spacing: 6) {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(Theme.codePrompt)
                            Text(tr("Loading full output..."))
                                .font(.caption2)
                                .foregroundStyle(Theme.codePrompt)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Theme.codeBackground, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .stroke(Color.white.opacity(0.08), lineWidth: 0.5)
                )
                .transition(.opacity)
            }
        }
    }
}

private struct TurnDiffRollupCard: View {
    let rollup: TurnDiffRollupPayload
    let onOpenDiff: (DiffSheetInput) -> Void

    @Environment(\.transcriptExpansionState) private var expansionState
    @State private var localExpanded = false

    private var disclosureKey: String {
        "diff:\(rollup.id)"
    }

    private var expanded: Bool {
        expansionState?.isExpanded(disclosureKey) ?? localExpanded
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    if let expansionState {
                        expansionState.toggle(disclosureKey)
                    } else {
                        localExpanded.toggle()
                    }
                }
            } label: {
                HStack(spacing: 8) {
                    Text(tr("%d files changed", rollup.files.count))
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.ink)
                    Spacer()

                    HStack(spacing: 6) {
                        Text("+\(rollup.totalAdded)")
                            .font(Theme.mono(11, weight: .semibold))
                            .foregroundStyle(Theme.diffAddedText)
                        Text("-\(rollup.totalDeleted)")
                            .font(Theme.mono(11, weight: .semibold))
                            .foregroundStyle(Theme.diffDeletedText)
                    }

                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Theme.tertiary)
                        .rotationEffect(.degrees(expanded ? 0 : -90))
                        .animation(.snappy(duration: 0.2), value: expanded)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 9)
                .background(Theme.fill.opacity(0.45))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if expanded {
                Divider().overlay(Theme.rule.opacity(0.7))

                VStack(spacing: 0) {
                    ForEach(Array(rollup.files.enumerated()), id: \.element.id) { idx, file in
                        if idx > 0 {
                            Divider().overlay(Theme.rule.opacity(0.45))
                        }

                        Button {
                            onOpenDiff(
                                DiffSheetInput(
                                    title: tr("Turn %d Changes", Int(rollup.turn)),
                                    diffs: rollup.files.map(\.diff),
                                    initialIndex: idx,
                                    itemIds: rollup.files.map(\.itemId)
                                )
                            )
                        } label: {
                            HStack(spacing: 8) {
                                Text(file.path)
                                    .font(Theme.mono(11.5))
                                    .foregroundStyle(Theme.ink)
                                    .lineLimit(1)
                                    .truncationMode(.middle)

                                Spacer()
                                Text("+\(file.added)")
                                    .font(Theme.mono(10.5))
                                    .foregroundStyle(Theme.diffAddedText)
                                Text("-\(file.deleted)")
                                    .font(Theme.mono(10.5))
                                    .foregroundStyle(Theme.diffDeletedText)
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(Theme.tertiary)
                            }
                            .padding(.horizontal, 14)
                            .padding(.vertical, 10)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
        .background(Theme.card.opacity(0.82), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Theme.rule.opacity(0.85), lineWidth: 0.5)
        )
        .padding(.vertical, 2)
    }
}

private struct QuestionAnswerReceiptRow: View {
    let receipt: QuestionAnswerPayload

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text(receipt.title ?? (receipt.displayHost ?? tr("Response")))
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.ink)
                    .lineLimit(1)
                Spacer()
                Text(outcomeLabel)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(Theme.secondary)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(Theme.fill.opacity(0.45))

            if !receipt.entries.isEmpty {
                Divider().overlay(Theme.rule.opacity(0.7))

                VStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(receipt.entries.enumerated()), id: \.offset) { idx, entry in
                        if idx > 0 {
                            Divider().overlay(Theme.rule.opacity(0.45))
                        }

                        VStack(alignment: .leading, spacing: 4) {
                            Text(entry.question)
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                                .fixedSize(horizontal: false, vertical: true)

                            Text(entry.skipped == true || entry.answer.isEmpty ? tr("Skipped") : entry.answer)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(entry.skipped == true ? Theme.tertiary : Theme.ink)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 9)
                    }
                }
            }
        }
        .background(Theme.card.opacity(0.82), in: RoundedRectangle(cornerRadius: 12))
        .clipShape(RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(Theme.rule.opacity(0.85), lineWidth: 0.5)
        )
    }

    private var outcomeLabel: String {
        switch receipt.outcome {
        case .answered: tr("Answered")
        case .accepted: tr("Accepted")
        case .declined: tr("Declined")
        case .cancelled: tr("Cancelled")
        case .unknown(let value): value.capitalized
        }
    }
}

private struct TranscriptDividerRow: View {
    let label: String

    var body: some View {
        HStack(spacing: 10) {
            Rectangle()
                .fill(Theme.rule)
                .frame(height: 0.5)
            Text(label)
                .font(.caption2.weight(.medium))
                .foregroundStyle(Theme.tertiary)
                .fixedSize()
            Rectangle()
                .fill(Theme.rule)
                .frame(height: 0.5)
        }
        .padding(.vertical, 10)
    }
}

private struct NoticeRowCard: View {
    let notice: NoticePayload

    var body: some View {
        if notice.noticeType == .contextCompacted {
            TranscriptDividerRow(label: tr("Context compacted"))
        } else {
            let noticeBg: Color = switch notice.level {
            case .error: Theme.danger.opacity(0.10)
            case .warning: Theme.attention.opacity(0.10)
            case .info, .unknown: Theme.fill
            }

            Text(notice.message)
                .font(.caption)
                .foregroundStyle(notice.level == .error ? Theme.danger : Theme.secondary)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(noticeBg, in: RoundedRectangle(cornerRadius: 8))
                .padding(.vertical, 2)
        }
    }
}

private struct TurnStatusRow: View {
    let status: TurnStatusPayload

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let plan = status.plan, !plan.isEmpty {
                SettledPlanCard(planId: status.id, steps: plan)
            }

            if status.status == .cancelled {
                TranscriptDividerRow(label: tr("Interrupted"))
            } else {
                HStack(spacing: 8) {
                    Text(status.status.rawValue.capitalized)
                    Text(RelativeTime.duration(ms: status.durationMs))
                }
                .font(.caption2)
                .foregroundStyle(status.status == .completed ? Theme.tertiary : Theme.danger)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, 2)
            }
        }
    }
}

private struct SettledPlanCard: View {
    let planId: String
    let steps: [PlanStepPayload]

    @Environment(\.transcriptExpansionState) private var expansionState
    @State private var localExpanded = false

    private var disclosureKey: String {
        "plan:\(planId)"
    }

    private var expanded: Bool {
        expansionState?.isExpanded(disclosureKey) ?? localExpanded
    }

    private var completedCount: Int {
        steps.filter { $0.status == .completed }.count
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    if let expansionState {
                        expansionState.toggle(disclosureKey)
                    } else {
                        localExpanded.toggle()
                    }
                }
            } label: {
                HStack(spacing: 6) {
                    Text(tr("Plan: %d/%d completed", completedCount, steps.count))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.secondary)

                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Theme.tertiary)
                        .rotationEffect(.degrees(expanded ? 0 : -90))
                        .animation(.snappy(duration: 0.18), value: expanded)

                    Spacer(minLength: 0)
                }
                .padding(.vertical, 2)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if expanded {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(steps) { step in
                        HStack(alignment: .top, spacing: 7) {
                            Text(step.status == .completed ? "✓" : "○")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(step.status == .completed ? Theme.secondary : Theme.tertiary)
                                .padding(.top, 1)

                            Text(step.content)
                                .font(.caption)
                                .foregroundStyle(step.status == .completed ? Theme.secondary : Theme.ink)
                                .strikethrough(step.status == .completed)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .background(Theme.card.opacity(0.78), in: RoundedRectangle(cornerRadius: 10))
                .overlay(
                    RoundedRectangle(cornerRadius: 10)
                        .stroke(Theme.rule.opacity(0.8), lineWidth: 0.5)
                )
                .transition(.opacity)
            }
        }
    }
}

private struct SubagentGroupCard: View {
    let group: SubagentGroupPayload
    let onSelect: (SubagentItemPayload) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(tr("Subagents (%d)", group.items.count))
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.secondary)

            HStack(alignment: .top, spacing: 10) {
                RoundedRectangle(cornerRadius: 1)
                    .fill(Theme.rule.opacity(0.8))
                    .frame(width: 1.5)
                    .padding(.vertical, 2)

                VStack(alignment: .leading, spacing: 8) {
                    ForEach(group.items) { sub in
                        Button {
                            onSelect(sub)
                        } label: {
                            HStack(spacing: 8) {
                                if sub.status.isActive {
                                    ProgressView()
                                        .controlSize(.mini)
                                        .tint(Theme.accent)
                                }

                                VStack(alignment: .leading, spacing: 2) {
                                    Text(sub.label)
                                        .font(.caption.weight(.medium))
                                        .foregroundStyle(sub.status == .failed ? Theme.danger : Theme.ink2)
                                        .lineLimit(1)

                                    if let op = sub.currentOperation {
                                        Text(op.summary ?? op.toolName)
                                            .font(.caption2)
                                            .foregroundStyle(Theme.tertiary)
                                            .lineLimit(1)
                                    } else if let msg = sub.lastMessage, !msg.isEmpty {
                                        Text(msg)
                                            .font(.caption2)
                                            .foregroundStyle(Theme.tertiary)
                                            .lineLimit(1)
                                    }
                                }

                                Spacer()

                                if let model = sub.model {
                                    Text(model)
                                        .font(.caption2)
                                        .foregroundStyle(Theme.tertiary)
                                }

                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(Theme.tertiary)
                            }
                            .padding(.vertical, 2)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .padding(.leading, 4)
        }
        .padding(.vertical, 2)
    }
}

private struct BackgroundTaskGroupCard: View {
    let group: BackgroundTaskGroupPayload
    let onSelect: (BackgroundTaskItemPayload) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(tr("Background Tasks (%d)", group.items.count))
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.secondary)

            HStack(alignment: .top, spacing: 10) {
                RoundedRectangle(cornerRadius: 1)
                    .fill(Theme.rule.opacity(0.8))
                    .frame(width: 1.5)
                    .padding(.vertical, 2)

                VStack(alignment: .leading, spacing: 8) {
                    ForEach(group.items) { task in
                        Button {
                            onSelect(task)
                        } label: {
                            HStack(spacing: 8) {
                                if task.status.isActive {
                                    ProgressView()
                                        .controlSize(.mini)
                                        .tint(Theme.accent)
                                }

                                VStack(alignment: .leading, spacing: 2) {
                                    Text(task.label)
                                        .font(.caption.weight(.medium))
                                        .foregroundStyle(Theme.ink2)
                                        .lineLimit(1)

                                    if let detail = task.progress ?? task.summary ?? task.command {
                                        Text(detail)
                                            .font(Theme.mono(10.5))
                                            .foregroundStyle(Theme.tertiary)
                                            .lineLimit(1)
                                    }
                                }

                                Spacer()

                                if let exitCode = task.exitCode, exitCode != 0 {
                                    Text("exit \(exitCode)")
                                        .font(Theme.mono(10))
                                        .foregroundStyle(Theme.secondary)
                                }

                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(Theme.tertiary)
                            }
                            .padding(.vertical, 2)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .padding(.leading, 4)
        }
        .padding(.vertical, 2)
    }
}

private struct ArtifactCard: View {
    let artifact: ArtifactItemPayload
    let onInspect: () -> Void
    let onReview: (ArtifactAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Button(action: onInspect) {
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text(artifact.title)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(2)
                        Spacer()
                        statusChip
                    }

                    if let summary = artifact.summary, !summary.isEmpty {
                        Text(summary)
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                            .lineLimit(3)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if artifact.status == .awaitingReview {
                GlassContainer(spacing: 10) {
                    HStack(spacing: 10) {
                        Button(tr("Approve")) {
                            onReview(.approve)
                        }
                        .buttonStyle(GlassActionPillStyle(tint: Theme.accent, prominent: true))
                        Button(tr("Dismiss")) {
                            onReview(.dismiss)
                        }
                        .buttonStyle(GlassActionPillStyle())
                    }
                }
            }
        }
        .padding(12)
        .background(Theme.card.opacity(0.82), in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(
                    artifact.status == .awaitingReview ? Theme.attention : Theme.rule.opacity(0.85),
                    lineWidth: artifact.status == .awaitingReview ? 1 : 0.5
                )
        )
    }

    private var statusChip: some View {
        let color: Color = switch artifact.status {
        case .awaitingReview: Theme.attention
        case .approved: Theme.secondary
        case .dismissed: Theme.tertiary
        case .draft, .unknown: Theme.secondary
        }

        let label: String = switch artifact.status {
        case .awaitingReview: tr("Review")
        case .approved: tr("Approved")
        case .dismissed: tr("Dismissed")
        case .draft, .unknown: tr("Draft")
        }

        return Text(label)
            .font(.caption2.weight(.medium))
            .foregroundStyle(color)
    }
}

private struct ToolDisplayPresentation {
    let verb: String
    let target: String
    let lineHint: String?
}

private extension ToolCallPayload {
    var displayPresentation: ToolDisplayPresentation {
        if let diffs, let firstDiff = diffs.first {
            let verb: String = switch firstDiff.changeType {
            case .added: tr("Created")
            case .deleted: tr("Deleted")
            default: tr("Edited")
            }

            let baseName = Self.lastPathComponent(of: firstDiff.path)
            let target = diffs.count > 1 ? "\(baseName) (+\(diffs.count - 1))" : baseName
            return ToolDisplayPresentation(verb: verb, target: target, lineHint: nil)
        }

        let firstLoc = locations.first
        let locName: String? = firstLoc.map {
            let base = Self.lastPathComponent(of: $0.path)
            return locations.count > 1 ? "\(base) (+\(locations.count - 1))" : base
        }

        let lineHint = locations.count == 1 ? firstLoc?.line.map { "#L\($0)" } : nil
        let trimmedTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSummary = inputSummary?.trimmingCharacters(in: .whitespacesAndNewlines)
        let summaryCandidate = (trimmedSummary?.isEmpty == false) ? trimmedSummary : nil

        let meaningfulTitle: String? =
            (!trimmedTitle.isEmpty && !Self.isGenericTitle(trimmedTitle))
            ? trimmedTitle
            : nil
        let fallbackTitle = trimmedTitle.isEmpty ? nil : trimmedTitle
        let titleCandidate = meaningfulTitle ?? summaryCandidate ?? fallbackTitle
        let cleanedName = name
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "_", with: " ")

        switch toolType {
        case .read:
            return ToolDisplayPresentation(
                verb: tr("Analyzed"),
                target: locName ?? titleCandidate ?? tr("tool.fallback.file"),
                lineHint: lineHint
            )
        case .execute:
            return ToolDisplayPresentation(
                verb: tr("Ran"),
                target: titleCandidate ?? tr("command"),
                lineHint: nil
            )
        case .edit:
            return ToolDisplayPresentation(
                verb: tr("Edited"),
                target: locName ?? titleCandidate ?? tr("tool.fallback.file"),
                lineHint: lineHint
            )
        case .delete:
            return ToolDisplayPresentation(
                verb: tr("Deleted"),
                target: locName ?? titleCandidate ?? tr("tool.fallback.file"),
                lineHint: nil
            )
        case .move:
            return ToolDisplayPresentation(
                verb: tr("Moved"),
                target: locName ?? titleCandidate ?? tr("tool.fallback.file"),
                lineHint: nil
            )
        case .search:
            return ToolDisplayPresentation(
                verb: tr("Searched"),
                target: meaningfulTitle ?? locName ?? summaryCandidate ?? fallbackTitle ?? tr("workspace"),
                lineHint: nil
            )
        case .fetch:
            return ToolDisplayPresentation(
                verb: tr("Fetched"),
                target: titleCandidate ?? tr("resource"),
                lineHint: nil
            )
        case .think:
            return ToolDisplayPresentation(
                verb: tr("Thought"),
                target: titleCandidate ?? tr("Thought process"),
                lineHint: nil
            )
        case .switchMode:
            return ToolDisplayPresentation(
                verb: tr("Called"),
                target: titleCandidate ?? (cleanedName.isEmpty ? tr("tool") : cleanedName),
                lineHint: nil
            )
        case .other, .unknown:
            let fallback = cleanedName.isEmpty ? tr("tool") : cleanedName
            return ToolDisplayPresentation(
                verb: tr("Called"),
                target: meaningfulTitle ?? locName ?? summaryCandidate ?? fallbackTitle ?? fallback,
                lineHint: lineHint
            )
        }
    }

    private static let genericTitles: Set<String> = [
        "tool call", "run_command", "run command", "exec_command", "shell_command",
        "execute", "bash", "shell", "pwsh", "exec",
        "read_file", "view_file", "open_file", "cat", "read",
        "edit_file", "write_file", "replace_file_content", "multi_replace_file_content",
        "apply_patch", "write_to_file", "edit", "write",
        "delete_file", "remove_file", "delete",
        "move_file", "rename_file", "move",
        "grep_search", "find_by_name", "search_web", "grep", "glob", "search",
        "read_url_content", "web_fetch", "fetch",
        "update_focus", "update_steps",
    ]

    private static func isGenericTitle(_ title: String) -> Bool {
        Self.genericTitles.contains(title.lowercased())
    }

    private static func lastPathComponent(of path: String) -> String {
        let normalized = path
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "\\", with: "/")
        guard !normalized.isEmpty else { return "" }
        return (normalized as NSString).lastPathComponent
    }
}

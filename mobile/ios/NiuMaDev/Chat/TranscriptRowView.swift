import SwiftUI
import UIKit

import NiuMaDevCore

struct TranscriptCallbacks {
    let onOpenImage: (UIImage) -> Void
    let onOpenDiff: (DiffSheetInput) -> Void
    let onOpenSubagent: (SubagentItemPayload) -> Void
    let onOpenBackgroundTask: (BackgroundTaskItemPayload) -> Void
    let onOpenArtifact: (ArtifactItemPayload) -> Void
    let onReviewArtifact: (String, ArtifactAction) -> Void
    let onOpenHtmlRender: (HtmlRenderRefPayload) -> Void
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
                onOpenImage: callbacks.onOpenImage
            )
        case .assistant(let item):
            AssistantMessageRow(
                item: item,
                hostId: hostId,
                core: core,
                monospaced: monospaced,
                fontSize: fontSize,
                onOpenImage: callbacks.onOpenImage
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
            ThoughtRowCard(thought: thought, fontSize: fontSize)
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
                                Label(ref.relativePath, systemImage: ref.referenceType == "directory" ? "folder" : "doc")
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
            }
        }
        .padding(.top, isFirstRow ? 0 : 12)
        .padding(.bottom, 4)
    }
}

private struct AssistantMessageRow: View {
    let item: AssistantMessagePayload
    let hostId: String
    let core: MobileCore?
    let monospaced: Bool
    let fontSize: CGFloat
    let onOpenImage: (UIImage) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !item.text.isEmpty {
                MarkdownContentView(text: item.text, monospaced: monospaced, fontSize: fontSize)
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

    @State private var expanded = false

    private var captionSize: CGFloat {
        max(11, fontSize - 2)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.22)) {
                    expanded.toggle()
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
                                ThoughtRowCard(thought: thought, fontSize: fontSize)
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
        if group.isStreaming {
            if let preview = group.activePreview?.trimmingCharacters(in: .whitespacesAndNewlines),
               !preview.isEmpty {
                return preview
            }
            return tr("Working...")
        }

        let summary = semanticSummary

        if group.failedCount > 0 {
            return summary + tr(" (%d failed)", group.failedCount)
        }

        return summary
    }

    private var semanticSummary: String {
        var editedFiles = 0
        var analyzedFiles = 0
        var commands = 0
        var searches = 0
        var fetches = 0
        var otherTools = 0
        var thoughts = 0

        for step in group.steps {
            switch step {
            case .thought:
                thoughts += 1
            case .toolCall(let tool):
                if let diffs = tool.diffs, !diffs.isEmpty {
                    editedFiles += diffs.count
                } else {
                    switch tool.effectiveKind {
                    case .edit, .delete, .move:
                        editedFiles += max(1, tool.locations.count)
                    case .read:
                        analyzedFiles += max(1, tool.locations.count)
                    case .execute:
                        commands += 1
                    case .search:
                        searches += 1
                    case .fetch:
                        fetches += 1
                    case .other:
                        otherTools += 1
                    }
                }
            case .unknown:
                break
            }
        }

        var parts: [String] = []

        if analyzedFiles > 0 {
            parts.append(
                analyzedFiles == 1
                    ? tr("Analyzed 1 file")
                    : tr("Analyzed %d files", analyzedFiles)
            )
        }

        if editedFiles > 0 {
            parts.append(
                editedFiles == 1
                    ? tr("Edited 1 file")
                    : tr("Edited %d files", editedFiles)
            )
        }

        if commands > 0 {
            parts.append(
                commands == 1
                    ? tr("Ran 1 command")
                    : tr("Ran %d commands", commands)
            )
        }

        if searches > 0 {
            parts.append(
                searches == 1
                    ? tr("Searched 1 time")
                    : tr("Searched %d times", searches)
            )
        }

        if fetches > 0 {
            parts.append(
                fetches == 1
                    ? tr("Fetched 1 resource")
                    : tr("Fetched %d resources", fetches)
            )
        }

        if otherTools > 0 {
            parts.append(
                otherTools == 1
                    ? tr("1 tool step")
                    : tr("%d tool steps", otherTools)
            )
        }

        if parts.isEmpty {
            if thoughts == 1 {
                return tr("Thought process")
            }
            if thoughts > 1 {
                return tr("%d reasoning notes", thoughts)
            }

            return tr("Completed %d steps", group.steps.count)
        }

        return parts.joined(separator: tr("summary.separator"))
    }
}

private struct ThoughtRowCard: View {
    let thought: ThoughtPayload
    let fontSize: CGFloat
    @State private var expanded = false

    private var captionSize: CGFloat {
        max(11, fontSize - 2)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Button {
                withAnimation(.snappy(duration: 0.18)) {
                    expanded.toggle()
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

            if expanded && !thought.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                HStack(alignment: .top, spacing: 8) {
                    RoundedRectangle(cornerRadius: 1)
                        .fill(Theme.rule)
                        .frame(width: 1.5)
                        .padding(.vertical, 2)

                    Text(thought.text)
                        .font(.system(size: max(11, fontSize - 2)))
                        .foregroundStyle(Theme.secondary)
                        .lineSpacing(max(3, ((fontSize - 2) * 0.28).rounded()))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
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

    @State private var expanded = false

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

    private var hasInputOrOutput: Bool {
        cleanedInput != nil || cleanedOutput != nil
    }

    private var inputLabel: String {
        tool.toolType == "execute" ? tr("Command") : tr("Input")
    }

    private var isRunning: Bool {
        tool.status == "pending" || tool.status == "in_progress"
    }

    private var presentation: ToolDisplayPresentation {
        tool.displayPresentation
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                guard hasInputOrOutput else { return }
                withAnimation(.snappy(duration: 0.2)) {
                    expanded.toggle()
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
                            initialIndex: 0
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
                                .font(Theme.mono(10, weight: .semibold))
                                .textCase(.uppercase)
                                .tracking(0.5)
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
                                    .font(Theme.mono(10, weight: .semibold))
                                    .textCase(.uppercase)
                                    .tracking(0.5)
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

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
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
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(Theme.fill.opacity(0.45))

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
                                initialIndex: idx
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
        case "answered": tr("Answered")
        case "accepted": tr("Accepted")
        case "declined": tr("Declined")
        case "cancelled": tr("Cancelled")
        default: receipt.outcome.capitalized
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
        if notice.noticeType == "context_compacted" {
            TranscriptDividerRow(label: tr("Context compacted"))
        } else {
            let accentColor: Color = switch notice.level {
            case "error": Theme.danger
            case "warning": Theme.attention
            default: Theme.rule
            }

            HStack(alignment: .top, spacing: 8) {
                RoundedRectangle(cornerRadius: 1)
                    .fill(accentColor)
                    .frame(width: 2)
                    .padding(.vertical, 2)

                Text(notice.message)
                    .font(.caption)
                    .foregroundStyle(notice.level == "error" ? Theme.danger : Theme.secondary)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(.vertical, 2)
        }
    }
}

private struct TurnStatusRow: View {
    let status: TurnStatusPayload

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let plan = status.plan, !plan.isEmpty {
                SettledPlanCard(steps: plan)
            }

            if status.status == "cancelled" {
                TranscriptDividerRow(label: tr("Interrupted"))
            } else {
                Text("\(status.status.capitalized) · \(RelativeTime.duration(ms: status.durationMs))")
                    .font(.caption2)
                    .foregroundStyle(status.status == "completed" ? Theme.tertiary : Theme.danger)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.vertical, 2)
            }
        }
    }
}

private struct SettledPlanCard: View {
    let steps: [PlanStepPayload]
    @State private var expanded = false

    private var completedCount: Int {
        steps.filter { $0.status == "completed" }.count
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    expanded.toggle()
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
                            Text(step.status == "completed" ? "✓" : "○")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(step.status == "completed" ? Theme.secondary : Theme.tertiary)
                                .padding(.top, 1)

                            Text(step.content)
                                .font(.caption)
                                .foregroundStyle(step.status == "completed" ? Theme.secondary : Theme.ink)
                                .strikethrough(step.status == "completed")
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
                                if sub.status == "running" || sub.status == "pending" {
                                    ProgressView()
                                        .controlSize(.mini)
                                        .tint(Theme.accent)
                                }

                                VStack(alignment: .leading, spacing: 2) {
                                    Text(sub.label)
                                        .font(.caption.weight(.medium))
                                        .foregroundStyle(sub.status == "failed" ? Theme.danger : Theme.ink2)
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
                                if isBackgroundTaskActiveStatus(task.status) {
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

            if artifact.status == "awaiting_review" {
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
                .stroke(artifact.status == "awaiting_review" ? Theme.attention : Theme.rule.opacity(0.85), lineWidth: artifact.status == "awaiting_review" ? 1 : 0.5)
        )
    }

    private var statusChip: some View {
        let color: Color = switch artifact.status {
        case "awaiting_review": Theme.attention
        case "approved": Theme.secondary
        case "dismissed": Theme.tertiary
        default: Theme.secondary
        }

        let label: String = switch artifact.status {
        case "awaiting_review": tr("Review")
        case "approved": tr("Approved")
        case "dismissed": tr("Dismissed")
        default: tr("Draft")
        }

        return Text(label)
            .font(.caption2.weight(.medium))
            .foregroundStyle(color)
    }
}

private enum EffectiveToolType {
    case read
    case edit
    case delete
    case move
    case execute
    case search
    case fetch
    case other
}

private struct ToolDisplayPresentation {
    let verb: String
    let target: String
    let lineHint: String?
}

private extension ToolCallPayload {
    var effectiveKind: EffectiveToolType {
        switch toolType.lowercased() {
        case "read":
            return .read
        case "edit":
            return .edit
        case "delete":
            return .delete
        case "move":
            return .move
        case "execute":
            return .execute
        case "search":
            return .search
        case "fetch":
            return .fetch
        default:
            break
        }

        switch name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "run_command", "bash", "shell", "shell_command", "exec_command", "pwsh", "execute", "exec":
            return .execute
        case "read_file", "view_file", "open_file", "cat", "read":
            return .read
        case "edit_file", "write_file", "replace_file_content", "multi_replace_file_content", "apply_patch", "write_to_file":
            return .edit
        case "delete_file", "remove_file":
            return .delete
        case "move_file", "rename_file":
            return .move
        case "grep_search", "find_by_name", "search_web", "grep", "glob", "ripgrep", "find", "search":
            return .search
        case "read_url_content", "fetch", "web_fetch", "http_get":
            return .fetch
        default:
            return .other
        }
    }

    var displayPresentation: ToolDisplayPresentation {
        let meaningfulTitle = Self.meaningfulTitle(title: title)
        let inputSummary = Self.extractInputSummary(inputText)
        let firstLoc = locations.first
        let locName: String? = firstLoc.map {
            let base = Self.shortDisplayPath($0.path)
            return locations.count > 1 ? "\(base) (+\(locations.count - 1))" : base
        }
        let lineHint = locations.count == 1 ? firstLoc?.line.map { "#L\($0)" } : nil

        if let diffs, let firstDiff = diffs.first {
            let change = firstDiff.changeType?.lowercased()

            let verb: String = switch change {
            case "added": tr("Created")
            case "deleted": tr("Deleted")
            default: tr("Edited")
            }

            let baseName = Self.shortDisplayPath(firstDiff.path)
            let target = diffs.count > 1 ? "\(baseName) (+\(diffs.count - 1))" : baseName
            return ToolDisplayPresentation(verb: verb, target: target, lineHint: nil)
        }

        switch effectiveKind {
        case .read:
            let cleanedTitle = meaningfulTitle.map {
                Self.cleanPathTarget(
                    $0,
                    stripPrefixes: ["Read ", "Reading ", "View ", "Viewing ", "Open ", "Analyze ", "Analyzed "]
                )
            }
            let target = locName ?? cleanedTitle ?? inputSummary ?? tr("tool.fallback.file")
            return ToolDisplayPresentation(verb: tr("Analyzed"), target: target, lineHint: lineHint)
        case .execute:
            let target = meaningfulTitle ?? inputSummary ?? tr("command")
            return ToolDisplayPresentation(verb: tr("Ran"), target: target, lineHint: nil)
        case .edit:
            let cleanedTitle = meaningfulTitle.map {
                Self.cleanPathTarget(
                    $0,
                    stripPrefixes: ["Edit ", "Edited ", "Editing ", "Write ", "Writing ", "Update ", "Modify "]
                )
            }
            let target = locName ?? cleanedTitle ?? inputSummary ?? tr("tool.fallback.file")
            return ToolDisplayPresentation(verb: tr("Edited"), target: target, lineHint: lineHint)
        case .delete:
            let cleanedTitle = meaningfulTitle.map {
                Self.cleanPathTarget($0, stripPrefixes: ["Delete ", "Deleted ", "Remove ", "Removed "])
            }
            let target = locName ?? cleanedTitle ?? inputSummary ?? tr("tool.fallback.file")
            return ToolDisplayPresentation(verb: tr("Deleted"), target: target, lineHint: nil)
        case .move:
            let cleanedTitle = meaningfulTitle.map {
                Self.cleanPathTarget($0, stripPrefixes: ["Move ", "Moved ", "Rename ", "Renamed "])
            }
            let target = locName ?? cleanedTitle ?? inputSummary ?? tr("tool.fallback.file")
            return ToolDisplayPresentation(verb: tr("Moved"), target: target, lineHint: nil)
        case .search:
            let target = meaningfulTitle ?? inputSummary ?? locName ?? tr("workspace")
            return ToolDisplayPresentation(verb: tr("Searched"), target: target, lineHint: nil)
        case .fetch:
            let target = meaningfulTitle ?? inputSummary ?? tr("resource")
            return ToolDisplayPresentation(verb: tr("Fetched"), target: target, lineHint: nil)
        case .other:
            let fallbackName = name
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .replacingOccurrences(of: "_", with: " ")
            let target = meaningfulTitle ?? inputSummary ?? locName ?? (fallbackName.isEmpty ? tr("tool") : fallbackName)
            return ToolDisplayPresentation(verb: tr("Called"), target: target, lineHint: lineHint)
        }
    }

    private static func meaningfulTitle(title: String) -> String? {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let lower = trimmed.lowercased()

        let genericNames: Set<String> = [
            "tool call",
            "run_command", "run command", "exec_command", "shell_command",
            "execute", "bash", "shell", "pwsh", "exec",
            "read_file", "view_file", "open_file", "cat", "read",
            "edit_file", "write_file", "replace_file_content", "multi_replace_file_content", "apply_patch", "write_to_file", "edit", "write",
            "grep_search", "find_by_name", "search_web", "grep", "glob", "search",
            "read_url_content", "web_fetch", "fetch",
            "update_focus", "update_steps",
        ]

        if genericNames.contains(lower) {
            return nil
        }

        let compact = trimmed
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")

        return compact.isEmpty ? nil : truncate(compact, maxChars: 110)
    }

    private static func cleanPathTarget(_ text: String, stripPrefixes: [String]) -> String {
        var cleaned = text.trimmingCharacters(in: .whitespacesAndNewlines)

        for prefix in stripPrefixes {
            if cleaned.lowercased().hasPrefix(prefix.lowercased()) {
                let remainder = String(cleaned.dropFirst(prefix.count))
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                if !remainder.isEmpty {
                    cleaned = remainder
                    break
                }
            }
        }

        if !cleaned.contains(" "), cleaned.contains("/") || cleaned.contains("\\") {
            return shortDisplayPath(cleaned)
        }

        return cleaned
    }

    private static func extractInputSummary(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }

        if let data = trimmed.data(using: .utf8),
           let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            let keys = [
                "toolSummary", "focus",
                "CommandLine", "command", "cmd",
                "query", "Query", "pattern", "Pattern",
                "url", "Url", "uri", "URI",
                "Path", "path", "AbsolutePath", "file_path", "filePath", "filepath",
                "TargetFile", "target_file", "DirectoryPath", "SearchPath", "filename",
            ]

            let pathKeys: Set<String> = [
                "Path", "path", "AbsolutePath", "file_path", "filePath", "filepath",
                "TargetFile", "target_file", "DirectoryPath", "SearchPath", "filename",
            ]

            for key in keys {
                if let value = obj[key] as? String {
                    let compact = value
                        .components(separatedBy: .whitespacesAndNewlines)
                        .filter { !$0.isEmpty }
                        .joined(separator: " ")

                    if !compact.isEmpty {
                        let display = pathKeys.contains(key) ? shortDisplayPath(compact) : compact
                        return truncate(display, maxChars: 100)
                    }
                }
            }
        }

        guard let firstLine = trimmed
            .components(separatedBy: .newlines)
            .map({ $0.trimmingCharacters(in: .whitespacesAndNewlines) })
            .first(where: { !$0.isEmpty }) else {
            return nil
        }

        let compact = firstLine
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")

        return compact.isEmpty ? nil : truncate(compact, maxChars: 100)
    }

    private static func shortDisplayPath(_ path: String) -> String {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        let components = trimmed
            .replacingOccurrences(of: "\\", with: "/")
            .split(separator: "/")
            .map(String.init)
        return components.last ?? trimmed
    }

    private static func truncate(_ text: String, maxChars: Int) -> String {
        if text.count <= maxChars {
            return text
        }
        return String(text.prefix(max(1, maxChars - 1))) + "…"
    }
}

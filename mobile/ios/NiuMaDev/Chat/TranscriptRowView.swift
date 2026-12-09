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
    let callbacks: TranscriptCallbacks

    var body: some View {
        switch row {
        case .user(let item):
            UserMessageRow(
                item: item,
                hostId: hostId,
                core: core,
                onOpenImage: callbacks.onOpenImage
            )
        case .assistant(let item):
            AssistantMessageRow(
                item: item,
                hostId: hostId,
                core: core,
                monospaced: monospaced,
                onOpenImage: callbacks.onOpenImage
            )
        case .workGroup(let group):
            WorkGroupCard(
                group: group,
                hostId: hostId,
                core: core,
                callbacks: callbacks
            )
        case .singleThought(let thought):
            ThoughtRowCard(thought: thought)
        case .singleToolCall(let tool):
            ToolCallCard(
                tool: tool,
                hostId: hostId,
                core: core,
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
            .padding(.vertical, 4)
        }
    }
}

private struct UserMessageRow: View {
    let item: UserMessagePayload
    let hostId: String
    let core: MobileCore?
    let onOpenImage: (UIImage) -> Void

    var body: some View {
        HStack {
            Spacer(minLength: 44)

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
                                Label(ref.relativePath, systemImage: ref.kind == "directory" ? "folder" : "doc")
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
                        .font(.system(size: 15))
                        .foregroundStyle(Theme.ink)
                        .textSelection(.enabled)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 16))
                }
            }
        }
    }
}

private struct AssistantMessageRow: View {
    let item: AssistantMessagePayload
    let hostId: String
    let core: MobileCore?
    let monospaced: Bool
    let onOpenImage: (UIImage) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !item.text.isEmpty {
                MarkdownContentView(text: item.text, monospaced: monospaced)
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
        .padding(.vertical, 2)
    }
}

private struct WorkGroupCard: View {
    let group: WorkGroupPayload
    let hostId: String
    let core: MobileCore?
    let callbacks: TranscriptCallbacks

    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                withAnimation(.snappy(duration: 0.2)) {
                    expanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    if group.isStreaming {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(Theme.accent)
                    } else {
                        Image(systemName: group.failedCount > 0 ? "exclamationmark.circle.fill" : "checkmark.circle.fill")
                            .font(.caption)
                            .foregroundStyle(group.failedCount > 0 ? Theme.danger : Theme.online)
                    }

                    VStack(alignment: .leading, spacing: 2) {
                        Text(headerTitle)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(1)

                        if let preview = group.activePreview, !preview.isEmpty, !expanded {
                            Text(preview)
                                .font(.caption2)
                                .foregroundStyle(Theme.secondary)
                                .lineLimit(1)
                        }
                    }

                    Spacer()

                    Image(systemName: expanded ? "chevron.up" : "chevron.down")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(Theme.tertiary)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if expanded {
                Divider().overlay(Theme.rule)

                VStack(alignment: .leading, spacing: 8) {
                    ForEach(group.steps) { step in
                        switch step {
                        case .thought(let thought):
                            ThoughtRowCard(thought: thought)
                        case .toolCall(let tool):
                            ToolCallCard(
                                tool: tool,
                                hostId: hostId,
                                core: core,
                                callbacks: callbacks
                            )
                        }
                    }
                }
                .padding(10)
            }
        }
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(Theme.rule, lineWidth: 0.5)
        )
    }

    private var headerTitle: String {
        if group.isStreaming {
            return tr("Working (%d steps)...", group.steps.count)
        }

        if group.failedCount > 0 {
            return tr("%d steps (%d failed)", group.steps.count, group.failedCount)
        }

        return tr("Completed %d steps", group.steps.count)
    }
}

private struct ThoughtRowCard: View {
    let thought: ThoughtPayload
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.snappy(duration: 0.18)) {
                    expanded.toggle()
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "brain")
                        .font(.caption)
                        .foregroundStyle(Theme.secondary)

                    Text(thought.streaming ? tr("Thinking...") : tr("Thought"))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.secondary)

                    Spacer()

                    Image(systemName: expanded ? "chevron.up" : "chevron.down")
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
            }
            .buttonStyle(.plain)

            if expanded || thought.streaming {
                Text(thought.text)
                    .font(.caption)
                    .foregroundStyle(Theme.ink2)
                    .lineLimit(expanded ? nil : 4)
                    .textSelection(.enabled)
            }
        }
        .padding(10)
        .background(Theme.fill.opacity(0.6), in: RoundedRectangle(cornerRadius: 10))
    }
}

private struct ToolCallCard: View {
    let tool: ToolCallPayload
    let hostId: String
    let core: MobileCore?
    let callbacks: TranscriptCallbacks

    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(.snappy(duration: 0.18)) {
                    expanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    toolStatusIcon

                    VStack(alignment: .leading, spacing: 2) {
                        Text(tool.title.isEmpty ? tool.name : tool.title)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(expanded ? nil : 1)

                        if let loc = tool.locations.first {
                            Text(loc.line.map { "\(loc.path):\($0)" } ?? loc.path)
                                .font(Theme.mono(10.5))
                                .foregroundStyle(Theme.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                    }

                    Spacer()

                    if let code = tool.exitCode {
                        Text("exit \(code)")
                            .font(Theme.mono(10))
                            .foregroundStyle(code == 0 ? Theme.online : Theme.danger)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.fill, in: .capsule)
                    }

                    Image(systemName: expanded ? "chevron.up" : "chevron.down")
                        .font(.caption2)
                        .foregroundStyle(Theme.tertiary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if let diffs = tool.diffs, !diffs.isEmpty {
                Button {
                    callbacks.onOpenDiff(
                        DiffSheetInput(
                            title: tool.title.isEmpty ? tool.name : tool.title,
                            diffs: diffs,
                            initialIndex: 0
                        )
                    )
                } label: {
                    Label(
                        tr("View Diff (%d %@)", diffs.count, diffs.count == 1 ? tr("file") : tr("files")),
                        systemImage: "doc.text.magnifyingglass"
                    )
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.accent)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(Theme.accent.opacity(0.12), in: .capsule)
                }
                .buttonStyle(.plain)
            }

            if let htmlRender = tool.htmlRender {
                Button {
                    callbacks.onOpenHtmlRender(htmlRender)
                } label: {
                    HStack(spacing: 8) {
                        Image(systemName: "safari")
                            .foregroundStyle(Theme.accent)

                        VStack(alignment: .leading, spacing: 1) {
                            Text(htmlRender.title.isEmpty ? tr("Interactive Preview") : htmlRender.title)
                                .font(.caption.weight(.semibold))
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
                    .padding(10)
                    .background(Theme.accent.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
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

            if expanded, let output = tool.outputText, !output.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    Text(output.prefix(6000))
                        .font(Theme.mono(11))
                        .foregroundStyle(Theme.codeText)
                        .textSelection(.enabled)
                        .padding(10)
                }
                .background(Theme.codeBackground, in: RoundedRectangle(cornerRadius: 8))
            }
        }
        .padding(10)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .stroke(Theme.rule, lineWidth: 0.5)
        )
    }

    @ViewBuilder
    private var toolStatusIcon: some View {
        switch tool.status {
        case "pending", "in_progress":
            ProgressView()
                .controlSize(.mini)
                .tint(Theme.accent)
        case "completed":
            Image(systemName: "checkmark.circle.fill")
                .font(.caption)
                .foregroundStyle(Theme.online)
        case "failed":
            Image(systemName: "xmark.circle.fill")
                .font(.caption)
                .foregroundStyle(Theme.danger)
        default:
            Image(systemName: "minus.circle")
                .font(.caption)
                .foregroundStyle(Theme.tertiary)
        }
    }
}

private struct TurnDiffRollupCard: View {
    let rollup: TurnDiffRollupPayload
    let onOpenDiff: (DiffSheetInput) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Label(
                    tr("%d files changed", rollup.files.count),
                    systemImage: "doc.on.doc"
                )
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

            ForEach(Array(rollup.files.enumerated()), id: \.element.id) { idx, file in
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
                    }
                    .padding(.vertical, 4)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(Theme.rule, lineWidth: 0.5)
        )
    }
}

private struct QuestionAnswerReceiptRow: View {
    let receipt: QuestionAnswerPayload

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: receipt.requestKind == "url" ? "link" : "checkmark.bubble")
                    .font(.caption)
                    .foregroundStyle(Theme.accent)

                Text(receipt.title ?? (receipt.displayHost ?? tr("Response")))
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.ink)

                Spacer()

                Text(receipt.outcome.capitalized)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(Theme.secondary)
            }

            ForEach(Array(receipt.entries.enumerated()), id: \.offset) { _, entry in
                VStack(alignment: .leading, spacing: 2) {
                    Text(entry.question)
                        .font(.caption2)
                        .foregroundStyle(Theme.secondary)

                    Text(entry.skipped == true ? tr("Skipped") : entry.answer)
                        .font(.caption)
                        .foregroundStyle(Theme.ink)
                }
            }
        }
        .padding(10)
        .background(Theme.fill.opacity(0.6), in: RoundedRectangle(cornerRadius: 10))
    }
}

private struct NoticeRowCard: View {
    let notice: NoticePayload

    var body: some View {
        let color: Color = switch notice.level {
        case "error": Theme.danger
        case "warning": Theme.attention
        default: Theme.secondary
        }

        HStack(alignment: .top, spacing: 8) {
            Image(systemName: notice.level == "error" ? "exclamationmark.triangle.fill" : "info.circle.fill")
                .font(.caption)
                .foregroundStyle(color)

            Text(notice.message)
                .font(.caption)
                .foregroundStyle(Theme.ink)
                .textSelection(.enabled)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
        .background(color.opacity(0.1), in: RoundedRectangle(cornerRadius: 10))
    }
}

private struct TurnStatusRow: View {
    let status: TurnStatusPayload

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: status.status == "completed" ? "checkmark.circle" : "xmark.circle")
                .font(.caption2)
                .foregroundStyle(status.status == "completed" ? Theme.tertiary : Theme.danger)

            Text("\(status.status.capitalized) · \(RelativeTime.duration(ms: status.durationMs))")
                .font(.caption2)
                .foregroundStyle(Theme.tertiary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.vertical, 2)
    }
}

private struct SubagentGroupCard: View {
    let group: SubagentGroupPayload
    let onSelect: (SubagentItemPayload) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(tr("Subagents (%d)", group.items.count), systemImage: "person.2.fill")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.accent)

            ForEach(group.items) { sub in
                Button {
                    onSelect(sub)
                } label: {
                    HStack(spacing: 8) {
                        statusIcon(sub.status)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(sub.label)
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                                .lineLimit(1)

                            if let op = sub.currentOperation {
                                Text(op.summary ?? op.toolName)
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            } else if let msg = sub.lastMessage, !msg.isEmpty {
                                Text(msg)
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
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
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                    .padding(8)
                    .background(Theme.fill.opacity(0.55), in: RoundedRectangle(cornerRadius: 8))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(Theme.rule, lineWidth: 0.5)
        )
    }

    @ViewBuilder
    private func statusIcon(_ status: String) -> some View {
        if status == "running" || status == "pending" {
            ProgressView()
                .controlSize(.mini)
                .tint(Theme.accent)
        } else if status == "completed" || status == "idle" {
            Image(systemName: "checkmark.circle.fill")
                .font(.caption)
                .foregroundStyle(Theme.online)
        } else if status == "failed" {
            Image(systemName: "xmark.circle.fill")
                .font(.caption)
                .foregroundStyle(Theme.danger)
        } else {
            Image(systemName: "stop.circle.fill")
                .font(.caption)
                .foregroundStyle(Theme.tertiary)
        }
    }
}

private struct BackgroundTaskGroupCard: View {
    let group: BackgroundTaskGroupPayload
    let onSelect: (BackgroundTaskItemPayload) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(tr("Background Tasks (%d)", group.items.count), systemImage: "gearshape.2.fill")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.accent)

            ForEach(group.items) { task in
                Button {
                    onSelect(task)
                } label: {
                    HStack(spacing: 8) {
                        if task.status == "running" || task.status == "pending" {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(Theme.accent)
                        } else {
                            Image(systemName: task.status == "completed" ? "checkmark.circle.fill" : "xmark.circle.fill")
                                .font(.caption)
                                .foregroundStyle(task.status == "completed" ? Theme.online : Theme.danger)
                        }

                        VStack(alignment: .leading, spacing: 2) {
                            Text(task.label)
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                                .lineLimit(1)

                            if let detail = task.progress ?? task.summary ?? task.command {
                                Text(detail)
                                    .font(Theme.mono(10.5))
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }
                        }

                        Spacer()

                        if let exitCode = task.exitCode {
                            Text("exit \(exitCode)")
                                .font(Theme.mono(10))
                                .foregroundStyle(exitCode == 0 ? Theme.online : Theme.danger)
                        }

                        Image(systemName: "chevron.right")
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                    .padding(8)
                    .background(Theme.fill.opacity(0.55), in: RoundedRectangle(cornerRadius: 8))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(Theme.rule, lineWidth: 0.5)
        )
    }
}

private struct ArtifactCard: View {
    let artifact: ArtifactItemPayload
    let onInspect: () -> Void
    let onReview: (ArtifactAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Button(action: onInspect) {
                HStack(alignment: .top, spacing: 10) {
                    Image(systemName: artifact.artifactKind == "plan" ? "list.bullet.clipboard.fill" : "doc.richtext.fill")
                        .font(.title3)
                        .foregroundStyle(Theme.accent)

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
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if artifact.status == "awaiting_review" {
                HStack(spacing: 10) {
                    Button {
                        onReview(.approve)
                    } label: {
                        Text(tr("Approve"))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.onAccent)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 7)
                            .background(Theme.accent, in: .capsule)
                    }
                    .buttonStyle(.plain)

                    Button {
                        onReview(.dismiss)
                    } label: {
                        Text(tr("Dismiss"))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.ink)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 7)
                            .background(Theme.fill, in: .capsule)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(12)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .stroke(artifact.status == "awaiting_review" ? Theme.attention : Theme.rule, lineWidth: artifact.status == "awaiting_review" ? 1.2 : 0.5)
        )
    }

    private var statusChip: some View {
        let color: Color = switch artifact.status {
        case "awaiting_review": Theme.attention
        case "approved": Theme.online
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
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.14), in: .capsule)
    }
}

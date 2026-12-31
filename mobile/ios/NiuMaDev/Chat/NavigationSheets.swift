import SwiftUI

import NiuMaDevCore

struct OutlineSheet: View {
    let session: ChatSessionModel
    let onJumpToItem: (String) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var outline: ConversationOutlinePayload?
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            Group {
                if let errorMessage {
                    ContentUnavailableView(
                        tr("Outline Unavailable"),
                        systemImage: "exclamationmark.triangle",
                        description: Text(errorMessage)
                    )
                } else if let outline {
                    if outline.entries.isEmpty {
                        ContentUnavailableView(
                            tr("No Turns Yet"),
                            systemImage: "list.bullet.indent"
                        )
                    } else {
                        List(outline.entries) { entry in
                            Button {
                                onJumpToItem(entry.itemId)
                            } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    HStack {
                                        Text(tr("Turn %d", Int(entry.turn)))
                                            .font(.caption.weight(.semibold))
                                            .foregroundStyle(Theme.accent)
                                        Spacer()
                                        Text(RelativeTime.format(ms: entry.createdAtMs))
                                            .font(.caption2)
                                            .foregroundStyle(Theme.tertiary)
                                    }

                                    Text(entry.userPreview)
                                        .font(.subheadline.weight(.medium))
                                        .foregroundStyle(Theme.ink)
                                        .lineLimit(2)

                                    if let reply = entry.assistantPreview, !reply.isEmpty {
                                        Text(reply)
                                            .font(.caption)
                                            .foregroundStyle(Theme.secondary)
                                            .lineLimit(2)
                                    }
                                }
                                .padding(.vertical, 4)
                            }
                            .buttonStyle(.plain)
                            .listRowBackground(Theme.card)
                        }
                        .listStyle(.insetGrouped)
                        .scrollContentBackground(.hidden)
                    }
                } else {
                    ProgressView()
                }
            }
            .background(Theme.canvas)
            .navigationTitle(tr("Conversation Outline"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .task {
                do {
                    outline = try await session.fetchOutline()
                } catch let err as MobileError {
                    errorMessage = err.friendlyMessage
                } catch {
                    errorMessage = error.localizedDescription
                }
            }
        }
    }
}

struct RewindForkSheet: View {
    let session: ChatSessionModel
    let onRewound: (String?) -> Void
    let onForked: (ChatRoute) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var outline: ConversationOutlinePayload?
    @State private var selectedTurn: UInt32?
    @State private var rewindScope: NiuMaDevCore.RewindScope = .conversationAndFiles
    @State private var isWorking = false
    @State private var errorMessage: String?

    private var capabilities: RewindCapabilitiesPayload {
        session.state.slots.rewindCapabilities ?? RewindCapabilitiesPayload(conversation: false, files: false)
    }

    var body: some View {
        NavigationStack {
            List {
                if let errorMessage {
                    Section {
                        Text(errorMessage)
                            .font(.footnote)
                            .foregroundStyle(Theme.danger)
                    }
                }

                Section {
                    if let entries = outline?.entries, !entries.isEmpty {
                        ForEach(entries) { entry in
                            let selected = selectedTurn == entry.turn

                            Button {
                                selectedTurn = entry.turn
                            } label: {
                                HStack(spacing: 10) {
                                    Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                                        .foregroundStyle(selected ? Theme.accent : Theme.tertiary)

                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(tr("Turn %d", Int(entry.turn)))
                                            .font(.caption.weight(.semibold))
                                            .foregroundStyle(Theme.accent)
                                        Text(entry.userPreview)
                                            .font(.subheadline)
                                            .foregroundStyle(Theme.ink)
                                            .lineLimit(2)
                                    }
                                }
                            }
                            .buttonStyle(.plain)
                        }
                    } else if outline == nil {
                        ProgressView()
                    } else {
                        Text(tr("No completed turns available yet."))
                            .foregroundStyle(Theme.secondary)
                    }
                } header: {
                    SectionLabel(tr("Target Turn"))
                }
                .listRowBackground(Theme.card)

                Section {
                    Button {
                        performFork()
                    } label: {
                        Label(
                            selectedTurn.map { tr("Fork Session at Turn %d", Int($0)) } ?? tr("Fork Entire Session"),
                            systemImage: "tuningfork"
                        )
                    }
                    .disabled(isWorking)
                } header: {
                    SectionLabel(tr("Fork"))
                }
                .listRowBackground(Theme.card)

                if capabilities.any {
                    Section {
                        Picker(tr("Rewind Scope"), selection: $rewindScope) {
                            if capabilities.conversation && capabilities.files {
                                Text(tr("Conversation & Files")).tag(NiuMaDevCore.RewindScope.conversationAndFiles)
                            }
                            if capabilities.conversation {
                                Text(tr("Conversation Only")).tag(NiuMaDevCore.RewindScope.conversationOnly)
                            }
                            if capabilities.files {
                                Text(tr("Files Only")).tag(NiuMaDevCore.RewindScope.filesOnly)
                            }
                        }

                        Button(role: .destructive) {
                            performRewind()
                        } label: {
                            Label(tr("Rewind to Selected Turn"), systemImage: "arrow.uturn.backward")
                        }
                        .disabled(isWorking || selectedTurn == nil)
                    } header: {
                        SectionLabel(tr("Rewind"))
                    }
                    .listRowBackground(Theme.card)
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(tr("Rewind or Fork"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Close")) {
                        dismiss()
                    }
                }
            }
            .task {
                if let defaultScope = session.state.derived.defaultRewindScope?.coreScope {
                    rewindScope = defaultScope
                } else if !capabilities.files && capabilities.conversation {
                    rewindScope = .conversationOnly
                } else if !capabilities.conversation && capabilities.files {
                    rewindScope = .filesOnly
                }

                do {
                    outline = try await session.fetchOutline()
                    selectedTurn = outline?.entries.last?.turn
                } catch let err as MobileError {
                    errorMessage = err.friendlyMessage
                } catch {
                    errorMessage = error.localizedDescription
                }
            }
        }
    }

    private func performFork() {
        isWorking = true
        errorMessage = nil

        Task {
            defer { isWorking = false }

            do {
                let newRoute = try await session.fork(targetTurn: selectedTurn)
                onForked(newRoute)
            } catch let err as MobileError {
                errorMessage = err.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }

    private func performRewind() {
        guard let turn = selectedTurn else { return }
        isWorking = true
        errorMessage = nil

        Task {
            defer { isWorking = false }

            do {
                let restored = try await session.rewind(targetTurn: turn, scope: rewindScope)
                onRewound(restored)
                dismiss()
            } catch let err as MobileError {
                errorMessage = err.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }
}

struct ChatInfoSheet: View {
    let provider: ProviderRecord?
    let fallbackProviderName: String?
    let usage: ContextUsagePayload?
    let metrics: ChatTurnMetricsPayload?

    @Environment(\.dismiss) private var dismiss

    private var resolvedProviderName: String? {
        if let name = provider?.name, !name.isEmpty {
            return name
        }
        if let fallback = fallbackProviderName, !fallback.isEmpty {
            return fallback
        }

        return nil
    }

    var body: some View {
        NavigationStack {
            List {
                if let providerName = resolvedProviderName {
                    Section {
                        HStack(spacing: 10) {
                            ProviderLogoView(provider: provider, size: 18, color: Theme.ink)
                            Text(providerName)
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(Theme.ink)
                            Spacer()
                        }
                        .padding(.vertical, 2)
                    } header: {
                        SectionLabel(tr("Provider"))
                    }
                    .listRowBackground(Theme.card)
                }

                if let usage {
                    Section {
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                Text(tr("Context Window"))
                                    .font(.subheadline.weight(.semibold))
                                Spacer()
                                Text("\(usage.percentInt)%")
                                    .font(Theme.mono(13, weight: .semibold))
                                    .foregroundStyle(usage.percentInt >= 85 ? Theme.attention : Theme.accent)
                            }

                            ProgressView(value: usage.fraction)
                                .tint(usage.percentInt >= 85 ? Theme.attention : Theme.accent)
                            Text("\(formatTokens(usage.usedTokens)) / \(formatTokens(usage.windowTokens)) tokens")
                                .font(Theme.mono(11.5))
                                .foregroundStyle(Theme.secondary)
                        }
                        .padding(.vertical, 4)
                    } header: {
                        SectionLabel(tr("Context"))
                    }
                    .listRowBackground(Theme.card)
                }

                if let metrics {
                    Section {
                        metricRow(tr("Turn"), "#\(metrics.turn)")

                        if let ttft = metrics.ttftMs {
                            metricRow(tr("TTFT"), RelativeTime.duration(ms: ttft))
                        }
                        if let apiTtft = metrics.apiTtftMs {
                            metricRow(tr("API TTFT"), RelativeTime.duration(ms: apiTtft))
                        }
                        if let rate = metrics.cacheHitRate {
                            metricRow(tr("Cache Hit Rate"), String(format: "%.1f%%", rate * 100))
                        }
                        if let input = metrics.totalInputTokens {
                            metricRow(tr("Input Tokens"), formatTokens(input))
                        }
                        if let cached = metrics.cachedReadTokens {
                            metricRow(tr("Cached Read"), formatTokens(cached))
                        }
                        if let output = metrics.outputTokens {
                            metricRow(tr("Output Tokens"), formatTokens(output))
                        }
                        if let gen = metrics.generationMs {
                            metricRow(tr("Generation Time"), RelativeTime.duration(ms: gen))
                        }
                        if let tps = metrics.tokensPerSec {
                            let suffix = metrics.tokensPerSecEstimated ? " (est.)" : ""
                            metricRow(tr("Throughput"), String(format: "%.1f tok/s%@", tps, suffix))
                        }
                    } header: {
                        SectionLabel(tr("Latest Turn Metrics"))
                    }
                    .listRowBackground(Theme.card)
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(tr("Chat Info"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
        }
    }

    private func metricRow(_ title: String, _ value: String) -> some View {
        HStack {
            Text(title)
                .foregroundStyle(Theme.ink)
            Spacer()
            Text(value)
                .font(Theme.mono(13))
                .foregroundStyle(Theme.secondary)
        }
    }

    private func formatTokens(_ count: UInt64) -> String {
        if count >= 1_000_000 {
            return String(format: "%.2fM", Double(count) / 1_000_000)
        }
        if count >= 1_000 {
            return String(format: "%.1fk", Double(count) / 1_000)
        }

        return "\(count)"
    }
}

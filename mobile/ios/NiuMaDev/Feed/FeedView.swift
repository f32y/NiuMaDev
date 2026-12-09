import SwiftUI

import NiuMaDevCore

struct FeedView: View {
    @Bindable var model: AppModel
    let onSelectChat: (ChatRoute) -> Void

    @State private var busyEntryIds: Set<String> = []
    @State private var actionError: String?

    var body: some View {
        Group {
            if model.hosts.isEmpty {
                EmptyPairedStateView(
                    onPair: { model.showingPairing = true }
                )
            } else if model.feedEntries.isEmpty {
                ScrollView {
                    VStack(spacing: 16) {
                        Spacer(minLength: 80)

                        Image(systemName: "tray")
                            .font(.system(size: 44))
                            .foregroundStyle(Theme.tertiary)

                        Text(tr("All Caught Up"))
                            .font(.title3.weight(.semibold))
                            .foregroundStyle(Theme.ink)

                        Text(tr("Active Agent tasks and approvals across your paired computers will appear here."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                            .multilineTextAlignment(.center)
                            .padding(.horizontal, 36)

                        if let firstOnline = model.hosts.first(where: { $0.status.isOnline }) {
                            Button {
                                model.newSessionHostId = firstOnline.hostId
                            } label: {
                                Label(tr("New Session"), systemImage: "plus")
                            }
                            .buttonStyle(PrimaryButtonStyle())
                            .frame(maxWidth: 220)
                            .padding(.top, 8)
                        }
                    }
                    .frame(maxWidth: .infinity)
                }
                .refreshable {
                    model.refreshAll()
                }
                .background(Theme.canvas)
            } else {
                List {
                    if let actionError {
                        Section {
                            HStack(spacing: 8) {
                                Image(systemName: "exclamationmark.triangle.fill")
                                    .foregroundStyle(Theme.danger)

                                Text(actionError)
                                    .font(.footnote)
                                    .foregroundStyle(Theme.danger)

                                Spacer()

                                Button(tr("Dismiss")) {
                                    self.actionError = nil
                                }
                                .font(.footnote.weight(.medium))
                            }
                        }
                    }

                    ForEach(bucketGroups, id: \.key) { group in
                        Section {
                            ForEach(group.entries) { entry in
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
                            SectionLabel(group.title)
                        }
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
        .navigationTitle(tr("Feed"))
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
    }

    private var bucketGroups: [(key: String, title: String, entries: [FeedEntryRecord])] {
        let order: [(String, String)] = [
            ("needs_you", tr("Needs You")),
            ("working", tr("Working")),
            ("unread", tr("Unread")),
            ("earlier", tr("Earlier")),
        ]

        return order.compactMap { key, title in
            let items = model.feedEntries.filter { $0.bucket == key }

            return items.isEmpty ? nil : (key, title, items)
        }
    }

    private func respondPermission(entry: FeedEntryRecord, requestId: String, optionId: String?) {
        busyEntryIds.insert(entry.id)

        actionError = nil

        Task {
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

            busyEntryIds.remove(entry.id)
        }
    }

    private func reviewArtifact(entry: FeedEntryRecord, artifactId: String, action: ArtifactAction) {
        busyEntryIds.insert(entry.id)

        actionError = nil

        Task {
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

            busyEntryIds.remove(entry.id)
        }
    }
}

private struct FeedEntryRow: View {
    let entry: FeedEntryRecord
    let isBusy: Bool
    let onTap: () -> Void
    let onPermissionRespond: (String, String?) -> Void
    let onArtifactReview: (String, ArtifactAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button(action: onTap) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(alignment: .center, spacing: 6) {
                        if entry.chat.needsAttention {
                            Circle()
                                .fill(Theme.attention)
                                .frame(width: 8, height: 8)
                        } else if entry.chat.isWorking {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(Theme.accent)
                        } else if entry.chat.hasUnread {
                            Circle()
                                .fill(Theme.accent)
                                .frame(width: 8, height: 8)
                        }

                        Text(entry.chat.displayTitle)
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(1)

                        Spacer()

                        Text(RelativeTime.format(ms: entry.chat.updatedAtMs))
                            .font(.caption)
                            .foregroundStyle(Theme.tertiary)
                    }

                    HStack(spacing: 6) {
                        Text(entry.hostName)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.secondary)

                        Text("·")
                            .foregroundStyle(Theme.tertiary)

                        Text(entry.workspaceName)
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                            .lineLimit(1)

                        Text("·")
                            .foregroundStyle(Theme.tertiary)

                        Text(entry.providerName)
                            .font(.caption)
                            .foregroundStyle(Theme.accent)

                        Spacer()

                        if entry.chat.activeSubagentCount > 0 {
                            Label("\(entry.chat.activeSubagentCount)", systemImage: "person.2")
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                        }

                        if entry.chat.activeBgTaskCount > 0 {
                            Label("\(entry.chat.activeBgTaskCount)", systemImage: "terminal")
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.secondary)
                        }
                    }

                    if let preview = entry.chat.latestPreview, !preview.isEmpty {
                        Text(preview)
                            .font(.subheadline)
                            .foregroundStyle(Theme.ink2)
                            .lineLimit(2)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            inlineBlockerView
        }
    }

    @ViewBuilder
    private var inlineBlockerView: some View {
        switch entry.blocker {
        case .none:
            EmptyView()
        case .permission(let requestId, let toolName, let title, let optionsJson):
            let options = decodePermissionOptions(optionsJson)
            let allowOnce = options.first { $0.kind == "allow_once" } ?? options.first
            let rejectOnce = options.first { $0.kind == "reject_once" }

            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image(systemName: "hand.raised.fill")
                        .font(.caption)
                        .foregroundStyle(Theme.attention)

                    Text("\(toolName): \(title)")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(2)
                }

                HStack(spacing: 8) {
                    if let allowOnce {
                        Button {
                            onPermissionRespond(requestId, allowOnce.optionId)
                        } label: {
                            Text(allowOnce.name)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 12)
                                .padding(.vertical, 6)
                                .foregroundStyle(Theme.onAccent)
                                .background(Theme.accent, in: .capsule)
                        }
                        .buttonStyle(.plain)
                        .disabled(isBusy)
                    }

                    Button {
                        onPermissionRespond(requestId, rejectOnce?.optionId)
                    } label: {
                        Text(rejectOnce?.name ?? tr("Deny"))
                            .font(.caption.weight(.semibold))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 6)
                            .foregroundStyle(Theme.ink)
                            .background(Theme.fill, in: .capsule)
                    }
                    .buttonStyle(.plain)
                    .disabled(isBusy)

                    if isBusy {
                        ProgressView()
                            .controlSize(.mini)
                    }
                }
            }
            .padding(10)
            .background(Theme.attention.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
        case .question(_, let title):
            Button(action: onTap) {
                HStack(spacing: 6) {
                    Image(systemName: "questionmark.circle.fill")
                        .foregroundStyle(Theme.attention)

                    Text(title)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(2)

                    Spacer()

                    Text(tr("Answer"))
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.accent)
                }
                .padding(10)
                .background(Theme.attention.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
            }
            .buttonStyle(.plain)
        case .urlElicitation(_, let displayHost, let message):
            Button(action: onTap) {
                HStack(spacing: 6) {
                    Image(systemName: "link.circle.fill")
                        .foregroundStyle(Theme.attention)

                    Text("\(displayHost): \(message)")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(2)

                    Spacer()

                    Text(tr("Review"))
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.accent)
                }
                .padding(10)
                .background(Theme.attention.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
            }
            .buttonStyle(.plain)
        case .artifactReview(let artifactId, let title):
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image(systemName: "doc.text.fill")
                        .font(.caption)
                        .foregroundStyle(Theme.attention)

                    Text(tr("Review plan: %@", title))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(2)
                }

                HStack(spacing: 8) {
                    Button {
                        onArtifactReview(artifactId, .approve)
                    } label: {
                        Text(tr("Approve"))
                            .font(.caption.weight(.semibold))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 6)
                            .foregroundStyle(Theme.onAccent)
                            .background(Theme.accent, in: .capsule)
                    }
                    .buttonStyle(.plain)
                    .disabled(isBusy)

                    Button {
                        onArtifactReview(artifactId, .dismiss)
                    } label: {
                        Text(tr("Dismiss"))
                            .font(.caption.weight(.semibold))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 6)
                            .foregroundStyle(Theme.ink)
                            .background(Theme.fill, in: .capsule)
                    }
                    .buttonStyle(.plain)
                    .disabled(isBusy)

                    if isBusy {
                        ProgressView()
                            .controlSize(.mini)
                    }
                }
            }
            .padding(10)
            .background(Theme.attention.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
        }
    }

    private func decodePermissionOptions(_ raw: String) -> [InlinePermissionOption] {
        guard let data = raw.data(using: .utf8) else { return [] }

        return (try? JSONDecoder().decode([InlinePermissionOption].self, from: data)) ?? []
    }
}

private struct InlinePermissionOption: Decodable {
    let optionId: String
    let name: String
    let kind: String
}

struct EmptyPairedStateView: View {
    let onPair: () -> Void

    var body: some View {
        VStack(spacing: 18) {
            Spacer()

            Image(systemName: "laptopcomputer.and.iphone")
                .font(.system(size: 56))
                .foregroundStyle(Theme.accent)

            Text(tr("Pair with NiuMaDev"))
                .font(.title2.weight(.semibold))
                .foregroundStyle(Theme.ink)

            Text(tr("Open Settings → Remote on your computer and scan the pairing QR code to connect over LAN or Relay."))
                .font(.subheadline)
                .foregroundStyle(Theme.secondary)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 36)

            Button(action: onPair) {
                Label(tr("Pair a Computer"), systemImage: "qrcode.viewfinder")
            }
            .buttonStyle(PrimaryButtonStyle())
            .frame(maxWidth: 260)
            .padding(.top, 6)

            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Theme.canvas)
    }
}

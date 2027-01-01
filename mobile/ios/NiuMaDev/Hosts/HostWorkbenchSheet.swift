import SwiftUI

import NiuMaDevCore

/// Remote workbench administration sheet for an online computer: global FTS chat search,
/// diagnostics, workspaces, providers, redacted MCP servers, and paired-device permissions.
struct HostWorkbenchSheet: View {
    @Bindable var model: AppModel
    let target: HostWorkbenchTarget
    let onOpenChat: (ChatRoute) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var searchQuery: String = ""
    @State private var searchHits: [RemoteChatSearchHitItem] = []
    @State private var searching = false
    @State private var diagnostics: RemoteWorkbenchDiagnosticsResponse?
    @State private var mcpServers: [RemoteMcpServerItem] = []
    @State private var remotePeers: [RemotePairedPeerItem] = []
    @State private var loading = false
    @State private var busy = false
    @State private var errorMessage: String?

    @State private var showingAddWorkspace = false
    @State private var newWorkspaceName: String = ""
    @State private var newWorkspacePath: String = ""

    private var workspaces: [WorkspaceRecord] {
        model.workspacesByHost[target.hostId] ?? []
    }

    private var providers: [ProviderRecord] {
        model.providersByHost[target.hostId] ?? []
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
                    .listRowBackground(Theme.card)
                }

                Section {
                    HStack(spacing: 8) {
                        TextField(tr("Search chats on this computer..."), text: $searchQuery)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .onSubmit {
                                runSearch()
                            }

                        Button(tr("Search")) {
                            runSearch()
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(searching || searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }

                    if searching {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        ForEach(searchHits) { hit in
                            Button {
                                dismiss()
                                onOpenChat(ChatRoute(hostId: target.hostId, chatId: hit.chatId))
                            } label: {
                                VStack(alignment: .leading, spacing: 3) {
                                    HStack {
                                        Text(hit.title)
                                            .font(.subheadline.weight(.semibold))
                                            .foregroundStyle(Theme.ink)
                                            .lineLimit(1)
                                        Spacer()
                                        Text(hit.workspaceName)
                                            .font(.caption2)
                                            .foregroundStyle(Theme.secondary)
                                    }

                                    if let snippet = hit.snippet, !snippet.isEmpty {
                                        Text(snippet)
                                            .font(.caption)
                                            .foregroundStyle(Theme.secondary)
                                            .lineLimit(2)
                                    }
                                }
                            }
                        }
                    }
                } header: {
                    SectionLabel(tr("Global Search"))
                }
                .listRowBackground(Theme.card)

                if let diag = diagnostics {
                    Section {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("\(diag.hostName) • v\(diag.appVersion)")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.ink)

                            Text(
                                tr(
                                    "Workspaces: %d • Chats: %d/%d • MCP: %d • Bots: %d",
                                    Int(diag.workspaceCount),
                                    Int(diag.activeChatCount),
                                    Int(diag.totalChatCount),
                                    Int(diag.mcpServerCount),
                                    Int(diag.botCount)
                                )
                            )
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)

                            Text(
                                tr(
                                    "Paired devices: %d • Connected now: %d",
                                    Int(diag.pairedDeviceCount),
                                    Int(diag.connectedDeviceCount)
                                )
                            )
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                        }
                    } header: {
                        SectionLabel(tr("Diagnostics"))
                    }
                    .listRowBackground(Theme.card)
                }

                Section {
                    ForEach(workspaces) { ws in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(ws.name)
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Theme.ink)
                                Text(ws.rootPath)
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }

                            Spacer()
                        }
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                runAdminAction {
                                    try await model.workspaceRemove(hostId: target.hostId, workspaceId: ws.id)
                                }
                            } label: {
                                Label(tr("Remove"), systemImage: "trash")
                            }
                        }
                    }

                    Button {
                        newWorkspaceName = ""
                        newWorkspacePath = ""
                        showingAddWorkspace = true
                    } label: {
                        Label(tr("Add Workspace"), systemImage: "folder.badge.plus")
                            .font(.subheadline.weight(.medium))
                    }
                    .disabled(busy)
                } header: {
                    SectionLabel(tr("Workspaces"))
                }
                .listRowBackground(Theme.card)

                Section {
                    ForEach(providers) { provider in
                        HStack(spacing: 8) {
                            Text(provider.name)
                                .font(.subheadline)
                                .foregroundStyle(Theme.ink)
                            Spacer()

                            Button(tr("Probe")) {
                                runAdminAction {
                                    try await model.providerProbe(hostId: target.hostId, providerId: provider.id)
                                }
                            }
                            .font(.caption)
                            .buttonStyle(.bordered)
                            .disabled(busy)

                            Button(provider.enabled ? tr("Disable") : tr("Enable")) {
                                runAdminAction {
                                    try await model.providerSetEnabled(
                                        hostId: target.hostId,
                                        providerId: provider.id,
                                        enabled: !provider.enabled
                                    )
                                }
                            }
                            .font(.caption)
                            .buttonStyle(.bordered)
                            .disabled(busy)
                        }
                    }
                } header: {
                    SectionLabel(tr("Providers"))
                }
                .listRowBackground(Theme.card)

                Section {
                    if mcpServers.isEmpty {
                        Text(tr("No MCP servers configured."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                    } else {
                        ForEach(mcpServers) { server in
                            VStack(alignment: .leading, spacing: 2) {
                                HStack {
                                    Text(server.name)
                                        .font(.subheadline.weight(.medium))
                                        .foregroundStyle(Theme.ink)
                                    Spacer()
                                    Text(server.enabled ? tr("Enabled") : tr("Disabled"))
                                        .font(.caption2)
                                        .foregroundStyle(server.enabled ? Theme.accent : Theme.secondary)
                                }

                                Text(server.command ?? server.url ?? server.transport)
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(Theme.secondary)
                                    .lineLimit(1)
                            }
                            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                                Button(role: .destructive) {
                                    runAdminAction {
                                        try await model.mcpServerDelete(hostId: target.hostId, serverId: server.id)
                                    }
                                } label: {
                                    Label(tr("Delete"), systemImage: "trash")
                                }
                            }
                        }
                    }
                } header: {
                    SectionLabel(tr("MCP Servers"))
                }
                .listRowBackground(Theme.card)

                Section {
                    ForEach(remotePeers) { peer in
                        HStack(spacing: 8) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(peer.deviceName)
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Theme.ink)
                                Text(peer.isReadOnly ? tr("Read-Only") : tr("Full Control"))
                                    .font(.caption2)
                                    .foregroundStyle(peer.isReadOnly ? Theme.attention : Theme.accent)
                            }

                            Spacer()

                            Button(peer.isReadOnly ? tr("Full") : tr("Read-Only")) {
                                runAdminAction {
                                    try await model.remotePeerSetReadOnly(
                                        hostId: target.hostId,
                                        deviceId: peer.deviceId,
                                        readOnly: !peer.isReadOnly
                                    )
                                }
                            }
                            .font(.caption)
                            .buttonStyle(.bordered)
                            .disabled(busy)
                        }
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                runAdminAction {
                                    try await model.remotePeerRevoke(hostId: target.hostId, deviceId: peer.deviceId)
                                }
                            } label: {
                                Label(tr("Revoke"), systemImage: "xmark.shield")
                            }
                        }
                    }
                } header: {
                    SectionLabel(tr("Paired Devices"))
                }
                .listRowBackground(Theme.card)
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(target.hostName)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }

                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        loadAll()
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .disabled(loading)
                }
            }
            .alert(tr("Add Remote Workspace"), isPresented: $showingAddWorkspace) {
                TextField(tr("Name"), text: $newWorkspaceName)
                TextField(tr("Remote folder path"), text: $newWorkspacePath)
                Button(tr("Cancel"), role: .cancel) {}

                Button(tr("Add")) {
                    let name = newWorkspaceName.trimmingCharacters(in: .whitespacesAndNewlines)
                    let path = newWorkspacePath.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !name.isEmpty, !path.isEmpty else { return }
                    runAdminAction {
                        try await model.workspaceAdd(hostId: target.hostId, name: name, rootPath: path)
                    }
                }
            }
            .task {
                loadAll()
            }
        }
    }

    private func loadAll() {
        loading = true
        errorMessage = nil

        Task {
            defer { loading = false }

            do {
                async let diagReq = model.workbenchDiagnostics(hostId: target.hostId)
                async let mcpReq = model.mcpServerList(hostId: target.hostId)
                async let peersReq = model.remotePeersList(hostId: target.hostId)
                let (diag, mcps, peers) = try await (diagReq, mcpReq, peersReq)
                diagnostics = diag
                mcpServers = mcps
                remotePeers = peers
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }

    private func runSearch() {
        let trimmed = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        searching = true
        errorMessage = nil

        Task {
            defer { searching = false }

            do {
                let res = try await model.chatsSearch(hostId: target.hostId, query: trimmed)
                searchHits = res.hits
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }

    private func runAdminAction(_ work: @escaping () async throws -> Void) {
        busy = true
        errorMessage = nil

        Task {
            defer { busy = false }

            do {
                try await work()
                loadAll()
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }
}

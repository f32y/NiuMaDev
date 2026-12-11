import SwiftUI

import NiuMaDevCore

struct NewSessionSheet: View {
    @Bindable var model: AppModel
    let hostId: String
    let onCreated: (ChatRoute) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var selectedWorkspaceId: String = ""
    @State private var selectedProviderId: String = ""
    @State private var customTitle: String = ""
    @State private var isCreating = false
    @State private var errorMessage: String?

    private var workspaces: [WorkspaceRecord] {
        model.workspacesByHost[hostId] ?? []
    }

    private var providers: [ProviderRecord] {
        (model.providersByHost[hostId] ?? []).filter { $0.enabled }
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    if providers.isEmpty {
                        Text(tr("No enabled providers on this computer."))
                            .foregroundStyle(Theme.secondary)
                    } else {
                        GlassContainer(spacing: 8) {
                            LazyVGrid(columns: [GridItem(.adaptive(minimum: 110), spacing: 8)], spacing: 8) {
                                ForEach(providers) { provider in
                                    let selected = provider.id == selectedProviderId

                                    Button {
                                        selectedProviderId = provider.id
                                    } label: {
                                        Text(provider.name)
                                            .font(.subheadline.weight(.medium))
                                            .lineLimit(1)
                                            .frame(maxWidth: .infinity)
                                            .padding(.horizontal, 12)
                                            .padding(.vertical, 10)
                                            .foregroundStyle(selected ? Theme.onAccent : Theme.ink)
                                            .glassRounded(
                                                12,
                                                tint: selected ? Theme.accent : nil,
                                                interactive: true
                                            )
                                    }
                                    .buttonStyle(.plain)
                                }
                            }
                        }
                        .padding(.vertical, 4)
                    }
                } header: {
                    SectionLabel(tr("Agent Provider"))
                }
                .listRowBackground(Theme.card)

                Section {
                    if workspaces.isEmpty {
                        Text(tr("No workspaces found on this computer."))
                            .foregroundStyle(Theme.secondary)
                    } else {
                        ForEach(workspaces) { workspace in
                            let selected = workspace.id == selectedWorkspaceId

                            Button {
                                selectedWorkspaceId = workspace.id

                                if let def = workspace.defaultProviderId,
                                   providers.contains(where: { $0.id == def }) {
                                    selectedProviderId = def
                                }
                            } label: {
                                HStack(spacing: 10) {
                                    Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                                        .foregroundStyle(selected ? Theme.accent : Theme.tertiary)

                                    VStack(alignment: .leading, spacing: 2) {
                                        HStack(spacing: 6) {
                                            Text(workspace.name)
                                                .font(.subheadline.weight(.semibold))
                                                .foregroundStyle(Theme.ink)

                                            if workspace.temporary {
                                                Text(tr("Temporary"))
                                                    .font(.caption2.weight(.medium))
                                                    .foregroundStyle(Theme.attention)
                                                    .padding(.horizontal, 6)
                                                    .padding(.vertical, 2)
                                                    .background(Theme.attention.opacity(0.14), in: .capsule)
                                            }
                                        }

                                        Text(workspace.rootPath)
                                            .font(.caption)
                                            .foregroundStyle(Theme.secondary)
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                    }

                                    Spacer()

                                    if let branch = workspace.gitBranch, !branch.isEmpty {
                                        Text(branch)
                                            .font(.caption2)
                                            .foregroundStyle(Theme.secondary)
                                    }
                                }
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                } header: {
                    SectionLabel(tr("Workspace"))
                }
                .listRowBackground(Theme.card)

                Section {
                    TextField(tr("Optional session title"), text: $customTitle)
                } header: {
                    SectionLabel(tr("Title"))
                }
                .listRowBackground(Theme.card)

                if let errorMessage {
                    Section {
                        Text(errorMessage)
                            .font(.footnote)
                            .foregroundStyle(Theme.danger)
                    }
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(tr("New Session"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Cancel")) {
                        dismiss()
                    }
                }

                ToolbarItem(placement: .confirmationAction) {
                    Button {
                        createSession()
                    } label: {
                        if isCreating {
                            ProgressView()
                        } else {
                            Text(tr("Create"))
                                .fontWeight(.semibold)
                        }
                    }
                    .disabled(isCreating || selectedWorkspaceId.isEmpty || selectedProviderId.isEmpty)
                }
            }
            .onAppear {
                if selectedWorkspaceId.isEmpty, let first = workspaces.first {
                    selectedWorkspaceId = first.id

                    if let def = first.defaultProviderId,
                       providers.contains(where: { $0.id == def }) {
                        selectedProviderId = def
                    }
                }

                if selectedProviderId.isEmpty, let firstProvider = providers.first {
                    selectedProviderId = firstProvider.id
                }
            }
        }
    }

    private func createSession() {
        isCreating = true
        errorMessage = nil

        let title = customTitle.trimmingCharacters(in: .whitespacesAndNewlines)

        Task {
            do {
                let created = try await model.createChat(
                    hostId: hostId,
                    workspaceId: selectedWorkspaceId,
                    providerId: selectedProviderId,
                    title: title.isEmpty ? nil : title
                )

                onCreated(ChatRoute(hostId: hostId, chatId: created.chatId))
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }

            isCreating = false
        }
    }
}

import SwiftUI
import UIKit

import NiuMaDevCore

/// Interactive remote Workspace Files and Git inspector sheet for an online paired computer.
struct WorkspaceToolsSheet: View {
    @Bindable var model: AppModel
    let target: WorkspaceToolsTarget

    @Environment(\.dismiss) private var dismiss

    enum ToolTab: String, CaseIterable {
        case files
        case git
    }

    @State private var selectedTab: ToolTab = .files

    // Files state
    @State private var currentPath: String = ""
    @State private var entries: [RemoteFsEntryItem] = []
    @State private var filesLoading = false
    @State private var filesError: String?
    @State private var openFile: RemoteFsReadTextResponse?
    @State private var fileDraft: String = ""
    @State private var fileDirty = false
    @State private var fileSaving = false
    @State private var showingNewFolderAlert = false
    @State private var newFolderName: String = ""

    // Git state
    @State private var gitStatus: RemoteGitStatusResponse?
    @State private var gitBranches: [RemoteGitBranchItem] = []
    @State private var gitLoading = false
    @State private var gitBusy = false
    @State private var gitError: String?
    @State private var commitMessage: String = ""
    @State private var activeDiffTitle: String?
    @State private var activeDiffText: String = ""
    @State private var activeDiffPath: String?
    @State private var activeDiffStaged = false
    @State private var activeDiffNextOffset: UInt64?
    @State private var loadingMoreChunk = false

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("", selection: $selectedTab) {
                    Text(tr("Files")).tag(ToolTab.files)
                    Text(tr("Git")).tag(ToolTab.git)
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, 16)
                .padding(.vertical, 10)

                if selectedTab == .files {
                    filesContent
                } else {
                    gitContent
                }
            }
            .background(Theme.canvas)
            .navigationTitle(target.workspace.name)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }

                ToolbarItem(placement: .topBarTrailing) {
                    if selectedTab == .files {
                        HStack(spacing: 12) {
                            Button {
                                newFolderName = ""
                                showingNewFolderAlert = true
                            } label: {
                                Image(systemName: "folder.badge.plus")
                            }

                            Button {
                                loadDirectory(currentPath)
                            } label: {
                                Image(systemName: "arrow.clockwise")
                            }
                        }
                    } else {
                        Button {
                            loadGit()
                        } label: {
                            Image(systemName: "arrow.clockwise")
                        }
                    }
                }
            }
            .alert(tr("New Folder"), isPresented: $showingNewFolderAlert) {
                TextField(tr("Folder Name"), text: $newFolderName)
                Button(tr("Cancel"), role: .cancel) {}
                Button(tr("Create")) {
                    createFolder()
                }
            }
            .sheet(
                isPresented: Binding(
                    get: { openFile != nil },
                    set: { if !$0 { openFile = nil } }
                )
            ) {
                fileEditorSheet
            }
            .sheet(
                isPresented: Binding(
                    get: { activeDiffTitle != nil },
                    set: { if !$0 { activeDiffTitle = nil } }
                )
            ) {
                diffViewerSheet
            }
            .task {
                loadDirectory("")
            }
            .onChange(of: selectedTab) { _, nextTab in
                if nextTab == .git && gitStatus == nil && !gitLoading {
                    loadGit()
                }
            }
        }
    }

    @ViewBuilder
    private var filesContent: some View {
        List {
            if let filesError {
                Section {
                    Text(filesError)
                        .font(.footnote)
                        .foregroundStyle(Theme.danger)
                }
                .listRowBackground(Theme.card)
            }

            Section {
                if !currentPath.isEmpty {
                    Button {
                        loadDirectory(parentPath(of: currentPath))
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: "arrow.turn.left.up")
                                .foregroundStyle(Theme.accent)
                            Text("..")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                        }
                    }
                }

                if filesLoading && entries.isEmpty {
                    HStack(spacing: 10) {
                        ProgressView()
                            .controlSize(.small)
                        Text(tr("Loading directory..."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                    }
                } else if entries.isEmpty {
                    Text(tr("This directory is empty."))
                        .font(.subheadline)
                        .foregroundStyle(Theme.secondary)
                } else {
                    ForEach(entries) { entry in
                        Button {
                            if entry.isDirectory {
                                loadDirectory(entry.relativePath)
                            } else {
                                openTextFile(entry.relativePath)
                            }
                        } label: {
                            HStack(spacing: 10) {
                                Image(systemName: entry.isDirectory ? "folder.fill" : "doc.text")
                                    .foregroundStyle(entry.isDirectory ? Theme.directory : Theme.secondary)
                                    .frame(width: 20)

                                Text(entry.name)
                                    .font(.subheadline)
                                    .foregroundStyle(Theme.ink)
                                    .lineLimit(1)

                                Spacer()

                                if !entry.isDirectory {
                                    Text(formatByteCount(entry.byteLength))
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(Theme.tertiary)
                                } else {
                                    Image(systemName: "chevron.right")
                                        .font(.caption2)
                                        .foregroundStyle(Theme.tertiary)
                                }
                            }
                        }
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                deleteEntry(entry.relativePath)
                            } label: {
                                Label(tr("Trash"), systemImage: "trash")
                            }
                        }
                    }
                }
            } header: {
                SectionLabel(currentPath.isEmpty ? "/" : "/\(currentPath)")
            }
            .listRowBackground(Theme.card)
        }
        .listStyle(.insetGrouped)
        .scrollContentBackground(.hidden)
    }

    @ViewBuilder
    private var gitContent: some View {
        List {
            if let gitError {
                Section {
                    Text(gitError)
                        .font(.footnote)
                        .foregroundStyle(Theme.danger)
                }
                .listRowBackground(Theme.card)
            }

            if gitLoading && gitStatus == nil {
                Section {
                    HStack(spacing: 10) {
                        ProgressView()
                            .controlSize(.small)
                        Text(tr("Loading Git status..."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                    }
                }
                .listRowBackground(Theme.card)
            } else if let status = gitStatus {
                if !status.isRepo {
                    Section {
                        Text(tr("This workspace is not a Git repository."))
                            .font(.subheadline)
                            .foregroundStyle(Theme.secondary)
                    }
                    .listRowBackground(Theme.card)
                } else {
                    Section {
                        HStack(spacing: 8) {
                            Image(systemName: "arrow.triangle.branch")
                                .foregroundStyle(Theme.accent)
                            Text(status.branch ?? (status.detached ? "HEAD" : "-"))
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.ink)

                            if status.ahead > 0 {
                                Text("↑\(status.ahead)")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(Theme.accent)
                            }

                            if status.behind > 0 {
                                Text("↓\(status.behind)")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(Theme.attention)
                            }

                            Spacer()

                            if !gitBranches.isEmpty {
                                Menu(tr("Switch")) {
                                    ForEach(gitBranches) { branch in
                                        Button {
                                            runGitAction("checkout", branch: branch.name)
                                        } label: {
                                            if branch.current {
                                                Label(branch.name, systemImage: "checkmark")
                                            } else {
                                                Text(branch.name)
                                            }
                                        }
                                        .disabled(branch.current || gitBusy)
                                    }
                                }
                                .font(.caption.weight(.semibold))
                            }
                        }

                        HStack(spacing: 10) {
                            Button(tr("Pull")) {
                                runGitAction("pull")
                            }
                            .buttonStyle(.bordered)
                            .disabled(gitBusy)

                            Button(tr("Push")) {
                                runGitAction("push")
                            }
                            .buttonStyle(.bordered)
                            .disabled(gitBusy)

                            if gitBusy {
                                Spacer()
                                ProgressView()
                                    .controlSize(.small)
                            }
                        }
                    } header: {
                        SectionLabel(tr("Repository"))
                    }
                    .listRowBackground(Theme.card)

                    Section {
                        HStack(spacing: 8) {
                            TextField(tr("Commit message"), text: $commitMessage)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()

                            Button(tr("Commit")) {
                                let trimmed = commitMessage.trimmingCharacters(in: .whitespacesAndNewlines)
                                guard !trimmed.isEmpty else { return }
                                runGitAction("commit", message: trimmed) {
                                    commitMessage = ""
                                }
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(gitBusy || commitMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        }
                    } header: {
                        SectionLabel(tr("Commit"))
                    }
                    .listRowBackground(Theme.card)

                    Section {
                        if status.files.isEmpty {
                            Text(tr("Working tree clean."))
                                .font(.subheadline)
                                .foregroundStyle(Theme.secondary)
                        } else {
                            ForEach(status.files) { file in
                                HStack(spacing: 10) {
                                    Button {
                                        loadDiff(for: file)
                                    } label: {
                                        VStack(alignment: .leading, spacing: 2) {
                                            Text(file.path)
                                                .font(.system(size: 13, weight: .medium, design: .monospaced))
                                                .foregroundStyle(Theme.ink)
                                                .lineLimit(1)
                                            Text(file.untracked ? "??" : "\(file.indexStatus)\(file.worktreeStatus)")
                                                .font(.caption2.monospaced())
                                                .foregroundStyle(Theme.secondary)
                                        }
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                    }
                                    .buttonStyle(.plain)

                                    if file.unstaged {
                                        Button(tr("Stage")) {
                                            runGitAction("stage", paths: [file.path])
                                        }
                                        .font(.caption.weight(.semibold))
                                        .buttonStyle(.bordered)
                                        .disabled(gitBusy)
                                    }

                                    if file.staged {
                                        Button(tr("Unstage")) {
                                            runGitAction("unstage", paths: [file.path])
                                        }
                                        .font(.caption.weight(.semibold))
                                        .buttonStyle(.bordered)
                                        .disabled(gitBusy)
                                    }
                                }
                            }
                        }
                    } header: {
                        SectionLabel(tr("Changed Files"))
                    }
                    .listRowBackground(Theme.card)
                }
            }
        }
        .listStyle(.insetGrouped)
        .scrollContentBackground(.hidden)
    }

    @ViewBuilder
    private var fileEditorSheet: some View {
        NavigationStack {
            VStack(spacing: 0) {
                if let openFile, openFile.truncated {
                    HStack(spacing: 8) {
                        Text(tr("Large file preview is truncated (read-only)."))
                            .font(.caption)
                            .foregroundStyle(Theme.attention)
                        Spacer()

                        if let nextOffset = openFile.nextOffsetBytes {
                            Button {
                                loadNextFileChunk(file: openFile, offsetBytes: nextOffset)
                            } label: {
                                if loadingMoreChunk {
                                    ProgressView()
                                        .controlSize(.mini)
                                } else {
                                    Text(tr("Load More"))
                                        .font(.caption.weight(.semibold))
                                }
                            }
                            .disabled(loadingMoreChunk)
                        }
                    }
                    .padding(8)
                    .frame(maxWidth: .infinity)
                    .background(Theme.attention.opacity(0.12))
                }

                TextEditor(text: $fileDraft)
                    .font(.system(size: 13, design: .monospaced))
                    .disabled(openFile?.truncated ?? true)
                    .onChange(of: fileDraft) { _, newValue in
                        fileDirty = (newValue != (openFile?.text ?? ""))
                    }
            }
            .navigationTitle(openFile?.relativePath ?? "")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(tr("Close")) {
                        openFile = nil
                    }
                }

                ToolbarItem(placement: .topBarTrailing) {
                    HStack(spacing: 12) {
                        Button {
                            UIPasteboard.general.string = fileDraft
                        } label: {
                            Image(systemName: "doc.on.doc")
                        }

                        if let file = openFile, !file.truncated {
                            Button(tr("Save")) {
                                saveOpenFile(file)
                            }
                            .disabled(!fileDirty || fileSaving)
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var diffViewerSheet: some View {
        NavigationStack {
            VStack(spacing: 0) {
                ScrollView([.vertical, .horizontal]) {
                    Text(activeDiffText.isEmpty ? tr("No diff output.") : activeDiffText)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(Theme.ink)
                        .textSelection(.enabled)
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }

                if let nextOffset = activeDiffNextOffset {
                    Divider().overlay(Theme.rule)

                    HStack {
                        Text(tr("Diff truncated."))
                            .font(.caption)
                            .foregroundStyle(Theme.secondary)
                        Spacer()

                        Button {
                            loadNextDiffChunk(offsetBytes: nextOffset)
                        } label: {
                            if loadingMoreChunk {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Text(tr("Load More"))
                                    .font(.caption.weight(.semibold))
                            }
                        }
                        .disabled(loadingMoreChunk)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 8)
                    .background(Theme.sheet)
                }
            }
            .background(Theme.canvas)
            .navigationTitle(activeDiffTitle ?? tr("Diff"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(tr("Close")) {
                        activeDiffTitle = nil
                    }
                }
            }
        }
    }

    private func loadDirectory(_ path: String) {
        filesLoading = true
        filesError = nil

        Task {
            defer { filesLoading = false }

            do {
                let res = try await model.fsListDir(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: path
                )
                currentPath = res.relativePath
                entries = res.entries
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func openTextFile(_ relativePath: String) {
        filesLoading = true
        filesError = nil

        Task {
            defer { filesLoading = false }

            do {
                let res = try await model.fsReadText(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: relativePath
                )
                openFile = res
                fileDraft = res.text
                fileDirty = false
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func saveOpenFile(_ file: RemoteFsReadTextResponse) {
        fileSaving = true
        filesError = nil

        Task {
            defer { fileSaving = false }

            do {
                let res = try await model.fsWriteText(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: file.relativePath,
                    content: fileDraft,
                    expectedSha256: file.sha256
                )

                openFile = RemoteFsReadTextResponse(
                    relativePath: res.relativePath,
                    text: fileDraft,
                    byteLength: res.byteLength,
                    sha256: res.sha256,
                    truncated: false
                )

                fileDirty = false
                loadDirectory(currentPath)
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func createFolder() {
        let name = newFolderName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else { return }
        let rel = currentPath.isEmpty ? name : "\(currentPath)/\(name)"

        Task {
            do {
                try await model.fsMkdir(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: rel
                )
                loadDirectory(currentPath)
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func deleteEntry(_ relativePath: String) {
        Task {
            do {
                try await model.fsDelete(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: relativePath,
                    permanent: false
                )

                loadDirectory(currentPath)
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func loadGit() {
        gitLoading = true
        gitError = nil

        Task {
            defer { gitLoading = false }

            do {
                async let statusReq = model.workspaceGitStatus(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id
                )
                async let branchesReq = model.workspaceGitBranches(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id
                )
                let (status, branches) = try await (statusReq, branchesReq)
                gitStatus = status
                gitBranches = branches.branches
            } catch let error as MobileError {
                gitError = error.friendlyMessage
            } catch {
                gitError = error.localizedDescription
            }
        }
    }

    private func loadNextFileChunk(file: RemoteFsReadTextResponse, offsetBytes: UInt64) {
        guard !loadingMoreChunk else { return }
        loadingMoreChunk = true

        Task {
            defer { loadingMoreChunk = false }

            do {
                let next = try await model.fsReadText(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    relativePath: file.relativePath,
                    offsetBytes: offsetBytes
                )
                let combinedText = fileDraft + next.text
                fileDraft = combinedText

                openFile = RemoteFsReadTextResponse(
                    relativePath: file.relativePath,
                    text: combinedText,
                    byteLength: next.byteLength,
                    sha256: next.sha256,
                    truncated: next.truncated,
                    nextOffsetBytes: next.nextOffsetBytes
                )
            } catch let error as MobileError {
                filesError = error.friendlyMessage
            } catch {
                filesError = error.localizedDescription
            }
        }
    }

    private func loadDiff(for file: RemoteGitFileStatusItem) {
        gitError = nil
        let isStaged = file.staged && !file.unstaged

        Task {
            do {
                let res = try await model.workspaceGitDiff(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    path: file.path,
                    staged: isStaged
                )

                activeDiffTitle = file.path
                activeDiffPath = file.path
                activeDiffStaged = isStaged
                activeDiffText = res.diff
                activeDiffNextOffset = res.nextOffsetBytes
            } catch let error as MobileError {
                gitError = error.friendlyMessage
            } catch {
                gitError = error.localizedDescription
            }
        }
    }

    private func loadNextDiffChunk(offsetBytes: UInt64) {
        guard !loadingMoreChunk else { return }
        loadingMoreChunk = true

        Task {
            defer { loadingMoreChunk = false }

            do {
                let res = try await model.workspaceGitDiff(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    path: activeDiffPath,
                    staged: activeDiffStaged,
                    offsetBytes: offsetBytes
                )
                activeDiffText += res.diff
                activeDiffNextOffset = res.nextOffsetBytes
            } catch let error as MobileError {
                gitError = error.friendlyMessage
            } catch {
                gitError = error.localizedDescription
            }
        }
    }

    private func runGitAction(
        _ action: String,
        paths: [String] = [],
        message: String? = nil,
        branch: String? = nil,
        onSuccess: (() -> Void)? = nil
    ) {
        gitBusy = true
        gitError = nil

        Task {
            defer { gitBusy = false }

            do {
                let res = try await model.workspaceGitAction(
                    hostId: target.hostId,
                    workspaceId: target.workspace.id,
                    action: action,
                    paths: paths,
                    message: message,
                    branch: branch
                )

                if res.ok {
                    onSuccess?()
                    loadGit()
                } else {
                    gitError = res.stderr.isEmpty ? tr("Git action failed.") : res.stderr
                }
            } catch let error as MobileError {
                gitError = error.friendlyMessage
            } catch {
                gitError = error.localizedDescription
            }
        }
    }

    private func parentPath(of path: String) -> String {
        guard let slash = path.lastIndex(of: "/") else { return "" }
        return String(path[..<slash])
    }

    private func formatByteCount(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(min(bytes, UInt64(Int64.max))), countStyle: .file)
    }
}

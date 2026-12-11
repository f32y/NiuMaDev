import PhotosUI
import SwiftUI
import UIKit

import NiuMaDevCore

struct ComposerView: View {
    @Bindable var session: ChatSessionModel
    @Binding var draftText: String
    let onOpenMetrics: () -> Void

    @State private var attachments: [BlobRefPayload] = []
    @State private var attachmentThumbs: [String: UIImage] = [:]
    @State private var references: [FileReferencePayload] = []

    @State private var pickedPhotos: [PhotosPickerItem] = []
    @State private var isUploadingImage = false

    @State private var fileSuggestions: [FileReferencePayload] = []
    @State private var fileSearchTask: Task<Void, Never>?

    @State private var queueExpanded = true
    @State private var editingQueueItemId: String?
    @State private var editingQueueText: String = ""

    private var slots: ViewSlotsPayload {
        session.state.slots
    }

    private var queuedPrompts: [QueuedPromptPayload] {
        slots.queuedPrompts ?? []
    }

    private var slashQuery: String? {
        guard draftText.hasPrefix("/") else { return nil }

        let body = String(draftText.dropFirst())

        if body.contains(" ") || body.contains("\n") {
            return nil
        }

        return body.lowercased()
    }

    private var filteredCommands: [SlashCommandPayload] {
        guard let query = slashQuery else { return [] }

        let includeSkills = session.appModel.codexMergeSkills

        return slots.commands.filter { cmd in
            if cmd.kind == "skill" && !includeSkills {
                return false
            }

            if query.isEmpty {
                return true
            }

            return cmd.name.lowercased().contains(query) || cmd.description.lowercased().contains(query)
        }
    }

    private var atMentionQuery: String? {
        guard let atIdx = draftText.lastIndex(of: "@") else { return nil }

        if atIdx > draftText.startIndex {
            let prev = draftText[draftText.index(before: atIdx)]

            if !prev.isWhitespace && !prev.isNewline {
                return nil
            }
        }

        let token = String(draftText[draftText.index(after: atIdx)...])

        if token.contains(" ") || token.contains("\n") {
            return nil
        }

        return token
    }

    private var modelConfigOption: ChatConfigOptionPayload? {
        slots.configOptions.first { opt in
            opt.category?.lowercased() == "model" || opt.id.lowercased() == "model"
        }
    }

    private var otherConfigOptions: [ChatConfigOptionPayload] {
        let modelId = modelConfigOption?.id

        return slots.configOptions.filter { $0.id != modelId }
    }

    var body: some View {
        VStack(spacing: 8) {
            if !queuedPrompts.isEmpty {
                promptQueueBar
            }

            if !filteredCommands.isEmpty {
                slashPopup
            } else if !fileSuggestions.isEmpty && atMentionQuery != nil {
                fileMentionPopup
            }

            VStack(alignment: .leading, spacing: 8) {
                if !attachments.isEmpty || !references.isEmpty {
                    chipsStrip
                }

                inputField

                bottomControlBar
            }
            .padding(.horizontal, 12)
            .padding(.top, 10)
            .padding(.bottom, 9)
            .background(Theme.sheet.opacity(0.62), in: RoundedRectangle(cornerRadius: 22))
            .glassRounded(22, tint: Theme.sheet.opacity(0.55))
            .padding(.horizontal, 12)
            .padding(.bottom, 6)
        }
        .onChange(of: draftText) { _, newText in
            session.scheduleDraftSave(
                text: newText,
                attachments: attachments,
                references: references
            )

            updateFileMentionSearch()
        }
        .onChange(of: pickedPhotos) { _, items in
            guard !items.isEmpty else { return }

            handlePickedPhotos(items)

            pickedPhotos = []
        }
    }

    private var promptQueueBar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Button {
                    withAnimation(.snappy(duration: 0.18)) {
                        queueExpanded.toggle()
                    }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: queueExpanded ? "chevron.down" : "chevron.right")
                            .font(.caption2.weight(.semibold))

                        Text(tr("Queue (%d)", queuedPrompts.count))
                            .font(.caption.weight(.semibold))

                        if let paused = slots.queuePausedReason {
                            Text("· \(paused.capitalized)")
                                .font(.caption2)
                                .foregroundStyle(Theme.attention)
                        }
                    }
                    .foregroundStyle(Theme.ink)
                }
                .buttonStyle(.plain)

                Spacer()

                if slots.queuePausedReason != nil {
                    Button(tr("Resume")) {
                        session.queueResume()
                    }
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.accent)
                } else {
                    Button(tr("Pause")) {
                        session.queuePause()
                    }
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.secondary)
                }

                Button(tr("Clear")) {
                    session.queueClear()
                }
                .font(.caption)
                .foregroundStyle(Theme.danger)
            }

            if queueExpanded {
                ForEach(Array(queuedPrompts.enumerated()), id: \.element.id) { idx, item in
                    VStack(alignment: .leading, spacing: 6) {
                        if editingQueueItemId == item.id {
                            HStack(spacing: 6) {
                                TextField("", text: $editingQueueText, axis: .vertical)
                                    .font(.caption)
                                    .padding(6)
                                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 8))

                                Button(tr("Save")) {
                                    let updated = editingQueueText.trimmingCharacters(in: .whitespacesAndNewlines)

                                    if !updated.isEmpty {
                                        session.queueUpdate(itemId: item.id, text: updated)
                                    }

                                    session.queueSetEditing(itemId: nil)

                                    editingQueueItemId = nil
                                }
                                .font(.caption.weight(.semibold))

                                Button(tr("Cancel")) {
                                    session.queueSetEditing(itemId: nil)

                                    editingQueueItemId = nil
                                }
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                            }
                        } else {
                            HStack(spacing: 8) {
                                Text("\(idx + 1).")
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.tertiary)

                                Text(item.text)
                                    .font(.caption)
                                    .foregroundStyle(Theme.ink)
                                    .lineLimit(2)

                                Spacer()

                                Button {
                                    session.queueSteer(itemId: item.id)
                                } label: {
                                    Image(systemName: "bolt.fill")
                                        .font(.caption)
                                        .foregroundStyle(Theme.accent)
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel(tr("Steer Now"))

                                Menu {
                                    Button(tr("Edit")) {
                                        editingQueueItemId = item.id
                                        editingQueueText = item.text

                                        session.queueSetEditing(itemId: item.id)
                                    }

                                    if idx > 0 {
                                        Button(tr("Move Up")) {
                                            session.queueReorder(itemId: item.id, targetIndex: UInt32(idx - 1))
                                        }
                                    }

                                    if idx + 1 < queuedPrompts.count {
                                        Button(tr("Move Down")) {
                                            session.queueReorder(itemId: item.id, targetIndex: UInt32(idx + 1))
                                        }
                                    }

                                    Button(tr("Remove"), role: .destructive) {
                                        session.queueRemove(itemId: item.id)
                                    }
                                } label: {
                                    Image(systemName: "ellipsis.circle")
                                        .font(.caption)
                                        .foregroundStyle(Theme.secondary)
                                }
                            }
                        }
                    }
                    .padding(8)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 8))
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(Theme.sheet.opacity(0.62), in: RoundedRectangle(cornerRadius: 18))
        .glassRounded(18, tint: Theme.sheet.opacity(0.55))
        .padding(.horizontal, 12)
    }

    private var slashPopup: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 4) {
                ForEach(filteredCommands.prefix(8)) { cmd in
                    Button {
                        draftText = "/\(cmd.name) "
                    } label: {
                        HStack(spacing: 8) {
                            Text("/\(cmd.name)")
                                .font(Theme.mono(13, weight: .semibold))
                                .foregroundStyle(Theme.accent)

                            if cmd.kind == "skill" {
                                Text("skill")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.secondary)
                                    .padding(.horizontal, 5)
                                    .padding(.vertical, 1)
                                    .background(Theme.fill, in: .capsule)
                            }

                            Text(cmd.description)
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                                .lineLimit(1)

                            Spacer()
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(6)
        }
        .frame(maxHeight: 200)
        .background(Theme.sheet.opacity(0.68), in: RoundedRectangle(cornerRadius: 18))
        .glassRounded(18, tint: Theme.sheet.opacity(0.55))
        .padding(.horizontal, 12)
    }

    private var fileMentionPopup: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 4) {
                ForEach(fileSuggestions.prefix(8)) { file in
                    Button {
                        insertFileReference(file)
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: file.kind == "directory" ? "folder.fill" : "doc.text")
                                .font(.caption)
                                .foregroundStyle(file.kind == "directory" ? Theme.directory : Theme.secondary)

                            Text(file.relativePath)
                                .font(Theme.mono(12))
                                .foregroundStyle(Theme.ink)
                                .lineLimit(1)
                                .truncationMode(.middle)

                            Spacer()
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(6)
        }
        .frame(maxHeight: 180)
        .background(Theme.sheet.opacity(0.68), in: RoundedRectangle(cornerRadius: 18))
        .glassRounded(18, tint: Theme.sheet.opacity(0.55))
        .padding(.horizontal, 12)
    }

    private var chipsStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(attachments) { blob in
                    ZStack(alignment: .topTrailing) {
                        if let thumb = attachmentThumbs[blob.blobId] {
                            Image(uiImage: thumb)
                                .resizable()
                                .scaledToFill()
                                .frame(width: 52, height: 52)
                                .clipShape(RoundedRectangle(cornerRadius: 8))
                        } else {
                            RoundedRectangle(cornerRadius: 8)
                                .fill(Theme.fill)
                                .frame(width: 52, height: 52)
                                .overlay {
                                    Image(systemName: "photo")
                                        .foregroundStyle(Theme.secondary)
                                }
                        }

                        Button {
                            attachments.removeAll { $0.blobId == blob.blobId }
                            attachmentThumbs.removeValue(forKey: blob.blobId)
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.caption)
                                .foregroundStyle(.white, Theme.ink)
                        }
                        .offset(x: 4, y: -4)
                    }
                }

                ForEach(references) { ref in
                    HStack(spacing: 4) {
                        Image(systemName: ref.kind == "directory" ? "folder" : "doc")
                            .font(.caption2)

                        Text(ref.relativePath)
                            .font(.caption2.weight(.medium))
                            .lineLimit(1)

                        Button {
                            references.removeAll { $0.absolutePath == ref.absolutePath }
                        } label: {
                            Image(systemName: "xmark")
                                .font(.system(size: 9, weight: .bold))
                        }
                    }
                    .foregroundStyle(Theme.accent)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 5)
                    .glassCapsule(tint: Theme.accent.opacity(0.14), interactive: true)
                }
            }
        }
    }

    private var inputField: some View {
        TextField(
            slots.isWorking ? tr("Queue or steer message...") : tr("Ask NiuMaDev... (/ commands, @ files)"),
            text: $draftText,
            axis: .vertical
        )
        .lineLimit(1 ... 6)
        .font(.system(size: 15))
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
    }

    private var bottomControlBar: some View {
        HStack(spacing: 8) {
            if slots.supportsImages != false {
                PhotosPicker(
                    selection: $pickedPhotos,
                    maxSelectionCount: max(1, 5 - attachments.count),
                    matching: .images
                ) {
                    Group {
                        if isUploadingImage {
                            ProgressView()
                                .controlSize(.small)
                        } else {
                            Image(systemName: "photo.badge.plus")
                                .font(.system(size: 15, weight: .medium))
                                .foregroundStyle(Theme.ink)
                        }
                    }
                    .frame(width: 32, height: 32)
                    .background(Theme.fill, in: Circle())
                }
                .disabled(attachments.count >= 5 || isUploadingImage)
            }

            if let provider = session.provider {
                ProviderLogoView(provider: provider, size: 16, color: Theme.ink)
                    .frame(width: 32, height: 32)
                    .background(Theme.fill, in: Circle())
                    .accessibilityLabel(provider.name)
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    modelSelectorControl

                    ForEach(otherConfigOptions) { opt in
                        configOptionControl(opt)
                    }

                    if let usage = slots.usage {
                        Button(action: onOpenMetrics) {
                            HStack(spacing: 4) {
                                Image(systemName: "gauge.medium")
                                    .font(.caption2)

                                Text("\(usage.percentInt)%")
                                    .font(Theme.mono(11, weight: .medium))
                            }
                            .foregroundStyle(usage.percentInt >= 85 ? Theme.attention : Theme.ink2)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 6)
                            .background(
                                usage.percentInt >= 85 ? Theme.attention.opacity(0.16) : Theme.fill,
                                in: .capsule
                            )
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            HStack(spacing: 6) {
                if slots.isWorking {
                    Button {
                        session.cancelTurn()
                    } label: {
                        Image(systemName: "stop.fill")
                            .font(.system(size: 12, weight: .bold))
                            .foregroundStyle(.white)
                            .frame(width: 32, height: 32)
                            .background(Theme.danger, in: Circle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(tr("Stop"))
                }

                sendActionButton
            }
        }
    }

    @ViewBuilder
    private var modelSelectorControl: some View {
        if let modelOpt = modelConfigOption {
            let currentLabel = modelOpt.options.first { $0.value == modelOpt.currentValue }?.name
                ?? (modelOpt.currentValue.isEmpty ? tr("Model") : modelOpt.currentValue)

            Menu {
                ForEach(modelOpt.options) { choice in
                    Button {
                        session.setConfigOption(configId: modelOpt.id, value: choice.value)
                    } label: {
                        if choice.value == modelOpt.currentValue {
                            Label(choice.name, systemImage: "checkmark")
                        } else {
                            Text(choice.name)
                        }
                    }
                }
            } label: {
                HStack(spacing: 5) {
                    Text(currentLabel)
                        .font(.caption.weight(.medium))
                        .lineLimit(1)

                    Image(systemName: "chevron.up.chevron.down")
                        .font(.system(size: 8.5, weight: .semibold))
                        .foregroundStyle(Theme.secondary)
                }
                .foregroundStyle(Theme.ink)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Theme.fill, in: .capsule)
            }
        } else if session.state.isHibernatedPreview {
            Button {
                session.wakeAndAttach()
            } label: {
                HStack(spacing: 5) {
                    Text(tr("Model"))
                        .font(.caption.weight(.medium))
                        .lineLimit(1)

                    Image(systemName: "chevron.up.chevron.down")
                        .font(.system(size: 8.5, weight: .semibold))
                        .foregroundStyle(Theme.tertiary)
                }
                .foregroundStyle(Theme.secondary)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Theme.fill, in: .capsule)
            }
            .buttonStyle(.plain)
        } else if session.state.isLoading {
            HStack(spacing: 5) {
                ProgressView()
                    .controlSize(.mini)

                Text(tr("Model"))
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
            }
            .foregroundStyle(Theme.secondary)
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Theme.fill, in: .capsule)
        }
    }

    @ViewBuilder
    private func configOptionControl(_ opt: ChatConfigOptionPayload) -> some View {
        if opt.type == "boolean" {
            let enabled = opt.currentValue == "true"

            Button {
                session.setConfigOption(configId: opt.id, value: enabled ? "false" : "true")
            } label: {
                Text(opt.name)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(enabled ? Theme.onAccent : Theme.ink)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 6)
                    .background(enabled ? Theme.accent : Theme.fill, in: .capsule)
            }
            .buttonStyle(.plain)
        } else {
            let currentLabel = opt.options.first { $0.value == opt.currentValue }?.name ?? opt.currentValue

            Menu {
                ForEach(opt.options) { choice in
                    Button {
                        session.setConfigOption(configId: opt.id, value: choice.value)
                    } label: {
                        if choice.value == opt.currentValue {
                            Label(choice.name, systemImage: "checkmark")
                        } else {
                            Text(choice.name)
                        }
                    }
                }
            } label: {
                HStack(spacing: 4) {
                    Text(currentLabel)
                        .font(.caption2.weight(.medium))
                        .lineLimit(1)

                    Image(systemName: "chevron.up.chevron.down")
                        .font(.system(size: 8))
                        .foregroundStyle(Theme.secondary)
                }
                .foregroundStyle(Theme.ink)
                .padding(.horizontal, 9)
                .padding(.vertical, 6)
                .background(Theme.fill, in: .capsule)
            }
        }
    }

    @ViewBuilder
    private var sendActionButton: some View {
        if slots.isWorking && canSend {
            Menu {
                Button {
                    send(intent: .queue)
                } label: {
                    Label(tr("Add to Queue"), systemImage: "text.append")
                }

                Button {
                    send(intent: .steer)
                } label: {
                    Label(tr("Steer Current Turn"), systemImage: "bolt.fill")
                }
            } label: {
                Image(systemName: "arrow.up")
                    .font(.system(size: 14, weight: .bold))
                    .foregroundStyle(Theme.onAccent)
                    .frame(width: 32, height: 32)
                    .background(Theme.accent, in: Circle())
            } primaryAction: {
                send(intent: .auto)
            }
        } else {
            Button {
                send(intent: .auto)
            } label: {
                if session.isSubmitting {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(Theme.onAccent)
                        .frame(width: 32, height: 32)
                        .background(Theme.accent, in: Circle())
                } else {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 14, weight: .bold))
                        .foregroundStyle(canSend ? Theme.onAccent : Theme.tertiary)
                        .frame(width: 32, height: 32)
                        .background(canSend ? Theme.accent : Theme.fill, in: Circle())
                }
            }
            .buttonStyle(.plain)
            .disabled(!canSend || session.isSubmitting)
        }
    }

    private var canSend: Bool {
        let trimmed = draftText.trimmingCharacters(in: .whitespacesAndNewlines)

        return !trimmed.isEmpty || !attachments.isEmpty
    }

    private func send(intent: PromptIntent) {
        let text = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        let currentAttachments = attachments
        let currentReferences = references

        guard !text.isEmpty || !currentAttachments.isEmpty else { return }

        Task {
            let ok = await session.submitPrompt(
                text: text,
                attachments: currentAttachments,
                references: currentReferences,
                intent: intent
            )

            if ok {
                draftText = ""
                attachments = []
                attachmentThumbs = [:]
                references = []
                fileSuggestions = []

                session.scheduleDraftSave(text: "", attachments: [], references: [])
            }
        }
    }

    private func updateFileMentionSearch() {
        fileSearchTask?.cancel()

        guard let query = atMentionQuery else {
            fileSuggestions = []

            return
        }

        fileSearchTask = Task {
            try? await Task.sleep(for: .milliseconds(160))

            guard !Task.isCancelled else { return }

            let results = await session.searchWorkspaceFiles(query: query)

            if !Task.isCancelled {
                fileSuggestions = results
            }
        }
    }

    private func insertFileReference(_ file: FileReferencePayload) {
        if let atIdx = draftText.lastIndex(of: "@") {
            draftText = String(draftText[..<atIdx])
        }

        if !references.contains(where: { $0.absolutePath == file.absolutePath }) {
            references.append(file)
        }

        fileSuggestions = []
    }

    private func handlePickedPhotos(_ items: [PhotosPickerItem]) {
        isUploadingImage = true

        Task {
            defer { isUploadingImage = false }

            for item in items {
                guard attachments.count < 5 else { break }

                guard let raw = try? await item.loadTransferable(type: Data.self),
                      let prepared = await BlobImageCache.prepareImageForUpload(rawData: raw)
                else { continue }

                do {
                    let blob = try await session.uploadImageBlob(
                        data: prepared.data,
                        mediaType: prepared.mediaType
                    )

                    attachments.append(blob)

                    if let uiImage = UIImage(data: prepared.data) {
                        attachmentThumbs[blob.blobId] = uiImage
                    }
                } catch let error as MobileError {
                    session.bannerError = error.friendlyMessage
                } catch {
                    session.bannerError = error.localizedDescription
                }
            }
        }
    }
}

import Foundation
import Observation

import NiuMaDevCore

/// Per-chat observable controller wrapping `ChatSessionHandle` with async FFI execution.
@MainActor
@Observable
final class ChatSessionModel {
    let appModel: AppModel
    let route: ChatRoute

    private(set) var state: ChatRenderPayload = .empty
    private(set) var refreshTick: Int = 0
    private(set) var isLoadingOlder = false
    private(set) var isSubmitting = false
    var bannerError: String?

    private var handle: ChatSessionHandle?
    private var observerBridge: StateObserverBridge?
    private var draftTask: Task<Void, Never>?

    init(appModel: AppModel, route: ChatRoute) {
        self.appModel = appModel
        self.route = route
    }

    var isHostOnline: Bool {
        appModel.host(for: route.hostId)?.status.isOnline == true
    }

    var summary: ChatSummaryRecord? {
        appModel.chatSummary(hostId: route.hostId, chatId: route.chatId)
    }

    var workspace: WorkspaceRecord? {
        guard let wsId = summary?.workspaceId else { return nil }
        return appModel.workspace(hostId: route.hostId, workspaceId: wsId)
    }

    var provider: ProviderRecord? {
        guard let pid = summary?.providerId else { return nil }
        return appModel.provider(hostId: route.hostId, providerId: pid)
    }

    var displayTitle: String {
        if !state.slots.title.isEmpty {
            return state.slots.title
        }
        return summary?.displayTitle ?? tr("Session")
    }

    var isWorking: Bool {
        state.derived.isWorking
    }

    var needsAttention: Bool {
        state.derived.needsAttention
    }

    var hasActivePlan: Bool {
        state.derived.hasActivePlan
    }

    var canCancel: Bool {
        state.derived.canCancel
    }

    func attach() {
        guard handle == nil, let core = appModel.core else { return }
        appModel.activeChatRoute = route
        let bridge = StateObserverBridge { [weak self] in
            self?.refreshRenderState()
        }
        self.observerBridge = bridge

        do {
            let opened = try core.openChat(
                hostId: route.hostId,
                chatId: route.chatId,
                observer: bridge
            )
            self.handle = opened
            refreshRenderState()
        } catch let error as MobileError {
            bannerError = error.friendlyMessage
        } catch {
            bannerError = error.localizedDescription
        }
    }

    func detach() {
        draftTask?.cancel()
        draftTask = nil

        if appModel.activeChatRoute == route {
            appModel.activeChatRoute = nil
        }

        handle?.detach()
        handle = nil
        observerBridge = nil
    }

    func refreshRenderState() {
        guard let handle else { return }
        let json = handle.renderStateJson()

        guard let decoded = decodeJsonOrLog(
            ChatRenderPayload.self,
            from: json,
            context: "chatRenderState"
        ) else { return }

        state = decoded
        refreshTick &+= 1
    }

    func reload() {
        guard let handle else { return }
        Task.detached(priority: .userInitiated) {
            try? handle.reload()
        }
    }

    func wakeAndAttach() {
        guard let handle else { return }
        bannerError = nil

        Task {
            do {
                try await Task.detached(priority: .userInitiated) {
                    try handle.wakeAndAttach()
                }.value
            } catch let error as MobileError {
                bannerError = error.friendlyMessage
            } catch {
                bannerError = error.localizedDescription
            }
        }
    }

    func loadOlderPage() async -> Bool {
        guard let handle, state.hasOlder, !isLoadingOlder else { return false }
        isLoadingOlder = true
        defer { isLoadingOlder = false }

        do {
            let loaded = try await Task.detached(priority: .userInitiated) {
                try handle.loadOlderPage()
            }.value

            if loaded {
                refreshRenderState()
            }

            return loaded
        } catch let error as MobileError {
            bannerError = error.friendlyMessage
            return false
        } catch {
            bannerError = error.localizedDescription
            return false
        }
    }

    func loadHistoryUntil(itemId: String) async -> Bool {
        guard let handle else { return false }

        do {
            return try await Task.detached(priority: .userInitiated) {
                try handle.loadHistoryUntilItem(itemId: itemId)
            }.value
        } catch let error as MobileError {
            bannerError = error.friendlyMessage
            return false
        } catch {
            bannerError = error.localizedDescription
            return false
        }
    }

    func fetchOutline() async throws -> ConversationOutlinePayload {
        guard let handle else {
            throw MobileError.NotConnected(message: tr("Session is not attached."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try handle.outlineJson()
        }.value

        guard let data = json.data(using: .utf8) else {
            throw MobileError.Internal(message: tr("Invalid outline response."))
        }

        return try JSONDecoder().decode(ConversationOutlinePayload.self, from: data)
    }

    func submitPrompt(
        text: String,
        attachments: [BlobRefPayload],
        references: [FileReferencePayload],
        intent: PromptIntent
    ) async -> Bool {
        guard let handle else { return false }
        isSubmitting = true
        bannerError = nil
        defer { isSubmitting = false }
        let attachmentsJson = encodeJson(attachments)
        let referencesJson = encodeJson(references)

        do {
            try await Task.detached(priority: .userInitiated) {
                try handle.submitPrompt(
                    text: text,
                    attachmentsJson: attachmentsJson,
                    referencesJson: referencesJson,
                    intent: intent
                )
            }.value

            return true
        } catch let error as MobileError {
            bannerError = error.friendlyMessage
            return false
        } catch {
            bannerError = error.localizedDescription
            return false
        }
    }

    func cancelTurn() {
        runHandleAction { try $0.cancelTurn() }
    }

    func queueSteer(itemId: String) {
        runHandleAction { try $0.queueSteer(itemId: itemId) }
    }

    func queueRemove(itemId: String) {
        runHandleAction { try $0.queueRemove(itemId: itemId) }
    }

    func queueUpdate(itemId: String, text: String) {
        runHandleAction { try $0.queueUpdate(itemId: itemId, text: text) }
    }

    func queueReorder(itemId: String, targetIndex: UInt32) {
        runHandleAction { try $0.queueReorder(itemId: itemId, targetIndex: targetIndex) }
    }

    func queueSetEditing(itemId: String?) {
        runHandleAction { try $0.queueSetEditing(itemId: itemId) }
    }

    func queuePause() {
        runHandleAction { try $0.queuePause() }
    }

    func queueResume() {
        runHandleAction { try $0.queueResume() }
    }

    func queueClear() {
        runHandleAction { try $0.queueClear() }
    }

    func setConfigOption(configId: String, value: String) {
        runHandleAction { try $0.setConfigOption(configId: configId, value: value) }
    }

    func setMode(modeId: String) {
        runHandleAction { try $0.setMode(modeId: modeId) }
    }

    func scheduleDraftSave(
        text: String,
        attachments: [BlobRefPayload],
        references: [FileReferencePayload]
    ) {
        draftTask?.cancel()
        guard let handle else { return }
        let attachmentsJson = encodeJson(attachments)
        let referencesJson = encodeJson(references)

        draftTask = Task {
            try? await Task.sleep(for: .milliseconds(500))
            guard !Task.isCancelled else { return }

            await Task.detached(priority: .utility) {
                try? handle.saveDraft(
                    text: text,
                    attachmentsJson: attachmentsJson,
                    referencesJson: referencesJson
                )
            }.value
        }
    }

    func respondPermission(requestId: String, optionId: String?) {
        runHandleAction { try $0.respondPermission(requestId: requestId, optionId: optionId) }
    }

    func respondQuestion(requestId: String, answers: [String: Any]?) {
        let answersJson: String?

        if let answers,
           let data = try? JSONSerialization.data(withJSONObject: answers),
           let raw = String(data: data, encoding: .utf8) {
            answersJson = raw
        } else {
            answersJson = nil
        }

        runHandleAction { try $0.respondQuestion(requestId: requestId, answersJson: answersJson) }
    }

    func respondUrl(requestId: String, action: UrlAction) {
        runHandleAction { try $0.respondUrl(requestId: requestId, action: action) }
    }

    func reviewArtifact(artifactId: String, action: ArtifactAction) {
        runHandleAction { try $0.reviewArtifact(artifactId: artifactId, action: action) }
    }

    func fork(targetTurn: UInt32?) async throws -> ChatRoute {
        guard let handle else {
            throw MobileError.NotConnected(message: tr("Session is not attached."))
        }

        let created = try await Task.detached(priority: .userInitiated) {
            try handle.fork(targetTurn: targetTurn)
        }.value

        return ChatRoute(hostId: route.hostId, chatId: created.chatId)
    }

    func rewind(targetTurn: UInt32, scope: NiuMaDevCore.RewindScope) async throws -> String? {
        guard let handle else {
            throw MobileError.NotConnected(message: tr("Session is not attached."))
        }
        return try await Task.detached(priority: .userInitiated) {
            try handle.rewind(targetTurn: targetTurn, scope: scope)
        }.value
    }

    func searchWorkspaceFiles(query: String) async -> [FileReferencePayload] {
        guard let core = appModel.core, let workspaceId = summary?.workspaceId else {
            return []
        }

        let hostId = route.hostId

        let json: String? = await Task.detached(priority: .userInitiated) {
            try? core.searchWorkspaceFilesJson(
                hostId: hostId,
                workspaceId: workspaceId,
                query: query,
                limit: 20
            )
        }.value
        guard let json else { return [] }

        return decodeJsonOrLog(
            [FileReferencePayload].self,
            from: json,
            context: "workspaceSearchFiles"
        ) ?? []
    }

    func uploadImageBlob(data: Data, mediaType: String) async throws -> BlobRefPayload {
        guard let core = appModel.core else {
            throw MobileError.NotConnected(message: tr("Host is not connected."))
        }

        let hostId = route.hostId
        let json = try await Task.detached(priority: .userInitiated) {
            try core.uploadBlob(hostId: hostId, mediaType: mediaType, bytes: data)
        }.value

        guard let jsonData = json.data(using: .utf8) else {
            throw MobileError.Internal(message: tr("Invalid blob upload response."))
        }

        return try JSONDecoder().decode(BlobRefPayload.self, from: jsonData)
    }

    private func runHandleAction(_ action: @escaping @Sendable (ChatSessionHandle) throws -> Void) {
        guard let handle else { return }
        bannerError = nil

        Task {
            do {
                try await Task.detached(priority: .userInitiated) {
                    try action(handle)
                }.value
            } catch let error as MobileError {
                bannerError = error.friendlyMessage
            } catch {
                bannerError = error.localizedDescription
            }
        }
    }

    private func encodeJson<T: Encodable>(_ value: T) -> String {
        guard let data = try? JSONEncoder().encode(value),
              let raw = String(data: data, encoding: .utf8)
        else { return "[]" }
        return raw
    }
}

final class StateObserverBridge: StateObserver, @unchecked Sendable {
    private let onChanged: @MainActor @Sendable () -> Void

    init(onChanged: @escaping @MainActor @Sendable () -> Void) {
        self.onChanged = onChanged
    }

    func changed() {
        let callback = onChanged
        Task { @MainActor in
            callback()
        }
    }
}

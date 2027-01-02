import Foundation
import Network
import Observation
import SwiftUI
import UIKit
import UserNotifications

import NiuMaDevCore

/// Root application state coordinating the Rust `MobileCore`, paired hosts, Task Feed,
/// APNs push registration, scene lifecycle, and user preferences.
@MainActor
@Observable
final class AppModel {
    static let shared = AppModel()

    let lockManager = AppLockManager()

    private(set) var core: MobileCore?
    private(set) var bootError: String?

    private(set) var hosts: [PairedHostRecordView] = []
    private(set) var workspacesByHost: [String: [WorkspaceRecord]] = [:]
    private(set) var providersByHost: [String: [ProviderRecord]] = [:]
    private(set) var chatsByHost: [String: [ChatSummaryRecord]] = [:]
    private(set) var botsByHost: [String: [BotRecord]] = [:]
    private(set) var feedEntries: [FeedEntryRecord] = []
    private var botIdByChatRoute: [String: String] = [:]

    var rootTab: RootTab = .chats
    var selectedRoute: ChatRoute?
    var activeChatRoute: ChatRoute?
    var pendingChatDirective: ChatNotificationDirective?
    private var deferredNotificationPayload: PushNotificationPayload?

    var showingPairing = false
    var pendingPairingUri: String?
    var showingSettings = false
    var newSessionHostId: String?

    var pushAuthorizationStatus: UNAuthorizationStatus = .notDetermined
    private(set) var apnsTokenHex: String?
    private static let maxPushAutoRetries: UInt32 = 4
    private var syncedPushHosts: [String: String] = [:]
    private var unregisteredPushHosts: Set<String> = []
    private var inFlightPushHosts: [String: PushRegistrationPlan] = [:]
    private var failedPushPlans: [String: PushRegistrationPlan] = [:]
    private var pushRetryTasks: [String: Task<Void, Never>] = [:]
    private var pushRetryAttempts: [String: UInt32] = [:]
    private var pushNextRetryAtMs: [String: UInt64] = [:]

    private var snapshotReloadTask: Task<Void, Never>?
    private var pendingFullReload = false
    private var pendingHostReloadIds: Set<String> = []
    private var pendingFeedReload = false

    private(set) var homeTitleStatus: HomeTitleStatus = .idle
    private var homeTitleStatusShownAt: ContinuousClock.Instant?
    private var homeTitleStatusTask: Task<Void, Never>?
    private static let homeStatusShowDelay: Duration = .milliseconds(220)
    private static let homeStatusMinVisible: Duration = .milliseconds(380)

    var appearance: AppAppearance {
        didSet {
            UserDefaults.standard.set(appearance.rawValue, forKey: Keys.appearance)
            appearance.apply()
        }
    }

    var language: AppLanguage {
        didSet {
            LocalizationStore.shared.language = language
            languageVersion += 1
        }
    }

    var languageVersion: Int = 0

    var networkMode: NetworkMode {
        didSet {
            UserDefaults.standard.set(networkModeRaw(networkMode), forKey: Keys.networkMode)
            core?.setNetworkMode(mode: networkMode)
        }
    }

    static let defaultTranscriptFontSize: Double = 16.0
    static let minTranscriptFontSize: Double = 11.0
    static let maxTranscriptFontSize: Double = 24.0
    static let transcriptFontSizeStep: Double = 0.5

    var monospacedTranscript: Bool {
        didSet {
            UserDefaults.standard.set(monospacedTranscript, forKey: Keys.monospacedTranscript)
        }
    }

    var transcriptFontSize: Double {
        didSet {
            let clamped = Self.clampTranscriptFontSize(transcriptFontSize)
            if clamped != transcriptFontSize {
                transcriptFontSize = clamped
                return
            }
            UserDefaults.standard.set(clamped, forKey: Keys.transcriptFontSize)
        }
    }

    var showArchivedChats: Bool = false

    var codexMergeSkills: Bool {
        didSet {
            UserDefaults.standard.set(codexMergeSkills, forKey: Keys.codexMergeSkills)
        }
    }

    var stepByStepQuestions: Bool {
        didSet {
            UserDefaults.standard.set(stepByStepQuestions, forKey: Keys.stepByStepQuestions)
        }
    }

    var pushTurnFinished: Bool {
        didSet {
            UserDefaults.standard.set(pushTurnFinished, forKey: Keys.pushTurnFinished)
            syncPushRegistrations()
        }
    }

    var pushTurnFailed: Bool {
        didSet {
            UserDefaults.standard.set(pushTurnFailed, forKey: Keys.pushTurnFailed)
            syncPushRegistrations()
        }
    }

    var pushApprovalNeeded: Bool {
        didSet {
            UserDefaults.standard.set(pushApprovalNeeded, forKey: Keys.pushApprovalNeeded)
            syncPushRegistrations()
        }
    }

    var pushQuestionAsked: Bool {
        didSet {
            UserDefaults.standard.set(pushQuestionAsked, forKey: Keys.pushQuestionAsked)
            syncPushRegistrations()
        }
    }

    var pushArtifactReviewNeeded: Bool {
        didSet {
            UserDefaults.standard.set(pushArtifactReviewNeeded, forKey: Keys.pushArtifactReviewNeeded)
            syncPushRegistrations()
        }
    }

    var foldStates: [String: HostFoldState] = [:]
    private var hostOrder: [String] = []

    private let pathMonitor = NWPathMonitor()
    private let pathQueue = DispatchQueue(label: "io.f32.niumadev.network-path")
    private var lastNetworkFingerprint: String?
    private var backgroundTaskId: UIBackgroundTaskIdentifier = .invalid
    private var observerBridge: CoreObserverBridge?

    private enum Keys {
        static let appearance = "nmd.appearance"
        static let hostOrder = "nmd.hostOrder"
        static let networkMode = "nmd.networkMode"
        static let monospacedTranscript = "nmd.agent.monospacedTranscript"
        static let transcriptFontSize = "nmd.agent.transcriptFontSize"
        static let codexMergeSkills = "nmd.agent.codexMergeSkills"
        static let stepByStepQuestions = "nmd.agent.stepByStepQuestions"
        static let pushTurnFinished = "nmd.push.turnFinished"
        static let pushTurnFailed = "nmd.push.turnFailed"
        static let pushApprovalNeeded = "nmd.push.approvalNeeded"
        static let pushQuestionAsked = "nmd.push.questionAsked"
        static let pushArtifactReviewNeeded = "nmd.push.artifactReviewNeeded"
    }

    private init() {
        let defaults = UserDefaults.standard

        defaults.register(defaults: [
            Keys.transcriptFontSize: Self.defaultTranscriptFontSize,
            Keys.codexMergeSkills: true,
            Keys.pushTurnFinished: true,
            Keys.pushTurnFailed: true,
            Keys.pushApprovalNeeded: true,
            Keys.pushQuestionAsked: true,
            Keys.pushArtifactReviewNeeded: true,
        ])

        self.appearance = AppAppearance(rawValue: defaults.string(forKey: Keys.appearance) ?? "") ?? .system
        self.hostOrder = defaults.stringArray(forKey: Keys.hostOrder) ?? []
        self.language = LocalizationStore.shared.language
        self.networkMode = Self.parseNetworkMode(defaults.string(forKey: Keys.networkMode))
        self.monospacedTranscript = defaults.bool(forKey: Keys.monospacedTranscript)
        self.transcriptFontSize = Self.clampTranscriptFontSize(defaults.double(forKey: Keys.transcriptFontSize))
        self.codexMergeSkills = defaults.bool(forKey: Keys.codexMergeSkills)
        self.stepByStepQuestions = defaults.bool(forKey: Keys.stepByStepQuestions)
        self.pushTurnFinished = defaults.bool(forKey: Keys.pushTurnFinished)
        self.pushTurnFailed = defaults.bool(forKey: Keys.pushTurnFailed)
        self.pushApprovalNeeded = defaults.bool(forKey: Keys.pushApprovalNeeded)
        self.pushQuestionAsked = defaults.bool(forKey: Keys.pushQuestionAsked)
        self.pushArtifactReviewNeeded = defaults.bool(forKey: Keys.pushArtifactReviewNeeded)

        startCore()
        startNetworkMonitor()
        refreshNotificationAuthorization()
    }

    var deviceId: String {
        core?.deviceId() ?? ""
    }

    var formattedDeviceId: String {
        core?.formattedDeviceId() ?? "----"
    }

    var appVersion: String {
        let short = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "3.0.0"
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "1"
        return "\(short) (\(build))"
    }

    var attentionCount: Int {
        feedEntries.filter { $0.bucket == .needsYou }.count
    }

    var hasAnyBotsSupport: Bool {
        hosts.contains { $0.botsEnabled } || botsByHost.values.contains { !$0.isEmpty }
    }

    var totalBotNeedsYouCount: UInt32 {
        botsByHost.values.reduce(into: UInt32(0)) { total, list in
            for bot in list {
                total &+= bot.needsYouCount
            }
        }
    }

    private var rawHomeTitleStatus: HomeTitleStatus {
        guard !hosts.isEmpty else { return .idle }

        let hasOnline = hosts.contains { $0.status.isOnline }
        let hasConnecting = hosts.contains { $0.status.isConnecting }
        let hasSyncing = hosts.contains { $0.status.isOnline && $0.isSyncing }

        if !hasOnline && hasConnecting {
            return .connecting
        }
        if hasSyncing {
            return .updating
        }

        return .idle
    }

    private func syncHomeTitleStatus() {
        let target = rawHomeTitleStatus

        if target == homeTitleStatus {
            homeTitleStatusTask?.cancel()
            homeTitleStatusTask = nil
            return
        }

        if homeTitleStatus == .idle {
            guard homeTitleStatusTask == nil else { return }

            homeTitleStatusTask = Task { @MainActor [weak self] in
                try? await Task.sleep(for: Self.homeStatusShowDelay)
                guard let self, !Task.isCancelled else { return }
                self.homeTitleStatusTask = nil

                let current = self.rawHomeTitleStatus
                guard current != .idle else { return }
                self.homeTitleStatus = current
                self.homeTitleStatusShownAt = .now
            }

            return
        }

        if target != .idle {
            homeTitleStatusTask?.cancel()
            homeTitleStatusTask = nil
            homeTitleStatus = target
            homeTitleStatusShownAt = .now
            return
        }

        homeTitleStatusTask?.cancel()
        homeTitleStatusTask = nil

        let remaining: Duration

        if let shownAt = homeTitleStatusShownAt {
            let elapsed = shownAt.duration(to: .now)
            remaining = elapsed < Self.homeStatusMinVisible ? Self.homeStatusMinVisible - elapsed : .zero
        } else {
            remaining = .zero
        }

        if remaining <= .zero {
            homeTitleStatus = .idle
            homeTitleStatusShownAt = nil
            return
        }

        homeTitleStatusTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: remaining)
            guard let self, !Task.isCancelled else { return }
            self.homeTitleStatusTask = nil

            let current = self.rawHomeTitleStatus

            if current == .idle {
                self.homeTitleStatus = .idle
                self.homeTitleStatusShownAt = nil
            } else if current != self.homeTitleStatus {
                self.homeTitleStatus = current
                self.homeTitleStatusShownAt = .now
            }
        }
    }

    func host(for hostId: String) -> PairedHostRecordView? {
        hosts.first { $0.hostId == hostId }
    }

    func workspace(hostId: String, workspaceId: String) -> WorkspaceRecord? {
        workspacesByHost[hostId]?.first { $0.id == workspaceId }
    }

    func provider(hostId: String, providerId: String) -> ProviderRecord? {
        providersByHost[hostId]?.first { $0.id == providerId }
    }

    func chatSummary(hostId: String, chatId: String) -> ChatSummaryRecord? {
        chatsByHost[hostId]?.first { $0.chatId == chatId }
    }

    func bots(for hostId: String) -> [BotRecord] {
        botsByHost[hostId] ?? []
    }

    func bot(hostId: String, botId: String) -> BotRecord? {
        botsByHost[hostId]?.first { $0.botId == botId }
    }

    func bot(hostId: String, chatId: String) -> BotRecord? {
        if let homeMatch = botsByHost[hostId]?.first(where: { $0.homeChatId == chatId }) {
            return homeMatch
        }
        if let botId = botIdByChatRoute["\(hostId)/\(chatId)"] {
            return bot(hostId: hostId, botId: botId)
        }

        return nil
    }

    func registerBotChat(hostId: String, chatId: String, botId: String) {
        let key = "\(hostId)/\(chatId)"
        if botIdByChatRoute[key] != botId {
            botIdByChatRoute[key] = botId
        }
    }

    func isWorkspaceExpanded(for key: String) -> Bool {
        (foldStates[key] ?? .expanded).isExpanded
    }

    func toggleWorkspaceExpanded(for key: String) {
        foldStates[key] = (foldStates[key] ?? .expanded).toggled()
    }

    func handleScenePhase(_ phase: ScenePhase) {
        switch phase {
        case .active:
            endBackgroundTaskIfNeeded()
            appearance.apply()
            core?.setAppPhase(phase: .active)
            refreshNotificationAuthorization()
            syncPushRegistrations()
        case .inactive:
            core?.setAppPhase(phase: .inactive)
        case .background:
            lockManager.lockIfEnabled()
            beginBriefBackgroundTask()
            core?.setAppPhase(phase: .background)
        @unknown default:
            break
        }
    }

    func handleIncomingURL(_ url: URL) {
        let raw = url.absoluteString
        guard Self.isSupportedPairingURI(raw) else { return }
        pendingPairingUri = raw
        showingPairing = true
    }

    static func isSupportedPairingURI(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let lowered = trimmed.lowercased()

        if lowered.hasPrefix("nmd://pair") || lowered.hasPrefix("#pair=") {
            return true
        }
        if (lowered.hasPrefix("https://") || lowered.hasPrefix("http://")),
           let components = URLComponents(string: trimmed),
           let fragment = components.fragment,
           fragment.hasPrefix("pair=") {
            return true
        }

        return false
    }

    static func clampTranscriptFontSize(_ value: Double) -> Double {
        guard value.isFinite, value > 0 else {
            return defaultTranscriptFontSize
        }
        let snapped = (value * 2.0).rounded() / 2.0
        return min(maxTranscriptFontSize, max(minTranscriptFontSize, snapped))
    }

    func resetTranscriptFontSize() {
        transcriptFontSize = Self.defaultTranscriptFontSize
    }

    func openChat(hostId: String, chatId: String) {
        let route = ChatRoute(hostId: hostId, chatId: chatId)
        selectedRoute = route
        clearDeliveredNotifications(for: route)
    }

    func handleNotificationTap(_ payload: PushNotificationPayload) {
        if lockManager.isLocked {
            deferredNotificationPayload = payload
            return
        }
        applyNotificationPayload(payload)
    }

    func consumeDeferredNotificationIfUnlocked() {
        guard !lockManager.isLocked, let payload = deferredNotificationPayload else {
            return
        }
        deferredNotificationPayload = nil
        applyNotificationPayload(payload)
    }

    func consumeChatDirective(id: UUID) {
        if pendingChatDirective?.id == id {
            pendingChatDirective = nil
        }
    }

    func clearDeliveredNotifications(for route: ChatRoute) {
        let targetThread = route.id

        UNUserNotificationCenter.current().getDeliveredNotifications { notifications in
            let identifiers = notifications.compactMap { notification -> String? in
                let content = notification.request.content

                if content.threadIdentifier == targetThread {
                    return notification.request.identifier
                }
                if let payload = PushNotificationPayload.resolve(from: content.userInfo),
                   payload.route == route {
                    return notification.request.identifier
                }

                return nil
            }

            if !identifiers.isEmpty {
                UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: identifiers)
            }
        }
    }

    private func applyNotificationPayload(_ payload: PushNotificationPayload) {
        guard let host = host(for: payload.hostId) else {
            return
        }

        showingSettings = false
        showingPairing = false
        newSessionHostId = nil

        if !host.status.isOnline {
            retryHost(payload.hostId)
        }

        pendingChatDirective = ChatNotificationDirective(
            route: payload.route,
            kind: payload.kind
        )
        openChat(hostId: payload.hostId, chatId: payload.chatId)
    }

    func reloadAllSnapshots() {
        guard core != nil else { return }
        pendingFullReload = true
        scheduleSnapshotReload()
    }

    func reloadHostData(hostId: String) {
        guard core != nil else { return }
        pendingHostReloadIds.insert(hostId)
        pendingFeedReload = true
        scheduleSnapshotReload()
    }

    func reloadFeed() {
        guard core != nil else { return }
        pendingFeedReload = true
        scheduleSnapshotReload()
    }

    private func scheduleSnapshotReload() {
        guard snapshotReloadTask == nil, let core else { return }

        snapshotReloadTask = Task { [weak self] in
            while let self {
                let runFull = self.pendingFullReload
                let hostIds = self.pendingHostReloadIds
                let runFeed = self.pendingFeedReload

                guard runFull || !hostIds.isEmpty || runFeed else {
                    break
                }

                self.pendingFullReload = false
                self.pendingHostReloadIds.removeAll(keepingCapacity: true)
                self.pendingFeedReload = false

                if runFull {
                    let loaded = await Task.detached(priority: .userInitiated) {
                        let latestHosts = decodeJsonOrLog(
                            [PairedHostRecordView].self,
                            from: core.pairedHostsJson(),
                            context: "pairedHosts"
                        ) ?? []

                        var nextWorkspaces: [String: [WorkspaceRecord]] = [:]
                        var nextProviders: [String: [ProviderRecord]] = [:]
                        var nextChats: [String: [ChatSummaryRecord]] = [:]
                        var nextBots: [String: [BotRecord]] = [:]

                        for host in latestHosts {
                            nextWorkspaces[host.hostId] = core.workspaces(hostId: host.hostId)
                            nextProviders[host.hostId] = core.providers(hostId: host.hostId)
                            nextChats[host.hostId] = core.chats(hostId: host.hostId)
                            nextBots[host.hostId] = core.bots(hostId: host.hostId)
                        }

                        let nextFeed = decodeJsonOrLog(
                            [FeedEntryRecord].self,
                            from: core.feedEntriesJson(),
                            context: "feedEntries"
                        ) ?? []

                        return (latestHosts, nextWorkspaces, nextProviders, nextChats, nextBots, nextFeed)
                    }.value

                    let sortedHosts = self.orderedHosts(loaded.0)
                    if self.hosts != sortedHosts { self.hosts = sortedHosts }
                    self.syncHomeTitleStatus()
                    if self.workspacesByHost != loaded.1 { self.workspacesByHost = loaded.1 }
                    if self.providersByHost != loaded.2 { self.providersByHost = loaded.2 }
                    if self.chatsByHost != loaded.3 { self.chatsByHost = loaded.3 }
                    if self.botsByHost != loaded.4 { self.botsByHost = loaded.4 }
                    if self.feedEntries != loaded.5 { self.feedEntries = loaded.5 }
                    if !self.hasAnyBotsSupport && self.rootTab == .bots {
                        self.rootTab = .chats
                    }

                    self.syncPushRegistrations()
                } else {
                    let loaded = await Task.detached(priority: .userInitiated) {
                        var updatedWorkspaces: [String: [WorkspaceRecord]] = [:]
                        var updatedProviders: [String: [ProviderRecord]] = [:]
                        var updatedChats: [String: [ChatSummaryRecord]] = [:]
                        var updatedBots: [String: [BotRecord]] = [:]

                        for hostId in hostIds {
                            updatedWorkspaces[hostId] = core.workspaces(hostId: hostId)
                            updatedProviders[hostId] = core.providers(hostId: hostId)
                            updatedChats[hostId] = core.chats(hostId: hostId)
                            updatedBots[hostId] = core.bots(hostId: hostId)
                        }

                        let nextFeed: [FeedEntryRecord]? = runFeed
                            ? (decodeJsonOrLog(
                                [FeedEntryRecord].self,
                                from: core.feedEntriesJson(),
                                context: "feedEntries"
                            ) ?? [])
                            : nil

                        return (updatedWorkspaces, updatedProviders, updatedChats, updatedBots, nextFeed)
                    }.value

                    for (hostId, list) in loaded.0 where self.workspacesByHost[hostId] != list {
                        self.workspacesByHost[hostId] = list
                    }

                    for (hostId, list) in loaded.1 where self.providersByHost[hostId] != list {
                        self.providersByHost[hostId] = list
                    }

                    for (hostId, list) in loaded.2 where self.chatsByHost[hostId] != list {
                        self.chatsByHost[hostId] = list
                    }

                    for (hostId, list) in loaded.3 where self.botsByHost[hostId] != list {
                        self.botsByHost[hostId] = list
                    }

                    if let nextFeed = loaded.4, self.feedEntries != nextFeed {
                        self.feedEntries = nextFeed
                    }

                    if !self.hasAnyBotsSupport && self.rootTab == .bots {
                        self.rootTab = .chats
                    }
                }
            }

            self?.snapshotReloadTask = nil
        }
    }

    func refreshAll() {
        core?.refreshAll()
    }

    func retryHost(_ hostId: String) {
        core?.retryHost(hostId: hostId)
    }

    func pair(uri: String) async throws -> PairedHostRecordView {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.pairJson(uri: uri)
        }.value

        guard let data = json.data(using: .utf8) else {
            throw MobileError.Internal(message: tr("Invalid pairing response."))
        }

        let record = try JSONDecoder().decode(PairedHostRecordView.self, from: data)
        reloadAllSnapshots()

        return record
    }

    func forgetHost(_ hostId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.forgetHost(hostId: hostId)
        }.value
        PushKeys.remove(for: hostId)
        clearPushHostState(for: hostId)
        hostOrder.removeAll { $0 == hostId }
        UserDefaults.standard.set(hostOrder, forKey: Keys.hostOrder)

        if selectedRoute?.hostId == hostId {
            selectedRoute = nil
        }
        if pendingChatDirective?.route.hostId == hostId {
            pendingChatDirective = nil
        }
        if deferredNotificationPayload?.hostId == hostId {
            deferredNotificationPayload = nil
        }

        reloadAllSnapshots()
    }

    func moveHosts(fromOffsets source: IndexSet, toOffset destination: Int) {
        var reordered = hosts
        reordered.move(fromOffsets: source, toOffset: destination)
        guard reordered != hosts else { return }
        hosts = reordered
        let ids = reordered.map(\.hostId)
        hostOrder = ids
        UserDefaults.standard.set(ids, forKey: Keys.hostOrder)
    }

    private func orderedHosts(_ incoming: [PairedHostRecordView]) -> [PairedHostRecordView] {
        guard !hostOrder.isEmpty else { return incoming }

        var rankById: [String: Int] = [:]
        rankById.reserveCapacity(hostOrder.count)

        for (index, id) in hostOrder.enumerated() where rankById[id] == nil {
            rankById[id] = index
        }

        return incoming.enumerated().sorted { lhs, rhs in
            let leftRank = rankById[lhs.element.hostId]
            let rightRank = rankById[rhs.element.hostId]

            switch (leftRank, rightRank) {
            case let (l?, r?):
                return l < r
            case (_?, nil):
                return true
            case (nil, _?):
                return false
            case (nil, nil):
                return lhs.offset < rhs.offset
            }
        }.map(\.element)
    }

    func renameHost(_ hostId: String, name: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.renameHost(hostId: hostId, name: name)
        }.value
        reloadAllSnapshots()
    }

    func createChat(
        hostId: String,
        workspaceId: String,
        providerId: String,
        title: String? = nil
    ) async throws -> ChatSummaryRecord {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let summary = try await Task.detached(priority: .userInitiated) {
            try core.createChat(
                hostId: hostId,
                workspaceId: workspaceId,
                providerId: providerId,
                title: title
            )
        }.value

        reloadHostData(hostId: hostId)

        return summary
    }

    func renameChat(hostId: String, chatId: String, title: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.renameChat(hostId: hostId, chatId: chatId, title: title)
        }.value
    }

    func hibernateChat(hostId: String, chatId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.hibernateChat(hostId: hostId, chatId: chatId)
        }.value
    }

    func closeChat(hostId: String, chatId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.closeChat(hostId: hostId, chatId: chatId)
        }.value
        let closedRoute = ChatRoute(hostId: hostId, chatId: chatId)

        if selectedRoute == closedRoute {
            selectedRoute = nil
        }
        if pendingChatDirective?.route == closedRoute {
            pendingChatDirective = nil
        }
    }

    func archiveChat(hostId: String, chatId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.archiveChat(hostId: hostId, chatId: chatId)
        }.value
        let archivedRoute = ChatRoute(hostId: hostId, chatId: chatId)

        if selectedRoute == archivedRoute {
            selectedRoute = nil
        }
        if pendingChatDirective?.route == archivedRoute {
            pendingChatDirective = nil
        }
    }

    func unarchiveChat(hostId: String, chatId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.unarchiveChat(hostId: hostId, chatId: chatId)
        }.value
    }

    func deleteChat(hostId: String, chatId: String) async throws {
        guard let core else { return }
        try await Task.detached(priority: .userInitiated) {
            try core.deleteChat(hostId: hostId, chatId: chatId)
        }.value
        let deletedRoute = ChatRoute(hostId: hostId, chatId: chatId)

        if selectedRoute == deletedRoute {
            selectedRoute = nil
        }
        if pendingChatDirective?.route == deletedRoute {
            pendingChatDirective = nil
        }

        reloadHostData(hostId: hostId)
    }

    func openBotHomeChat(hostId: String, botId: String) async throws -> ChatSummaryRecord {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let summary = try await Task.detached(priority: .userInitiated) {
            try core.openBotHomeChat(hostId: hostId, botId: botId)
        }.value

        if var list = botsByHost[hostId],
           let idx = list.firstIndex(where: { $0.botId == botId }),
           list[idx].homeChatId != summary.chatId {
            list[idx].homeChatId = summary.chatId
            botsByHost[hostId] = list
        }

        return summary
    }

    func setBotPaused(hostId: String, botId: String, paused: Bool) async throws -> BotRecord {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let updated = try await Task.detached(priority: .userInitiated) {
            try core.setBotPaused(hostId: hostId, botId: botId, paused: paused)
        }.value

        if var list = botsByHost[hostId],
           let idx = list.firstIndex(where: { $0.botId == botId }),
           list[idx] != updated {
            list[idx] = updated
            botsByHost[hostId] = list
        }

        return updated
    }

    func fetchBotDetail(hostId: String, botId: String) async throws -> RemoteBotDetailPayload {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botDetailJson(hostId: hostId, botId: botId)
        }.value

        return try decodeRpcPayload(RemoteBotDetailPayload.self, from: json, context: "botDetail")
    }

    func fetchBotItemDetail(hostId: String, itemId: String) async throws -> RemoteBotItemDetailPayload {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botGetItemDetailJson(hostId: hostId, itemId: itemId)
        }.value

        return try decodeRpcPayload(RemoteBotItemDetailPayload.self, from: json, context: "botItemDetail")
    }

    func fetchBotAutomationDetail(
        hostId: String,
        automationId: String
    ) async throws -> RemoteBotAutomationSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botGetAutomationDetailJson(hostId: hostId, automationId: automationId)
        }.value

        return try decodeRpcPayload(
            RemoteBotAutomationSummary.self,
            from: json,
            context: "botAutomationDetail"
        )
    }

    func fetchBotRunDetail(
        hostId: String,
        runId: String
    ) async throws -> RemoteBotAutomationRunSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botGetRunDetailJson(hostId: hostId, runId: runId)
        }.value

        return try decodeRpcPayload(
            RemoteBotAutomationRunSummary.self,
            from: json,
            context: "botRunDetail"
        )
    }

    func fetchBotFilesMeta(hostId: String, botId: String) async throws -> RemoteBotFilesMetaPayload {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botGetFilesMetaJson(hostId: hostId, botId: botId)
        }.value

        return try decodeRpcPayload(RemoteBotFilesMetaPayload.self, from: json, context: "botFilesMeta")
    }

    func readBotFile(
        hostId: String,
        botId: String,
        file: RemoteBotFileKind
    ) async throws -> RemoteBotFilePayload {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let fileRaw = file.rawValue

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botReadFileJson(hostId: hostId, botId: botId, file: fileRaw)
        }.value

        return try decodeRpcPayload(RemoteBotFilePayload.self, from: json, context: "botReadFile")
    }

    func fetchProviderModels(
        hostId: String,
        providerId: String? = nil
    ) async throws -> RemoteProviderModelsPayload {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.providerGetModelsJson(hostId: hostId, providerId: providerId)
        }.value

        return try decodeRpcPayload(RemoteProviderModelsPayload.self, from: json, context: "providerModels")
    }

    func loadMoreChats(hostId: String, limit: UInt32? = nil) async throws -> Bool {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        return try await Task.detached(priority: .userInitiated) {
            try core.loadMoreChats(hostId: hostId, limit: limit)
        }.value
    }

    func answerBotItem(
        hostId: String,
        itemId: String,
        answerText: String,
        expectedVersion: UInt64?
    ) async throws -> RemoteBotItemSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botAnswerItemJson(
                hostId: hostId,
                itemId: itemId,
                answerText: answerText,
                expectedVersion: expectedVersion
            )
        }.value

        return try decodeRpcPayload(RemoteBotItemSummary.self, from: json, context: "botAnswerItem")
    }

    func updateBotItemStatus(
        hostId: String,
        itemId: String,
        status: BotItemStatus,
        expectedVersion: UInt64?
    ) async throws -> RemoteBotItemSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let statusRaw = status.rawValue

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botUpdateItemStatusJson(
                hostId: hostId,
                itemId: itemId,
                status: statusRaw,
                expectedVersion: expectedVersion
            )
        }.value

        return try decodeRpcPayload(RemoteBotItemSummary.self, from: json, context: "botUpdateItemStatus")
    }

    func setBotAutomationEnabled(
        hostId: String,
        automationId: String,
        enabled: Bool
    ) async throws -> RemoteBotAutomationSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botSetAutomationEnabledJson(
                hostId: hostId,
                automationId: automationId,
                enabled: enabled
            )
        }.value

        return try decodeRpcPayload(
            RemoteBotAutomationSummary.self,
            from: json,
            context: "botSetAutomationEnabled"
        )
    }

    func runBotAutomationNow(
        hostId: String,
        automationId: String
    ) async throws -> RemoteBotAutomationRunSummary {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.botRunAutomationNowJson(hostId: hostId, automationId: automationId)
        }.value

        return try decodeRpcPayload(
            RemoteBotAutomationRunSummary.self,
            from: json,
            context: "botRunAutomationNow"
        )
    }

    func cancelBotAutomationRun(hostId: String, runId: String) async throws -> Bool {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        return try await Task.detached(priority: .userInitiated) {
            try core.botCancelAutomationRun(hostId: hostId, runId: runId)
        }.value
    }

    func fsListDir(
        hostId: String,
        workspaceId: String,
        relativePath: String = ""
    ) async throws -> RemoteFsListResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.fsListDirJson(
                hostId: hostId,
                workspaceId: workspaceId,
                relativePath: relativePath.isEmpty ? nil : relativePath,
                showHidden: false
            )
        }.value

        return try decodeRpcPayload(RemoteFsListResponse.self, from: json, context: "fsListDir")
    }

    func fsReadText(
        hostId: String,
        workspaceId: String,
        relativePath: String,
        maxBytes: UInt32? = nil,
        offsetBytes: UInt64? = nil
    ) async throws -> RemoteFsReadTextResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.fsReadTextJson(
                hostId: hostId,
                workspaceId: workspaceId,
                relativePath: relativePath,
                maxBytes: maxBytes,
                offsetBytes: offsetBytes
            )
        }.value

        return try decodeRpcPayload(RemoteFsReadTextResponse.self, from: json, context: "fsReadText")
    }

    func fsWriteText(
        hostId: String,
        workspaceId: String,
        relativePath: String,
        content: String,
        expectedSha256: String?
    ) async throws -> RemoteFsWriteTextResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.fsWriteTextJson(
                hostId: hostId,
                workspaceId: workspaceId,
                relativePath: relativePath,
                content: content,
                expectedSha256: expectedSha256
            )
        }.value

        return try decodeRpcPayload(RemoteFsWriteTextResponse.self, from: json, context: "fsWriteText")
    }

    func fsMkdir(hostId: String, workspaceId: String, relativePath: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.fsMkdir(
                hostId: hostId,
                workspaceId: workspaceId,
                relativePath: relativePath
            )
        }.value
    }

    func fsDelete(
        hostId: String,
        workspaceId: String,
        relativePath: String,
        permanent: Bool? = false
    ) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.fsDelete(
                hostId: hostId,
                workspaceId: workspaceId,
                relativePath: relativePath,
                permanent: permanent
            )
        }.value
    }

    func workspaceGitStatus(
        hostId: String,
        workspaceId: String
    ) async throws -> RemoteGitStatusResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.workspaceGitStatusJson(hostId: hostId, workspaceId: workspaceId)
        }.value

        return try decodeRpcPayload(RemoteGitStatusResponse.self, from: json, context: "gitStatus")
    }

    func workspaceGitDiff(
        hostId: String,
        workspaceId: String,
        path: String?,
        staged: Bool?,
        maxBytes: UInt32? = nil,
        offsetBytes: UInt64? = nil
    ) async throws -> RemoteGitDiffResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.workspaceGitDiffJson(
                hostId: hostId,
                workspaceId: workspaceId,
                path: path,
                staged: staged,
                maxBytes: maxBytes,
                offsetBytes: offsetBytes
            )
        }.value

        return try decodeRpcPayload(RemoteGitDiffResponse.self, from: json, context: "gitDiff")
    }

    func workspaceGitBranches(
        hostId: String,
        workspaceId: String
    ) async throws -> RemoteGitBranchesResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.workspaceGitBranchesJson(hostId: hostId, workspaceId: workspaceId)
        }.value

        return try decodeRpcPayload(RemoteGitBranchesResponse.self, from: json, context: "gitBranches")
    }

    func workspaceGitAction(
        hostId: String,
        workspaceId: String,
        action: String,
        paths: [String] = [],
        message: String? = nil,
        branch: String? = nil
    ) async throws -> RemoteGitActionResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.workspaceGitActionJson(
                hostId: hostId,
                workspaceId: workspaceId,
                action: action,
                paths: paths,
                message: message,
                branch: branch
            )
        }.value

        return try decodeRpcPayload(RemoteGitActionResponse.self, from: json, context: "gitAction")
    }

    func chatsSearch(
        hostId: String,
        query: String,
        workspaceId: String? = nil,
        limit: UInt32? = 30
    ) async throws -> RemoteGlobalSearchResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.chatsSearchJson(
                hostId: hostId,
                query: query,
                workspaceId: workspaceId,
                limit: limit
            )
        }.value

        return try decodeRpcPayload(RemoteGlobalSearchResponse.self, from: json, context: "chatsSearch")
    }

    func workbenchDiagnostics(hostId: String) async throws -> RemoteWorkbenchDiagnosticsResponse {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.workbenchDiagnosticsJson(hostId: hostId)
        }.value

        return try decodeRpcPayload(
            RemoteWorkbenchDiagnosticsResponse.self,
            from: json,
            context: "workbenchDiagnostics"
        )
    }

    func mcpServerList(hostId: String) async throws -> [RemoteMcpServerItem] {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.mcpServerListJson(hostId: hostId, workspaceId: nil)
        }.value

        return try decodeRpcPayload([RemoteMcpServerItem].self, from: json, context: "mcpServerList")
    }

    func mcpServerDelete(hostId: String, serverId: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.mcpServerDelete(hostId: hostId, serverId: serverId)
        }.value
    }

    func remotePeersList(hostId: String) async throws -> [RemotePairedPeerItem] {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        let json = try await Task.detached(priority: .userInitiated) {
            try core.remotePeersListJson(hostId: hostId)
        }.value

        return try decodeRpcPayload([RemotePairedPeerItem].self, from: json, context: "remotePeersList")
    }

    func remotePeerSetReadOnly(hostId: String, deviceId: String, readOnly: Bool) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.remotePeerSetReadOnly(hostId: hostId, deviceId: deviceId, readOnly: readOnly)
        }.value
    }

    func remotePeerRevoke(hostId: String, deviceId: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.remotePeerRevoke(hostId: hostId, deviceId: deviceId)
        }.value
    }

    func workspaceAdd(hostId: String, name: String, rootPath: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        _ = try await Task.detached(priority: .userInitiated) {
            try core.workspaceAddJson(
                hostId: hostId,
                name: name,
                rootPath: rootPath,
                defaultProviderId: nil
            )
        }.value

        reloadHostData(hostId: hostId)
    }

    func workspaceRemove(hostId: String, workspaceId: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        try await Task.detached(priority: .userInitiated) {
            try core.workspaceRemove(hostId: hostId, workspaceId: workspaceId, keepData: true)
        }.value
        reloadHostData(hostId: hostId)
    }

    func providerSetEnabled(hostId: String, providerId: String, enabled: Bool) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        _ = try await Task.detached(priority: .userInitiated) {
            try core.providerSetEnabledJson(hostId: hostId, providerId: providerId, enabled: enabled)
        }.value
        reloadHostData(hostId: hostId)
    }

    func providerProbe(hostId: String, providerId: String) async throws {
        guard let core else {
            throw MobileError.Internal(message: tr("Core is not initialized."))
        }

        _ = try await Task.detached(priority: .userInitiated) {
            try core.providerProbeJson(hostId: hostId, providerId: providerId)
        }.value
    }

    private func decodeRpcPayload<T: Decodable>(
        _ type: T.Type,
        from json: String,
        context: String
    ) throws -> T {
        guard let data = json.data(using: .utf8) else {
            throw MobileError.Internal(message: tr("Invalid response payload."))
        }

        do {
            return try JSONDecoder().decode(type, from: data)
        } catch {
            throw MobileError.Internal(message: "\(context): \(error.localizedDescription)")
        }
    }

    func quickRespondPermission(
        hostId: String,
        chatId: String,
        requestId: String,
        optionId: String?
    ) async throws {
        guard let core else { return }

        try await Task.detached(priority: .userInitiated) {
            try core.quickRespondPermission(
                hostId: hostId,
                chatId: chatId,
                requestId: requestId,
                optionId: optionId
            )
        }.value
    }

    func quickReviewArtifact(
        hostId: String,
        chatId: String,
        artifactId: String,
        action: ArtifactAction
    ) async throws {
        guard let core else { return }

        try await Task.detached(priority: .userInitiated) {
            try core.quickReviewArtifact(
                hostId: hostId,
                chatId: chatId,
                artifactId: artifactId,
                action: action
            )
        }.value
    }

    func requestNotificationPermission() {
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { granted, _ in
            Task { @MainActor in
                self.refreshNotificationAuthorization()
                if granted {
                    UIApplication.shared.registerForRemoteNotifications()
                }
            }
        }
    }

    func refreshNotificationAuthorization() {
        UNUserNotificationCenter.current().getNotificationSettings { settings in
            Task { @MainActor in
                self.pushAuthorizationStatus = settings.authorizationStatus
                if settings.authorizationStatus == .authorized
                    || settings.authorizationStatus == .provisional {
                    UIApplication.shared.registerForRemoteNotifications()
                }
            }
        }
    }

    func didReceiveAPNsToken(_ tokenData: Data) {
        let newTokenHex = tokenData.map { String(format: "%02x", $0) }.joined()
        let tokenChanged = apnsTokenHex != newTokenHex
        apnsTokenHex = newTokenHex

        if tokenChanged {
            syncedPushHosts.removeAll()
            unregisteredPushHosts.removeAll()
            inFlightPushHosts.removeAll()
            failedPushPlans.removeAll()
            pushRetryAttempts.removeAll()
            pushNextRetryAtMs.removeAll()

            for task in pushRetryTasks.values {
                task.cancel()
            }

            pushRetryTasks.removeAll()
        }

        syncPushRegistrations()
    }

    func enabledPushKinds() -> [PushType] {
        var kinds: [PushType] = []
        if pushTurnFinished { kinds.append(.turnFinished) }
        if pushTurnFailed { kinds.append(.turnFailed) }
        if pushApprovalNeeded { kinds.append(.approvalNeeded) }
        if pushQuestionAsked { kinds.append(.questionAsked) }
        if pushArtifactReviewNeeded { kinds.append(.artifactReviewNeeded) }

        return kinds
    }

    func syncPushRegistrations() {
        guard let core, let token = apnsTokenHex, !token.isEmpty else { return }
        let kinds = enabledPushKinds()
        let environment = Self.resolvePushEnvironment()
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1000)
        let onlineHostIds = Set(hosts.filter { $0.status.isOnline }.map(\.hostId))

        // Clear cached sync state for offline hosts so reconnecting always re-syncs
        // (self-healing if the desktop host cleared an expired registration).
        let trackedHostIds = Set(syncedPushHosts.keys)
            .union(unregisteredPushHosts)
            .union(inFlightPushHosts.keys)
            .union(failedPushPlans.keys)
            .union(pushRetryTasks.keys)
            .union(pushRetryAttempts.keys)
            .union(pushNextRetryAtMs.keys)

        for hostId in trackedHostIds where !onlineHostIds.contains(hostId) {
            clearPushHostState(for: hostId)
        }

        for host in hosts where host.status.isOnline {
            let hostId = host.hostId
            let candidates = candidatePushRelayUrls(
                relayUrl: host.relayUrl,
                fallbackUrls: host.relayFallbackUrls
            )
            let configuredEndpoint = configuredPushEndpoint()
            guard configuredEndpoint != nil || !candidates.isEmpty else { continue }

            let relayUrls = configuredEndpoint.map { [$0] } ?? candidates

            let desiredFingerprint: String? = kinds.isEmpty
                ? nil
                : computePushFingerprint(
                    token: token,
                    kinds: kinds,
                    environment: environment,
                    relayUrls: relayUrls
                )

            let lastRegistered: String? = syncedPushHosts[hostId]
                ?? (PushKeys.rawKey(for: hostId) != nil && !unregisteredPushHosts.contains(hostId) ? "stored" : nil)

            let rawPlan = Self.evaluatePushPlan(
                desiredFingerprint: desiredFingerprint,
                lastRegisteredFingerprint: lastRegistered,
                isOnline: host.status.isOnline,
                nextRetryAtMs: nil,
                nowMs: nowMs
            )

            guard rawPlan != .noOp, inFlightPushHosts[hostId] != rawPlan else {
                continue
            }

            let plan: PushRegistrationPlan

            if failedPushPlans[hostId] == rawPlan {
                let attempt = pushRetryAttempts[hostId, default: 0]
                guard attempt < Self.maxPushAutoRetries else { continue }

                plan = Self.evaluatePushPlan(
                    desiredFingerprint: desiredFingerprint,
                    lastRegisteredFingerprint: lastRegistered,
                    isOnline: host.status.isOnline,
                    nextRetryAtMs: pushNextRetryAtMs[hostId],
                    nowMs: nowMs
                )
            } else {
                failedPushPlans.removeValue(forKey: hostId)
                pushRetryAttempts.removeValue(forKey: hostId)
                pushNextRetryAtMs.removeValue(forKey: hostId)
                plan = rawPlan
            }

            switch plan {
            case .noOp, .unknown:
                continue
            case .unregister:
                pushRetryTasks.removeValue(forKey: hostId)?.cancel()
                inFlightPushHosts[hostId] = plan

                Task { @MainActor [weak self] in
                    let succeeded = await Task.detached {
                        (try? core.unregisterPush(hostId: hostId)) != nil
                    }.value
                    self?.finishPushSync(hostId: hostId, plan: plan, succeeded: succeeded)
                }
            case .register:
                guard let keyBase64 = PushKeys.key(for: hostId) else { continue }
                pushRetryTasks.removeValue(forKey: hostId)?.cancel()
                inFlightPushHosts[hostId] = plan

                Task { @MainActor [weak self] in
                    let succeeded = await Task.detached {
                        guard let endpoint = await Self.resolvePushEndpoint(
                            configuredEndpoint: configuredEndpoint,
                            relayUrls: candidates
                        ) else {
                            return false
                        }

                        let registration = PushRegistrationRecord(
                            endpoint: endpoint,
                            token: token,
                            environment: environment,
                            keyBase64: keyBase64,
                            pushTypes: kinds
                        )

                        return (try? core.registerPush(hostId: hostId, registration: registration)) != nil
                    }.value
                    self?.finishPushSync(hostId: hostId, plan: plan, succeeded: succeeded)
                }
            }
        }
    }

    private func clearPushHostState(for hostId: String) {
        syncedPushHosts.removeValue(forKey: hostId)
        unregisteredPushHosts.remove(hostId)
        inFlightPushHosts.removeValue(forKey: hostId)
        failedPushPlans.removeValue(forKey: hostId)
        pushRetryTasks.removeValue(forKey: hostId)?.cancel()
        pushRetryAttempts.removeValue(forKey: hostId)
        pushNextRetryAtMs.removeValue(forKey: hostId)
    }

    private func finishPushSync(hostId: String, plan: PushRegistrationPlan, succeeded: Bool) {
        guard inFlightPushHosts[hostId] == plan else { return }
        inFlightPushHosts.removeValue(forKey: hostId)

        if succeeded {
            failedPushPlans.removeValue(forKey: hostId)
            pushRetryAttempts.removeValue(forKey: hostId)
            pushNextRetryAtMs.removeValue(forKey: hostId)
            pushRetryTasks.removeValue(forKey: hostId)?.cancel()

            switch plan {
            case .register(let fingerprint):
                syncedPushHosts[hostId] = fingerprint
                unregisteredPushHosts.remove(hostId)
            case .unregister:
                syncedPushHosts.removeValue(forKey: hostId)
                unregisteredPushHosts.insert(hostId)
            case .noOp, .unknown:
                break
            }
        } else {
            if case .register = plan {
                syncedPushHosts.removeValue(forKey: hostId)
            }
            failedPushPlans[hostId] = plan
            schedulePushSyncRetry(for: hostId)
        }
    }

    private func schedulePushSyncRetry(for hostId: String) {
        let attempt = pushRetryAttempts[hostId, default: 0]
        guard attempt < Self.maxPushAutoRetries else { return }
        let delayMs = pushRetryDelayMs(attempt: attempt)
        pushRetryAttempts[hostId] = attempt + 1
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1000)
        pushNextRetryAtMs[hostId] = nowMs + delayMs
        pushRetryTasks[hostId]?.cancel()

        pushRetryTasks[hostId] = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(delayMs))
            guard !Task.isCancelled, let self else { return }
            self.pushRetryTasks.removeValue(forKey: hostId)
            self.pushNextRetryAtMs.removeValue(forKey: hostId)
            self.syncPushRegistrations()
        }
    }

    private static func evaluatePushPlan(
        desiredFingerprint: String?,
        lastRegisteredFingerprint: String?,
        isOnline: Bool,
        nextRetryAtMs: UInt64?,
        nowMs: UInt64
    ) -> PushRegistrationPlan {
        guard let rawJson = try? planPushRegistrationJson(
            desiredFingerprint: desiredFingerprint,
            lastRegisteredFingerprint: lastRegisteredFingerprint,
            isOnline: isOnline,
            nextRetryAtMs: nextRetryAtMs,
            nowMs: nowMs
        ) else {
            return .noOp
        }

        return decodeJsonOrLog(
            PushRegistrationPlan.self,
            from: rawJson,
            context: "pushRegistrationPlan"
        ) ?? .noOp
    }

    private static func resolvePushEnvironment() -> PushEnvironment {
        if let profileUrl = Bundle.main.url(forResource: "embedded", withExtension: "mobileprovision"),
           let raw = try? Data(contentsOf: profileUrl),
           let plistStart = raw.range(of: Data("<?xml".utf8)) ?? raw.range(of: Data("<plist".utf8)),
           let plistEnd = raw.range(of: Data("</plist>".utf8), in: plistStart.lowerBound..<raw.endIndex)
        {
            let plistData = raw.subdata(in: plistStart.lowerBound..<plistEnd.upperBound)

            if let plist = try? PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any],
               let entitlements = plist["Entitlements"] as? [String: Any],
               let apsEnv = entitlements["aps-environment"] as? String
            {
                return apsEnv == "development" ? .sandbox : .production
            }
        }

        #if DEBUG
        return .sandbox
        #else
        return .production
        #endif
    }

    private func configuredPushEndpoint() -> String? {
        guard let configured = Bundle.main.object(forInfoDictionaryKey: "NMDPushEndpoint") as? String else {
            return nil
        }
        let trimmed = configured.trimmingCharacters(in: .whitespacesAndNewlines)
        return (!trimmed.isEmpty && trimmed.hasPrefix("https://")) ? trimmed : nil
    }

    private static func buildPushUrl(from relayUrl: String, path: String) -> URL? {
        guard let components = URLComponents(string: relayUrl) else {
            return nil
        }

        var pushComponents = URLComponents()
        pushComponents.scheme = components.scheme == "ws" ? "http" : "https"
        pushComponents.host = components.host
        pushComponents.port = components.port
        pushComponents.path = path

        return pushComponents.url
    }

    private static func resolvePushEndpoint(
        configuredEndpoint: String?,
        relayUrls: [String]
    ) async -> String? {
        if let configuredEndpoint {
            return configuredEndpoint
        }
        guard let first = relayUrls.first else {
            return nil
        }
        if relayUrls.count == 1 {
            return buildPushUrl(from: first, path: "/v4/push")?.absoluteString
        }

        struct HealthCapabilities: Decodable {
            let apns: Bool?
        }

        struct HealthResponse: Decodable {
            let capabilities: HealthCapabilities?
        }

        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 3
        let session = URLSession(configuration: config)
        defer { session.finishTasksAndInvalidate() }

        for candidate in relayUrls {
            guard let healthUrl = buildPushUrl(from: candidate, path: "/health"),
                  let pushUrl = buildPushUrl(from: candidate, path: "/v4/push") else {
                continue
            }
            if let (data, resp) = try? await session.data(from: healthUrl),
               let http = resp as? HTTPURLResponse,
               (200..<300).contains(http.statusCode),
               let parsed = decodeJsonOrLog(HealthResponse.self, from: data, context: "relayHealth")
            {
                if parsed.capabilities?.apns == false {
                    continue
                }
                return pushUrl.absoluteString
            }
        }

        return nil
    }

    private func startCore() {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        let stateDir = appSupport.appendingPathComponent("NiuMaDev", isDirectory: true)
        try? FileManager.default.createDirectory(at: stateDir, withIntermediateDirectories: true)
        let bridge = CoreObserverBridge(model: self)
        self.observerBridge = bridge
        let platform = UIDevice.current.userInterfaceIdiom == .pad
            ? RemoteDevicePlatform.ipados.rawValue
            : RemoteDevicePlatform.ios.rawValue
        let deviceName = UIDevice.current.name
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "3.0.0"

        do {
            let core = try MobileCore(
                stateDir: stateDir.path,
                deviceName: deviceName,
                platform: platform,
                appVersion: version,
                observer: bridge
            )
            core.setNetworkMode(mode: networkMode)
            self.core = core
            reloadAllSnapshots()
        } catch let error as MobileError {
            bootError = error.friendlyMessage
        } catch {
            bootError = error.localizedDescription
        }
    }

    private func startNetworkMonitor() {
        pathMonitor.pathUpdateHandler = { [weak self] path in
            let interfaces = path.availableInterfaces
                .map { "\($0.name):\($0.type)" }
                .sorted()
                .joined(separator: ",")
            let fingerprint = "\(path.status)|\(interfaces)|\(path.isExpensive)|\(path.isConstrained)"

            Task { @MainActor in
                guard let self else { return }

                // Skip the initial snapshot emitted on monitor startup and duplicate updates
                // so active dials and Relay sessions are not disturbed without a real path change.
                if let previous = self.lastNetworkFingerprint {
                    guard previous != fingerprint else { return }
                    self.lastNetworkFingerprint = fingerprint
                    self.core?.networkChanged()
                } else {
                    self.lastNetworkFingerprint = fingerprint
                }
            }
        }

        pathMonitor.start(queue: pathQueue)
    }

    private func beginBriefBackgroundTask() {
        endBackgroundTaskIfNeeded()

        backgroundTaskId = UIApplication.shared.beginBackgroundTask(withName: "NiuMaDevGracefulFlush") { [weak self] in
            Task { @MainActor in
                self?.endBackgroundTaskIfNeeded()
            }
        }

        Task {
            try? await Task.sleep(for: .seconds(5))
            endBackgroundTaskIfNeeded()
        }
    }

    private func endBackgroundTaskIfNeeded() {
        guard backgroundTaskId != .invalid else { return }
        UIApplication.shared.endBackgroundTask(backgroundTaskId)
        backgroundTaskId = .invalid
    }

    private static func decodeJson<T: Decodable>(
        _ type: T.Type,
        from raw: String,
        context: String,
        fallback: T
    ) -> T {
        decodeJsonOrLog(type, from: raw, context: context) ?? fallback
    }

    private func networkModeRaw(_ mode: NetworkMode) -> String {
        switch mode {
        case .auto: "auto"
        case .relayOnly: "relay_only"
        case .lanOnly: "lan_only"
        }
    }

    private static func parseNetworkMode(_ raw: String?) -> NetworkMode {
        switch raw {
        case "relay_only": .relayOnly
        case "lan_only": .lanOnly
        default: .auto
        }
    }
}

private final class CoreObserverBridge: CoreObserver, @unchecked Sendable {
    private weak var model: AppModel?

    init(model: AppModel) {
        self.model = model
    }

    func hostsChanged() {
        Task { @MainActor [weak self] in
            self?.model?.reloadAllSnapshots()
        }
    }

    func hostDataChanged(hostId: String) {
        Task { @MainActor [weak self] in
            self?.model?.reloadHostData(hostId: hostId)
        }
    }

    func feedChanged() {
        Task { @MainActor [weak self] in
            self?.model?.reloadFeed()
        }
    }
}

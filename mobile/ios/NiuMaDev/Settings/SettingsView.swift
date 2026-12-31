import SwiftUI
import UIKit
import UserNotifications

import NiuMaDevCore

struct SettingsView: View {
    @Bindable var model: AppModel
    @Environment(\.dismiss) private var dismiss

    @State private var hostToRename: PairedHostRecordView?
    @State private var renameText = ""
    @State private var hostToForget: PairedHostRecordView?
    @State private var copiedDeviceId = false
    @State private var errorMessage: String?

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

                pairedComputersSection
                deviceIdentitySection
                notificationsSection
                agentPreferencesSection
                securitySection
                appearanceAndNetworkSection
                aboutAndLogsSection
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(tr("Settings"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .alert(
                tr("Rename Computer"),
                isPresented: Binding(
                    get: { hostToRename != nil },
                    set: { if !$0 { hostToRename = nil } }
                )
            ) {
                TextField(tr("Computer Name"), text: $renameText)
                Button(tr("Cancel"), role: .cancel) {
                    hostToRename = nil
                }

                Button(tr("Save")) {
                    if let host = hostToRename {
                        let trimmed = renameText.trimmingCharacters(in: .whitespacesAndNewlines)
                        hostToRename = nil

                        if !trimmed.isEmpty {
                            Task {
                                do {
                                    try await model.renameHost(host.hostId, name: trimmed)
                                } catch let err as MobileError {
                                    errorMessage = err.friendlyMessage
                                } catch {
                                    errorMessage = error.localizedDescription
                                }
                            }
                        }
                    }
                }
            }
            .confirmationDialog(
                tr("Forget Computer?"),
                isPresented: Binding(
                    get: { hostToForget != nil },
                    set: { if !$0 { hostToForget = nil } }
                ),
                titleVisibility: .visible
            ) {
                if let host = hostToForget {
                    Button(tr("Forget %@", host.hostName), role: .destructive) {
                        hostToForget = nil

                        Task {
                            do {
                                try await model.forgetHost(host.hostId)
                            } catch let err as MobileError {
                                errorMessage = err.friendlyMessage
                            } catch {
                                errorMessage = error.localizedDescription
                            }
                        }
                    }
                }

                Button(tr("Cancel"), role: .cancel) {
                    hostToForget = nil
                }
            } message: {
                Text(tr("You will need to scan a new pairing QR code to reconnect."))
            }
        }
    }

    private var pairedComputersSection: some View {
        Section {
            if model.hosts.isEmpty {
                Text(tr("No paired computers yet."))
                    .foregroundStyle(Theme.secondary)
            } else {
                let canReorder = model.hosts.count > 1

                ForEach(model.hosts) { host in
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(host.hostName)
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.ink)

                            HStack(spacing: 8) {
                                Text(host.formattedHostId)
                                    .font(Theme.mono(11))
                                Text("v\(host.appVersion)")
                                    .font(.caption2)
                            }
                            .foregroundStyle(Theme.secondary)
                        }

                        Spacer()

                        HostConnectionIndicator(status: host.status, size: 14)

                        if canReorder {
                            Image(systemName: "line.3.horizontal")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(Theme.tertiary)
                                .frame(width: 24, height: 28, alignment: .trailing)
                                .accessibilityLabel(tr("Reorder"))
                        }
                    }
                    .pairedHostDragItem(host.hostId, enabled: canReorder)
                    .swipeActions(edge: .trailing) {
                        Button(role: .destructive) {
                            hostToForget = host
                        } label: {
                            Label(tr("Forget"), systemImage: "trash")
                        }

                        if host.status.isOnline {
                            Button {
                                hostToRename = host
                                renameText = host.hostName
                            } label: {
                                Label(tr("Rename"), systemImage: "pencil")
                            }
                            .tint(Theme.accent)
                        }
                    }
                }
                .onMove { source, destination in
                    model.moveHosts(fromOffsets: source, toOffset: destination)
                }
            }

            Button {
                dismiss()
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
                    model.showingPairing = true
                }
            } label: {
                Label(tr("Pair Another Computer"), systemImage: "qrcode.viewfinder")
            }
        } header: {
            SectionLabel(tr("Paired Computers"))
        }
        .listRowBackground(Theme.card)
    }

    private var deviceIdentitySection: some View {
        Section {
            Button {
                UIPasteboard.general.string = model.formattedDeviceId
                copiedDeviceId = true
                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                    copiedDeviceId = false
                }
            } label: {
                HStack {
                    Text(tr("Device ID"))
                        .foregroundStyle(Theme.ink)
                    Spacer()
                    Text(copiedDeviceId ? tr("Copied") : model.formattedDeviceId)
                        .font(Theme.mono(13))
                        .foregroundStyle(copiedDeviceId ? Theme.online : Theme.secondary)
                }
            }
        } header: {
            SectionLabel(tr("This Device"))
        }
        .listRowBackground(Theme.card)
    }

    private var notificationsSection: some View {
        Section {
            HStack {
                Text(tr("Push Status"))

                Spacer()
                Text(pushStatusLabel)
                    .foregroundStyle(pushStatusColor)
            }

            if model.pushAuthorizationStatus == .notDetermined {
                Button(tr("Enable Push Notifications")) {
                    model.requestNotificationPermission()
                }
            } else if model.pushAuthorizationStatus == .denied {
                Button(tr("Open iOS Notification Settings")) {
                    if let url = URL(string: UIApplication.openSettingsURLString) {
                        UIApplication.shared.open(url)
                    }
                }
            }

            Toggle(tr("Turn Finished"), isOn: $model.pushTurnFinished)
            Toggle(tr("Turn Failed"), isOn: $model.pushTurnFailed)
            Toggle(tr("Approval Needed"), isOn: $model.pushApprovalNeeded)
            Toggle(tr("Question Asked"), isOn: $model.pushQuestionAsked)
            Toggle(tr("Plan Review Needed"), isOn: $model.pushArtifactReviewNeeded)
        } header: {
            SectionLabel(tr("Notifications"))
        } footer: {
            Text(tr("Push notifications are end-to-end encrypted with ChaCha20-Poly1305 and decrypted locally on this device."))
        }
        .listRowBackground(Theme.card)
    }

    private var agentPreferencesSection: some View {
        Section {
            HStack(spacing: 8) {
                Text(tr("Transcript Font Size"))
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
                Spacer(minLength: 4)

                if abs(model.transcriptFontSize - AppModel.defaultTranscriptFontSize) > 0.01 {
                    Button {
                        model.resetTranscriptFontSize()
                    } label: {
                        Image(systemName: "arrow.counterclockwise")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(tr("Reset Font Size"))
                    .accessibilityIdentifier("settings.fontSizeReset")
                }

                Text(formattedFontSize(model.transcriptFontSize))
                    .font(Theme.mono(13))
                    .foregroundStyle(Theme.secondary)
                    .frame(minWidth: 38, alignment: .trailing)

                Stepper(
                    "",
                    value: $model.transcriptFontSize,
                    in: AppModel.minTranscriptFontSize ... AppModel.maxTranscriptFontSize,
                    step: AppModel.transcriptFontSizeStep
                )
                .labelsHidden()
                .accessibilityIdentifier("settings.fontSizeStepper")
            }

            Toggle(tr("Monospaced Transcript"), isOn: $model.monospacedTranscript)
            Toggle(tr("Merge Provider Skills in / Menu"), isOn: $model.codexMergeSkills)
            Toggle(tr("Step-by-Step Questions"), isOn: $model.stepByStepQuestions)
        } header: {
            SectionLabel(tr("Agent"))
        }
        .listRowBackground(Theme.card)
    }

    private func formattedFontSize(_ size: Double) -> String {
        if size.truncatingRemainder(dividingBy: 1) == 0 {
            return "\(Int(size))pt"
        }
        return String(format: "%.1fpt", size)
    }

    private var securitySection: some View {
        Section {
            Toggle(
                model.lockManager.biometryLabel,
                isOn: Binding(
                    get: { model.lockManager.isEnabled },
                    set: { model.lockManager.isEnabled = $0 }
                )
            )
            .disabled(!model.lockManager.canUseBiometricsOrPasscode)
        } header: {
            SectionLabel(tr("Security"))
        } footer: {
            Text(tr("Require Face ID, Touch ID, or device passcode whenever returning to NiuMaDev."))
        }
        .listRowBackground(Theme.card)
    }

    private var appearanceAndNetworkSection: some View {
        Section {
            Picker(tr("Appearance"), selection: $model.appearance) {
                ForEach(AppAppearance.allCases) { item in
                    Text(item.label).tag(item)
                }
            }

            Picker(tr("Connection Path"), selection: $model.networkMode) {
                Text(tr("Auto (LAN + Relay)")).tag(NetworkMode.auto)
                Text(tr("Relay Only")).tag(NetworkMode.relayOnly)
                Text(tr("LAN Only")).tag(NetworkMode.lanOnly)
            }

            Picker(tr("Language"), selection: $model.language) {
                ForEach(AppLanguage.allCases) { item in
                    Text(item.label).tag(item)
                }
            }
        } header: {
            SectionLabel(tr("General"))
        }
        .listRowBackground(Theme.card)
    }

    private var aboutAndLogsSection: some View {
        Section {
            HStack {
                Text(tr("Version"))

                Spacer()
                Text(model.appVersion)
                    .foregroundStyle(Theme.secondary)
            }

            NavigationLink {
                LogsView()
            } label: {
                Text(tr("Diagnostic Logs"))
            }
        } header: {
            SectionLabel(tr("Diagnostics"))
        }
        .listRowBackground(Theme.card)
    }

    private var pushStatusLabel: String {
        switch model.pushAuthorizationStatus {
        case .authorized, .provisional, .ephemeral:
            return model.apnsTokenHex != nil ? tr("Active") : tr("Authorized")
        case .denied:
            return tr("Denied")
        case .notDetermined:
            return tr("Not Enabled")
        @unknown default:
            return tr("Unknown")
        }
    }

    private var pushStatusColor: Color {
        switch model.pushAuthorizationStatus {
        case .authorized, .provisional, .ephemeral: Theme.online
        case .denied: Theme.danger
        default: Theme.secondary
        }
    }
}

private extension View {
    @ViewBuilder
    func pairedHostDragItem(_ hostId: String, enabled: Bool) -> some View {
        if enabled {
            self.onDrag {
                NSItemProvider(object: hostId as NSString)
            }
        } else {
            self
        }
    }
}

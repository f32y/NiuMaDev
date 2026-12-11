import SwiftUI
import UIKit
import VisionKit

import NiuMaDevCore

struct PairingView: View {
    @Bindable var model: AppModel
    let initialUri: String?

    @Environment(\.dismiss) private var dismiss

    @State private var manualUri: String = ""
    @State private var clipboardUri: String?
    @State private var isPairing = false
    @State private var errorMessage: String?
    @State private var scannerUnavailableReason: String?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 20) {
                    scannerCard

                    if let clipboardUri {
                        Button {
                            submitPairing(uri: clipboardUri)
                        } label: {
                            HStack(spacing: 10) {
                                Image(systemName: "doc.on.clipboard")
                                    .foregroundStyle(Theme.accent)

                                VStack(alignment: .leading, spacing: 2) {
                                    Text(tr("Pairing Link Detected in Clipboard"))
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(Theme.ink)

                                    Text(clipboardUri)
                                        .font(.caption)
                                        .foregroundStyle(Theme.secondary)
                                        .lineLimit(1)
                                }

                                Spacer()

                                Text(tr("Pair"))
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(Theme.accent)
                            }
                            .padding(14)
                            .glassRounded(16, interactive: true)
                        }
                        .buttonStyle(.plain)
                        .disabled(isPairing)
                    }

                    VStack(alignment: .leading, spacing: 10) {
                        SectionLabel(tr("Manual Pairing Link"))

                        TextField("nmd://pair?v=3&... / https://.../#pair=...", text: $manualUri, axis: .vertical)
                            .accessibilityIdentifier("pairing.manualInput")
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .font(Theme.mono(13))
                            .padding(12)
                            .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))

                        if let errorMessage {
                            Text(errorMessage)
                                .font(.footnote)
                                .foregroundStyle(Theme.danger)
                        }

                        Button {
                            submitPairing(uri: manualUri)
                        } label: {
                            if isPairing {
                                ProgressView()
                                    .tint(Theme.onAccent)
                            } else {
                                Text(tr("Pair Computer"))
                            }
                        }
                        .buttonStyle(PrimaryButtonStyle())
                        .accessibilityIdentifier("pairing.submitButton")
                        .disabled(isPairing || manualUri.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
                .padding(16)
            }
            .background(Theme.canvas)
            .navigationTitle(tr("Pair Computer"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Cancel")) {
                        dismiss()
                    }
                }
            }
            .onAppear {
                checkClipboard()

                if let initialUri, !initialUri.isEmpty {
                    manualUri = initialUri

                    submitPairing(uri: initialUri)
                }
            }
        }
    }

    @ViewBuilder
    private var scannerCard: some View {
        if DataScannerViewController.isSupported && DataScannerViewController.isAvailable {
            ZStack(alignment: .bottom) {
                QRScannerRepresentable { scanned in
                    if !isPairing {
                        manualUri = scanned

                        submitPairing(uri: scanned)
                    }
                } onUnavailable: { reason in
                    scannerUnavailableReason = reason
                }
                .frame(height: 280)
                .clipShape(RoundedRectangle(cornerRadius: 18))

                Text(tr("Point camera at the QR code in desktop Settings → Remote"))
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.white)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 7)
                    .glassCapsule(tint: Color.black.opacity(0.35))
                    .padding(.bottom, 12)
            }
        } else {
            VStack(spacing: 10) {
                Image(systemName: "qrcode.viewfinder")
                    .font(.system(size: 38))
                    .foregroundStyle(Theme.secondary)

                Text(scannerUnavailableReason ?? tr("Camera QR scanner is unavailable on this device. Paste the nmd://pair link below."))
                    .font(.footnote)
                    .foregroundStyle(Theme.secondary)
                    .multilineTextAlignment(.center)
            }
            .frame(maxWidth: .infinity)
            .padding(24)
            .background(Theme.card, in: RoundedRectangle(cornerRadius: 16))
        }
    }

    private func checkClipboard() {
        guard UIPasteboard.general.hasStrings,
              let raw = UIPasteboard.general.string?.trimmingCharacters(in: .whitespacesAndNewlines),
              AppModel.isSupportedPairingURI(raw)
        else {
            clipboardUri = nil

            return
        }

        clipboardUri = raw
    }

    private func submitPairing(uri: String) {
        let trimmed = uri.trimmingCharacters(in: .whitespacesAndNewlines)

        guard !trimmed.isEmpty else { return }

        isPairing = true
        errorMessage = nil

        Task {
            do {
                _ = try await model.pair(uri: trimmed)

                dismiss()
            } catch let error as MobileError {
                errorMessage = error.friendlyMessage
            } catch {
                errorMessage = error.localizedDescription
            }

            isPairing = false
        }
    }
}

private struct QRScannerRepresentable: UIViewControllerRepresentable {
    let onScanned: (String) -> Void
    let onUnavailable: (String) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onScanned: onScanned)
    }

    func makeUIViewController(context: Context) -> DataScannerViewController {
        let controller = DataScannerViewController(
            recognizedDataTypes: [.barcode(symbologies: [.qr])],
            qualityLevel: .balanced,
            recognizesMultipleItems: false,
            isHighFrameRateTrackingEnabled: false,
            isPinchToZoomEnabled: true,
            isGuidanceEnabled: false,
            isHighlightingEnabled: true
        )

        controller.delegate = context.coordinator

        do {
            try controller.startScanning()
        } catch {
            onUnavailable(error.localizedDescription)
        }

        return controller
    }

    func updateUIViewController(_ uiViewController: DataScannerViewController, context: Context) {}

    static func dismantleUIViewController(_ uiViewController: DataScannerViewController, coordinator: Coordinator) {
        uiViewController.stopScanning()
    }

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        let onScanned: (String) -> Void
        private var lastPayload: String?

        init(onScanned: @escaping (String) -> Void) {
            self.onScanned = onScanned
        }

        func dataScanner(
            _ dataScanner: DataScannerViewController,
            didAdd addedItems: [RecognizedItem],
            allItems: [RecognizedItem]
        ) {
            for item in addedItems {
                if case .barcode(let barcode) = item,
                   let payload = barcode.payloadStringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
                   AppModel.isSupportedPairingURI(payload),
                   payload != lastPayload {
                    lastPayload = payload

                    onScanned(payload)

                    return
                }
            }
        }
    }
}

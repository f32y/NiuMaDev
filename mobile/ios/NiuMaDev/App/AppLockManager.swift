import Foundation
import LocalAuthentication
import Observation
import SwiftUI

/// Biometric and device-passcode app lock backed by `LocalAuthentication`.
@MainActor
@Observable
final class AppLockManager {
    private let defaultsKey = "nmd.security.appLockEnabled"

    var isEnabled: Bool {
        didSet {
            UserDefaults.standard.set(isEnabled, forKey: defaultsKey)

            if !isEnabled {
                isLocked = false
                lastError = nil
            }
        }
    }

    var isLocked: Bool = false
    var isAuthenticating: Bool = false
    var lastError: String?

    init() {
        let saved = UserDefaults.standard.bool(forKey: "nmd.security.appLockEnabled")

        self.isEnabled = saved
        self.isLocked = saved
    }

    var canUseBiometricsOrPasscode: Bool {
        let context = LAContext()

        var error: NSError?

        return context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &error)
    }

    var biometryLabel: String {
        let context = LAContext()

        var error: NSError?

        _ = context.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &error)

        switch context.biometryType {
        case .faceID:
            return tr("Face ID & Passcode")
        case .touchID:
            return tr("Touch ID & Passcode")
        case .opticID:
            return tr("Optic ID & Passcode")
        default:
            return tr("Device Passcode")
        }
    }

    func lockIfEnabled() {
        guard isEnabled else { return }

        isLocked = true
    }

    func unlock() {
        guard isEnabled, isLocked, !isAuthenticating else { return }

        isAuthenticating = true
        lastError = nil

        let context = LAContext()
        let reason = tr("Unlock NiuMaDev to view your remote Agent sessions.")

        context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { [weak self] success, error in
            Task { @MainActor in
                guard let self else { return }

                self.isAuthenticating = false

                if success {
                    self.isLocked = false
                    self.lastError = nil
                } else if let error {
                    self.lastError = error.localizedDescription
                }
            }
        }
    }
}

struct AppLockOverlayView: View {
    let manager: AppLockManager

    var body: some View {
        ZStack {
            Theme.canvas.ignoresSafeArea()

            VStack(spacing: 20) {
                Image(systemName: "lock.shield.fill")
                    .font(.system(size: 52))
                    .foregroundStyle(Theme.accent)

                Text(tr("NiuMaDev Locked"))
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(Theme.ink)

                Text(tr("Authenticate to access your paired hosts and Agent sessions."))
                    .font(.subheadline)
                    .foregroundStyle(Theme.secondary)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 32)

                if let err = manager.lastError, !err.isEmpty {
                    Text(err)
                        .font(.footnote)
                        .foregroundStyle(Theme.danger)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 32)
                }

                Button {
                    manager.unlock()
                } label: {
                    if manager.isAuthenticating {
                        ProgressView()
                            .tint(Theme.onAccent)
                    } else {
                        Label(tr("Unlock"), systemImage: "faceid")
                    }
                }
                .buttonStyle(PrimaryButtonStyle())
                .frame(maxWidth: 260)
                .disabled(manager.isAuthenticating)
            }
        }
        .onAppear {
            manager.unlock()
        }
    }
}

import UIKit
import UserNotifications

final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        UNUserNotificationCenter.current().delegate = self

        return true
    }

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        Task { @MainActor in
            AppModel.shared.didReceiveAPNsToken(deviceToken)
        }
    }

    func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        // Simulator and unsigned local builds do not issue APNs device tokens.
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        let userInfo = notification.request.content.userInfo

        if let payload = PushNotificationPayload.resolve(from: userInfo) {
            let isViewingChat = await MainActor.run {
                let model = AppModel.shared

                return !model.lockManager.isLocked
                    && !model.showingSettings
                    && !model.showingPairing
                    && model.newSessionHostId == nil
                    && model.activeChatRoute == payload.route
            }

            if isViewingChat {
                return []
            }
        }

        return [.banner, .sound, .list]
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        guard response.actionIdentifier == UNNotificationDefaultActionIdentifier else {
            return
        }

        let userInfo = response.notification.request.content.userInfo

        if let payload = PushNotificationPayload.resolve(from: userInfo) {
            await MainActor.run {
                AppModel.shared.handleNotificationTap(payload)
            }
        }
    }
}

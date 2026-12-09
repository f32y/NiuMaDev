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

        if let host = userInfo["host"] as? String,
           let chatId = userInfo["chatId"] as? String {
            let isViewingChat = await MainActor.run {
                AppModel.shared.activeChatRoute == ChatRoute(hostId: host, chatId: chatId)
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
        let userInfo = response.notification.request.content.userInfo

        if let host = userInfo["host"] as? String,
           let chatId = userInfo["chatId"] as? String {
            await MainActor.run {
                AppModel.shared.openChat(hostId: host, chatId: chatId)
            }
        }
    }
}

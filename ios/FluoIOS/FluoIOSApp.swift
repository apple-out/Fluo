import SwiftUI

@main
struct FluoIOSApp: App {
    @StateObject private var store = BrowserStore()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            ContentView(store: store)
                .onChange(of: scenePhase) { phase in
                    if phase == .background {
                        store.pauseTranslationForBackground()
                        store.persistUserData()
                    } else if phase == .inactive {
                        store.persistUserData()
                    } else if phase == .active {
                        store.resumePausedTranslationIfNeeded()
                    }
                }
                .onReceive(NotificationCenter.default.publisher(for: UIApplication.didReceiveMemoryWarningNotification)) { _ in
                    store.handleMemoryWarning()
                }
        }
    }
}

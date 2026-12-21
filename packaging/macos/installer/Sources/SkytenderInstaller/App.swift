import SwiftUI

@main
struct InstallerApp: App {
    @NSApplicationDelegateAdaptor(Delegate.self) private var delegate
    @StateObject private var model = Model()

    var body: some Scene {
        Window("Skytender Installer", id: "main") {
            ContentView(model: model)
                .frame(width: 640, height: 600)
                .onAppear { delegate.model = model }
        }
        .windowResizability(.contentSize)
    }
}

final class Delegate: NSObject, NSApplicationDelegate {
    var model: Model?
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    // The helper would finish without the app, but nobody would see a new admin password
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard model?.page == .running else { return .terminateNow }
        model?.alert = "Please wait until the changes are done."
        return .terminateCancel
    }
}

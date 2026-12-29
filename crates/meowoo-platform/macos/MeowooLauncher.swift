import AppKit

@main
enum MeowooLauncher {
    @MainActor
    static func main() async throws {
        let app = Bundle.main
        guard let id = app.bundleIdentifier else { exit(64) }
        let running = NSRunningApplication.runningApplications(withBundleIdentifier: id)
        let resident = app.bundleURL.appendingPathComponent("Contents/MacOS/meowoo")
        if !running.contains(where: { $0.executableURL == resident }) {
            let config = NSWorkspace.OpenConfiguration()
            config.activates = false
            config.addsToRecentItems = false
            config.arguments = ["--background"]
            _ = try await NSWorkspace.shared.openApplication(at: app.bundleURL, configuration: config)
        }
        UserDefaults.standard.set(UUID().uuidString, forKey: "MeowooLoginLaunchReceipt")
    }
}

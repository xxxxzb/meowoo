import Foundation
import CryptoKit
import ServiceManagement

@main
enum MeowooLogin {
    static let fingerprintKey = "MeowooLoginAgentFingerprint"
    static let receiptKey = "MeowooLoginLaunchReceipt"
    static let interruptedUpgrade = Data()

    static func main() async {
        do {
            try await run()
        } catch {
            let error = error as NSError
            FileHandle.standardError.write(Data("\(error.domain) (\(error.code)): \(error.localizedDescription)\n".utf8))
            exit(1)
        }
    }

    @MainActor
    static func run() async throws {
        let args = CommandLine.arguments
        let app = Bundle.main
        guard let id = app.bundleIdentifier, args.count >= 2 else { exit(64) }
        if args[1] == "legacy", args.count == 3 {
            report(SMAppService.statusForLegacyPlist(at: URL(fileURLWithPath: args[2])))
            return
        }

        let name = id + ".login.plist"
        let service = SMAppService.agent(plistName: name)
        switch args[1] {
        case "status":
            break
        case "enable", "sync":
            if args[1] == "enable" || service.status == .enabled {
                try await enable(service, in: app.bundleURL, label: id + ".login")
            }
        case "disable":
            if service.status == .enabled || service.status == .requiresApproval {
                try await service.unregister()
            }
            UserDefaults.standard.removeObject(forKey: fingerprintKey)
            UserDefaults.standard.removeObject(forKey: receiptKey)
        default:
            exit(64)
        }
        let status = service.status
        if (status == .notRegistered || status == .notFound),
           UserDefaults.standard.data(forKey: fingerprintKey) == interruptedUpgrade {
            print("interrupted")
        } else {
            report(status)
        }
    }

    // Only changes to the launch agent itself require re-registration.
    static func enable(_ service: SMAppService, in app: URL, label: String) async throws {
        guard service.status != .requiresApproval else { return }
        let launcher = try Data(contentsOf: app.appendingPathComponent("Contents/MacOS/meowoo-launcher"))
        let config = try Data(contentsOf: app.appendingPathComponent("Contents/Library/LaunchAgents/\(label).plist"))
        let fingerprint = Data(SHA256.hash(data: launcher + config))
        let defaults = UserDefaults.standard
        if service.status == .enabled {
            guard defaults.data(forKey: fingerprintKey) != fingerprint else { return }
            defaults.set(interruptedUpgrade, forKey: fingerprintKey)
            try await service.unregister()
        }
        let previous = defaults.string(forKey: receiptKey)
        guard service.status != .requiresApproval else { return }
        try service.register()
        if service.status == .enabled, try await !didLaunch(since: previous) {
            try await verifyLaunch(service, label: label, previous: previous)
        }
        if service.status == .enabled || service.status == .requiresApproval {
            defaults.set(fingerprint, forKey: fingerprintKey)
        }
    }

    static func didLaunch(since previous: String?) async throws -> Bool {
        for _ in 0..<30 {
            if let receipt = UserDefaults.standard.string(forKey: receiptKey), receipt != previous {
                return true
            }
            try await Task.sleep(for: .milliseconds(50))
        }
        return false
    }

    // macOS can report an enabled agent while launchd still checks its previous ad-hoc signature.
    static func verifyLaunch(_ service: SMAppService, label: String, previous: String?) async throws {
        guard service.status == .enabled else { return }
        let start = Process()
        start.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        start.arguments = ["kickstart", "gui/\(getuid())/\(label)"]
        start.standardOutput = FileHandle.nullDevice
        start.standardError = FileHandle.nullDevice
        try start.run()
        start.waitUntilExit()
        if try await didLaunch(since: previous) || service.status != .enabled { return }
        try await service.unregister()
        guard service.status != .requiresApproval else { return }
        try service.register()
        if service.status == .enabled, try await !didLaunch(since: previous) {
            guard service.status == .enabled else { return }
            try await service.unregister()
            throw CocoaError(.executableLoad)
        }
    }

    static func report(_ status: SMAppService.Status) {
        switch status {
        case .enabled: print("enabled")
        case .requiresApproval: print("approval")
        case .notRegistered: print("disabled")
        case .notFound: print("missing")
        @unknown default: exit(1)
        }
    }
}

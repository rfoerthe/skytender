import Foundation

public struct StepFailure: Error {
    public var message: String
    public init(_ message: String) { self.message = message }
}

/// Carries out the steps. In the helper `run` starts the real commands as root; tests and the
/// simulation pass their own.
public struct Executor {
    public typealias Run = (Command, (String) -> Void) throws -> Int32
    public var run: Run
    public var exists: (String) -> Bool
    public var remove: (String) -> Void
    /// Root-only directory with the checked copies of the package and uninstall.sh
    public var work: String

    public static let packageName = "skytender.pkg"
    public static let uninstallName = "uninstall.sh"

    public init(work: String, run: @escaping Run,
                exists: @escaping (String) -> Bool = FileManager.default.fileExists(atPath:),
                remove: @escaping (String) -> Void = { try? FileManager.default.removeItem(atPath: $0) }) {
        self.work = work
        self.run = run
        self.exists = exists
        self.remove = remove
    }

    /// Choice changes for installer(8): agent on or off. The rest keeps the package's defaults.
    public static func choiceChanges(agent: Bool) throws -> Data {
        let change: [String: Any] = [
            "choiceIdentifier": "agent", "choiceAttribute": "selected", "attributeSetting": agent ? 1 : 0,
        ]
        return try PropertyListSerialization.data(fromPropertyList: [change], format: .xml, options: 0)
    }

    public func execute(_ req: Request, emit: @escaping (Event) -> Void) {
        var out = Outcome()
        for (i, step) in req.steps.enumerated() {
            emit(.started(step: i))
            do {
                try perform(step, req.server, &out, emit)
            } catch let e as StepFailure {
                return emit(.failed(step: i, message: e.message))
            } catch {
                return emit(.failed(step: i, message: error.localizedDescription))
            }
        }
        emit(.done(out))
    }

    private func perform(_ step: Step, _ server: ServerSetup?, _ out: inout Outcome, _ emit: (Event) -> Void) throws {
        switch step {
        case .removeAgent(let purge): try uninstall(["--agent"], purge, emit)
        case .removeServer(let purge): try uninstall(["--server"], purge, emit)
        case .removeCommand: try uninstall([], false, emit)
        case .installPackage(let agent):
            try install(agent: agent, emit)
            if agent { out.pairing = pairing() }
        case .setUpServer:
            guard let server, server.problem == nil else {
                throw StepFailure(server?.problem ?? "The server's settings are missing.")
            }
            try setUp(server, &out, emit)
        }
    }

    private func uninstall(_ args: [String], _ purge: Bool, _ emit: (Event) -> Void) throws {
        let rc = try run(Command("/bin/sh", ["\(work)/\(Self.uninstallName)"] + args + (purge ? ["--purge"] : []))) {
            emit(.log($0))
        }
        guard rc == 0 else { throw StepFailure("Removing failed (exit status \(rc)).") }
    }

    private func install(agent: Bool, _ emit: (Event) -> Void) throws {
        let choices = "\(work)/choices.plist"
        try Self.choiceChanges(agent: agent).write(to: URL(fileURLWithPath: choices))
        var last = ""
        let rc = try run(Command("/usr/sbin/installer", [
            "-pkg", "\(work)/\(Self.packageName)", "-target", "/", "-applyChoiceChangesXML", choices, "-verboseR",
        ])) { line in
            // "installer:%42.5" is progress; "installer:PHASE:…" and "installer:STATUS:…" are text,
            // sent again with every bit of progress
            if line.hasPrefix("installer:%"), let p = Double(line.dropFirst(11)) { return emit(.progress(p / 100)) }
            var text = line
            for prefix in ["installer:", "PHASE:", "STATUS:"] where text.hasPrefix(prefix) {
                text.removeFirst(prefix.count)
            }
            text = text.trimmingCharacters(in: .whitespaces)
            guard !text.isEmpty, text != last else { return }
            last = text
            emit(.log(text))
        }
        guard rc == 0 else {
            throw StepFailure("Installing the package failed: \(last) (exit status \(rc)). Details are in /var/log/install.log.")
        }
    }

    /// The code to enter in the web UI, or that the agent is already paired. The agent has just
    /// been started, so it may need a moment.
    private func pairing() -> String? {
        var lines: [String] = []
        let rc = try? run(Command(Paths.command, ["agent", "pairing-code"])) { lines.append($0) }
        return rc == 0 ? lines.last { !$0.isEmpty } : nil
    }

    private func setUp(_ s: ServerSetup, _ out: inout Outcome, _ emit: (Event) -> Void) throws {
        if s.role == .existing && !exists(Paths.serverCA) {
            throw StepFailure("This Mac has no data of an earlier server. Go back and choose another role.")
        }
        let hadData = exists(Paths.serverData)
        let bundle = "\(work)/fleet.stbundle"
        if let data = s.bundle, s.role.needsBundle {
            try data.write(to: URL(fileURLWithPath: bundle))
        }
        defer { if s.role.needsBundle { remove(bundle) } }
        var error: String?
        var admin: String?, url: String?
        let rc = try run(s.command(bundlePath: bundle)) { line in
            let t = line.trimmingCharacters(in: .whitespaces)
            if t.hasPrefix("Admin password: ") {
                // Shown once in the app, kept out of the log
                admin = String(t.dropFirst(16))
                return
            }
            if t.hasPrefix("Web UI") { url = t.dropFirst(6).trimmingCharacters(in: .whitespaces) }
            if t.hasPrefix("Error: ") { error = String(t.dropFirst(7)) }
            emit(.log(line))
        }
        // Also after a failure: a fleet that was created keeps this password
        out.adminPassword = admin
        out.webUI = url
        guard rc == 0 else {
            // Leave no empty directory behind that would look like an earlier server's data
            if !hadData && !exists(Paths.serverCA) { remove(Paths.serverData) }
            var msg = "Setting up the server failed: \(error ?? "exit status \(rc)")"
            if let admin { msg += "\n\nThe fleet was created. Its admin password is \(admin) – write it down." }
            throw StepFailure(msg)
        }
    }
}

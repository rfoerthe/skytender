// Root side of the Skytender Installer. The app starts it with administrator privileges:
//   SetupHelper SOCKET
// It connects to the app's socket, reads one request and reports back. It only runs the package
// and the uninstall.sh it was built with, from copies that only root can change.
//
// Not started as root it simulates: every command is only logged (for working on the app).
import CryptoKit
import Foundation
import SetupKit

guard CommandLine.arguments.count == 2 else {
    FileHandle.standardError.write(Data("usage: SetupHelper SOCKET (started by the Skytender Installer)\n".utf8))
    exit(2)
}
let simulate = geteuid() != 0
if !simulate {
    // Real and effective user: sh would otherwise drop the privileges again
    guard setgid(0) == 0, setuid(0) == 0 else { exit(1) }
}
umask(0o077)

guard let channel = try? Channel.connect(to: CommandLine.arguments[1]) else { exit(1) }
// If the app is gone, carry on: a step must not stop halfway
func emit(_ e: Event) { try? channel.send(e) }

/// Copies a file of the app into the root-only directory and checks the copy.
func stage(_ name: String, as target: String, sha256: String, in dir: String) throws {
    let resources = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
        .deletingLastPathComponent().appendingPathComponent("Resources")
    let data = try Data(contentsOf: resources.appendingPathComponent(name))
    let sum = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    guard sum == sha256 else { throw StepFailure("\(name) in the app was changed. Download the installer again.") }
    try data.write(to: URL(fileURLWithPath: dir + "/" + target))
}

func simulated(_ c: Command, _ line: (String) -> Void) -> Int32 {
    line("(simulated) " + ([c.path] + c.args).joined(separator: " "))
    for i in 1...10 {
        usleep(120_000)
        line("installer:%\(i * 10)")
    }
    if c.args.first == "server" {
        if let m = ProcessInfo.processInfo.environment["SKYTENDER_SETUP_FAIL"] {
            line("Error: \(m)")
            return 1
        }
        if c.args.contains("--name") { line("  Admin password: simulated-password") }
        line("  Web UI   https://this-mac:8443")
    }
    if c.args.first == "agent" { line("123-456 (simulated)") }
    return 0
}

do {
    guard let req = try channel.receive(Request.self) else { exit(1) }
    // Mode 0700; /var/run can only be written by root
    var template = Array((simulate ? NSTemporaryDirectory() : "/var/run/").appending("skytender-setup.XXXXXX").utf8CString)
    guard mkdtemp(&template) != nil else { throw StepFailure("Can't create a temporary directory.") }
    let work = String(cString: template)
    defer { try? FileManager.default.removeItem(atPath: work) }
    if simulate {
        Executor(work: work, run: simulated, exists: { _ in true }, remove: { _ in }).execute(req, emit: emit)
    } else {
        try stage("skytender.pkg", as: Executor.packageName, sha256: packageSHA256, in: work)
        try stage("uninstall.sh", as: Executor.uninstallName, sha256: uninstallSHA256, in: work)
        Executor(work: work, run: { try $0.run(onLine: $1) }).execute(req, emit: emit)
    }
} catch {
    emit(.failed(step: nil, message: (error as? StepFailure)?.message ?? error.localizedDescription))
}

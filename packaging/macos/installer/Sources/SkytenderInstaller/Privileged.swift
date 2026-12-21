import AppKit
import SetupKit

/// Starts the helper with administrator privileges and passes its reports on.
///
/// For working on the app: with SKYTENDER_SETUP_SIMULATE=1 the helper runs without privileges and
/// only logs its commands; SKYTENDER_SETUP_STATE='{"version":"1.4.0",…}' (all fields of MacState)
/// stands in for the state of the Mac.
enum Privileged {
    static let simulate = ProcessInfo.processInfo.environment["SKYTENDER_SETUP_SIMULATE"] == "1"

    static func detect() -> MacState {
        if simulate, let json = ProcessInfo.processInfo.environment["SKYTENDER_SETUP_STATE"],
           let s = try? JSONDecoder().decode(MacState.self, from: Data(json.utf8)) { return s }
        return MacState.detect()
    }

    enum StartError: Error { case cancelled, failed(String) }

    /// Asks for the administrator password (system dialog), returns once the helper is started.
    @MainActor
    static func start(_ request: Request, prompt: String, onEvent: @escaping @MainActor (Event) -> Void) throws {
        let helper = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/SetupHelper").path
        let listener: Listener
        do { listener = try Listener() } catch { throw StartError.failed("\(error)") }
        if simulate {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: helper)
            p.arguments = [listener.path]
            do { try p.run() } catch { throw StartError.failed(error.localizedDescription) }
        } else {
            // In the background, so the script returns right after the password
            let shell = "\(quoted(helper)) \(quoted(listener.path)) >/dev/null 2>&1 </dev/null &"
            let source = "do shell script \(literal(shell)) with prompt \(literal(prompt)) with administrator privileges"
            var error: NSDictionary?
            if NSAppleScript(source: source)?.executeAndReturnError(&error) == nil {
                listener.stop()
                if error?[NSAppleScript.errorNumber] as? Int == -128 { throw StartError.cancelled }
                throw StartError.failed(error?[NSAppleScript.errorMessage] as? String ?? "The helper couldn't be started.")
            }
        }
        let uid = simulate ? getuid() : 0
        Thread.detachNewThread {
            func report(_ e: Event) { DispatchQueue.main.async { MainActor.assumeIsolated { onEvent(e) } } }
            defer { listener.stop() }
            do {
                let channel = try listener.accept(uid: uid, timeout: 30)
                try channel.send(request)
                while let e = try channel.receive(Event.self) {
                    report(e)
                    switch e {
                    case .done, .failed: return
                    default: break
                    }
                }
                report(.failed(step: nil, message: "The helper stopped unexpectedly. Check what is installed before you try again."))
            } catch {
                report(.failed(step: nil, message: "\(error)"))
            }
        }
    }

    private static func quoted(_ s: String) -> String { "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'" }
    private static func literal(_ s: String) -> String {
        "\"" + s.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"") + "\""
    }
}

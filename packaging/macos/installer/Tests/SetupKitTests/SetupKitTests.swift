import XCTest
@testable import SetupKit

final class PlanTests: XCTestCase {
    let both = MacState(version: "1.4.0", agentInstalled: true, serverInstalled: true, agentData: true, serverData: true)
    func plan(_ s: MacState, _ c: Choice, payload: String = "1.4.0") throws -> [Step] {
        try makePlan(state: s, choice: c, payload: payload)
    }

    func testFreshMac() throws {
        let s = MacState()
        XCTAssertEqual(Choice(suggestedFor: s), Choice(agent: true, server: false))
        XCTAssertEqual(try plan(s, Choice(agent: true, server: false)), [.installPackage(agent: true)])
        XCTAssertEqual(try plan(s, Choice(agent: true, server: true)), [.installPackage(agent: true), .setUpServer])
        XCTAssertEqual(try plan(s, Choice(agent: false, server: true)), [.installPackage(agent: false), .setUpServer])
        XCTAssertEqual(try plan(s, Choice(agent: false, server: false)), [])
    }

    func testNothingToDoAndReinstall() throws {
        XCTAssertEqual(try plan(both, Choice(suggestedFor: both)), [])
        XCTAssertEqual(try plan(both, Choice(agent: true, server: true, reinstall: true)), [.installPackage(agent: true)])
    }

    func testUpdateKeepsWhatIsThere() throws {
        XCTAssertEqual(try plan(both, Choice(suggestedFor: both), payload: "1.10.0"), [.installPackage(agent: true)])
        let serverOnly = MacState(version: "1.4.0", serverInstalled: true, serverData: true)
        XCTAssertEqual(Choice(suggestedFor: serverOnly), Choice(agent: false, server: true))
        XCTAssertEqual(try plan(serverOnly, Choice(suggestedFor: serverOnly), payload: "1.5.0"), [.installPackage(agent: false)])
    }

    func testRemoveOneOption() throws {
        XCTAssertEqual(try plan(both, Choice(agent: true, server: false)), [.removeServer(purge: false)])
        XCTAssertEqual(try plan(both, Choice(agent: false, server: true, purgeAgent: true)), [.removeAgent(purge: true)])
        // Removing and updating at once: remove first, so the package doesn't restart what goes
        XCTAssertEqual(try plan(both, Choice(agent: true, server: false), payload: "1.5.0"),
                       [.removeServer(purge: false), .installPackage(agent: true)])
    }

    func testRemoveEverything() throws {
        XCTAssertEqual(try plan(both, Choice(agent: false, server: false)),
                       [.removeAgent(purge: false), .removeServer(purge: false)])
        XCTAssertEqual(try plan(both, Choice(agent: false, server: false, purgeAgent: true, purgeServer: true)),
                       [.removeAgent(purge: true), .removeServer(purge: true)])
        // Only the command is left
        XCTAssertEqual(try plan(MacState(version: "1.4.0"), Choice(agent: false, server: false)), [.removeCommand])
        // Removing works with an older app too
        XCTAssertEqual(try plan(both, Choice(agent: false, server: false), payload: "1.0.0").count, 2)
    }

    func testKeptDataCanBeDeletedLater() throws {
        let kept = MacState(agentData: true, serverData: true)
        XCTAssertEqual(try plan(kept, Choice(agent: false, server: false)), [])
        XCTAssertEqual(try plan(kept, Choice(agent: false, server: false, purgeAgent: true, purgeServer: true)),
                       [.removeAgent(purge: true), .removeServer(purge: true)])
    }

    func testSwapRolesReinstallsTheCommand() throws {
        // Removing the only component takes the command along, so the package is needed again
        let agentOnly = MacState(version: "1.4.0", agentInstalled: true, agentData: true)
        XCTAssertEqual(try plan(agentOnly, Choice(agent: false, server: true)),
                       [.removeAgent(purge: false), .installPackage(agent: false), .setUpServer])
        XCTAssertEqual(try plan(agentOnly, Choice(agent: true, server: true)), [.setUpServer])
    }

    func testNewServerOverKeptData() throws {
        let kept = MacState(version: "1.4.0", agentInstalled: true, serverData: true)
        XCTAssertEqual(try plan(kept, Choice(agent: true, server: true)), [.setUpServer])
        XCTAssertEqual(try plan(kept, Choice(agent: true, server: true, purgeServer: true)),
                       [.removeServer(purge: true), .setUpServer])
    }

    func testRunningServerIsNeverPurgedWhileKept() throws {
        XCTAssertEqual(try plan(both, Choice(agent: true, server: true, purgeAgent: true, purgeServer: true)), [])
    }

    func testNoDowngradeAndLegacy() {
        XCTAssertThrowsError(try plan(both, Choice(agent: true, server: true, reinstall: true), payload: "1.3.0")) {
            XCTAssertEqual($0 as? PlanError, .newerInstalled("1.4.0"))
        }
        let old = MacState(agentInstalled: true, legacy: true)
        XCTAssertThrowsError(try plan(old, Choice(agent: false, server: false))) {
            XCTAssertEqual($0 as? PlanError, .updateLegacyFirst)
        }
        XCTAssertEqual(try plan(old, Choice(agent: true, server: false)), [.installPackage(agent: true)])
    }
}

final class ServerSetupTests: XCTestCase {
    func testAddress() {
        var s = ServerSetup()
        for (input, want) in [("nas", "nas:8444"), (" nas.lan:9000 ", "nas.lan:9000"), ("", nil), ("a b", nil),
                              ("https://nas:8443", nil), ("nas:x", nil), ("--ca-only", nil)] as [(String, String?)] {
            s.activeServer = input
            XCTAssertEqual(s.apiAddress, want, input)
        }
    }

    func testProblems() {
        var s = ServerSetup()
        XCTAssertNil(s.problem)
        s.fleetName = " "
        XCTAssertNotNil(s.problem)
        s.role = .standby
        s.bundle = Data([1])
        XCTAssertNotNil(s.problem)
        s.passphrase = "secret"
        s.activeServer = "nas:8443"
        XCTAssertNotNil(s.problem)
        s.activeServer = "nas"
        XCTAssertNil(s.problem)
        let c = s.command(bundlePath: "/b")
        XCTAssertEqual(c.args, ["server", "setup", "--import", "/b", "--standby", "nas:8444"])
        XCTAssertEqual(c.env, ["SKYTENDER_PASSPHRASE": "secret"])
        s.role = .existing
        XCTAssertEqual(s.command(bundlePath: "/b").env, [:])
    }
}

final class ExecutorTests: XCTestCase {
    var work = ""
    override func setUpWithError() throws {
        work = NSTemporaryDirectory() + UUID().uuidString
        try FileManager.default.createDirectory(atPath: work, withIntermediateDirectories: true)
    }
    override func tearDown() { try? FileManager.default.removeItem(atPath: work) }

    /// Runs the steps with canned output; returns the commands and events.
    func execute(_ steps: [Step], _ server: ServerSetup? = nil, exists: Set<String> = [], removed: ((String) -> Void)? = nil,
                 answer: @escaping (Command) -> (Int32, [String]) = { _ in (0, []) }) -> ([Command], [Event]) {
        var cmds: [Command] = [], events: [Event] = []
        Executor(work: work, run: { c, line in
            cmds.append(c)
            let (rc, out) = answer(c)
            out.forEach(line)
            return rc
        }, exists: exists.contains, remove: { removed?($0) }).execute(Request(steps: steps, server: server)) { events.append($0) }
        return (cmds, events)
    }

    func testUninstallArguments() {
        let (cmds, _) = execute([.removeAgent(purge: false), .removeServer(purge: true), .removeCommand])
        XCTAssertEqual(cmds.map { Array($0.args.dropFirst()) }, [["--agent"], ["--server", "--purge"], []])
    }

    func testStopsAtTheFirstFailure() {
        let (cmds, events) = execute([.removeServer(purge: false), .installPackage(agent: true)]) { _ in (1, []) }
        XCTAssertEqual(cmds.count, 1)
        guard case .failed(step: 0, _)? = events.last else { return XCTFail("\(events)") }
    }

    func testProgressAndPairing() {
        let (_, events) = execute([.installPackage(agent: true)]) {
            $0.path == Paths.command ? (0, ["ABC-123"]) : (0, [
                "installer:%50.0", "installer:PHASE:Running scripts", "installer:STATUS:",
                "installer:PHASE:Running scripts", "installer: The upgrade was successful.",
            ])
        }
        guard case .progress(0.5) = events[1], case .log("Running scripts") = events[2],
              case .log("The upgrade was successful.") = events[3], case .done(let o) = events[4] else { return XCTFail("\(events)") }
        XCTAssertEqual(o.pairing, "ABC-123")
    }

    func testAdminPasswordStaysOutOfTheLog() {
        let (_, events) = execute([.setUpServer], ServerSetup()) { _ in
            (0, ["  Admin password: hunter2", "  Web UI   https://mac:8443"])
        }
        guard case .done(let o)? = events.last else { return XCTFail("\(events)") }
        XCTAssertEqual(o.adminPassword, "hunter2")
        XCTAssertEqual(o.webUI, "https://mac:8443")
        for case .log(let l) in events { XCTAssertFalse(l.contains("hunter2")) }
    }

    func testFailedSetupRemovesOnlyItsOwnDirectory() {
        var removed: [String] = []
        let fail: (Command) -> (Int32, [String]) = { _ in (1, ["Error: wrong passphrase"]) }
        let (_, events) = execute([.setUpServer], ServerSetup(), removed: { removed.append($0) }, answer: fail)
        XCTAssertEqual(removed, [Paths.serverData])
        guard case .failed(_, let m)? = events.last else { return XCTFail("\(events)") }
        XCTAssertTrue(m.contains("wrong passphrase"))
        // Data that was there before stays
        removed = []
        _ = execute([.setUpServer], ServerSetup(), exists: [Paths.serverData], removed: { removed.append($0) }, answer: fail)
        XCTAssertEqual(removed, [])
    }

    func testExistingRoleNeedsAFleet() {
        var s = ServerSetup()
        s.role = .existing
        XCTAssertEqual(execute([.setUpServer], s, exists: [Paths.serverData]).0, [])
        XCTAssertEqual(execute([.setUpServer], s, exists: [Paths.serverData, Paths.serverCA]).0.count, 1)
    }
}

final class WireTests: XCTestCase {
    func testRoundTripAndPeerCheck() throws {
        let l = try Listener()
        let helper = try Channel.connect(to: l.path)
        let app = try l.accept(uid: getuid(), timeout: 1)
        var s = ServerSetup()
        s.bundle = Data(repeating: 7, count: 300_000)
        DispatchQueue.global().async { try? app.send(Request(steps: [.removeAgent(purge: true), .setUpServer], server: s)) }
        let r = try XCTUnwrap(helper.receive(Request.self))
        XCTAssertEqual(r.steps, [.removeAgent(purge: true), .setUpServer])
        XCTAssertEqual(r.server, s)
        // Someone else than the expected user is turned away
        _ = try Channel.connect(to: l.path)
        XCTAssertThrowsError(try l.accept(uid: getuid() + 1, timeout: 1))
    }
}

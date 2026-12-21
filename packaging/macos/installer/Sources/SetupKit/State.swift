import Foundation

public enum Paths {
    public static let command = "/usr/local/bin/skytender"
    public static let agentPlist = "/Library/LaunchDaemons/de.skytender.agent.plist"
    public static let serverPlist = "/Library/LaunchDaemons/de.skytender.server.plist"
    public static let agentData = "/Library/Application Support/skytender"
    public static let agentConfig = agentData + "/agent.toml"
    public static let serverData = "/Library/Application Support/skytender-server"
    public static let serverCA = serverData + "/fleet/ca.pem"
    /// Former name; the package's core component migrates it
    public static let legacyData = ["/Library/Application Support/cbackup", "/Library/Application Support/cbackup-server"]
    public static let legacyAgentPlist = "/Library/LaunchDaemons/de.cbackup.agent.plist"
    public static let legacyServerPlist = "/Library/LaunchDaemons/de.cbackup.server.plist"
}

/// What is on this Mac. Read without root, so `serverData` only says that the directory exists.
public struct MacState: Codable, Equatable, Sendable {
    /// Version of the installed command; nil if there is none
    public var version: String?
    public var agentInstalled = false
    public var agentRunning = false
    public var agentData = false
    public var serverInstalled = false
    public var serverRunning = false
    public var serverData = false
    /// An installation under the former name cbackup
    public var legacy = false
    public var restic = true
    public var rclone = true

    public init(version: String? = nil, agentInstalled: Bool = false, serverInstalled: Bool = false,
                agentData: Bool = false, serverData: Bool = false, legacy: Bool = false) {
        self.version = version
        self.agentInstalled = agentInstalled
        self.agentRunning = agentInstalled
        self.serverInstalled = serverInstalled
        self.serverRunning = serverInstalled
        self.agentData = agentData
        self.serverData = serverData
        self.legacy = legacy
    }

    public var anythingInstalled: Bool { version != nil || agentInstalled || serverInstalled }

    public static func detect() -> MacState {
        let has = FileManager.default.fileExists(atPath:)
        var s = MacState()
        s.agentInstalled = has(Paths.agentPlist)
        s.serverInstalled = has(Paths.serverPlist)
        s.agentData = has(Paths.agentConfig)
        s.serverData = has(Paths.serverData)
        s.legacy = Paths.legacyData.contains(where: has)
        if s.legacy {
            s.agentInstalled = s.agentInstalled || has(Paths.legacyAgentPlist)
            s.serverInstalled = s.serverInstalled || has(Paths.legacyServerPlist)
        }
        if has(Paths.command) {
            // "skytender 1.4.0"; a command that doesn't answer counts as version 0, so it is replaced
            let out = Command(Paths.command, ["--version"]).output()
            s.version = out.split(whereSeparator: \.isWhitespace).last.map(String.init) ?? "0"
        }
        s.agentRunning = running("de.skytender.agent")
        s.serverRunning = running("de.skytender.server")
        let brew = ["/opt/homebrew/bin/", "/usr/local/bin/"]
        s.restic = brew.contains { has($0 + "restic") }
        s.rclone = brew.contains { has($0 + "rclone") }
        return s
    }

    private static func running(_ label: String) -> Bool {
        Command("/bin/launchctl", ["print", "system/\(label)"]).output().contains("state = running")
    }
}

/// Compares versions like 1.10.0 and 1.9.2 by number.
public func isVersion(_ a: String, olderThan b: String) -> Bool {
    a.compare(b, options: .numeric) == .orderedAscending
}

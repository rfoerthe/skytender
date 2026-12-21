import Foundation

/// How this Mac runs the server when it is set up; see `skytender server setup`.
public struct ServerSetup: Codable, Equatable, Sendable {
    public enum Role: String, Codable, CaseIterable, Sendable {
        case existing, new, standby, takeover
        public var needsBundle: Bool { self == .standby || self == .takeover }
    }
    public var role: Role = .new
    public var fleetName = "home"
    public var bundle: Data?
    public var passphrase = ""
    public var activeServer = ""

    public init() {}

    /// The active server's API as host:port; port 8444 if none is given, nil if it isn't usable.
    public var apiAddress: String? {
        let s = activeServer.trimmingCharacters(in: .whitespaces)
        let parts = s.split(separator: ":", omittingEmptySubsequences: false)
        guard let host = parts.first, !host.isEmpty, parts.count <= 2, !host.hasPrefix("-"),
              !s.contains(where: { $0 == "/" || $0.isWhitespace }) else { return nil }
        if parts.count == 1 { return "\(host):8444" }
        guard let port = UInt16(parts[1]), port > 0 else { return nil }
        return "\(host):\(port)"
    }

    /// What is still missing or wrong, nil if setup can start.
    public var problem: String? {
        switch role {
        case .existing: return nil
        case .new:
            let n = fleetName.trimmingCharacters(in: .whitespaces)
            return n.isEmpty ? "Enter a name for the fleet." : n.hasPrefix("-") ? "The name can't start with “-”." : nil
        case .standby, .takeover:
            if bundle == nil { return "Choose the fleet bundle." }
            if passphrase.isEmpty { return "Enter the bundle's passphrase." }
            if role == .standby {
                guard let a = apiAddress else { return "Enter the active server's address as host:8444." }
                if a.hasSuffix(":8443") { return "8443 is the web UI; the server API is on port 8444." }
            }
            return nil
        }
    }

    /// `skytender server setup …`. The passphrase goes through the environment, not the arguments.
    public func command(bundlePath: String) -> Command {
        var args = ["server", "setup"]
        switch role {
        case .existing: break
        case .new: args += ["--name", fleetName.trimmingCharacters(in: .whitespaces)]
        case .standby: args += ["--import", bundlePath, "--standby", apiAddress ?? ""]
        case .takeover: args += ["--import", bundlePath]
        }
        return Command(Paths.command, args, env: role.needsBundle ? ["SKYTENDER_PASSPHRASE": passphrase] : [:])
    }
}

/// What the user wants on this Mac.
public struct Choice: Equatable, Sendable {
    public var agent: Bool
    public var server: Bool
    /// Delete the data of a component that is removed, was removed earlier, or (server) is set up anew
    public var purgeAgent = false
    public var purgeServer = false
    /// Install the package again although this version is already there
    public var reinstall = false

    public init(agent: Bool, server: Bool, purgeAgent: Bool = false, purgeServer: Bool = false, reinstall: Bool = false) {
        self.agent = agent
        self.server = server
        self.purgeAgent = purgeAgent
        self.purgeServer = purgeServer
        self.reinstall = reinstall
    }

    /// What is there stays; on a Mac without Skytender the agent is suggested.
    public init(suggestedFor s: MacState) {
        self.init(agent: s.agentInstalled || !s.anythingInstalled, server: s.serverInstalled)
    }
}

/// One of the few things the helper does as root.
public enum Step: Codable, Equatable, Sendable {
    case removeAgent(purge: Bool)
    case removeServer(purge: Bool)
    /// Neither agent nor server, only the command is left
    case removeCommand
    case installPackage(agent: Bool)
    case setUpServer

    public var deletesData: Bool {
        switch self {
        case .removeAgent(let purge), .removeServer(let purge): return purge
        default: return false
        }
    }

    public var isRemoval: Bool {
        switch self {
        case .removeAgent, .removeServer, .removeCommand: return true
        default: return false
        }
    }
}

public enum PlanError: Error, Equatable {
    /// This app would replace a newer command
    case newerInstalled(String)
    /// An installation under the name cbackup has to be updated before anything is removed
    case updateLegacyFirst
}

/// The steps from the state to the choice, in this order: removals, package, server setup.
public func makePlan(state s: MacState, choice c: Choice, payload: String) throws -> [Step] {
    var steps: [Step] = []
    if s.legacy && ((s.agentInstalled && !c.agent) || (s.serverInstalled && !c.server) || c.purgeAgent || c.purgeServer) {
        throw PlanError.updateLegacyFirst
    }
    if !c.agent && (s.agentInstalled || (c.purgeAgent && s.agentData)) {
        steps.append(.removeAgent(purge: c.purgeAgent))
    }
    if (!c.server && s.serverInstalled) || (!s.serverInstalled && c.purgeServer && s.serverData) {
        steps.append(.removeServer(purge: c.purgeServer))
    }
    guard c.agent || c.server else {
        if steps.isEmpty && s.version != nil { steps.append(.removeCommand) }
        return steps
    }
    let agentStays = s.agentInstalled && c.agent
    let serverStays = s.serverInstalled && c.server
    // uninstall.sh removes the command too once neither agent nor server is left
    let command = steps.isEmpty || agentStays || serverStays ? s.version : nil
    let outdated = command.map { isVersion($0, olderThan: payload) } ?? true
    if outdated || s.legacy || c.reinstall || (c.agent && !agentStays) {
        if let v = command, isVersion(payload, olderThan: v) { throw PlanError.newerInstalled(v) }
        steps.append(.installPackage(agent: c.agent))
    }
    if c.server && !serverStays { steps.append(.setUpServer) }
    return steps
}

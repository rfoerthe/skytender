import SetupKit
import SwiftUI

@MainActor
final class Model: ObservableObject {
    enum Page { case choose, server, review, running, done, failed }

    @Published var page = Page.choose
    @Published var state = MacState()
    @Published var choice = Choice(agent: true, server: false)
    @Published var server = ServerSetup()
    @Published var bundleName: String?
    @Published var purgeConfirmed = false
    @Published var alert: String?

    // The run
    @Published var steps: [Step] = []
    @Published var titles: [String] = []
    @Published var current = -1
    @Published var progress: Double?
    @Published var log: [String] = []
    @Published var outcome = Outcome()
    @Published var failure = ""

    let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0"

    init() { refresh() }

    func refresh() {
        state = Privileged.detect()
        choice = Choice(suggestedFor: state)
        server.role = state.serverData ? .existing : .new
        purgeConfirmed = false
        page = .choose
    }

    var plan: Result<[Step], PlanError> {
        do { return .success(try makePlan(state: state, choice: choice, payload: version)) } catch {
            return .failure(error as! PlanError)
        }
    }
    var planned: [Step] { (try? plan.get()) ?? [] }
    var needsServerSetup: Bool { planned.contains(.setUpServer) }
    var deletesData: Bool { planned.contains(where: \.deletesData) }
    var updateAvailable: Bool { state.version.map { isVersion($0, olderThan: version) } ?? false }
    /// A new fleet or an import can't start on top of an earlier server's data
    var mustDeleteOldServer: Bool { needsServerSetup && state.serverData && server.role != .existing }

    func chooseEverythingOff() {
        choice.agent = false
        choice.server = false
        choice.reinstall = false
    }

    func setRole(_ role: ServerSetup.Role) {
        server.role = role
        if role == .existing { choice.purgeServer = false }
    }

    func pickBundle() {
        let p = NSOpenPanel()
        p.message = "Choose the fleet bundle (.stbundle) exported from the active server (Settings → Fleet bundle)."
        p.directoryURL = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first
        guard p.runModal() == .OK, let url = p.url else { return }
        do {
            // Read here, as the user: root may not look into protected folders such as Downloads
            let data = try Data(contentsOf: url)
            guard !data.isEmpty, data.count < 512 << 20 else { throw CocoaError(.fileReadCorruptFile) }
            server.bundle = data
            bundleName = url.lastPathComponent
        } catch {
            alert = "The fleet bundle couldn't be read: \(error.localizedDescription)"
        }
    }

    func next() {
        switch page {
        case .choose where needsServerSetup: page = .server
        case .choose, .server:
            purgeConfirmed = false
            page = .review
        default: break
        }
    }

    func back() {
        page = page == .review && needsServerSetup ? .server : .choose
        // Purging the kept data was chosen on the server page
        if page == .choose && needsServerSetup { choice.purgeServer = false }
    }

    func start() {
        steps = planned
        titles = steps.map { $0.title(on: state) }
        current = -1
        progress = nil
        log = []
        outcome = Outcome()
        let removesOnly = steps.allSatisfy(\.isRemoval)
        do {
            try Privileged.start(Request(steps: steps, server: needsServerSetup ? server : nil),
                                 prompt: "Skytender Installer wants to \(removesOnly ? "remove Skytender components" : "make changes to Skytender on this Mac").",
                                 onEvent: { [weak self] in self?.handle($0) })
            page = .running
        } catch Privileged.StartError.cancelled {
            // Stay on the review page
        } catch Privileged.StartError.failed(let m) {
            alert = m
        } catch {
            alert = error.localizedDescription
        }
    }

    private func handle(_ e: Event) {
        switch e {
        case .started(let i):
            current = i
            progress = nil
        case .progress(let p): progress = min(max(p, 0), 1)
        case .log(let l): log.append(l)
        case .done(let o):
            current = steps.count
            outcome = o
            server.passphrase = ""
            state = Privileged.detect()
            page = .done
        case .failed(_, let m):
            failure = m
            state = Privileged.detect()
            page = .failed
        }
    }
}

extension Step {
    /// `state`: before the change; data can also be left over from an earlier installation
    func title(on state: MacState) -> String {
        switch self {
        case .removeAgent(true) where !state.agentInstalled: return "Delete the earlier agent's data"
        case .removeServer(true) where !state.serverInstalled: return "Delete the earlier server's data"
        case .removeAgent(let purge): return purge ? "Remove the agent and delete its data" : "Remove the agent"
        case .removeServer(let purge): return purge ? "Remove the server and delete its data" : "Remove the server"
        case .removeCommand: return "Remove the skytender command"
        case .installPackage(let agent): return agent ? "Install the skytender command and the agent" : "Install the skytender command"
        case .setUpServer: return "Set up the server"
        }
    }

    var detail: String {
        switch self {
        case .removeAgent(true): return "Deletes the configuration, pairing and repo passwords for good."
        case .removeAgent(false): return "This Mac is no longer backed up. Configuration, pairing and repo passwords stay."
        case .removeServer(true): return "Deletes the fleet CA, database and admin password for good."
        case .removeServer(false): return "The web UI on this Mac goes away. Fleet CA and database stay."
        case .removeCommand: return "Neither agent nor server needs it."
        case .installPackage: return "Agent and server restart briefly if they are running; their settings stay."
        case .setUpServer: return "Runs as the hidden user _skytender and starts at every boot."
        }
    }

    var icon: String {
        switch self {
        case .removeAgent, .removeServer, .removeCommand: return deletesData ? "trash.fill" : "minus.circle.fill"
        case .installPackage: return "arrow.down.circle.fill"
        case .setUpServer: return "server.rack"
        }
    }

    var color: Color { deletesData ? .red : isRemoval ? .orange : .accentColor }
}

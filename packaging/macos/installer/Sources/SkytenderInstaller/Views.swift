import SetupKit
import SwiftUI

struct ContentView: View {
    @ObservedObject var model: Model

    var body: some View {
        VStack(spacing: 0) {
            Header(model: model)
            Divider()
            Group {
                switch model.page {
                case .choose: ChoosePage(model: model)
                case .server: ServerPage(model: model)
                case .review: ReviewPage(model: model)
                case .running: RunningPage(model: model)
                case .done: DonePage(model: model)
                case .failed: FailedPage(model: model)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        }
        .alert("Skytender Installer", isPresented: Binding(get: { model.alert != nil }, set: { if !$0 { model.alert = nil } })) {
            Button("OK") {}
        } message: { Text(model.alert ?? "") }
    }
}

struct Header: View {
    @ObservedObject var model: Model

    var body: some View {
        HStack(spacing: 14) {
            Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 52, height: 52).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Skytender").font(.title2.weight(.semibold))
                Text(subtitle).foregroundStyle(.secondary)
            }
            Spacer()
            if Privileged.simulate {
                Text("Simulation").font(.caption.weight(.medium)).padding(.horizontal, 8).padding(.vertical, 3)
                    .background(Capsule().fill(.orange.opacity(0.2)))
            }
        }
        .padding(.horizontal, 24).padding(.vertical, 14)
    }

    private var subtitle: String {
        guard let v = model.state.version else { return "Installer \(model.version) · not installed on this Mac" }
        if v == model.version { return "Version \(v) is installed" }
        return "Version \(v) is installed · installer \(model.version)"
    }
}

/// Page content above, buttons in a bar below.
struct PageLayout<Content: View, Buttons: View>: View {
    @ViewBuilder var content: Content
    @ViewBuilder var buttons: Buttons

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) { content }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(24)
            }
            Divider()
            HStack { buttons }.controlSize(.large).padding(.horizontal, 24).padding(.vertical, 14)
        }
    }
}

struct Card<Content: View>: View {
    @ViewBuilder var content: Content
    var body: some View {
        VStack(alignment: .leading, spacing: 10) { content }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(RoundedRectangle(cornerRadius: 10).fill(Color(nsColor: .controlBackgroundColor)))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor)))
    }
}

struct Notice: View {
    var icon = "exclamationmark.triangle.fill"
    var color = Color.orange
    var text: String
    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: icon).foregroundStyle(color).accessibilityHidden(true)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
        .font(.callout)
    }
}

// MARK: Choice

struct ChoosePage: View {
    @ObservedObject var model: Model

    var body: some View {
        PageLayout {
            Text("Switch on what this Mac should do. Switching something off removes it.").foregroundStyle(.secondary)
            ComponentCard(
                title: "Agent", icon: "externaldrive.badge.icloud",
                text: "Backs up this Mac with restic. Managed by the Skytender server, keeps going without it.",
                installed: model.state.agentInstalled, running: model.state.agentRunning, keptData: model.state.agentData,
                dataText: "configuration, pairing and repo passwords",
                on: $model.choice.agent, purge: $model.choice.purgeAgent)
            ComponentCard(
                title: "Server", icon: "server.rack",
                text: "Web UI and management for all agents. Best on a Mac that stays on.",
                installed: model.state.serverInstalled, running: model.state.serverRunning, keptData: model.state.serverData,
                dataText: "fleet CA, database and admin password",
                on: $model.choice.server, purge: $model.choice.purgeServer)
            if model.state.serverInstalled && !model.choice.server {
                Notice(text: "If this is the active server, promote a standby or move the fleet first. Otherwise nothing manages the agents any more.")
            }
            if case .failure(let e) = model.plan {
                Notice(color: .red, text: e.text(version: model.version))
            } else if model.updateAvailable && (model.choice.agent || model.choice.server) {
                Notice(icon: "arrow.up.circle.fill", color: .accentColor, text: "Skytender is updated to \(model.version). Settings, pairing and data stay.")
            }
            if model.state.version == model.version && (model.choice.agent || model.choice.server) {
                Toggle("Install version \(model.version) again (repairs the installation)", isOn: $model.choice.reinstall)
            }
        } buttons: {
            if model.state.anythingInstalled {
                Button("Uninstall Skytender…", role: .destructive) {
                    model.chooseEverythingOff()
                    if !model.planned.isEmpty { model.next() }
                }
                .disabled(model.state.legacy)
            }
            Spacer()
            Text(summary).foregroundStyle(.secondary)
            Button("Continue") { model.next() }
                .keyboardShortcut(.defaultAction).disabled(model.planned.isEmpty)
        }
    }

    private var summary: String {
        guard case .success(let steps) = model.plan else { return "" }
        return steps.isEmpty ? "No changes" : steps.count == 1 ? "1 change" : "\(steps.count) changes"
    }
}

extension PlanError {
    func text(version: String) -> String {
        switch self {
        case .newerInstalled(let v):
            return "Version \(v) is installed and newer than this installer (\(version)). Use the installer of \(v) or later; removing works with this one."
        case .updateLegacyFirst:
            return "This is an installation of cbackup, Skytender's former name. Update it first, then you can remove it."
        }
    }
}

struct ComponentCard: View {
    var title: String
    var icon: String
    var text: String
    var installed: Bool
    var running: Bool
    var keptData: Bool
    var dataText: String
    @Binding var on: Bool
    @Binding var purge: Bool

    var body: some View {
        Card {
            HStack(alignment: .top, spacing: 14) {
                Image(systemName: icon).font(.title2).frame(width: 30).foregroundStyle(Color.accentColor).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 8) {
                        Text(title).font(.headline)
                        status
                    }
                    Text(text).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                Spacer()
                Toggle(title, isOn: $on).toggleStyle(.switch).labelsHidden()
            }
            if !on && (installed || keptData) {
                Divider()
                Toggle(isOn: $purge) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(installed ? "Also delete its data" : "Delete the data that was kept")
                        Text("\(dataText.prefix(1).uppercased() + dataText.dropFirst()). Otherwise they stay for a later installation.")
                            .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        }
        .onChange(of: on) { if $0 { purge = false } }
    }

    private var status: some View {
        let (label, color): (String, Color) =
            installed && !on ? ("Will be removed", .orange)
            : installed ? (running ? ("Running", .green) : ("Installed, not running", .orange))
            : on ? ("Will be installed", .accentColor)
            : keptData ? ("Not installed, data kept", .secondary) : ("Not installed", .secondary)
        return Text(label).font(.caption.weight(.medium)).foregroundStyle(color)
            .padding(.horizontal, 7).padding(.vertical, 2)
            .background(Capsule().fill(color.opacity(0.14)))
    }
}

// MARK: Server setup

struct ServerPage: View {
    @ObservedObject var model: Model

    var body: some View {
        PageLayout {
            Text("How should this Mac run the server?").font(.headline)
            Picker("Role", selection: Binding(get: { model.server.role }, set: { model.setRole($0) })) {
                ForEach(roles, id: \.self) { r in
                    VStack(alignment: .leading, spacing: 1) {
                        Text(r.title)
                        Text(r.detail).font(.callout).foregroundStyle(.secondary)
                    }
                    .padding(.bottom, 6).tag(r)
                }
            }
            .pickerStyle(.radioGroup).labelsHidden()

            if model.server.role == .new {
                Card {
                    Field("Fleet name") { TextField("home", text: $model.server.fleetName) }
                    Text("Shown in the fleet's CA certificate.").font(.callout).foregroundStyle(.secondary)
                }
            }
            if model.server.role.needsBundle {
                Card {
                    Field("Fleet bundle") {
                        HStack {
                            Text(model.bundleName ?? "None chosen").foregroundStyle(model.bundleName == nil ? .secondary : .primary)
                                .lineLimit(1).truncationMode(.middle)
                            Button("Choose…") { model.pickBundle() }
                        }
                    }
                    Field("Passphrase") { SecureField("", text: $model.server.passphrase) }
                    if model.server.role == .standby {
                        Field("Active server") { TextField("server:8444", text: $model.server.activeServer) }
                        Text("The server API on port 8444, not the web UI's 8443.").font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
            if model.mustDeleteOldServer {
                Card {
                    Notice(text: "This Mac still has data of an earlier server. It has to go before a new one can be set up.")
                    Toggle("Delete the earlier server's fleet CA, database and admin password", isOn: $model.choice.purgeServer)
                }
            }
        } buttons: {
            Button("Back") { model.back() }
            Spacer()
            if let p = problem { Text(p).foregroundStyle(.secondary) }
            Button("Continue") { model.next() }.keyboardShortcut(.defaultAction).disabled(problem != nil)
        }
    }

    private var roles: [ServerSetup.Role] { model.state.serverData ? [.existing, .new, .standby, .takeover] : [.new, .standby, .takeover] }
    private var problem: String? {
        model.server.problem ?? (model.mustDeleteOldServer && !model.choice.purgeServer ? "The earlier data has to be deleted." : nil)
    }
}

/// A labelled field; the labels share one width so the fields line up.
struct Field<Content: View>: View {
    var label: String
    @ViewBuilder var content: Content
    init(_ label: String, @ViewBuilder content: () -> Content) {
        self.label = label
        self.content = content()
    }
    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(label).frame(width: 100, alignment: .trailing)
            content.textFieldStyle(.roundedBorder).accessibilityLabel(label)
            Spacer(minLength: 0)
        }
    }
}

extension ServerSetup.Role {
    var title: String {
        switch self {
        case .existing: return "Earlier server"
        case .new: return "New fleet"
        case .standby: return "Standby"
        case .takeover: return "Take over"
        }
    }
    var detail: String {
        switch self {
        case .existing: return "Start it again with the data kept on this Mac"
        case .new: return "This Mac becomes the active server"
        case .standby: return "This Mac mirrors the active server and can step in"
        case .takeover: return "This Mac replaces the active server; the old one steps down"
        }
    }
}

// MARK: Review

struct ReviewPage: View {
    @ObservedObject var model: Model

    var body: some View {
        PageLayout {
            Text(removesAll ? "Skytender will be removed from this Mac" : "These changes will be made").font(.headline)
            Card {
                ForEach(Array(model.planned.enumerated()), id: \.offset) { i, s in
                    if i > 0 { Divider() }
                    HStack(alignment: .top, spacing: 12) {
                        Image(systemName: s.icon).font(.title3).foregroundStyle(s.color).frame(width: 24).accessibilityHidden(true)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(s.title(on: model.state))
                            Text(s.detail).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }
            if keepsData {
                Notice(icon: "info.circle.fill", color: .accentColor, text: "Data stays on this Mac, so a later installation picks up where you left off. To delete it too, go back and tick “Also delete its data”.")
            }
            if model.deletesData {
                Card {
                    Notice(color: .red, text: warning)
                    Toggle("I understand that this can't be undone", isOn: $model.purgeConfirmed)
                }
            }
            Text("Backups in the cloud are not touched.").font(.callout).foregroundStyle(.secondary)
        } buttons: {
            Button("Back") { model.back() }
            Spacer()
            Button(model.planned.allSatisfy(\.isRemoval) ? "Remove" : model.planned.contains(where: \.isRemoval) ? "Apply" : "Install") { model.start() }
                .keyboardShortcut(model.deletesData ? nil : .defaultAction)
                .disabled(model.deletesData && !model.purgeConfirmed)
        }
    }

    private var removesAll: Bool { !model.choice.agent && !model.choice.server }
    private var keepsData: Bool { model.planned.contains(.removeAgent(purge: false)) || model.planned.contains(.removeServer(purge: false)) }
    private var warning: String {
        var w: [String] = []
        if model.planned.contains(.removeAgent(purge: true)) {
            w.append("Without the emergency kit, this Mac's backups can no longer be read.")
        }
        if model.planned.contains(.removeServer(purge: true)) {
            w.append("Without a fleet bundle or another server, every agent has to be paired again with a new fleet.")
        }
        return w.joined(separator: " ")
    }
}

// MARK: Run and result

struct RunningPage: View {
    @ObservedObject var model: Model

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            StepList(model: model, failed: false)
            LogView(lines: model.log)
        }
        .padding(24)
    }
}

struct StepList: View {
    @ObservedObject var model: Model
    var failed: Bool

    var body: some View {
        Card {
            ForEach(Array(model.titles.enumerated()), id: \.offset) { i, title in
                HStack(spacing: 12) {
                    Group {
                        if i < model.current {
                            Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).accessibilityLabel("Done")
                        } else if i == model.current && failed {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(.red).accessibilityLabel("Failed")
                        } else if i == model.current {
                            ProgressView().controlSize(.small)
                        } else {
                            Image(systemName: "circle").foregroundStyle(.tertiary).accessibilityLabel("Waiting")
                        }
                    }
                    .frame(width: 20)
                    Text(title)
                    Spacer()
                    if i == model.current, !failed, let p = model.progress { ProgressView(value: p).frame(width: 140) }
                }
            }
        }
    }
}

struct LogView: View {
    var lines: [String]
    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                Text(lines.joined(separator: "\n")).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading).padding(10)
                Color.clear.frame(height: 1).id("end")
            }
            .frame(minHeight: 120)
            .background(RoundedRectangle(cornerRadius: 8).fill(Color(nsColor: .textBackgroundColor)))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Color(nsColor: .separatorColor)))
            .onChange(of: lines.count) { _ in proxy.scrollTo("end") }
        }
    }
}

struct DonePage: View {
    @ObservedObject var model: Model
    @State private var showLog = false

    private var newAgent: Bool { model.steps.contains(.installPackage(agent: true)) }
    private var removedAgent: Bool { model.steps.contains { if case .removeAgent = $0 { return true } else { return false } } }

    var body: some View {
        PageLayout {
            HStack(spacing: 10) {
                Image(systemName: "checkmark.circle.fill").font(.title).foregroundStyle(.green).accessibilityHidden(true)
                Text(!model.choice.agent && !model.choice.server ? "Skytender was removed" : "Done").font(.title3.weight(.semibold))
            }
            StepList(model: model, failed: false)
            if let pw = model.outcome.adminPassword {
                Card {
                    Text("Admin password").font(.headline)
                    CopyField(value: pw)
                    Notice(text: "Write it down now. It isn't shown again.")
                }
            }
            if let url = model.outcome.webUI {
                Card {
                    Text("Web UI").font(.headline)
                    CopyField(value: url)
                    if let u = URL(string: url) { Link("Open in the browser", destination: u) }
                    Text("If the macOS firewall is on, allow incoming connections for skytender (ports 8443 and 8444).")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if newAgent {
                Card {
                    Text("Next steps for the agent").font(.headline)
                    if let p = model.outcome.pairing, p.contains("already paired") {
                        Text("Pairing: this Mac is already paired.")
                    } else if let p = model.outcome.pairing {
                        Text("Pairing: this Mac appears in the web UI under “Awaiting approval”. Enter this code there:")
                            .fixedSize(horizontal: false, vertical: true)
                        CopyField(value: p)
                    }
                    Text("Full Disk Access: add /usr/local/bin/skytender (⌘⇧G in the file dialog), if it isn't there yet.")
                        .fixedSize(horizontal: false, vertical: true)
                    HStack {
                        Button("Open Privacy Settings") { open("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles") }
                        Button("Copy Path") { copy(Paths.command) }
                    }
                }
            }
            if (model.choice.agent && !model.state.restic) || ((model.choice.agent || model.choice.server) && !model.state.rclone) {
                Card {
                    Notice(text: "restic or rclone is missing. Install both with Homebrew:")
                    CopyField(value: "brew install restic rclone")
                }
            }
            if removedAgent {
                Card {
                    Text("Left to do").font(.headline)
                    Text("Remove skytender from Full Disk Access. If this Mac won't come back, open it in the web UI under Nodes and choose “Forget node”.")
                        .fixedSize(horizontal: false, vertical: true)
                    Button("Open Privacy Settings") { open("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles") }
                }
            }
            DisclosureGroup("Log", isExpanded: $showLog) { LogView(lines: model.log).frame(height: 160) }
        } buttons: {
            Button("Change Something Else") { model.refresh() }
            Spacer()
            Button("Quit") { NSApp.terminate(nil) }.keyboardShortcut(.defaultAction)
        }
    }
}

struct FailedPage: View {
    @ObservedObject var model: Model

    var body: some View {
        PageLayout {
            StepList(model: model, failed: true)
            Card {
                Notice(icon: "xmark.octagon.fill", color: .red, text: model.failure).textSelection(.enabled)
            }
            Text("Steps with a check mark are done. The failed one may be done in part, later ones were not started.").font(.callout).foregroundStyle(.secondary)
            LogView(lines: model.log).frame(height: 170)
        } buttons: {
            Button("Copy Log") { copy((model.log + [model.failure]).joined(separator: "\n")) }
            Spacer()
            Button("Back to the Start") { model.refresh() }.keyboardShortcut(.defaultAction)
        }
    }
}

struct CopyField: View {
    var value: String
    @State private var copied = false
    var body: some View {
        HStack {
            Text(value).font(.system(.body, design: .monospaced)).textSelection(.enabled)
                .padding(.horizontal, 10).padding(.vertical, 6)
                .background(RoundedRectangle(cornerRadius: 6).fill(Color(nsColor: .textBackgroundColor)))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color(nsColor: .separatorColor)))
            Button(copied ? "Copied" : "Copy") {
                copy(value)
                copied = true
            }
        }
    }
}

@MainActor private func copy(_ s: String) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(s, forType: .string)
}

@MainActor private func open(_ s: String) {
    if let u = URL(string: s) { NSWorkspace.shared.open(u) }
}

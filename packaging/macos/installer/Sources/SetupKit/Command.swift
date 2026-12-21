import Foundation

/// A child process with a fixed, minimal environment and no stdin.
public struct Command: Equatable, Sendable {
    public var path: String
    public var args: [String]
    public var env: [String: String]

    public init(_ path: String, _ args: [String], env: [String: String] = [:]) {
        self.path = path
        self.args = args
        self.env = env
    }

    /// Runs it and hands over stdout and stderr line by line. Returns the exit status.
    public func run(onLine: (String) -> Void) throws -> Int32 {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
        p.environment = ["PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8"].merging(env) { $1 }
        p.currentDirectoryURL = URL(fileURLWithPath: "/")
        p.standardInput = FileHandle.nullDevice
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = pipe
        try p.run()
        var buf = Data()
        while case let chunk = pipe.fileHandleForReading.availableData, !chunk.isEmpty {
            buf.append(chunk)
            while let nl = buf.firstIndex(of: 0x0a) {
                onLine(String(decoding: buf[buf.startIndex..<nl], as: UTF8.self))
                buf.removeSubrange(buf.startIndex...nl)
            }
        }
        if !buf.isEmpty { onLine(String(decoding: buf, as: UTF8.self)) }
        p.waitUntilExit()
        return p.terminationStatus
    }

    /// Everything it prints, "" if it can't be started.
    public func output() -> String {
        var lines: [String] = []
        _ = try? run { lines.append($0) }
        return lines.joined(separator: "\n")
    }
}

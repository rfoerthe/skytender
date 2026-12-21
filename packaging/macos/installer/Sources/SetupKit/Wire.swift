import Foundation

/// App → helper, one JSON line. The helper decides itself how a step is done; the request names
/// no paths and no commands.
public struct Request: Codable, Sendable {
    public var steps: [Step]
    public var server: ServerSetup?
    public init(steps: [Step], server: ServerSetup?) {
        self.steps = steps
        self.server = server
    }
}

public struct Outcome: Codable, Equatable, Sendable {
    public var webUI: String?
    public var adminPassword: String?
    public var pairing: String?
    public init() {}
}

/// Helper → app, JSON lines. `done` or `failed` is the last one.
public enum Event: Codable, Sendable {
    case started(step: Int)
    case progress(Double)
    case log(String)
    case done(Outcome)
    case failed(step: Int?, message: String)
}

public struct WireError: Error, CustomStringConvertible {
    public var description: String
    init(_ what: String) { description = "\(what): \(String(cString: strerror(errno)))" }
}

/// JSON lines over a connected Unix socket. Passphrase and admin password only pass through
/// here, they never touch the disk or an argument list.
public final class Channel: @unchecked Sendable {
    private let fd: Int32
    private var buf = Data()

    init(fd: Int32) {
        self.fd = fd
        // A closed app must not kill the helper halfway through
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
    }
    deinit { close(fd) }

    public func send<T: Encodable>(_ value: T) throws {
        var data = try JSONEncoder().encode(value)
        data.append(0x0a)
        try data.withUnsafeBytes { p in
            var off = 0
            while off < p.count {
                let n = write(fd, p.baseAddress! + off, p.count - off)
                if n < 0 && errno == EINTR { continue }
                if n <= 0 { throw WireError("sending") }
                off += n
            }
        }
    }

    /// The next message, nil at the end of the connection.
    public func receive<T: Decodable>(_ type: T.Type) throws -> T? {
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            if let nl = buf.firstIndex(of: 0x0a) {
                let line = Data(buf[buf.startIndex..<nl])
                buf.removeSubrange(buf.startIndex...nl)
                return try JSONDecoder().decode(type, from: line)
            }
            let n = read(fd, &chunk, chunk.count)
            if n < 0 && errno == EINTR { continue }
            if n < 0 { throw WireError("receiving") }
            if n == 0 { return nil }
            buf.append(contentsOf: chunk[0..<n])
        }
    }

    public static func connect(to path: String) throws -> Channel {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw WireError("socket") }
        guard withAddress(path, { Darwin.connect(fd, $0, $1) }) == 0 else {
            defer { close(fd) }
            throw WireError("connecting to the installer")
        }
        return Channel(fd: fd)
    }
}

/// The app's end: a socket in a directory only this user (and root) can enter.
public final class Listener: @unchecked Sendable {
    public let path: String
    private let dir: String
    private let fd: Int32

    public init() throws {
        var template = Array((NSTemporaryDirectory() + "skytender.XXXXXX").utf8CString)
        guard mkdtemp(&template) != nil else { throw WireError("temporary directory") }   // mode 0700
        dir = String(cString: template)
        path = dir + "/s"
        fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0, withAddress(path, { bind(fd, $0, $1) }) == 0, listen(fd, 1) == 0 else {
            throw WireError("socket")
        }
    }
    deinit { stop() }

    /// Waits for the helper, which must run as `uid`; gives up after `timeout` seconds.
    public func accept(uid: uid_t, timeout: Int32) throws -> Channel {
        var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
        guard poll(&p, 1, timeout * 1000) == 1 else {
            errno = ETIMEDOUT
            throw WireError("starting the helper")
        }
        let c = Darwin.accept(fd, nil, nil)
        guard c >= 0 else { throw WireError("accept") }
        var peer = uid_t(), group = gid_t()
        guard getpeereid(c, &peer, &group) == 0, peer == uid else {
            close(c)
            errno = EPERM
            throw WireError("checking the helper")
        }
        return Channel(fd: c)
    }

    private var stopped = false
    public func stop() {
        guard !stopped else { return }
        stopped = true
        close(fd)
        unlink(path)
        rmdir(dir)
    }
}

private func withAddress(_ path: String, _ body: (UnsafePointer<sockaddr>, socklen_t) -> Int32) -> Int32 {
    var a = sockaddr_un()
    a.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8)
    guard bytes.count < MemoryLayout.size(ofValue: a.sun_path) else {
        errno = ENAMETOOLONG
        return -1
    }
    withUnsafeMutableBytes(of: &a.sun_path) { $0.copyBytes(from: bytes) }
    return withUnsafePointer(to: &a) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { body($0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    }
}

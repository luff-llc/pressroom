import Foundation

/// A simulator lease held by one agent session or task.
public struct Lease: Codable, Equatable, Sendable {
    public var owner: String
    public enum Kind: String, Codable, Sendable { case simulator }
    public var kind: Kind
    /// The simulator UDID.
    public var id: String
    public var createdAt: Date
    public var expiresAt: Date
    /// For simulators: this lease's own id, so one owner can hold several and give up one.
    public var lease: String?
    /// For simulators: when devdisk last saw the simulator in use (an app or a test running in
    /// it, or a tool on the Mac naming it), or the owner renewed. Idle release counts from here.
    public var lastActiveAt: Date?

    public init(owner: String, kind: Kind, id: String, createdAt: Date, expiresAt: Date,
                lease: String? = nil, lastActiveAt: Date? = nil) {
        self.owner = owner
        self.kind = kind
        self.id = id
        self.createdAt = createdAt
        self.expiresAt = expiresAt
        self.lease = lease
        self.lastActiveAt = lastActiveAt
    }

    /// The id `release --lease` and `renew --lease` take. A simulator lease written before
    /// leases had their own id answers to its UDID.
    public var leaseID: String { lease ?? id }

    public static func newSimulatorID() -> String {
        "sim-" + UUID().uuidString.prefix(8).lowercased()
    }
}

/// Leases live in one JSON file, guarded by `flock` so parallel agents cannot double-book.
public struct LeaseStore: Sendable {
    public var url: URL

    public init(home: URL = FileManager.default.homeDirectoryForCurrentUser) {
        if let dir = ProcessInfo.processInfo.environment["DEVDISK_STATE_DIR"], !dir.isEmpty {
            url = URL(fileURLWithPath: dir).appendingPathComponent("leases.json")
        } else {
            url = home.appendingPathComponent(".local/state/devdisk/leases.json")
        }
    }

    public init(url: URL) { self.url = url }

    public func read() -> [Lease] {
        (try? readForUpdate()) ?? []
    }

    private func readForUpdate() throws -> [Lease] {
        let data: Data
        do { data = try Data(contentsOf: url) }
        catch CocoaError.fileReadNoSuchFile { return [] }
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return try decoder.decode([Lease].self, from: data)
    }

    /// Runs `body` with exclusive access to the leases and saves what it leaves behind.
    /// Changes the leases under the lock. Throws when the lock cannot be taken or the change
    /// cannot be saved, so no caller reports a lease it does not hold.
    @discardableResult
    public func mutate<T>(_ body: (inout [Lease]) -> T) throws -> T {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let lock = open(url.path + ".lock", O_CREAT | O_RDWR, 0o644)
        guard lock >= 0, flock(lock, LOCK_EX) == 0 else {
            if lock >= 0 { close(lock) }
            throw CocoaError(.fileWriteNoPermission, userInfo: [NSFilePathErrorKey: url.path + ".lock"])
        }
        defer {
            flock(lock, LOCK_UN)
            close(lock)
        }
        // Never overwrite a damaged store or act as if its leases had expired.
        var leases = try readForUpdate()
        let before = leases
        let result = body(&leases)
        if leases != before {
            let encoder = JSONEncoder()
            encoder.dateEncodingStrategy = .iso8601
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            try encoder.encode(leases).write(to: url, options: .atomic)
        }
        return result
    }
}

/// Parses `90s`, `30m`, `2h`, `1d` or plain seconds.
public func parseDuration(_ text: String) -> TimeInterval? {
    let units: [Character: Double] = ["s": 1, "m": 60, "h": 3600, "d": 86400]
    if let last = text.last, let unit = units[last] {
        return Double(text.dropLast()).flatMap { $0 >= 0 ? $0 * unit : nil }
    }
    return Double(text).flatMap { $0 >= 0 ? $0 : nil }
}

public func formatDuration(_ seconds: TimeInterval) -> String {
    let s = Int(max(0, seconds))
    if s >= 172_800 { return "\(s / 86400)d" }
    if s >= 3600 { return "\(s / 3600)h\(String(format: "%02d", s % 3600 / 60))m" }
    return "\(s / 60)m"
}

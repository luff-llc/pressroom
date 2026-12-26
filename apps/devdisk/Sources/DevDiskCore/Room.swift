import Foundation

/// Answers "can a job that writes `need` bytes start without dropping below the floor?" and,
/// when it cannot, names the safe findings that would make room.
public struct RoomPlan: Codable, Sendable {
    /// Free counting what macOS evicts on demand when something writes (purgeable data:
    /// snapshots, iCloud copies, caches it manages): the volume's capacity for important use.
    public var freeBytes: Int64
    /// The level nothing new should start below: pressroom's `disk_floor_gb`, else 20 GB.
    public var floorBytes: Int64
    public var needBytes: Int64
    /// Free minus floor covers the need right now.
    public var enough: Bool
    public var shortfallBytes: Int64
    /// Safe findings, oldest first, that cover the shortfall; all safe findings if they cannot.
    public var findings: [Finding]
    public var findingsBytes: Int64
    /// Whether cleaning `findings` would cover the shortfall, by measured size. APFS clones
    /// can share blocks, so the space actually freed may be less.
    public var coverable: Bool
    /// The command that removes `findings`.
    public var command: [String]
    /// What the time budget cut short: "scan" when the scan gave nothing in time, else the
    /// scan's own unfinished parts. Empty when everything finished.
    public var unfinished: [String] = []
    /// Big output written today that no claim, lease, pin or exclusion covers, with its likely
    /// owner when one can be told.
    public var unclaimed: [Unclaimed] = []

    public struct Unclaimed: Codable, Sendable {
        public var path: String
        public var bytes: Int64
        /// The session or process working in it, or nil: "unclaimed", never a guess.
        public var owner: String?
    }

    /// Output this big, written today and covered by nothing, is named in a short status.
    public static let unclaimedMinimum: Int64 = 2 << 30

    /// Pressroom's floor from its `machine.conf`, or 20 GB.
    public static func floor(home: URL) -> Int64 {
        MachineConf.value("disk_floor_gb", home: home).flatMap(Double.init).map { Int64($0 * Double(1 << 30)) } ?? 20 << 30
    }

    /// `scanOptions` are the scan's own options as given (`--root`, `--min-size`, `--exclude`...),
    /// carried into the suggested command so its clean finds what this plan found.
    public static func plan(need: Int64, floor: Int64, volume: VolumeStatus, scanOptions: [String] = [],
                            wall: TimeInterval? = nil, scan: @escaping () -> ScanReport) -> RoomPlan {
        let free = volume.roomBytes
        let (shortfall, overflow) = need.subtractingReportingOverflow(free - floor)
        let missing = overflow ? Int64.max : max(0, shortfall)
        var plan = RoomPlan(freeBytes: free, floorBytes: floor, needBytes: need, enough: missing == 0,
                            shortfallBytes: missing, findings: [], findingsBytes: 0, coverable: missing == 0, command: [])
        guard missing > 0 else { return plan }
        let report: ScanReport?
        if let wall { report = within(wall, scan) } else { report = scan() }
        guard let report else {
            plan.unfinished = ["scan"]
            return plan
        }
        plan.unfinished = report.unfinished
        plan.unclaimed = report.findings
            .filter { $0.bytes >= unclaimedMinimum && $0.ageDays == 0 && $0.tier != .info }
            .prefix(5).map { Unclaimed(path: $0.path, bytes: $0.bytes, owner: nil) }
        var request = CleanRequest()
        request.needBytes = missing
        request.categories = Set(Category.allCases)
        plan.findings = Cleaner.select(report.findings, request)
        plan.findingsBytes = plan.findings.reduce(0) { $0 + $1.bytes }
        plan.coverable = plan.findingsBytes >= missing
        plan.command = ["devdisk", "clean", "--need", String(missing)] + scanOptions + ["--apply"]
        return plan
    }
}

/// Pressroom's `~/.pressroom/machine.conf` (or `$PRESSROOM_HOME/machine.conf`): `key = value`
/// lines, `#` starts a comment. One file holds the machine's limits, so press, devdisk and the
/// daemon read the same ones.
public enum MachineConf {
    public static func value(_ key: String, text: String) -> String? {
        for line in text.split(separator: "\n") {
            let content = line.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
            let parts = content.split(separator: "=", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
            if parts.count == 2, parts[0] == key { return parts[1] }
        }
        return nil
    }

    public static func value(_ key: String, home: URL = FileManager.default.homeDirectoryForCurrentUser) -> String? {
        let conf = PressroomLeases.folder(home: home).appendingPathComponent("machine.conf")
        return (try? String(contentsOf: conf, encoding: .utf8)).flatMap { value(key, text: $0) }
    }
}

/// The body's result if it finishes within `seconds`, else nil. A body that runs over is left
/// to end on its own thread; nothing waits for it.
func within<T>(_ seconds: TimeInterval, _ body: @escaping () -> T) -> T? {
    let done = DispatchSemaphore(value: 0)
    let lock = NSLock()
    var value: T?
    Thread.detachNewThread {
        let result = body()
        lock.lock(); value = result; lock.unlock()
        done.signal()
    }
    guard done.wait(timeout: .now() + max(0, seconds)) == .success else { return nil }
    lock.lock(); defer { lock.unlock() }
    return value
}

/// Who is likely writing a folder nothing claims: the one session, Pressroom job or process
/// whose working folder is inside it. Two or more, or none, is no answer.
public enum Owners {
    public struct Process: Sendable {
        public var pid: Int32
        public var parent: Int32
        public var command: String
        public var cwd: String?
        /// The agent session it runs for, from its environment (claude:<id>, codex:<id>).
        public var session: String?
        public init(pid: Int32, parent: Int32, command: String, cwd: String?, session: String?) {
            self.pid = pid; self.parent = parent; self.command = command; self.cwd = cwd; self.session = session
        }
    }

    /// `jobs`: Pressroom job holders by process id, from its leases.
    static func likely(_ path: String, processes: [Process], jobs: [Int32: String]) -> String? {
        let byPid = Dictionary(processes.map { ($0.pid, $0) }, uniquingKeysWith: { a, _ in a })
        let inside = processes.filter { p in p.cwd.map { Files.contains(path, $0) } ?? false }
        guard !inside.isEmpty else { return nil }
        // Each process inside answers for the nearest session or job above it, else for itself.
        var owners: Set<String> = []
        for process in inside {
            var cursor: Process? = process
            var owner: String?
            var seen: Set<Int32> = []
            while let p = cursor, seen.insert(p.pid).inserted {
                if let session = p.session { owner = session; break }
                if let job = jobs[p.pid] { owner = "pressroom job " + job; break }
                cursor = byPid[p.parent]
            }
            let name = owner ?? "process \(process.pid) (\((process.command as NSString).lastPathComponent))"
            owners.insert(name)
        }
        guard owners.count == 1, let owner = owners.first else { return nil }
        return owner
    }

    /// This user's processes with their working folders and agent sessions: one ps and one
    /// lsof. Empty when either fails.
    static func current() -> [Process] {
        let listing = Shell.run("/bin/ps", ["-wwEx", "-U", String(getuid()), "-o", "pid=,ppid=,command="], timeout: 5)
        let cwds = Shell.run("/usr/sbin/lsof", ["-a", "-d", "cwd", "-u", String(getuid()), "-Fpn"], timeout: 5)
        guard listing.status == 0, cwds.status == 0 || cwds.status == 1 else { return [] }
        var cwd: [Int32: String] = [:]
        var pid: Int32 = 0
        for line in cwds.output.split(separator: "\n") {
            if line.first == "p" { pid = Int32(line.dropFirst()) ?? 0 }
            if line.first == "n" { cwd[pid] = String(line.dropFirst()) }
        }
        return listing.output.split(separator: "\n").compactMap { line in
            let parts = line.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: true)
            guard parts.count == 3, let id = Int32(parts[0]), let parent = Int32(parts[1]) else { return nil }
            let rest = parts[2].split(separator: " ")
            let session = rest.lazy.compactMap { token -> String? in
                for (key, label) in [("CLAUDE_CODE_SESSION_ID=", "claude:"), ("CODEX_THREAD_ID=", "codex:")]
                    where token.hasPrefix(key) && token.count > key.count {
                    return label + token.dropFirst(key.count)
                }
                return nil
            }.first
            return Process(pid: id, parent: parent, command: rest.first.map(String.init) ?? "", cwd: cwd[id], session: session)
        }
    }

    /// Pressroom jobs by process id, from its lease files.
    static func jobs(home: URL) -> [Int32: String] {
        var jobs: [Int32: String] = [:]
        for lease in PressroomLeases.load(from: PressroomLeases.folder(home: home), now: Date()).leases {
            if let pid = lease.pid { jobs[pid] = lease.holder }
        }
        return jobs
    }
}

import Foundation

public struct SimDevice: Codable, Equatable, Sendable {
    public var udid: String
    public var name: String
    public var state: String
    public var runtime: String
    public var deviceType: String
    public var isAvailable: Bool
    public var dataBytes: Int64
    public var lastUsedAt: Date?

    public var isBooted: Bool { state == "Booted" }
    /// Devices devdisk created and may hand out. Anything else belongs to whoever made it.
    public var isPooled: Bool { name.hasPrefix(SimPlanner.poolPrefix) }
}

/// What a booted simulator costs right now.
public struct SimUsage: Codable, Equatable, Sendable {
    /// Sum of resident memory over the simulator's processes. Shared pages are counted
    /// once per process, so this overstates; it is still the right signal for "too many".
    public var residentBytes: Int64 = 0
    public var processes = 0
    public var bootedSeconds: TimeInterval = 0
}

public struct SimLimits: Sendable {
    /// Booted simulators allowed at once. A booted simulator runs a few hundred processes.
    public var maxBooted: Int
    /// `kern.memorystatus_level` (percent of memory available) required before another boot.
    public var minFreePercent = 20
    /// Pooled devices kept per device type and runtime.
    public var poolMax = 3
    /// How long a lease lasts unless renewed (`$DEVDISK_SIM_TTL`, default 1h).
    public var leaseTTL: TimeInterval
    /// A lease whose simulator shows no use for this long is released early (`$DEVDISK_SIM_IDLE`, default 20m).
    public var leaseIdle: TimeInterval
    /// Unleased booted simulators are shut down after this long.
    public var idle: TimeInterval = 2 * 3600
    /// Shut-down temporary simulators are deleted after this long unused.
    public var tempAge: TimeInterval = 24 * 3600
    public var tempPattern = "(?i)(^|[-_ ])(te?mp)([-_ ]|$)"
    /// How long an unleased booted simulator stays in use after it was last seen driven, or first
    /// seen at all (`$DEVDISK_SIM_GRACE`, default 15m).
    public var strayGrace: TimeInterval = 15 * 60
    /// How long a boot may take to bring up SpringBoard (`$DEVDISK_SIM_BOOT_MINUTES`, default 5).
    public var bootTimeout: TimeInterval = 300

    /// `maxBooted` is `sim_max_booted` from machine.conf, so press and devdisk always agree;
    /// `$DEVDISK_MAX_BOOTED` only when the conf has none; else RAM / 32 GB.
    public init(memoryBytes: UInt64 = ProcessInfo.processInfo.physicalMemory,
                environment: [String: String] = ProcessInfo.processInfo.environment,
                conf: String? = MachineConf.value("sim_max_booted")) {
        let positive = { (text: String?) in text.flatMap(Int.init).flatMap { $0 > 0 ? $0 : nil } }
        maxBooted = positive(conf) ?? positive(environment["DEVDISK_MAX_BOOTED"]) ?? max(1, Int(memoryBytes >> 30) / 32)
        leaseTTL = environment["DEVDISK_SIM_TTL"].flatMap(parseDuration).flatMap { $0 > 0 ? $0 : nil } ?? 3600
        leaseIdle = environment["DEVDISK_SIM_IDLE"].flatMap(parseDuration).flatMap { $0 > 0 ? $0 : nil } ?? 20 * 60
        if let grace = environment["DEVDISK_SIM_GRACE"].flatMap(parseDuration), grace >= 0 { strayGrace = grace }
        if let minutes = environment["DEVDISK_SIM_BOOT_MINUTES"].flatMap(Double.init), minutes > 0 { bootTimeout = minutes * 60 }
    }
}

public struct SimUse: Equatable, Sendable {
    public var driven: Set<String> = []
    public var apps: Set<String> = []
    /// Every simulator that is booted, used or not.
    public var booted: Set<String> = []
    public var all: Set<String> { driven.union(apps) }
}

public struct ReapAction: Codable, Equatable, Sendable {
    public var udid: String
    public var name: String
    /// `shutdown` or `delete`.
    public var action: String
    public var reason: String
    public var bytes: Int64
    public var residentBytes: Int64
    public var outcome: String = "planned"
}

/// Pure decisions, kept apart from `simctl` so they can be tested.
public enum SimPlanner {
    public static let poolPrefix = "devdisk-"

    /// Whether SpringBoard runs inside the simulator `udid`: the sign an iOS boot finished, which
    /// `simctl bootstatus` alone does not give when the system's daemons crash-loop.
    /// Input is the output of `ps -axo pid=,ppid=,rss=,etime=,command=`.
    public static func springBoardRunning(udid: String, psOutput: String) -> Bool {
        var parent: [Int: Int] = [:]
        var root: Int?
        var boards: [Int] = []
        for line in psOutput.split(separator: "\n") {
            let parts = line.split(separator: " ", maxSplits: 4, omittingEmptySubsequences: true)
            guard parts.count == 5, let pid = Int(parts[0]), let ppid = Int(parts[1]) else { continue }
            parent[pid] = ppid
            let command = parts[4]
            if command.hasPrefix("launchd_sim "), command.contains("/Devices/\(udid)/") { root = pid }
            if command.contains("/SpringBoard.app/SpringBoard") { boards.append(pid) }
        }
        guard let root else { return false }
        return boards.contains { pid in
            var current = pid, steps = 0
            while let up = parent[current], steps < 64 {
                if up == root { return true }
                current = up
                steps += 1
            }
            return false
        }
    }

    /// Boots a device, and if the boot does not finish, shuts it down, erases it and boots the
    /// now fresh device once more. A device that fails both is shut down and erased again, so it
    /// is never left booted half-way. True when a boot finished.
    public static func bootWithRetry(boot: () -> Bool, reset: () -> Void) -> Bool {
        for _ in 0..<2 {
            if boot() { return true }
            reset()
        }
        return false
    }

    public enum Pick: Equatable {
        case reuse(SimDevice)
        case create(name: String)
        /// The pool is at its cap and every device is leased.
        case full(holders: [Lease])
    }

    public static func active(_ leases: [Lease], now: Date) -> [Lease] {
        leases.filter { $0.kind == .simulator && $0.expiresAt > now }
    }

    /// `flavor` says whether a device is "slim" or "stock" (nil: it has no such state); with
    /// `want`, a free device already in that state comes first, booted before shut down, then a
    /// shut-down one acquire can turn over. A booted free device in the other state is never
    /// handed out: it cannot be turned over while it runs.
    public static func pick(devices: [SimDevice], leases: [Lease], owner: String, deviceType: String,
                            runtime: String, limits: SimLimits, now: Date, inUse: Set<String> = [],
                            want: SimFlavor? = nil, flavor: (SimDevice) -> String? = { _ in nil }) -> Pick {
        let live = active(leases, now: now)
        let pool = devices.filter { $0.isPooled && $0.isAvailable && $0.deviceType == deviceType && $0.runtime == runtime }
        // Every acquire is a lease of its own: an owner that already holds a device gets another one,
        // so two runs under one owner never share a simulator (and one's release cannot end the other's).
        // A device something is using now is never handed out, leased or not.
        let free = pool.filter { d in !live.contains { $0.id == d.udid } && !inUse.contains(d.udid) }
        func matches(_ d: SimDevice) -> Bool { want.map { w in flavor(d).map { $0 == w.rawValue } ?? true } ?? true }
        // A booted free device is already warm; prefer it over booting another.
        if let device = free.first(where: { $0.isBooted && matches($0) }) ?? free.first(where: { !$0.isBooted && matches($0) })
            ?? free.first(where: { !$0.isBooted }) {
            return .reuse(device)
        }
        if pool.count >= limits.poolMax {
            return .full(holders: live.filter { lease in pool.contains { $0.udid == lease.id } })
        }
        let short = deviceType.split(separator: ".").last.map(String.init) ?? deviceType
        let taken = Set(devices.map(\.name))
        let name = (1...).lazy.map { "\(poolPrefix)\(short)-\($0)" }.first { !taken.contains($0) }!
        return .create(name: name)
    }

    /// Why another simulator may not boot now, or nil when it may.
    public static func bootRefusal(devices: [SimDevice], memoryLevel: Int?, limits: SimLimits) -> String? {
        let booted = devices.filter(\.isBooted).count
        if booted >= limits.maxBooted {
            return "\(booted) of \(limits.maxBooted) allowed simulators are already booted"
        }
        if let level = memoryLevel, level < limits.minFreePercent {
            return "only \(level)% of memory is available (need \(limits.minFreePercent)%)"
        }
        return nil
    }

    public static func reap(devices: [SimDevice], usage: [String: SimUsage], leases: [Lease],
                            limits: SimLimits, now: Date, inUse: Set<String> = []) -> [ReapAction] {
        let live = active(leases, now: now)
        let temp = try? NSRegularExpression(pattern: limits.tempPattern)
        return devices.compactMap { device in
            if live.contains(where: { $0.id == device.udid }) || inUse.contains(device.udid) { return nil }
            let use = usage[device.udid] ?? SimUsage()
            func action(_ kind: String, _ reason: String) -> ReapAction {
                ReapAction(udid: device.udid, name: device.name, action: kind, reason: reason,
                           bytes: device.dataBytes, residentBytes: use.residentBytes)
            }
            if !device.isAvailable { return action("delete", "its runtime is not installed, so it cannot boot") }
            if device.isBooted {
                // A pooled simulator with no lease and nothing using it is a stray: whoever booted it
                // is done. It goes back to the pool after the lease idle time, not the 2h kept for
                // simulators devdisk does not own.
                guard use.bootedSeconds >= (device.isPooled ? limits.leaseIdle : limits.idle) else { return nil }
                return action("shutdown", "booted \(formatDuration(use.bootedSeconds)) with no lease; data is kept")
            }
            let isTemp = temp?.firstMatch(in: device.name, range: NSRange(device.name.startIndex..., in: device.name)) != nil
            guard isTemp, device.state == "Shutdown" else { return nil }
            let unused = device.lastUsedAt.map { now.timeIntervalSince($0) } ?? .infinity
            guard unused >= limits.tempAge else { return nil }
            return action("delete", device.lastUsedAt == nil ? "temporary simulator that was never booted"
                                                             : "temporary simulator unused for \(formatDuration(unused))")
        }
    }

    /// What `release` may do with the simulator of a lease it has just ended.
    public enum GiveBack: Equatable, Sendable {
        /// Another lease holds it, a process still drives it, or the process list cannot be read.
        case stillLeased, stillDriven, unknown
        /// Nothing uses it: shut it down, or keep it booted when asked to.
        case free

        /// What sim-seen.json says of the device afterwards. One left running because something may
        /// be using it was used just now, and keeps the whole grace once that ends; one kept booted
        /// on purpose is free at once; one shut down or leased has no record.
        public func seen(now: Date, keptBooted: Bool) -> Date? {
            switch self {
            case .stillLeased: return nil
            case .stillDriven, .unknown: return now
            case .free: return keptBooted ? .distantPast : nil
            }
        }
    }

    /// `driven` is nil when the process list could not be read.
    public static func giveBack(_ udid: String, leased: Set<String>, driven: Set<String>?) -> GiveBack {
        if leased.contains(udid) { return .stillLeased }
        guard let driven else { return .unknown }
        return driven.contains(udid) ? .stillDriven : .free
    }

    /// What uses each simulator right now. *Driven*: a test runner (`*-Runner.app`, XCTRunner, an
    /// `.xctest`) runs inside it, or a tool on the Mac (`xcodebuild`, `xctest`, `xcrun`/`simctl`)
    /// names its UDID or its name on the command line. *Apps*: an app installed into it runs, with
    /// nothing driving it (a leftover of finished tests, or a person's app).
    /// Not use: an app extension (`.appex`, such as a widget) the system keeps alive after its app
    /// and tests are gone, and a `simctl spawn <udid> notifyutil` watcher, which only listens.
    /// Input is the output of `ps -axo pid=,ppid=,rss=,etime=,command=`; `names` maps UDID to name.
    public static func use(psOutput: String, names: [String: String] = [:]) -> SimUse {
        var parent: [Int: Int] = [:]
        var commands: [Int: Substring] = [:]
        var roots: [Int: String] = [:]
        for line in psOutput.split(separator: "\n") {
            let parts = line.split(separator: " ", maxSplits: 4, omittingEmptySubsequences: true)
            guard parts.count == 5, let pid = Int(parts[0]), let ppid = Int(parts[1]) else { continue }
            parent[pid] = ppid
            commands[pid] = parts[4]
            if parts[4].hasPrefix("launchd_sim "), let range = parts[4].range(of: "/Devices/") {
                roots[pid] = String(parts[4][range.upperBound...].prefix(36))
            }
        }
        func simulator(of pid: Int) -> String? {
            var current = pid
            var steps = 0
            while let up = parent[current], steps < 64 {
                if let udid = roots[current] { return udid }
                current = up
                steps += 1
            }
            return roots[current]
        }
        /// Whether `command` names `name` as a whole word: `devdisk-iPhone-18-Pro-1` is not `…-10`.
        func mentions(_ command: Substring, _ name: String) -> Bool {
            var search = command.startIndex..<command.endIndex
            while let found = command.range(of: name, range: search) {
                let before = found.lowerBound == command.startIndex ? nil : command[command.index(before: found.lowerBound)]
                let after = found.upperBound == command.endIndex ? nil : command[found.upperBound]
                let edge = { (c: Character?) in c.map { !($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") } ?? true }
                if edge(before) && edge(after) { return true }
                search = found.upperBound..<command.endIndex
            }
            return false
        }
        let tools: Set<String> = ["xcodebuild", "xctest", "xcrun", "simctl"]
        let known = Set(roots.values).union(names.keys)
        var use = SimUse()
        use.booted = Set(roots.values)
        for (pid, command) in commands where roots[pid] == nil {
            if let udid = simulator(of: pid) {
                // Judge by the executable, not its arguments. A path with a space cuts this short,
                // which only ever counts more as use.
                let executable = command.split(separator: " ").first ?? ""
                let installed = executable.contains("/data/Containers/Bundle/Application/") && !executable.contains(".appex/")
                if executable.contains("-Runner.app/") || command.contains("XCTRunner") || command.contains(".xctest") {
                    use.driven.insert(udid)
                } else if installed {
                    use.apps.insert(udid)
                }
            } else {
                let tool = command.split(separator: " ").first.map { String($0.split(separator: "/").last ?? "") } ?? ""
                guard tools.contains(tool) else { continue }
                // `simctl spawn <udid> notifyutil …` (possibly behind `xcrun`) only listens.
                let words = command.split(separator: " ")
                if let simctl = words.firstIndex(where: { $0.split(separator: "/").last == "simctl" }), words.count > simctl + 3,
                   words[simctl + 1] == "spawn", words[simctl + 3].split(separator: "/").last == "notifyutil" { continue }
                for udid in known where command.contains(udid) || names[udid].map({ mentions(command, $0) }) == true {
                    use.driven.insert(udid)
                }
            }
        }
        return use
    }

    /// The one in-use verdict, for status, acquire and reap alike.
    /// A driven device is in use. A leased device running its apps is in use (its lease covers
    /// them). An unleased booted device stays in use for `grace` after it was last seen driven, so a
    /// test queue between two runs keeps its device. devdisk sees use only when it runs, so one it
    /// has no record of may have been driven until a moment ago: it gets the whole grace from that
    /// first look, whether or not an app still runs in it. `seen` remembers, per unleased device,
    /// when; the record stays while the device is booted, so the grace never restarts.
    public static func inUse(_ use: SimUse, leased: Set<String>, seen: inout [String: Date], now: Date,
                             grace: TimeInterval) -> Set<String> {
        for udid in leased { seen[udid] = nil }
        for udid in use.driven where !leased.contains(udid) { seen[udid] = now }
        for udid in use.booted where !leased.contains(udid) && seen[udid] == nil { seen[udid] = now }
        seen = seen.filter { udid, at in now.timeIntervalSince(at) < grace || use.booted.contains(udid) }
        var inUse = use.driven.union(use.apps.intersection(leased))
        for (udid, at) in seen where now.timeIntervalSince(at) < grace { inUse.insert(udid) }
        return inUse
    }

    /// Marks the simulator leases whose device is in use now, and renews them: a lease is never
    /// let lapse while its device is in use, even one already past its end, so a long test run
    /// keeps its device. Call it before dropping expired leases.
    public static func observe(_ leases: inout [Lease], inUse: Set<String>, ttl: TimeInterval, now: Date) {
        for i in leases.indices where leases[i].kind == .simulator && inUse.contains(leases[i].id) {
            leases[i].lastActiveAt = now
            leases[i].expiresAt = max(leases[i].expiresAt, now.addingTimeInterval(ttl))
        }
    }

    /// Live simulator leases whose device is not in use now and has not been seen in use (or
    /// renewed) for `limits.leaseIdle`. devdisk only sees use when it runs, so a short check
    /// between two devdisk runs can be missed; a long one is always caught while it runs.
    public static func idleLeases(_ leases: [Lease], inUse: Set<String>, limits: SimLimits, now: Date) -> [Lease] {
        active(leases, now: now).filter { lease in
            !inUse.contains(lease.id)
                && now.timeIntervalSince(max(lease.createdAt, lease.lastActiveAt ?? lease.createdAt)) >= limits.leaseIdle
        }
    }

    /// Attributes processes to simulators by walking down from each `launchd_sim`.
    /// Input is the output of `ps -axo pid=,ppid=,rss=,etime=,command=`.
    public static func usage(psOutput: String) -> [String: SimUsage] {
        struct Row { var ppid: Int; var rss: Int64 }
        var rows: [Int: Row] = [:]
        var children: [Int: [Int]] = [:]
        var roots: [(pid: Int, udid: String, seconds: TimeInterval)] = []
        for line in psOutput.split(separator: "\n") {
            let parts = line.split(separator: " ", maxSplits: 4, omittingEmptySubsequences: true)
            guard parts.count == 5, let pid = Int(parts[0]), let ppid = Int(parts[1]), let rss = Int64(parts[2]) else { continue }
            rows[pid] = Row(ppid: ppid, rss: rss * 1024)
            children[ppid, default: []].append(pid)
            let command = parts[4]
            if command.hasPrefix("launchd_sim "), let range = command.range(of: "/Devices/") {
                roots.append((pid, String(command[range.upperBound...].prefix(36)), elapsedSeconds(String(parts[3]))))
            }
        }
        var result: [String: SimUsage] = [:]
        for root in roots {
            var use = SimUsage(bootedSeconds: root.seconds)
            var queue = [root.pid]
            var seen: Set<Int> = []
            while let pid = queue.popLast() {
                guard seen.insert(pid).inserted, let row = rows[pid] else { continue }
                use.residentBytes += row.rss
                use.processes += 1
                queue += children[pid] ?? []
            }
            result[root.udid] = use
        }
        return result
    }

    /// Parses ps `etime`: `[[dd-]hh:]mm:ss`.
    static func elapsedSeconds(_ text: String) -> TimeInterval {
        var days = 0.0
        var clock = Substring(text)
        if let dash = text.firstIndex(of: "-") {
            days = Double(text[..<dash]) ?? 0
            clock = text[text.index(after: dash)...]
        }
        let seconds = clock.split(separator: ":").reduce(0.0) { $0 * 60 + (Double($1) ?? 0) }
        return days * 86400 + seconds
    }
}

/// Everything that touches `simctl` and the running system.
enum SimHost {
    static func devices() -> [SimDevice] {
        guard let data = Shell.run("xcrun", ["simctl", "list", "devices", "-j"], timeout: 60).output.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let runtimes = root["devices"] as? [String: [[String: Any]]] else { return [] }
        let iso = ISO8601DateFormatter()
        return runtimes.flatMap { runtime, list in
            list.compactMap { d -> SimDevice? in
                guard let udid = d["udid"] as? String else { return nil }
                return SimDevice(udid: udid, name: d["name"] as? String ?? udid, state: d["state"] as? String ?? "Unknown",
                                 runtime: runtime, deviceType: d["deviceTypeIdentifier"] as? String ?? "",
                                 isAvailable: d["isAvailable"] as? Bool ?? false,
                                 dataBytes: (d["dataPathSize"] as? NSNumber)?.int64Value ?? 0,
                                 lastUsedAt: (d["lastUsedAt"] as? String).flatMap(iso.date))
            }
        }.sorted { ($0.isBooted ? 0 : 1, $0.name) < ($1.isBooted ? 0 : 1, $1.name) }
    }

    /// The process list, or nil when ps failed, timed out or listed nothing.
    static func processes() -> String? {
        let run = Shell.run("/bin/ps", ["-axo", "pid=,ppid=,rss=,etime=,command="], timeout: 30)
        return run.status == 0 && !run.output.isEmpty ? run.output : nil
    }

    static func usage() -> [String: SimUsage] {
        SimPlanner.usage(psOutput: processes() ?? "")
    }

    /// What uses each simulator, or nil when the process list cannot be read: then nothing can be
    /// known to be unused, and callers keep every simulator as it is.
    static func use(_ devices: [SimDevice]? = nil, psOutput: String? = nil) -> SimUse? {
        // Devices first, then the process list: a test that starts while simctl lists devices is still seen.
        let names = Dictionary((devices ?? self.devices()).map { ($0.udid, $0.name) }, uniquingKeysWith: { a, _ in a })
        guard let ps = psOutput ?? processes() else { return nil }
        return SimPlanner.use(psOutput: ps, names: names)
    }

    /// The in-use verdict now (`SimPlanner.inUse`), remembering unleased use in sim-seen.json; nil
    /// when the process list cannot be read.
    static func inUse(store: LeaseStore, limits: SimLimits, devices: [SimDevice]? = nil, psOutput: String? = nil,
                      now: Date = Date()) -> Set<String>? {
        guard let use = use(devices, psOutput: psOutput) else { return nil }
        let leased = Set(SimPlanner.active(store.read(), now: now).filter { $0.kind == .simulator }.map(\.id))
        let url = store.url.deletingLastPathComponent().appendingPathComponent("sim-seen.json")
        var seen = (try? Data(contentsOf: url)).flatMap { try? JSONDecoder().decode([String: Date].self, from: $0) } ?? [:]
        let verdict = SimPlanner.inUse(use, leased: leased, seen: &seen, now: now, grace: limits.strayGrace)
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try? JSONEncoder().encode(seen).write(to: url, options: .atomic)
        return verdict
    }

    /// Records when each device whose lease just ended was last in use; nil drops its record.
    static func remember(_ marks: [String: Date?], store: LeaseStore) {
        guard !marks.isEmpty else { return }
        let url = store.url.deletingLastPathComponent().appendingPathComponent("sim-seen.json")
        var seen = (try? Data(contentsOf: url)).flatMap { try? JSONDecoder().decode([String: Date].self, from: $0) } ?? [:]
        for (udid, at) in marks { seen[udid] = at }
        try? JSONEncoder().encode(seen).write(to: url, options: .atomic)
    }

    /// Percent of memory the kernel considers available, the figure Activity Monitor's pressure graph follows.
    static func memoryLevel() -> Int? {
        var level: Int32 = 0
        var size = MemoryLayout<Int32>.size
        return sysctlbyname("kern.memorystatus_level", &level, &size, nil, 0) == 0 ? Int(level) : nil
    }

    /// Resolves a device type and runtime from loose names such as `iPhone 18 Pro` and `iOS 27.1`.
    /// Without a runtime, the newest installed one that supports the device type is used.
    static func resolve(deviceType: String, runtime: String?) -> (type: String, runtime: String)? {
        guard let data = Shell.run("xcrun", ["simctl", "list", "runtimes", "-j"], timeout: 60).output.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let runtimes = root["runtimes"] as? [[String: Any]] else { return nil }
        func matches(_ candidate: [String: Any], _ wanted: String) -> Bool {
            let id = candidate["identifier"] as? String ?? ""
            let name = candidate["name"] as? String ?? ""
            return name.caseInsensitiveCompare(wanted) == .orderedSame || id == wanted
                || id.lowercased().hasSuffix("." + wanted.lowercased().replacingOccurrences(of: " ", with: "-").replacingOccurrences(of: ".", with: "-"))
        }
        func version(_ r: [String: Any]) -> [Int] { (r["version"] as? String ?? "").split(separator: ".").map { Int($0) ?? 0 } }
        let usable = runtimes
            .filter { candidate in candidate["isAvailable"] as? Bool == true && (runtime.map { matches(candidate, $0) } ?? true) }
            .sorted { version($0).lexicographicallyPrecedes(version($1)) }
        for candidate in usable.reversed() {
            let types = candidate["supportedDeviceTypes"] as? [[String: Any]] ?? []
            if let type = types.first(where: { matches($0, deviceType) }),
               let typeID = type["identifier"] as? String, let runtimeID = candidate["identifier"] as? String {
                return (typeID, runtimeID)
            }
        }
        return nil
    }

    @discardableResult
    /// Boots `device` and waits up to `timeout` for it to finish: `bootstatus`, and for iOS,
    /// SpringBoard running inside it.
    static func bootAndWait(_ device: SimDevice, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        simctl("boot", device.udid)
        let status = Shell.run("xcrun", ["simctl", "bootstatus", device.udid, "-b"],
                               timeout: max(10, deadline.timeIntervalSinceNow))
        guard status.status == 0 else { return false }
        guard device.runtime.contains("iOS") else { return true }
        while true {
            if SimPlanner.springBoardRunning(udid: device.udid, psOutput: processes() ?? "") { return true }
            if Date() >= deadline { return false }
            Thread.sleep(forTimeInterval: 3)
        }
    }

    static func simctl(_ arguments: String...) -> ShellResult {
        Shell.run("xcrun", ["simctl"] + arguments, timeout: 300)
    }
}

/// The line of callers waiting for a simulator (`acquire --wait`), first come first served.
/// A waiter whose process has ended leaves the line by itself.
public struct SimQueue: Sendable {
    public struct Ticket: Codable, Equatable, Sendable {
        public var id: String
        public var line: String
        public var owner: String
        public var pid: Int32
        public var since: Date
    }

    static let pollSeconds: TimeInterval = 5
    public var url: URL
    public init(url: URL) { self.url = url }

    @discardableResult
    func mutate<T>(_ body: (inout [Ticket]) -> T) -> T {
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let lock = open(url.path + ".lock", O_CREAT | O_RDWR, 0o644)
        if lock >= 0 { flock(lock, LOCK_EX) }
        defer { if lock >= 0 { flock(lock, LOCK_UN); close(lock) } }
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        var tickets = (try? Data(contentsOf: url)).flatMap { try? decoder.decode([Ticket].self, from: $0) } ?? []
        tickets.removeAll { kill($0.pid, 0) != 0 && errno == ESRCH }
        let result = body(&tickets)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        try? encoder.encode(tickets).write(to: url, options: .atomic)
        return result
    }

    public func join(line: String, owner: String, pid: Int32 = getpid(), now: Date = Date()) -> Ticket {
        let ticket = Ticket(id: UUID().uuidString, line: line, owner: owner, pid: pid, since: now)
        mutate { $0.append(ticket) }
        return ticket
    }

    public func leave(_ ticket: Ticket) { mutate { $0.removeAll { $0.id == ticket.id } } }

    /// Who is ahead of `ticket` in its line; with no ticket, everyone waiting in `line`.
    public func ahead(of ticket: Ticket?, line: String? = nil) -> [Ticket] {
        mutate { tickets in
            let wanted = ticket?.line ?? line
            let queue = tickets.filter { $0.line == wanted }
            guard let ticket else { return queue }
            return Array(queue.prefix { $0.id != ticket.id })
        }
    }
}

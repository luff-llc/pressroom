import Foundation

public struct VolumeStatus: Codable, Sendable {
    public var totalBytes: Int64
    /// Free right now, the figure `df` reports and pressroom's disk floor uses.
    public var freeBytes: Int64
    /// Free once macOS evicts purgeable data (snapshots, iCloud copies, caches it manages),
    /// which it does on demand when something writes. It can be far larger than `freeBytes`.
    public var freeIncludingPurgeableBytes: Int64
    /// From `freeBytes`: `ok`, `low` (under 10% or 50 GB) or `critical` (under 5% or 20 GB).
    public var pressure: String

    public static func read(path: String = NSHomeDirectory()) -> VolumeStatus {
        var fs = statfs()
        let now: Int64 = statfs(path, &fs) == 0 ? Int64(fs.f_bavail) * Int64(fs.f_bsize) : 0
        let total: Int64 = Int64(fs.f_blocks) * Int64(fs.f_bsize)
        let purgeable = max(now, importantUsage(path: path) ?? 0)
        return VolumeStatus(totalBytes: total, freeBytes: now, freeIncludingPurgeableBytes: purgeable,
                            pressure: pressure(total: total, free: now))
    }

    /// Bytes free counting purgeable data, or nil when macOS does not say.
    static func importantUsage(path: String = NSHomeDirectory()) -> Int64? {
        let values = try? URL(fileURLWithPath: path).resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
        return values?.volumeAvailableCapacityForImportantUsage
    }

    /// The room admission goes by: free counting purgeable data, since macOS evicts it as soon
    /// as a write needs the space. Never less than `freeBytes`.
    public var roomBytes: Int64 { max(freeBytes, freeIncludingPurgeableBytes) }

    /// "20.1G free (35.5G counting purgeable) of 926.4G, pressure: critical"
    public var summary: String {
        let purgeable = freeIncludingPurgeableBytes - freeBytes > 1 << 30
            ? " (\(formatBytes(freeIncludingPurgeableBytes)) counting purgeable)" : ""
        return "\(formatBytes(freeBytes)) free\(purgeable) of \(formatBytes(totalBytes)), pressure: \(pressure)"
    }

    public static func pressure(total: Int64, free: Int64) -> String {
        let gb: Int64 = 1 << 30
        if free < 20 * gb || free * 20 < total { return "critical" }
        if free < 50 * gb || free * 10 < total { return "low" }
        return "ok"
    }
}

public struct ScanReport: Codable, Sendable {
    public var volume: VolumeStatus
    public var roots: [String]
    public var findings: [Finding]
    /// Bytes per tier, counting nested findings only once.
    public var totals: [String: Int64]
    /// Entries below `--min-size`, summed per category so nothing is hidden.
    public var belowMinimum: [String: Int64]
    /// How many sizes came from the cache instead of being measured in this run.
    public var sizesFromCache: Int
    public var seconds: Double
    /// What the time budget cut short: rule categories left out, and `sizes` when some sizes
    /// are lower bounds. Empty when the scan finished.
    public var unfinished: [String] = []
}

/// Set DEVDISK_TRACE=1 to print how long each phase takes.
func trace(_ message: String, since start: Date) {
    guard ProcessInfo.processInfo.environment["DEVDISK_TRACE"] != nil else { return }
    FileHandle.standardError.write(Data(String(format: "[%6.1fs] %@\n", Date().timeIntervalSince(start), message).utf8))
}

public enum Scanner {
    public static func scan(_ o: Options) -> ScanReport {
        let started = Date()
        let rules: [(Category, (Options) -> [Finding])] = [
            (.tmp, Rules.tmp), (.artifacts, Rules.artifacts), (.worktrees, Rules.worktrees), (.worktrees, Rules.scratchRoots), (.xcode, Rules.xcode),
            (.simulators, Rules.simulators), (.caches, Rules.caches), (.caches, Rules.pressroom), (.caches, Rules.cacheClaims), (.caches, Rules.instrumentsTraces), (.browsers, Rules.browsers),
            (.agents, Rules.agents), (.models, Rules.models), (.containers, Rules.containers),
        ].filter { o.categories.contains($0.0) }

        let deadline = o.budget.map { Walker.deadline(in: $0) }
        var unfinished: [String] = []
        var findings: [Finding]
        if let budget = o.budget {
            // Rules run on their own threads; those not done in time are left out, and their
            // threads end on their own.
            let group = DispatchGroup()
            let lock = NSLock()
            var found: [Int: [Finding]] = [:]
            for (index, rule) in rules.enumerated() {
                DispatchQueue.global().async(group: group) {
                    let result = rule.1(o)
                    lock.lock(); found[index] = result; lock.unlock()
                }
            }
            _ = group.wait(timeout: .now() + budget * 0.6)
            lock.lock()
            findings = found.keys.sorted().flatMap { found[$0] ?? [] }
            unfinished = rules.indices.filter { found[$0] == nil }.map { rules[$0].0.rawValue }
            lock.unlock()
        } else {
            findings = parallelMap(rules) { rule -> [Finding] in
                let ruleStart = Date()
                let found = rule.1(o)
                trace("rule \(rule.0.rawValue): \(found.count) candidates", since: ruleStart)
                return found
            }.flatMap { $0 }
        }
        findings = Protection.apply(findings, o, activity: o.activity ?? Activity.current(home: o.home))

        var cache = o.sizeCache.map { SizeCache(url: $0, ttl: o.sizeCacheTTL) }
        var sizes: [String: Int64] = [:]
        var unmeasured: [String] = []
        for finding in findings where finding.bytes == 0 {
            if let bytes = cache?.lookup(finding.path, now: o.now) {
                sizes[finding.path] = bytes
            } else {
                unmeasured.append(finding.path)
            }
        }
        let fromCache = sizes.count
        let sizeStart = Date()
        let (measured, cut) = Sizer.sizes(unmeasured, deadline: deadline)
        trace("measured \(unmeasured.count) paths", since: sizeStart)
        for (path, bytes) in measured {
            sizes[path] = bytes
            if !cut.contains(path) { cache?.store(path, bytes: bytes, now: o.now) }
        }
        if !cut.isEmpty { unfinished.append("sizes") }
        cache?.save(now: o.now)
        var small: [String: Int64] = [:]
        // Every child of a discovered root is listed, whatever its size, so nothing there goes unexplained.
        let rootChildren = Set(o.scratchRoots.map(\.path))
        findings = findings.compactMap { finding in
            var finding = finding
            if finding.bytes == 0 { finding.bytes = sizes[finding.path] ?? 0 }
            if finding.bytes < o.minBytes, !rootChildren.contains((finding.path as NSString).deletingLastPathComponent),
               !Rules.listedWhateverSize(finding) {
                small[finding.category.rawValue, default: 0] += finding.bytes
                return nil
            }
            return finding
        }
        findings.sort { $0.bytes > $1.bytes }

        return ScanReport(volume: .read(path: o.home.path), roots: o.roots.map(\.path), findings: findings,
                          totals: totals(findings), belowMinimum: small, sizesFromCache: fromCache,
                          seconds: (Date().timeIntervalSince(started) * 10).rounded() / 10,
                          unfinished: unfinished)
    }

    /// Sums bytes per tier, skipping findings that live inside another counted finding.
    static func totals(_ findings: [Finding]) -> [String: Int64] {
        var totals: [String: Int64] = [:]
        // Shortest paths first, so a parent is always counted before anything inside it.
        let sorted = findings.sorted { $0.path.count < $1.path.count }
        var counted: Set<String> = []
        for finding in sorted {
            var nested = counted.contains(finding.path)
            var cursor = Substring(finding.path)
            while !nested, let slash = cursor.lastIndex(of: "/"), slash > cursor.startIndex {
                cursor = cursor[..<slash]
                nested = counted.contains(String(cursor))
            }
            if nested { continue }
            counted.insert(finding.path)
            totals[finding.tier.rawValue, default: 0] += finding.bytes
        }
        return totals
    }
}

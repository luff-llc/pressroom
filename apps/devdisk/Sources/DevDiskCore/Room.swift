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

    /// Pressroom's floor from its `machine.conf`, or 20 GB.
    public static func floor(home: URL) -> Int64 {
        MachineConf.value("disk_floor_gb", home: home).flatMap(Double.init).map { Int64($0 * Double(1 << 30)) } ?? 20 << 30
    }

    /// `scanOptions` are the scan's own options as given (`--root`, `--min-size`, `--exclude`...),
    /// carried into the suggested command so its clean finds what this plan found.
    public static func plan(need: Int64, floor: Int64, volume: VolumeStatus, scanOptions: [String] = [],
                            scan: () -> ScanReport) -> RoomPlan {
        let free = volume.roomBytes
        let (shortfall, overflow) = need.subtractingReportingOverflow(free - floor)
        let missing = overflow ? Int64.max : max(0, shortfall)
        var plan = RoomPlan(freeBytes: free, floorBytes: floor, needBytes: need, enough: missing == 0,
                            shortfallBytes: missing, findings: [], findingsBytes: 0, coverable: missing == 0, command: [])
        guard missing > 0 else { return plan }
        var request = CleanRequest()
        request.needBytes = missing
        plan.findings = Cleaner.select(scan().findings, request)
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

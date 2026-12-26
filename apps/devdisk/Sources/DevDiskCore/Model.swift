import Foundation

/// How much judgment a finding needs before it is removed.
public enum Tier: String, Codable, Sendable {
    /// Regenerable and not recently used. `clean --apply` removes it.
    case safe
    /// Probably removable, but a person or agent must decide. Needs `--allow-review`.
    case review
    /// Reported so the space is explained. Never removed by this tool.
    case info
}

public enum Category: String, Codable, CaseIterable, Sendable {
    case tmp, artifacts, worktrees, xcode, simulators, caches, browsers, agents, models, containers
}

public enum Action: Codable, Equatable, Sendable {
    case delete
    case command([String])
    case none

    private enum CodingKeys: String, CodingKey { case kind, command }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .delete: try c.encode("delete", forKey: .kind)
        case .command(let argv):
            try c.encode("command", forKey: .kind)
            try c.encode(argv, forKey: .command)
        case .none: try c.encode("none", forKey: .kind)
        }
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .kind) {
        case "delete": self = .delete
        case "command": self = .command(try c.decode([String].self, forKey: .command))
        default: self = .none
        }
    }
}

public struct Finding: Codable, Sendable {
    public var category: Category
    public var path: String
    public var bytes: Int64
    public var ageDays: Int?
    public var tier: Tier
    public var reason: String
    public var action: Action

    public init(category: Category, path: String, bytes: Int64 = 0, ageDays: Int? = nil,
                tier: Tier, reason: String, action: Action) {
        self.category = category
        self.path = path
        self.bytes = bytes
        self.ageDays = ageDays
        self.tier = tier
        self.reason = reason
        self.action = action
    }
}

public struct Options: Sendable {
    public var home: URL
    public var tmpDirs: [URL]
    public var roots: [URL]
    /// Roots found from claims and lane origins rather than configured. Plain clones and
    /// folders that are not git under them are judged too, not only worktrees and build output.
    public var scratchRoots: [URL] = []
    public var categories: Set<Category>
    public var minBytes: Int64 = 100 << 20
    public var tmpDays = 3
    public var artifactDays = 7
    /// A clean worktree whose commits are merged or pushed, with no pin and no lease, is safe
    /// once idle this long: a superseded pin checkout, say. Removal is `git worktree remove` (A17).
    public var worktreeDays = 3
    /// A named simulator nobody leases is listed for review after this long unused.
    public var simulatorDays = 7
    /// A simulator runtime, a download of several GB, after this long.
    public var runtimeDays = 30
    public var maxDepth = 7
    /// Paths and globs that are never offered for removal.
    public var excludes: [String] = []
    /// What is running. nil reads the live system; tests pass a fixed snapshot.
    public var activity: Activity?
    /// Pressroom's live leases. nil reads its lease files; tests pass a fixed set.
    public var pressroom: PressroomLeases?
    /// The checkouts apps' pins.toml files name; read from the project roots when nil.
    public var pins: Pins?
    /// Shared download caches count as safe only after this many idle days.
    public var cacheDays = 30
    /// Where measured sizes are remembered between runs; nil measures everything every time.
    public var sizeCache: URL?
    public var sizeCacheTTL: TimeInterval = 3600
    public var now = Date()
    /// Seconds a scan may take. Rules still running when 60% of it is spent are left out (so
    /// nothing they would offer is), and sizes measured after it are lower bounds. Nil: no limit.
    public var budget: TimeInterval?

    public init(home: URL = FileManager.default.homeDirectoryForCurrentUser,
                tmpDirs: [URL]? = nil, roots: [URL]? = nil,
                categories: Set<Category> = Set(Category.allCases)) {
        self.home = home
        self.categories = categories
        self.tmpDirs = tmpDirs ?? Options.defaultTmpDirs()
        self.roots = roots ?? Options.defaultRoots(home: home) + Rules.openclawRoots(home: home)
        // Where work actually happens: beside what sessions claimed and what Pressroom built.
        if roots == nil, (ProcessInfo.processInfo.environment["DEVDISK_ROOTS"] ?? "").isEmpty {
            scratchRoots = Options.discoveredRoots(home: home, existing: self.roots)
            self.roots += scratchRoots
        }
    }

    /// The folders holding claimed paths and the work trees Pressroom's lane builds came from
    /// (`pressroom-origins.json`, `pressroom-uses.json`): `~/ci`, `~/luff-ci/wt` and the like.
    /// Only folders inside the home and outside ~/Library and Pressroom's own folder, and none
    /// inside, or holding, another root, so nothing is walked twice.
    static func discoveredRoots(home: URL, existing: [URL],
                                pressroom: URL? = nil) -> [URL] {
        let folder = pressroom ?? PressroomLeases.folder(home: home)
        var hints: [String] = PressroomLeases.load(from: folder).leases
            .filter { Claims.claimKind(of: $0) != nil }
            .flatMap(\.paths)
        hints += laneOrigins(pressroom: folder)
        let homePath = home.path
        let taken = existing.map(\.path)
        let parents = Set(hints.map { ($0 as NSString).deletingLastPathComponent })
            .filter { parent in
                parent != homePath && Files.contains(homePath, parent)
                    && !Files.contains(homePath + "/Library", parent)
                    && !Files.contains(folder.path, parent)
                    && !taken.contains { Files.contains($0, parent) || Files.contains(parent, $0) }
                    && isDirectory(parent)
            }
            .sorted { $0.count < $1.count }
        var kept: [String] = []
        for parent in parents where !kept.contains(where: { Files.contains($0, parent) }) { kept.append(parent) }
        return kept.map { URL(fileURLWithPath: $0) }
    }

    /// The work trees Pressroom's lane builds came from: `pressroom-origins.json` origins and
    /// `pressroom-uses.json` keys in every lane slot.
    static func laneOrigins(pressroom folder: URL) -> [String] {
        var origins: [String] = []
        for repo in Files.children(folder.path + "/lanes") {
            for toolchain in Files.children(repo) {
                for slot in Files.children(toolchain) {
                    for name in ["pressroom-origins.json", "pressroom-uses.json"] {
                        guard let data = FileManager.default.contents(atPath: slot + "/" + name),
                              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { continue }
                        if name == "pressroom-uses.json" {
                            origins += object.keys
                        } else {
                            origins += object.values.compactMap { ($0 as? [String: Any])?["origin"] as? String }.filter { !$0.isEmpty }
                        }
                    }
                }
            }
        }
        return origins
    }

    static func defaultTmpDirs() -> [URL] {
        var dirs = [URL(fileURLWithPath: "/private/tmp")]
        // realpath keeps the /private prefix, matching what lsof and du report.
        if let real = realpath(NSTemporaryDirectory(), nil) {
            let user = String(cString: real)
            free(real)
            if user != "/private/tmp" { dirs.append(URL(fileURLWithPath: user)) }
        }
        return dirs
    }

    static func defaultRoots(home: URL) -> [URL] {
        if let env = ProcessInfo.processInfo.environment["DEVDISK_ROOTS"], !env.isEmpty {
            return env.split(separator: ":").map { URL(fileURLWithPath: expandTilde(String($0), home: home)) }
        }
        return ["projects", "code", "Developer", "src", "work", "repos", "dev", "git"]
            .map { home.appendingPathComponent($0) }
            .filter { isDirectory($0.path) }
    }
}

func expandTilde(_ path: String, home: URL) -> String {
    if path == "~" { return home.path }
    if path.hasPrefix("~/") { return home.path + String(path.dropFirst(1)) }
    return path
}

func isDirectory(_ path: String) -> Bool {
    var isDir: ObjCBool = false
    return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && isDir.boolValue
}

public func formatBytes(_ bytes: Int64) -> String {
    let units = ["B", "K", "M", "G", "T"]
    var value = Double(bytes)
    var unit = 0
    while value >= 1024, unit < units.count - 1 {
        value /= 1024
        unit += 1
    }
    return unit < 2 ? "\(Int(value))\(units[unit])" : String(format: "%.1f%@", value, units[unit])
}

/// Parses sizes such as `500M`, `2G`, `1048576`.
public func parseBytes(_ text: String) -> Int64? {
    let upper = text.uppercased()
    let shifts: [Character: Int64] = ["K": 10, "M": 20, "G": 30, "T": 40]
    if let last = upper.last, let shift = shifts[last] {
        guard let value = Double(upper.dropLast()), value >= 0 else { return nil }
        let bytes = value * Double(Int64(1) << shift)
        guard bytes < Double(Int64.max) else { return nil }
        return Int64(bytes)
    }
    return Int64(upper).flatMap { $0 >= 0 ? $0 : nil }
}

/// Parses durations such as `7d` or `7` into days.
public func parseDays(_ text: String) -> Int? {
    let trimmed = text.hasSuffix("d") ? String(text.dropLast()) : text
    return Int(trimmed).flatMap { $0 >= 0 ? $0 : nil }
}

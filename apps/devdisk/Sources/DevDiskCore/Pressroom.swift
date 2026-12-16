import Foundation

/// Live leases from pressroom, the gatekeeper that admits builds on this machine.
/// Read straight from its lease files (`pressroom.lease/1`), so no daemon is needed.
public struct PressroomLeases: Sendable {
    public struct Lease: Codable, Sendable {
        let version: String
        public let id: String
        public let holder: String
        public let kind: String
        let mode: String
        public let paths: [String]
        public let created: UInt64
        public let expires: UInt64
        let pid: Int32?
    }

    public var leases: [Lease] = []
    /// Lease files that could not be read. Pressroom's contract says one of them might cover
    /// any path, so nothing is removed while one exists.
    public var unreadable: [String] = []

    public init(leases: [Lease] = [], unreadable: [String] = []) {
        self.leases = leases
        self.unreadable = unreadable
    }

    /// `$PRESSROOM_HOME` or `~/.pressroom`.
    public static func folder(home: URL) -> URL {
        if let dir = ProcessInfo.processInfo.environment["PRESSROOM_HOME"], !dir.isEmpty {
            return URL(fileURLWithPath: dir)
        }
        return home.appendingPathComponent(".pressroom")
    }

    public static func load(from folder: URL, now: Date = Date()) -> PressroomLeases {
        var result = PressroomLeases()
        let directory = folder.appendingPathComponent("leases")
        let files: [String]
        do {
            files = try FileManager.default.contentsOfDirectory(atPath: directory.path)
        } catch let error as NSError {
            if !Self.missing(error) {
                result.unreadable.append(directory.path)
            }
            return result
        }

        let decoder = JSONDecoder()
        for name in files.sorted() where name.hasSuffix(".json") && !name.hasPrefix(".") {
            let file = directory.appendingPathComponent(name)
            let data: Data
            do {
                data = try Data(contentsOf: file)
            } catch let error as NSError {
                // The daemon may have released the lease after we listed it.
                if !Self.missing(error) { result.unreadable.append(name) }
                continue
            }
            guard Self.hasUniqueKeys(data, decoder: decoder),
                  let lease = try? decoder.decode(Lease.self, from: data),
                  lease.version == "pressroom.lease/1",
                  name == lease.id + ".json",
                  !lease.paths.isEmpty,
                  lease.paths.allSatisfy({ path in
                      path.hasPrefix("/") && path.split(separator: "/").allSatisfy { $0 != "." && $0 != ".." }
                  }),
                  lease.pid.map({ $0 > 0 }) ?? true else {
                result.unreadable.append(name)
                continue
            }
            // Rule 10: live until its end, and only while its process exists, if it names one.
            if Double(lease.expires) <= now.timeIntervalSince1970 { continue }
            if let pid = lease.pid, kill(pid, 0) != 0, errno == ESRCH { continue }
            result.leases.append(lease)
        }
        return result
    }

    // Match whole JSON string tokens, so a colon inside a path or holder cannot
    // look like a field. Decode escaped keys before comparing their names.
    private static let token = try! NSRegularExpression(pattern: #""(?:[^"\\]|\\.)*"(\s*:)?"#)

    private static func hasUniqueKeys(_ data: Data, decoder: JSONDecoder) -> Bool {
        guard let text = String(data: data, encoding: .utf8) else { return false }
        let source = text as NSString
        var keys: Set<String> = []
        for match in token.matches(in: text, range: NSRange(location: 0, length: source.length)) {
            let colon = match.range(at: 1)
            guard colon.location != NSNotFound else { continue }
            let literal = NSRange(location: match.range.location, length: colon.location - match.range.location)
            guard let key = try? decoder.decode(String.self, from: Data(source.substring(with: literal).utf8)),
                  keys.insert(key).inserted else { return false }
        }
        return true
    }

    private static func missing(_ error: NSError) -> Bool {
        error.domain == NSCocoaErrorDomain &&
            (error.code == NSFileReadNoSuchFileError || error.code == NSFileNoSuchFileError)
    }

    /// One comparison for findings, claims and lease files, including /tmp and /private/tmp.
    static func pathKey(_ path: String) -> String {
        guard let real = realpath(path, nil) else { return path.lowercased() }
        defer { free(real) }
        return String(cString: real).lowercased()
    }

    /// The lease covering `path`, including a lease on its parent or descendant. A cache claim
    /// covers its folder and everything deeper, but not the folder's direct children: the cache
    /// rule judges each of those by when it was last used.
    public func covering(_ path: String, except id: String? = nil) -> Lease? {
        let target = Self.pathKey(path)
        let parent = (target as NSString).deletingLastPathComponent
        return leases.first { lease in
            let cache = Claims.claimKind(of: lease) == .cache
            return lease.id != id && lease.paths.contains { leased in
                let leased = Self.pathKey(leased)
                if Files.contains(target, leased) { return true }
                return Files.contains(leased, target) && !(cache && parent == leased)
            }
        }
    }

    /// Why `path` must be left alone, or nil.
    public func refusal(_ path: String, except id: String? = nil) -> String? {
        if let lease = covering(path, except: id) { return "leased by \(lease.holder) through pressroom (\(lease.kind))" }
        if let file = unreadable.first { return "pressroom lease file \(file) cannot be read, and it might cover this" }
        return nil
    }
}

/// Pressroom's own folders: warm build lanes, checkouts, scratch and results.
extension Rules {
    /// Ask Pressroom to prune its free lane slots until `need` bytes come free (`pressroom prune
    /// --need-gb`): leased and running slots are never touched. Nil when nothing is needed or
    /// there is no Pressroom.
    static func pruneLanes(need: Int64, apply: Bool, timeout: Double = 900) -> CleanResult? {
        guard need > 0, let tool = pressroomTool() else { return nil }
        let gb = String(format: "%.3f", Double(need) / Double(1 << 30))
        let result = Shell.run(tool, ["prune", "--need-gb", gb, "--json"] + (apply ? ["--apply"] : []),
                               timeout: timeout, includeStderr: false)
        guard result.status == 0,
              let line = result.output.split(separator: "\n").last(where: { $0.hasPrefix("{") }),
              let reply = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any],
              let freed = (reply["freedBytes"] as? NSNumber)?.int64Value else {
            return CleanResult(path: "pressroom lanes", bytes: 0, tier: .safe, outcome: "skipped",
                               detail: "pressroom prune --need-gb \(gb) failed (status \(result.status))")
        }
        return CleanResult(path: "pressroom lanes", bytes: freed, tier: .safe,
                           outcome: apply ? "removed" : "would-remove",
                           detail: "free lane slots pruned for the rest of the need (pressroom prune --need-gb \(gb))")
    }

    /// A lane untouched this long is cold enough to give back when space is short.
    static let pressroomLaneDays = 7

    static func pressroom(_ o: Options) -> [Finding] {
        let root = PressroomLeases.folder(home: o.home).path
        guard isDirectory(root) else { return [] }
        var candidates: [(path: String, label: String, days: Int)] = []
        // lanes/<repo>/<toolchain>/<n>: one warm build folder per parallel slot.
        for repo in Files.children(root + "/lanes") where isDirectory(repo) {
            for toolchain in Files.children(repo) where isDirectory(toolchain) {
                for slot in Files.children(toolchain) where isDirectory(slot) {
                    let name = "\((repo as NSString).lastPathComponent) \((toolchain as NSString).lastPathComponent) slot \((slot as NSString).lastPathComponent)"
                    candidates.append((slot, "pressroom build lane (\(name)); the next build there starts cold", pressroomLaneDays))
                }
            }
        }
        for folder in ["checkouts", "scratch", "results"] {
            for path in Files.children(root + "/" + folder) where isDirectory(path) {
                candidates.append((path, "pressroom \(folder.dropLast()) folder", pressroomLaneDays))
            }
        }
        let tool = pressroomTool()
        // Pressroom prunes its lanes down to their budgets when disk is short: say how much.
        var budgets: [String: (gb: Double, copyOf: String?)] = [:]
        if let tool, let data = Shell.run(tool, ["lanes", "--json", "--no-size"], timeout: 20).output.data(using: .utf8),
           let rows = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            for row in rows {
                guard let path = row["path"] as? String, let gb = (row["budgetGb"] as? NSNumber)?.doubleValue else { continue }
                budgets[path] = (gb, gb == 0 ? row["duplicateOf"] as? String : nil)
            }
        }
        let slots = candidates.map(\.path).filter { budgets[($0 as NSString).deletingLastPathComponent] != nil }
        let slotSizes = budgets.isEmpty ? [:] : Sizer.sizes(slots)
        var laneTotals: [String: Int64] = [:]
        for (slot, bytes) in slotSizes { laneTotals[(slot as NSString).deletingLastPathComponent, default: 0] += bytes }
        func onNeed(_ slot: String) -> String? {
            let lane = (slot as NSString).deletingLastPathComponent
            guard let budget = budgets[lane], let total = laneTotals[lane] else { return nil }
            let name = lane.split(separator: "/").suffix(2).joined(separator: "/")
            if let copy = budget.copyOf {
                return "Pressroom prunes its builds on need: a copy of \(copy) (lane \(name), \(formatBytes(total)))"
            }
            let over = max(0, total - Int64(budget.gb * Double(1 << 30)))
            return over > 0
                ? "Pressroom prunes about \(formatBytes(over)) of lane \(name) on need (\(formatBytes(total)) against its \(Int(budget.gb)) GB budget)"
                : "lane \(name) is within its \(Int(budget.gb)) GB budget (\(formatBytes(total)))"
        }
        return parallelMap(candidates) { candidate in
            let age = Files.ageDays(candidate.path, now: o.now, depth: 2)
            // Pressroom decides first: leases and its own grace time.
            if let tool {
                let check = Shell.run(tool, ["may-delete", candidate.path], timeout: 10)
                if check.status != 0 {
                    let why = check.output.split(separator: "\n").first.map(String.init) ?? "pressroom says it must be kept"
                    return Finding(category: .caches, path: candidate.path, bytes: slotSizes[candidate.path] ?? 0, ageDays: age,
                                   tier: .info, reason: (onNeed(candidate.path).map { $0 + "; " } ?? "") + candidate.label + "; " + why,
                                   action: .none)
                }
            }
            let idle = (age ?? 0) >= candidate.days
            let used = idle ? ", untouched for \(age ?? 0) days" : ", used within \(candidate.days) days"
            return Finding(category: .caches, path: candidate.path, bytes: slotSizes[candidate.path] ?? 0, ageDays: age,
                           tier: idle ? .safe : .review,
                           reason: idle ? candidate.label + used : (onNeed(candidate.path).map { $0 + "; " } ?? "") + candidate.label + used,
                           action: .delete)
        }
    }

    /// The oldest pressroom devdisk works with: claims are its leases (kind `build`, no process).
    static let minimumPressroom = [0, 2]

    /// The first `pressroom` command on PATH (then the usual install folders) that is 0.2 or later.
    /// An older one is never used quietly: `pressroomProblem` says which were passed over.
    static func pressroomTool() -> String? { PressroomFinder.shared.tool }

    /// Why no usable pressroom was found, naming any too old to use; nil when one was.
    static func pressroomProblem() -> String? { PressroomFinder.shared.problem }

    /// `pressroom 0.2.2` → [0, 2, 2]; nil for a pressroom too old to have `version`.
    static func pressroomVersion(_ output: String) -> [Int]? {
        let words = output.split(whereSeparator: { $0 == " " || $0 == "\n" })
        guard words.count >= 2, words[0] == "pressroom" else { return nil }
        let parts = words[1].split(separator: ".").compactMap { Int($0) }
        return parts.isEmpty ? nil : parts
    }

    static func isUsable(_ version: [Int]?) -> Bool {
        guard let version else { return false }
        return version.lexicographicallyPrecedes(minimumPressroom) == false
    }
}

/// Looks for pressroom once per run.
final class PressroomFinder: @unchecked Sendable {
    static let shared = PressroomFinder()
    let tool: String?
    let problem: String?

    private init() {
        // Shipped inside the Pressroom release, devdisk runs only the pressroom beside it:
        // a search through PATH could run a substitute that someone else put there.
        if let own = Bundle.main.executableURL?.resolvingSymlinksInPath() {
            let sibling = own.deletingLastPathComponent().appendingPathComponent("pressroom").path
            // Present but not runnable fails closed rather than searching elsewhere.
            if FileManager.default.fileExists(atPath: sibling) {
                let run = Shell.run(sibling, ["version"], timeout: 10)
                let version = run.status == 0 ? Rules.pressroomVersion(run.output) : nil
                tool = Rules.isUsable(version) ? sibling : nil
                problem = tool == nil ? "the pressroom beside devdisk (\(sibling)) is too old or does not run; reinstall the Pressroom release" : nil
                return
            }
        }
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        let folders = path.split(separator: ":").map(String.init).filter { $0.hasPrefix("/") }
        var seen: Set<String> = []
        let candidates = (folders + ["/opt/homebrew/bin", "/usr/local/bin", NSHomeDirectory() + "/.local/bin"])
            .map { $0 + "/pressroom" }
            .filter { FileManager.default.isExecutableFile(atPath: $0) && seen.insert($0).inserted }
        var old: [String] = []
        var found: String?
        for candidate in candidates {
            let run = Shell.run(candidate, ["version"], timeout: 10)
            let version = run.status == 0 ? Rules.pressroomVersion(run.output) : nil
            if Rules.isUsable(version) { found = candidate; break }
            old.append("\(candidate) (\(version.map { $0.map(String.init).joined(separator: ".") } ?? "too old to report a version"))")
        }
        tool = found
        if found != nil { problem = nil }
        else if old.isEmpty { problem = "devdisk needs pressroom 0.2 or later, and none is installed: brew install luff-llc/tap/pressroom" }
        else { problem = "devdisk needs pressroom 0.2 or later; passed over: " + old.joined(separator: ", ") + ". Upgrade: brew upgrade luff-llc/tap/pressroom" }
    }
}

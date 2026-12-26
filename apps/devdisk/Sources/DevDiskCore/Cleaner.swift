import Foundation

public struct CleanResult: Codable, Sendable {
    public var path: String
    public var bytes: Int64
    public var tier: Tier
    /// `would-remove`, `removed`, `failed` or `skipped`.
    public var outcome: String
    public var detail: String
}

struct CleanReport: Codable {
    let freedBytes: Int64
    let results: [CleanResult]
    /// What the scan's time budget cut short (see `ScanReport.unfinished`).
    let unfinished: [String]

    init(results: [CleanResult], unfinished: [String] = []) {
        self.results = results
        self.unfinished = unfinished
        self.freedBytes = results.filter { $0.outcome == "removed" }.reduce(0) { $0 + $1.bytes }
    }
}

public struct CleanRequest: Sendable {
    public var categories: Set<Category> = []
    public var paths: [String] = []
    public var allowReview = false
    public var apply = false
    public var needBytes: Int64?

    public init() {}
}

public enum Cleaner {
    /// Chooses findings to remove. Only scan findings are ever eligible; arbitrary paths are not.
    public static func select(_ findings: [Finding], _ request: CleanRequest) -> [Finding] {
        let paths = Set(request.paths.map { URL(fileURLWithPath: $0).standardizedFileURL.path })
        var seen: Set<String> = []
        let chosen = findings.filter { finding in
            guard finding.action != .none, finding.tier != .info else { return false }
            let named = paths.contains(URL(fileURLWithPath: finding.path).standardizedFileURL.path)
            let selected = named || request.categories.contains(finding.category)
            let eligible = finding.tier == .safe || (request.needBytes == nil && request.allowReview)
            return selected && eligible && seen.insert(finding.path).inserted
        }
        // Drop findings nested inside another chosen one; removing the parent covers them.
        let distinct = chosen.filter { finding in
            !chosen.contains { $0.path != finding.path && Files.contains($0.path, finding.path) }
        }
        guard let need = request.needBytes else { return distinct }
        let oldest = distinct.sorted { lhs, rhs in
            let left = lhs.ageDays ?? -1
            let right = rhs.ageDays ?? -1
            return left == right ? lhs.path < rhs.path : left > right
        }
        var remaining = need
        return Array(oldest.prefix { finding in
            guard remaining > 0 else { return false }
            remaining -= min(remaining, finding.bytes)
            return true
        })
    }

    /// The named paths a clean will not take, each with why, so naming one never fails silently.
    static func kept(_ findings: [Finding], _ request: CleanRequest) -> [CleanResult] {
        let standard = { (path: String) in URL(fileURLWithPath: path).standardizedFileURL.path }
        let chosen = Set(select(findings, request).map { standard($0.path) })
        return request.paths.compactMap { path in
            let path = standard(path)
            guard !chosen.contains(where: { $0 == path || Files.contains($0, path) }) else { return nil }
            let finding = findings.first { standard($0.path) == path }
            return CleanResult(path: path, bytes: finding?.bytes ?? 0, tier: finding?.tier ?? .info, outcome: "skipped",
                               detail: finding.map { "kept (\($0.tier.rawValue)): \($0.reason)" } ?? "not something a scan lists")
        }
    }

    /// Bytes the results freed (or would).
    static func freed(_ results: [CleanResult], apply: Bool) -> Int64 {
        results.filter { $0.outcome == (apply ? "removed" : "would-remove") }.reduce(0) { $0 + $1.bytes }
    }

    public static func clean(_ findings: [Finding], _ request: CleanRequest, options: Options) -> [CleanResult] {
        let pressroomFolder = PressroomLeases.folder(home: options.home)
        return kept(findings, request) + select(findings, request).map { finding in
            var result = CleanResult(path: finding.path, bytes: finding.bytes, tier: finding.tier,
                                     outcome: "would-remove", detail: finding.reason)
            // devdisk deletes nothing git can see; a linked worktree leaves through git instead.
            if finding.action == .delete, let why = Rules.gitSees(finding.path) {
                result.outcome = "skipped"
                result.detail = "kept: " + why
                return result
            }
            guard request.apply else { return result }
            // Two cleaners can run at once: what the other took is not a failure.
            var info = stat()
            if finding.action == .delete, lstat(finding.path, &info) != 0, errno == ENOENT {
                result.outcome = "skipped"
                result.detail = "already gone"
                return result
            }
            // A job may have started since the scan, so pressroom's leases are read again for every path.
            let leases = options.pressroom ?? PressroomLeases.load(from: pressroomFolder)
            if let refusal = refusal(finding, options) ?? leases.refusal(finding.path).map({ "skipped: " + $0 }) {
                result.outcome = "skipped"
                result.detail = refusal
                return result
            }
            switch finding.action {
            case .delete:
                // Inside pressroom's folders, removal goes through its delete lease so no job can
                // take a lease on the path mid-removal (contract rule 17).
                var deleteLease: String?
                if Files.contains(PressroomLeases.pathKey(pressroomFolder.path), PressroomLeases.pathKey(finding.path)) {
                    guard let tool = Rules.pressroomTool() else {
                        result.outcome = "skipped"
                        result.detail = "pressroom is required to remove paths in its home"
                        return result
                    }
                    let begin = Shell.run(tool, ["delete-begin", "--holder", "devdisk", finding.path],
                                          timeout: 30, includeStderr: true)
                    guard begin.status == 0 else {
                        result.outcome = "skipped"
                        result.detail = "pressroom refused: " + begin.output.trimmingCharacters(in: .whitespacesAndNewlines)
                        log(result, home: options.home)
                        return result
                    }
                    deleteLease = begin.output.trimmingCharacters(in: .whitespacesAndNewlines)
                }
                do {
                    try FileManager.default.removeItem(atPath: finding.path)
                    result.outcome = "removed"
                } catch {
                    result.outcome = "failed"
                    result.detail = error.localizedDescription
                }
                if let id = deleteLease, let tool = Rules.pressroomTool() {
                    Shell.run(tool, ["delete-end", id], timeout: 30)
                }
            case .command(let argv) where argv.count == 6 && argv[0] == "git" && argv[1] == "-C"
                && argv[3] == "worktree" && argv[4] == "remove":
                let removed = Rules.removeWorktree(argv[5], repo: argv[2])
                result.outcome = removed.ok ? "removed" : (removed.detail.hasPrefix("kept") ? "skipped" : "failed")
                if !removed.ok { result.detail = removed.detail }
            case .command(let argv) where argv.count == 4 && argv.starts(with: ["xcrun", "simctl", "erase"]):
                let store = LeaseStore(home: options.home)
                result.outcome = "skipped"
                do {
                    try store.mutate { leases in
                        guard Rules.canEraseSimulator(argv[3], leases: leases, store: store) else {
                            result.detail = "kept simulator because idle status could not be confirmed"
                            return
                        }
                        let run = Shell.run(argv[0], Array(argv.dropFirst()))
                        result.outcome = run.status == 0 ? "removed" : "failed"
                        if run.status != 0 { result.detail = "simctl erase exited \(run.status)" }
                    }
                } catch {
                    result.detail = "kept simulator because its leases could not be checked"
                }
            case .command(let argv):
                let run = Shell.run(argv[0], Array(argv.dropFirst()), includeStderr: true)
                result.outcome = run.status == 0 ? "removed" : "failed"
                if run.status != 0 {
                    let said = run.output.split(whereSeparator: \.isNewline).joined(separator: " ").prefix(300)
                    result.detail = "`\(argv.joined(separator: " "))` exited \(run.status)" + (said.isEmpty ? "" : ": \(said)")
                }
            case .none:
                result.outcome = "skipped"
            }
            log(result, home: options.home)
            return result
        }
    }

    /// Last line of defence: direct deletes must stay strictly inside home or a temp directory.
    /// After a clean: repositories where a tracked file now shows as deleted, with a few names.
    /// A rule that takes something git tracks is wrong, whatever it was.
    public static func trackedDeletions(_ results: [CleanResult]) -> [String] {
        var repos: Set<String> = []
        for result in results where result.outcome == "removed" {
            var dir = (result.path as NSString).deletingLastPathComponent
            while !dir.isEmpty, dir != "/", !FileManager.default.fileExists(atPath: dir) {
                dir = (dir as NSString).deletingLastPathComponent
            }
            let top = Shell.run("git", ["-C", dir, "rev-parse", "--show-toplevel"], timeout: 10)
            if top.status == 0 { repos.insert(top.output.trimmingCharacters(in: .whitespacesAndNewlines)) }
        }
        return repos.sorted().compactMap { repo in
            // `ls-files --deleted` compares the index with the files by name alone: no content
            // check, so no filter program runs.
            let listed = Shell.run("git", ["--no-optional-locks", "-C", repo, "ls-files", "--deleted", "-z"], timeout: 30)
            let deleted = listed.output.split(separator: "\0").map(String.init)
            guard listed.status == 0, !deleted.isEmpty else { return nil }
            let names = deleted.prefix(3).joined(separator: ", ")
            return "\(repo): \(deleted.count) tracked file\(deleted.count == 1 ? "" : "s") now deleted (\(names)); restore with git restore"
        }
    }

    static func refusal(_ finding: Finding, _ o: Options) -> String? {
        guard finding.action == .delete else { return nil }
        // Not standardized: Foundation would strip /private and break the prefix comparison.
        let path = finding.path
        if path.contains("/../") || path.hasSuffix("/..") { return "refused: path contains .." }
        let bases = [o.home.path] + o.tmpDirs.flatMap { [$0.path, $0.deletingLastPathComponent().path + "/X"] }
        let inside = bases.contains { path != $0 && Files.contains($0, path) }
        if !inside { return "refused: outside the home and temp directories" }
        if path.split(separator: "/").count < 3 { return "refused: path is too close to the filesystem root" }
        if Files.isSymlink(path) { return "refused: path is a symbolic link" }
        return nil
    }

    private static func log(_ result: CleanResult, home: URL) {
        let url = home.appendingPathComponent("Library/Logs/devdisk.log")
        let line = "\(ISO8601DateFormatter().string(from: Date())) \(result.outcome) \(result.bytes) \(result.path)"
            + (result.outcome == "failed" ? " (\(result.detail))" : "") + "\n"
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        if let handle = try? FileHandle(forWritingTo: url) {
            handle.seekToEndOfFile()
            handle.write(Data(line.utf8))
            try? handle.close()
        } else {
            try? Data(line.utf8).write(to: url)
        }
    }
}

import Foundation

/// Each rule proposes findings without sizes; the scanner measures them afterwards.
enum Rules {
    // MARK: Temporary directories

    static func tmp(_ o: Options) -> [Finding] {
        let uid = getuid()
        let active = Files.activeDirectories().filter { cwd in o.tmpDirs.contains { Files.contains($0.path, cwd) } }
        var findings: [Finding] = []
        for dir in o.tmpDirs {
            for path in Files.children(dir.path) {
                guard let attrs = try? FileManager.default.attributesOfItem(atPath: path),
                      (attrs[.ownerAccountID] as? NSNumber)?.uint32Value == uid,
                      let type = attrs[.type] as? FileAttributeType,
                      type == .typeDirectory || type == .typeRegular else { continue }
                let name = (path as NSString).lastPathComponent
                if name.hasPrefix("com.apple.") || name == "TemporaryItems" { continue }
                // Instruments recordings are cache, judged by `instrumentsTraces`.
                if isInstrumentsTrace(name: name, type: type) { continue }
                if type == .typeDirectory, let parts = splitTmp(path, name: name, o) {
                    findings += parts
                    continue
                }
                // An entry modified recently is "review" whatever its children say, so only old
                // entries pay for the look inside.
                let own = (attrs[.modificationDate] as? Date).map { max(0, Int(o.now.timeIntervalSince($0) / 86400)) }
                let age = (own ?? 0) < o.tmpDays || type == .typeRegular ? own : Files.ageDays(path, now: o.now)
                let inUse = active.contains { Files.contains(path, $0) }
                var finding = Finding(category: .tmp, path: path, ageDays: age, tier: .safe,
                                      reason: "temporary files untouched for \(age ?? 0) days", action: .delete)
                // A linked git worktree must leave through git, so the repository's list stays true,
                // and only when nothing in it would be lost.
                var unsaved: String?
                if type == .typeDirectory, let repo = linkedWorktreeRepository(path) {
                    finding.action = .command(["git", "-C", repo, "worktree", "remove", path])
                    finding.reason = "git worktree of \(repo), untouched for \(age ?? 0) days"
                    if (age ?? 0) >= o.tmpDays, !inUse {
                        let state = worktreeState(worktree: path, repo: repo)
                        if case .unsaved(let why) = state { unsaved = why }
                    }
                }
                if let unsaved {
                    finding.tier = .review
                    finding.reason = "git worktree with " + unsaved
                } else if inUse {
                    finding.tier = .review
                    finding.reason = "a running process is working inside it"
                } else if (age ?? 0) < o.tmpDays {
                    finding.tier = .review
                    finding.reason = "modified within the last \(o.tmpDays) days"
                }
                findings.append(finding)
            }
        }
        return findings
    }

    /// A recording Instruments or xctrace leaves in the temp folder: a `.trace` bundle or a
    /// `.ktrace` file.
    static func isInstrumentsTrace(name: String, type: FileAttributeType) -> Bool {
        (type == .typeDirectory && name.hasSuffix(".trace")) || (type == .typeRegular && name.hasSuffix(".ktrace"))
    }

    /// How long a recording sits untouched before it is safe to remove.
    static let traceIdleSeconds: TimeInterval = 24 * 3600

    /// Instruments and xctrace recordings in the temp folder are cache: safe once untouched for
    /// 24 hours and no running xctrace or Instruments holds a file in them. Nothing is hashed;
    /// what holds them comes from lsof on those two programs alone.
    static func instrumentsTraces(_ o: Options) -> [Finding] {
        let uid = getuid()
        var traces: [(path: String, newest: Date?)] = []
        for dir in o.tmpDirs {
            for path in Files.children(dir.path) {
                guard let attrs = try? FileManager.default.attributesOfItem(atPath: path),
                      (attrs[.ownerAccountID] as? NSNumber)?.uint32Value == uid,
                      let type = attrs[.type] as? FileAttributeType,
                      isInstrumentsTrace(name: (path as NSString).lastPathComponent, type: type) else { continue }
                traces.append((path, type == .typeDirectory ? Files.newest(path, depth: 3) : Files.modified(path)))
            }
        }
        guard !traces.isEmpty else { return [] }
        let held = tracerOpenFiles()
        return traces.map { trace($0.path, newest: $0.newest, held: held, now: o.now) }
    }

    /// The finding for one recording. `held` is what running tracers hold open (`tracerOpenFiles`),
    /// nil when that could not be read.
    static func trace(_ path: String, newest: Date?, held: [(pid: Int32, command: String, path: String)]?,
                      now: Date) -> Finding {
        let idle = newest.map { now.timeIntervalSince($0) } ?? 0
        let days = max(0, Int(idle / 86400))
        var finding = Finding(category: .caches, path: path, ageDays: days, tier: .safe,
                              reason: "Instruments recording untouched for \(days) days", action: .delete)
        if held == nil {
            finding.tier = .review
            finding.reason = "Instruments recording; what xctrace and Instruments hold open could not be read"
        } else if let holder = held?.first(where: { Files.contains(path, $0.path) }) {
            finding.tier = .review
            finding.reason = "held open by \(holder.command) (process \(holder.pid))"
        } else if idle < traceIdleSeconds {
            finding.tier = .review
            finding.reason = "Instruments recording written within the last 24 hours"
        }
        return finding
    }

    /// Files running xctrace and Instruments processes hold open; empty when none runs, nil when
    /// lsof failed.
    static func tracerOpenFiles() -> [(pid: Int32, command: String, path: String)]? {
        let run = Shell.run("/usr/sbin/lsof", ["-nP", "-c", "xctrace", "-c", "Instruments", "-Fpcn"], timeout: 15)
        guard run.status == 0 || run.status == 1 else { return nil }
        var found: [(pid: Int32, command: String, path: String)] = []
        var pid: Int32 = 0, command = ""
        for line in run.output.split(separator: "\n") {
            switch line.first {
            case "p": pid = Int32(line.dropFirst()) ?? 0
            case "c": command = String(line.dropFirst())
            case "n" where line.dropFirst().hasPrefix("/"): found.append((pid, command, String(line.dropFirst())))
            default: continue
            }
        }
        return found
    }

    /// What removing a linked worktree would lose, or nil when it would lose nothing.
    static func unsavedWork(worktree path: String, repo: String) -> String? {
        if case .unsaved(let why) = worktreeState(worktree: path, repo: repo) { return why }
        return nil
    }

    /// Whether a linked worktree can go, and why.
    public enum WorktreeState: Equatable, Sendable {
        /// Nothing uncommitted, hidden or ignored-and-repository, and every commit it has
        /// pointed at is merged or pushed.
        case clean
        case unsaved(String)

        /// How a finding says so, for a worktree that can go.
        var note: String? {
            switch self {
            case .clean: return "clean, and its commits are merged or pushed"
            case .unsaved: return nil
            }
        }
    }

    // MARK: What git can see

    /// Why devdisk must not delete `path` itself, because git can see something there, or nil.
    /// devdisk deletes nothing git can see except a clean linked worktree, through
    /// `git worktree remove` without `--force`. Git can see a path when it is, or is inside,
    /// a repository's store (`.git`, a bare repository, an object directory, which alternates
    /// can put anywhere); when it is inside a checkout and that checkout neither ignores it nor
    /// tracks nothing in it; or when it holds a repository at any depth.
    static func gitSees(_ path: String) -> String? {
        insideRepositoryStore(path) ?? insideCheckout(path) ?? holdsRepository(path)
    }

    /// The path as given (made absolute, `..` folded) and with links resolved; a link in either
    /// can hide a `.git` or a store.
    private static func spellings(_ path: String) -> [String] {
        let given = URL(fileURLWithPath: path).standardizedFileURL.path
        let resolved = URL(fileURLWithPath: path).resolvingSymlinksInPath().standardizedFileURL.path
        return given == resolved ? [given] : [given, resolved]
    }

    private static func exists(_ path: String) -> Bool { FileManager.default.fileExists(atPath: path) }

    /// Why `path` is, or is inside, a repository's own store, or nil.
    static func insideRepositoryStore(_ path: String) -> String? {
        for spelled in spellings(path) {
            if spelled.split(separator: "/").contains(".git") {
                return "\(spelled) is inside a git repository's .git folder"
            }
            var dir = spelled
            while dir != "/" && !dir.isEmpty {
                if exists(dir + "/pack") && exists(dir + "/info") {
                    return "\(spelled) is inside a git object store at \(dir)"
                }
                if dir != spelled, ["HEAD", "objects", "refs"].allSatisfy({ exists(dir + "/" + $0) }) {
                    return "\(spelled) is inside the bare git repository \(dir)"
                }
                dir = (dir as NSString).deletingLastPathComponent
            }
        }
        return nil
    }

    /// Why `path`, inside a checkout, must be kept, or nil: the checkout must ignore it and
    /// track nothing in it. Untracked, unignored files are the only copy of new work.
    static func insideCheckout(_ path: String) -> String? {
        for spelled in spellings(path) {
            var dir = (spelled as NSString).deletingLastPathComponent
            var nearest = true
            while dir != "/" && !dir.isEmpty {
                if exists(dir + "/.git") && !nearest {
                    // An outer checkout must track nothing in it either.
                    let relative = String(spelled.dropFirst(dir.count + 1))
                    let tracked = Shell.run("git", ["-C", dir, "ls-files", "-z", "--", relative], timeout: 20)
                    if tracked.status != 0 || !tracked.output.isEmpty {
                        return "\(spelled) holds files the checkout \(dir) tracks"
                    }
                } else if exists(dir + "/.git") {
                    nearest = false
                    // Relative to the checkout, so git need not match /var with /private/var.
                    let relative = String(spelled.dropFirst(dir.count + 1))
                    let ignored = Shell.run("git", ["-C", dir, "check-ignore", "-q", "--", relative], timeout: 20)
                    if ignored.status != 0 { return "\(spelled) is in the checkout \(dir), which does not ignore it" }
                    let tracked = Shell.run("git", ["-C", dir, "ls-files", "-z", "--", relative], timeout: 20)
                    if tracked.status != 0 || !tracked.output.isEmpty {
                        return "\(spelled) holds files the checkout \(dir) tracks"
                    }
                }
                dir = (dir as NSString).deletingLastPathComponent
            }
        }
        return nil
    }

    /// Why a folder must be kept because it holds a git repository, or nil. Any repository
    /// at any depth (a `.git` folder or file, a bare repository, an object store) keeps it:
    /// history, submodules, alternates and index flags give a repository too many places to
    /// hold the only copy of work. Walks at most `limit` folders, not following links; past
    /// that the folder is kept too.
    static func holdsRepository(_ root: String, limit: Int = 100_000) -> String? {
        var stack = [root]
        var walked = 0
        while let dir = stack.popLast() {
            walked += 1
            if walked > limit { return "more than \(limit) folders inside, too many to check for git repositories" }
            if exists(dir + "/.git") {
                return "holds a git repository at \(dir)"
            }
            if ["HEAD", "objects", "refs"].allSatisfy({ exists(dir + "/" + $0) }) {
                return "holds a bare git repository at \(dir)"
            }
            if exists(dir + "/pack") && exists(dir + "/info") {
                return "holds a git object store at \(dir)"
            }
            for child in Files.children(dir)
            where (try? FileManager.default.attributesOfItem(atPath: child))?[.type] as? FileAttributeType == .typeDirectory {
                stack.append(child)
            }
        }
        return nil
    }

    // MARK: Linked worktrees

    /// Why devdisk will not run `git status` in this checkout, or nil: a tracked file carries a
    /// `filter` attribute, so status could start a program the repository chose. Reading the
    /// attributes runs nothing. Such a worktree is kept, never assessed or removed.
    static func usesFilters(_ path: String, timeout: TimeInterval) -> String? {
        // check-attr prints "unset" and "unspecified" both for those states and for drivers so
        // named, so a driver with either name keeps the worktree outright.
        let drivers = Shell.run("git", ["-C", path, "config", "--name-only", "--get-regexp", "^filter\\."], timeout: timeout)
        guard drivers.status == 0 || (drivers.status == 1 && drivers.output.isEmpty) else { return "a config that cannot be read" }
        for line in drivers.output.split(separator: "\n") {
            let key = line.dropFirst("filter.".count)
            guard let dot = key.lastIndex(of: ".") else { continue }
            let name = Array(key[..<dot].utf8)
            if name == Array("unset".utf8) || name == Array("unspecified".utf8) {
                return "a filter driver named \(String(decoding: name, as: UTF8.self)), which devdisk never runs"
            }
        }
        let files = Shell.run("git", ["-C", path, "ls-files", "-z"], timeout: timeout)
        guard files.status == 0 else { return "a file list that failed or timed out" }
        if files.output.isEmpty { return nil }
        let attrs = Shell.run("git", ["-C", path, "check-attr", "-z", "--stdin", "filter"], timeout: timeout,
                              input: Data(files.output.utf8))
        guard attrs.status == 0 else { return "an attribute check that failed or timed out" }
        let fields = attrs.output.split(separator: "\0", omittingEmptySubsequences: false)
        var i = 0
        while i + 2 < fields.count {
            if fields[i + 2] != "unspecified" && fields[i + 2] != "unset" {
                return "files a filter program handles (\(fields[i])), which devdisk never runs"
            }
            i += 3
        }
        return nil
    }

    /// Files git has been told not to look at (assume-unchanged or skip-worktree): their edits
    /// never show in `git status`, so a worktree with any is never taken as clean.
    static func hiddenFromStatus(_ path: String, timeout: TimeInterval) -> String? {
        let listed = Shell.run("git", ["-C", path, "ls-files", "-v", "-z"], timeout: timeout)
        guard listed.status == 0 else { return "a file list that failed or timed out" }
        let hidden = listed.output.split(separator: "\0").contains { entry in
            guard let tag = entry.first else { return false }
            return tag == "S" || tag.isLowercase
        }
        return hidden ? "files marked assume-unchanged or skip-worktree" : nil
    }

    /// A repository inside the worktree that git ignores, which `git worktree remove` would
    /// delete without asking.
    static func ignoredRepository(_ path: String, timeout: TimeInterval) -> String? {
        let listed = Shell.run("git", ["-C", path, "ls-files", "-z", "--others", "--ignored", "--exclude-standard",
                                       "--directory"], timeout: timeout)
        guard listed.status == 0 else { return "an ignored-file list that failed or timed out" }
        // An ignored folder is build output; an ignored file (a .env, notes) may be the only copy.
        let harmless: Set<String> = [".DS_Store"]
        for entry in listed.output.split(separator: "\0") where !entry.hasSuffix("/") {
            if !harmless.contains((String(entry) as NSString).lastPathComponent) { return "ignored files, such as \(entry)" }
        }
        // A repository anywhere inside, even in a tracked folder whose files are unchanged.
        for child in Files.children(path) where (child as NSString).lastPathComponent != ".git" {
            guard (try? FileManager.default.attributesOfItem(atPath: child))?[.type] as? FileAttributeType == .typeDirectory else { continue }
            if let why = holdsRepository(child) { return "a folder that " + why }
        }
        return nil
    }

    /// What removing a linked worktree would lose, or `.clean`. Its branch and the repository's
    /// stashes outlive it; what can be lost is uncommitted, untracked or hidden files, an ignored
    /// repository inside it, and commits that neither a remote nor the main checkout's HEAD
    /// reaches, including any its HEAD pointed at before (its reflog goes with it). A check that
    /// fails or times out counts as something to lose.
    static func worktreeState(worktree path: String, repo: String, budget: TimeInterval = 30) -> WorktreeState {
        let deadline = Date().addingTimeInterval(budget)
        let left = { max(0.1, deadline.timeIntervalSinceNow) }
        let mainHead = Shell.run("git", ["-C", repo, "rev-parse", "HEAD"], timeout: 20)
        guard mainHead.status == 0 else { return .unsaved("a main checkout whose HEAD cannot be read") }
        let main = mainHead.output.trimmingCharacters(in: .whitespacesAndNewlines)
        // Every commit this worktree's HEAD has pointed at, newest first; the current one leads.
        let reflog = Shell.run("git", ["-C", path, "log", "-g", "--format=%H", "HEAD"], timeout: 20)
        guard reflog.status == 0 else { return .unsaved("a reflog check that failed or timed out") }
        // Refs only this worktree has (refs/worktree/, bisect) go with it too.
        let own = Shell.run("git", ["-C", path, "for-each-ref", "--format=%(objectname)", "refs/worktree/", "refs/bisect/"], timeout: 20)
        guard own.status == 0 else { return .unsaved("a ref check that failed or timed out") }
        let current = Shell.run("git", ["-C", path, "rev-parse", "HEAD"], timeout: 20)
        guard current.status == 0 else { return .unsaved("a HEAD that cannot be read") }
        let seen = Set((reflog.output + "\n" + own.output).split(separator: "\n").map(String.init) + [current.output.trimmingCharacters(in: .whitespacesAndNewlines)])
        let input = seen.sorted().joined(separator: "\n") + "\n--not\n" + main + "\n"
        let unpushed = Shell.run("git", ["-C", path, "rev-list", "--count", "--stdin"] + ["--not"] + pushedRefs(repo),
                                 timeout: left(), input: Data(input.utf8))
        if unpushed.status != 0 || unpushed.output.trimmingCharacters(in: .whitespacesAndNewlines) != "0" {
            return .unsaved("commits that are neither merged nor pushed")
        }
        if let hidden = hiddenFromStatus(path, timeout: left()) { return .unsaved(hidden) }
        // Submodules have configs (and filters) of their own; git refuses to remove such a
        // worktree without --force anyway.
        if FileManager.default.fileExists(atPath: path + "/.gitmodules") { return .unsaved("submodules") }
        if let filtered = usesFilters(path, timeout: left()) { return .unsaved(filtered) }
        // `git status` reads the whole tree and is the slowest check. Untracked files are asked
        // for explicitly, whatever status.showUntrackedFiles says.
        let status = Shell.run("git", ["--no-optional-locks", "-C", path, "status", "--porcelain", "-z",
                                       "--untracked-files=all"], timeout: left())
        if status.status != 0 { return .unsaved("a status check that failed or timed out") }
        // devdisk's own use stamp (`.devdisk-used`, touched by whoever reuses a cache entry) is
        // not work; it is removed just before `git worktree remove`.
        let changes = status.output.split(separator: "\0").filter { $0 != "?? " + usedStamp }
        if !changes.isEmpty { return .unsaved("uncommitted changes or untracked files") }
        guard deadline.timeIntervalSinceNow > 0 else { return .unsaved("checks that ran out of time") }
        if let nested = ignoredRepository(path, timeout: left()) { return .unsaved(nested) }
        return .clean
    }

    /// Refs whose commits are on a remote. A bare repository (a CI mirror) holds the remote's
    /// branches as its own, so its branches and tags count too.
    private static func pushedRefs(_ repo: String) -> [String] {
        let bare = Shell.run("git", ["-C", repo, "rev-parse", "--is-bare-repository"], timeout: 20)
            .output.trimmingCharacters(in: .whitespacesAndNewlines) == "true"
        return bare ? ["--remotes", "--branches", "--tags"] : ["--remotes"]
    }

    /// Remove a linked worktree, asking again first whether that would lose anything: files
    /// may have changed since the scan. Never `--force`: git itself then refuses a worktree
    /// with changes, untracked files or submodules.
    static func removeWorktree(_ path: String, repo: String) -> (ok: Bool, detail: String) {
        let state = worktreeState(worktree: path, repo: repo)
        if case .unsaved(let why) = state { return (false, "kept: worktree now has " + why) }
        let argv = ["-C", repo, "worktree", "remove", path]
        // The stamp is the only untracked file a clean worktree may hold; git would refuse it.
        let stamp = path + "/" + usedStamp
        if !Files.isSymlink(stamp), (try? FileManager.default.attributesOfItem(atPath: stamp))?[.type] as? FileAttributeType == .typeRegular {
            try? FileManager.default.removeItem(atPath: stamp)
        }
        let run = Shell.run("git", argv, timeout: 120)
        return run.status == 0 ? (true, state.note ?? "removed")
                               : (false, "kept: `git \(argv.joined(separator: " "))` exited \(run.status)")
    }

    /// For a linked worktree, the repository it belongs to: the main checkout, or a bare repository.
    static func linkedWorktreeRepository(_ path: String) -> String? {
        // `.git` is a file reading "gitdir: <repo>/.git/worktrees/<name>", or
        // "gitdir: <repo>.git/worktrees/<name>" for a bare repository; the path may be relative.
        guard let text = try? String(contentsOfFile: path + "/.git", encoding: .utf8), text.hasPrefix("gitdir: ") else { return nil }
        var gitdir = text.dropFirst(8).trimmingCharacters(in: .whitespacesAndNewlines)
        if !gitdir.hasPrefix("/") { gitdir = ((path + "/" + gitdir) as NSString).standardizingPath }
        guard let range = gitdir.range(of: "/worktrees/", options: .backwards) else { return nil }
        let common = String(gitdir[..<range.lowerBound])
        return common.hasSuffix("/.git") ? String(common.dropLast(5)) : common
    }

    // MARK: Build artifacts inside project roots

    private static let alwaysArtifacts: Set<String> = [
        "node_modules", ".next", ".nuxt", ".turbo", ".svelte-kit", ".parcel-cache", "DerivedData",
    ]
    private static let markerArtifacts: [String: [String]] = [
        "target": ["Cargo.toml"],
        ".build": ["Package.swift"],
        "Pods": ["Podfile"],
    ]
    private static let ignoredOutputNames: Set<String> = ["build", "dist", "out"]

    static func artifacts(_ o: Options) -> [Finding] {
        // Each top-level project is walked on its own thread.
        var starts: [(String, Int)] = []
        var findings: [Finding] = []
        for root in o.roots {
            for entry in listing(root.path) where entry.isDirectory {
                let found = classify(entry.path, in: root.path, o)
                if !found.isEmpty {
                    findings += found
                } else if entry.name != ".git" {
                    starts.append((entry.path, 1))
                }
            }
        }
        return findings + parallelMap(starts) { start -> [Finding] in
            var found: [Finding] = []
            walk(start.0, depth: start.1, o, &found)
            return found
        }.flatMap { $0 }
    }

    private struct Entry {
        var path: String
        var name: String
        var isDirectory: Bool
    }

    /// Real directories (not symlinks) come back flagged; the attributes arrive with the listing.
    private static func listing(_ dir: String) -> [Entry] {
        let keys: [URLResourceKey] = [.isDirectoryKey, .isSymbolicLinkKey]
        let urls = (try? FileManager.default.contentsOfDirectory(
            at: URL(fileURLWithPath: dir), includingPropertiesForKeys: keys, options: [])) ?? []
        return urls.map { url in
            let values = try? url.resourceValues(forKeys: Set(keys))
            let real = values?.isDirectory == true && values?.isSymbolicLink != true
            return Entry(path: dir + "/" + url.lastPathComponent, name: url.lastPathComponent, isDirectory: real)
        }
    }

    /// Folders that look like build output but hold state nothing rebuilds: `wrangler dev`'s
    /// local databases, and test results a project keeps.
    static func neverOffered(_ name: String) -> String? {
        if name == ".wrangler" { return "local state of `wrangler dev` (its D1, KV and R2 data); never offered" }
        if name.hasSuffix(".xcresult") { return "Xcode test results kept by the project; re-running the tests would make different ones; never offered" }
        return nil
    }

    static let lockfiles = ["package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "pnpm-lock.yaml", "bun.lockb", "bun.lock"]

    /// The lockfile that pins a `node_modules` in `dir`: beside it, or at the workspace root above it.
    static func lockfile(for dir: String, within root: String) -> String? {
        var current = dir
        while true {
            if let found = lockfiles.first(where: { FileManager.default.fileExists(atPath: current + "/" + $0) }) {
                return current + "/" + found
            }
            if current == root || FileManager.default.fileExists(atPath: current + "/.git") { return nil }
            let parent = (current as NSString).deletingLastPathComponent
            if parent == current || !Files.contains(root, parent) { return nil }
            current = parent
        }
    }

    /// Findings if `path` is a build artifact, none if it is an ordinary directory to descend into.
    private static func classify(_ path: String, in dir: String, _ o: Options) -> [Finding] {
        let name = (path as NSString).lastPathComponent
        if let why = neverOffered(name) {
            return [Finding(category: .artifacts, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .info,
                            reason: why, action: .none)]
        }
        if ignoredOutputNames.contains(name) {
            guard gitIgnores(path, in: dir) else { return [] }
            if let parts = splitOutput(path, o) { return parts }
            let idle = repoIdleDays(dir, now: o.now)
            let repoIdle = (idle ?? 0) >= idleRepoDays
            return [Finding(
                category: .artifacts, path: path, ageDays: Files.ageDays(path, now: o.now), tier: repoIdle ? .safe : .review,
                reason: repoIdle ? "git-ignored output folder with no releases or evidence; nobody has worked in the repository for \(idle ?? 0) days"
                                 : "git-ignored output folder; may hold release builds or evidence worth keeping",
                action: .delete)]
        }
        return classifyOne(path, in: dir, o).map { [$0] } ?? []
    }

    private static func classifyOne(_ path: String, in dir: String, _ o: Options) -> Finding? {
        let name = (path as NSString).lastPathComponent
        var regenerable = alwaysArtifacts.contains(name)
        if let markers = markerArtifacts[name] {
            regenerable = markers.contains { FileManager.default.fileExists(atPath: dir + "/" + $0) }
        }
        // Anchor writes Solana program keypairs into target/deploy; those cannot be rebuilt.
        if regenerable, name == "target",
           Files.children(path + "/deploy").contains(where: { $0.hasSuffix("-keypair.json") }) {
            return Finding(
                category: .artifacts, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .review,
                reason: "build output that also holds Solana program keypairs in target/deploy; back them up first",
                action: .delete)
        }
        // Without a lockfile a reinstall resolves every version afresh: not the same tree.
        if regenerable, name == "node_modules",
           lockfile(for: dir, within: o.roots.map(\.path).first { Files.contains($0, dir) } ?? dir) == nil {
            return Finding(
                category: .artifacts, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .review,
                reason: "node_modules with no lockfile beside it or above it; a reinstall may not give the same versions",
                action: .delete)
        }
        if regenerable {
            let age = Files.ageDays(path, now: o.now)
            let fresh = (age ?? 0) < o.artifactDays
            return Finding(
                category: .artifacts, path: path, ageDays: age, tier: fresh ? .review : .safe,
                reason: fresh ? "regenerable \(name), but used within \(o.artifactDays) days"
                              : "regenerable \(name), untouched for \(age ?? 0) days",
                action: .delete)
        }
        return nil
    }

    private static func walk(_ dir: String, depth: Int, _ o: Options, _ findings: inout [Finding]) {
        guard depth <= o.maxDepth else { return }
        for entry in listing(dir) where entry.isDirectory && entry.name != ".git" {
            let found = classify(entry.path, in: dir, o)
            if !found.isEmpty {
                findings += found
            } else {
                walk(entry.path, depth: depth + 1, o, &findings)
            }
        }
    }

    private static func gitIgnores(_ path: String, in dir: String) -> Bool {
        Shell.run("git", ["-C", dir, "check-ignore", "-q", path], timeout: 10).status == 0
    }

    // MARK: Git worktrees

    static func worktrees(_ o: Options) -> [Finding] {
        var repos: [String] = []
        for root in o.roots {
            for path in [root.path] + Files.children(root.path) {
                if isDirectory(path + "/.git") {
                    if !repos.contains(path) { repos.append(path) }
                } else if let repo = linkedWorktreeRepository(path), !repos.contains(repo) {
                    // A folder of worktrees whose repository lives elsewhere (a CI mirror).
                    repos.append(repo)
                }
            }
        }
        // OpenClaw keeps worktrees in one folder, away from the repositories they belong to.
        for path in Files.children(o.home.path + "/.openclaw/worktrees") {
            if let repo = linkedWorktreeRepository(path), !repos.contains(repo) { repos.append(repo) }
        }
        return parallelMap(repos) { worktrees(ofRepo: $0, o) }.flatMap { $0 }
    }

    private static func worktrees(ofRepo repo: String, _ o: Options) -> [Finding] {
        let listing = Shell.run("git", ["-C", repo, "worktree", "list", "--porcelain"], timeout: 20).output
        let paths = listing.split(separator: "\n").filter { $0.hasPrefix("worktree ") }.map { String($0.dropFirst(9)) }
        // The first entry is the main checkout itself.
        return parallelMap(Array(paths.dropFirst())) { worktree($0, repo: repo, o) }.compactMap { $0 }
    }

    private static func worktree(_ path: String, repo: String, _ o: Options) -> Finding? {
        guard isDirectory(path) else { return nil }
        let age = Files.ageDays(path, now: o.now)
        var problems: [String] = []
        let note = "clean worktree whose commits are merged or pushed"
        if (age ?? 0) < o.worktreeDays { problems.append("activity within \(o.worktreeDays) days") }
        else {
            let state = worktreeState(worktree: path, repo: repo)
            if case .unsaved(let why) = state { problems.append(why) }
        }
        return Finding(
            category: .worktrees, path: path, ageDays: age, tier: problems.isEmpty ? .safe : .review,
            reason: problems.isEmpty ? note : "worktree has " + problems.joined(separator: ", "),
            action: .command(["git", "-C", repo, "worktree", "remove", path]))
    }

    // MARK: Xcode

    static func xcode(_ o: Options) -> [Finding] {
        let dev = o.home.path + "/Library/Developer"
        var findings: [Finding] = []
        for path in Files.children(dev + "/Xcode/DerivedData") where isDirectory(path) {
            let age = Files.ageDays(path, now: o.now)
            let fresh = (age ?? 0) < o.artifactDays
            findings.append(Finding(category: .xcode, path: path, ageDays: age, tier: fresh ? .review : .safe,
                                    reason: fresh ? "DerivedData built within \(o.artifactDays) days"
                                                  : "DerivedData, rebuilt on next build", action: .delete))
        }
        for platform in Files.children(dev + "/Xcode") where platform.hasSuffix("DeviceSupport") {
            // Folder names look like "iPhone18,1 27.0.1 (24A446)"; keep the newest per device model.
            let groups = Dictionary(grouping: Files.children(platform).filter(isDirectory)) {
                String(($0 as NSString).lastPathComponent.split(separator: " ").first ?? "")
            }
            for (_, paths) in groups {
                let sorted = paths.sorted { (Files.modified($0) ?? .distantPast) > (Files.modified($1) ?? .distantPast) }
                for (index, path) in sorted.enumerated() {
                    let age = Files.ageDays(path, now: o.now)
                    // The newest set is kept, unless it is so old that the device has surely moved on.
                    let stale = index == 0 && (age ?? 0) >= 180
                    findings.append(Finding(
                        category: .xcode, path: path, ageDays: age,
                        tier: index == 0 ? (stale ? .review : .info) : .safe,
                        reason: index == 0 ? (stale ? "debug symbols for this device, but \(age ?? 0) days old; it has likely updated since, and Xcode re-fetches them when it is connected"
                                                    : "debug symbols for the device's current OS")
                                           : "debug symbols for a superseded OS; Xcode re-fetches them from the device if needed",
                        action: index == 0 && !stale ? .none : .delete))
                }
            }
        }
        for path in Files.children(dev + "/Xcode/Archives") where isDirectory(path) {
            findings.append(Finding(category: .xcode, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .review,
                                    reason: "app archives; contain dSYMs needed to symbolicate shipped builds", action: .delete))
        }
        for (path, reason) in [
            (dev + "/CoreSimulator/Caches", "simulator dyld caches, rebuilt on boot"),
            (o.home.path + "/Library/Caches/com.apple.dt.Xcode", "Xcode cache"),
        ] where isDirectory(path) {
            let age = Files.ageDays(path, now: o.now, depth: 2)
            let idle = (age ?? 0) >= o.artifactDays
            findings.append(Finding(category: .xcode, path: path, ageDays: age, tier: idle ? .safe : .review,
                                    reason: idle ? reason : reason + ", but used within \(o.artifactDays) days", action: .delete))
        }
        return findings
    }

    // MARK: Simulators

    static func simulators(_ o: Options) -> [Finding] {
        var findings: [Finding] = []
        var usedBy: [String: [String]] = [:]
        let iso = ISO8601DateFormatter()
        let limits = SimLimits()
        let temp = try? NSRegularExpression(pattern: limits.tempPattern)
        let store = LeaseStore(home: o.home)
        let leased = Set(store.read().filter { $0.expiresAt > o.now }.map(\.id))
        // Unleased use remembered by the in-use verdict, and what drives a simulator now; with no
        // process list, nothing is known to be idle.
        let activity = simulatorActivity(store)
        let seen = activity ?? [:]
        func age(_ value: Any?) -> Int? {
            (value as? String).flatMap(iso.date).map { max(0, Int(o.now.timeIntervalSince($0) / 86400)) }
        }
        // Simulators named after their device type ("iPhone 17") belong to no project: Xcode
        // made them, and they grow. Erasing keeps the simulator for whoever runs it by name.
        let stockNames = stockSimulatorNames()
        var activeRuntimes: Set<String> = []
        if let runtimes = simulatorDevices() {
            let use = simulatorUse(runtimes.values.flatMap { $0 })
            // Folders in the device set that simctl does not know: what a deleted device left behind.
            let known = Set(runtimes.values.flatMap { $0 }.compactMap { $0["udid"] as? String })
            for folder in Files.children(o.home.path + "/Library/Developer/CoreSimulator/Devices") {
                if let finding = orphanDeviceFolder(folder, known: known, now: o.now) { findings.append(finding) }
            }
            for (runtime, devices) in runtimes {
                let runtimeName = runtime.split(separator: ".").last.map(String.init) ?? runtime
                for device in devices {
                    guard let udid = device["udid"] as? String, let dataPath = device["dataPath"] as? String else { continue }
                    let name = device["name"] as? String ?? udid
                    usedBy[runtime, default: []].append(name)
                    if device["state"] as? String == "Booted" || leased.contains(udid) { activeRuntimes.insert(runtime) }
                    let used = age(device["lastUsedAt"])
                    var finding = Finding(
                        category: .simulators, path: (dataPath as NSString).deletingLastPathComponent,
                        bytes: (device["dataPathSize"] as? NSNumber)?.int64Value ?? 0, ageDays: used,
                        tier: .info, reason: "simulator \(name) (\(runtimeName)), recently used",
                        action: .command(["xcrun", "simctl", "delete", udid]))
                    if unusableDevice(device, leased: leased) {
                        finding.tier = .safe
                        finding.reason = "simulator \(name) (\(runtimeName)) " + unusableDeviceReason
                    } else if device["state"] as? String == "Booted" {
                        finding.reason = "simulator \(name) (\(runtimeName)) is booted"
                        finding.action = .none
                    } else if name.hasPrefix(SimPlanner.poolPrefix) {
                        // Keep pool devices out of the general delete rules, even when very old.
                        if let use, let activity,
                           idlePoolDevice(device, leased: leased, driven: use.all, seen: activity, now: o.now, idle: limits.idle) {
                            finding.tier = .safe
                            finding.reason = "idle pool simulator \(name) (\(runtimeName)), erase its data and keep it in the pool"
                            finding.action = .command(["xcrun", "simctl", "erase", udid])
                        } else {
                            finding.reason = "pool simulator \(name) (\(runtimeName)) has no confirmed idle data to erase"
                            finding.action = .none
                        }
                    } else if !leased.contains(udid), device["state"] as? String == "Shutdown",
                              temp?.firstMatch(in: name, range: NSRange(name.startIndex..., in: name)) != nil,
                              (used ?? Int.max) >= Int(limits.tempAge / 86400) {
                        finding.tier = .safe
                        finding.reason = "temporary simulator \(name) (\(runtimeName)) unused for \(simulatorAge(used)); `press sim reap --apply` removes these too"
                    } else if let use, idleStockDevice(device, stock: stockNames, leased: leased, driven: use.all, seen: seen, now: o.now) {
                        finding.tier = .safe
                        finding.reason = "stock simulator \(name) (\(runtimeName)), shut down, unleased and not used for \(simulatorAge(used)); erasing empties it and keeps it for projects that run it by name"
                        finding.action = .command(["xcrun", "simctl", "erase", udid])
                    } else if !leased.contains(udid), device["state"] as? String == "Shutdown",
                              stockNames.contains(name), (used ?? Int.max) >= 1 {
                        finding.tier = .review
                        finding.reason = "stock simulator \(name) (\(runtimeName)), unused for \(simulatorAge(used)); erasing empties it and keeps it for projects that run it by name"
                        finding.action = .command(["xcrun", "simctl", "erase", udid])
                    } else if ownerlessDevice(device, leased: leased, driven: use?.all, seen: seen, now: o.now, days: o.simulatorDays) {
                        finding.tier = .review
                        finding.reason = "simulator \(name) (\(runtimeName)) unused for \(simulatorAge(used)) and leased by nobody; "
                            + madeFor(dataPath) + "; deleting loses its installed apps and data"
                    } else {
                        finding.action = .none
                    }
                    findings.append(finding)
                    if device["state"] as? String == "Shutdown" { findings += wallpaperCaches(dataPath, name: name, o) }
                }
            }
        }
        // The simulator SDKs the installed Xcode builds for: a runtime of one of these versions
        // is the one Xcode runs tests on.
        var sdks: [String: Set<[Int]>] = [:]
        if let data = Shell.run("xcodebuild", ["-showsdks", "-json"], timeout: 30).output.data(using: .utf8),
           let list = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            for sdk in list {
                if let platform = sdk["platform"] as? String, platform.hasSuffix("simulator"),
                   let version = sdk["sdkVersion"] as? String {
                    sdks[platform, default: []].insert(SimulatorRuntimes.version(version))
                }
            }
        }
        if let data = Shell.run("xcrun", ["simctl", "runtime", "list", "-j"]).output.data(using: .utf8),
           let runtimes = try? JSONSerialization.jsonObject(with: data) as? [String: [String: Any]] {
            var newest: [String: [Int]] = [:]
            for runtime in runtimes.values {
                let platform = SimulatorRuntimes.platform(runtime["platformIdentifier"] as? String)
                let version = SimulatorRuntimes.version(runtime["version"] as? String ?? "")
                if newest[platform].map({ $0.lexicographicallyPrecedes(version) }) ?? true { newest[platform] = version }
            }
            for (identifier, runtime) in runtimes {
                let platform = SimulatorRuntimes.platform(runtime["platformIdentifier"] as? String)
                let version = SimulatorRuntimes.version(runtime["version"] as? String ?? "")
                let runtimeID = runtime["runtimeIdentifier"] as? String ?? ""
                // A runtime kept as a restore image: simctl unregisters it, then fails to remove the
                // image, which only the system may touch (seen 23 December 2026, iOS 27.1).
                let restoreImage = (runtime["path"] as? String)?.contains("/AssetData/Restore/") ?? false
                if runtime["deletable"] as? Bool == true, !sdks.isEmpty, !restoreImage,
                   SimulatorRuntimes.superseded(version: version, newest: newest[platform] ?? version,
                                                xcodeNeeds: sdks[platform] ?? [], active: activeRuntimes.contains(runtimeID)) {
                    let name = runtimeID.split(separator: ".").last.map(String.init) ?? identifier
                    findings.append(Finding(
                        category: .simulators, path: runtime["path"] as? String ?? identifier,
                        bytes: (runtime["sizeBytes"] as? NSNumber)?.int64Value ?? 0, ageDays: age(runtime["lastUsedAt"]),
                        tier: .safe,
                        reason: "simulator runtime \(name), older than this Mac's newest for its platform; the installed Xcode does not use it and no booted or leased simulator runs on it",
                        action: .command(["xcrun", "simctl", "runtime", "delete", identifier])))
                    continue
                }
                let name = (runtime["runtimeIdentifier"] as? String)?.split(separator: ".").last.map(String.init) ?? identifier
                let used = age(runtime["lastUsedAt"])
                let devices = usedBy[runtime["runtimeIdentifier"] as? String ?? ""] ?? []
                let deletable = runtime["deletable"] as? Bool == true && !restoreImage
                // No lastUsedAt means simctl has no record, not that the runtime is unused.
                let stale = deletable && ((used ?? 0) >= o.runtimeDays || devices.isEmpty)
                let users = devices.isEmpty ? "no simulator uses it"
                    : "used by \(devices.count) simulator\(devices.count == 1 ? "" : "s"): "
                      + devices.sorted().prefix(4).joined(separator: ", ") + (devices.count > 4 ? ", …" : "")
                findings.append(Finding(
                    category: .simulators, path: runtime["path"] as? String ?? identifier,
                    bytes: (runtime["sizeBytes"] as? NSNumber)?.int64Value ?? 0, ageDays: used,
                    tier: stale ? .review : .info,
                    reason: stale ? "simulator runtime \(name), \(users); unused for \(simulatorAge(used)); re-download is several GB"
                                  : "simulator runtime \(name), \(users)"
                                      + (restoreImage ? "; kept: simctl fails partway through removing a runtime stored this way" : ""),
                    action: stale ? .command(["xcrun", "simctl", "runtime", "delete", identifier]) : .none))
            }
            findings += strayRuntimeImages(registered: runtimes.values.compactMap { $0["path"] as? String }, o)
        }
        return findings
    }

    /// Runtime images on disk that simctl does not list: what a removal that stopped partway
    /// leaves. Nothing else on the machine reports them, and only the system can remove them.
    static func strayRuntimeImages(registered: [String], assets: String = "/System/Library/AssetsV2", _ o: Options) -> [Finding] {
        Files.children(assets).filter { $0.hasSuffix("SimulatorRuntime") }.flatMap(Files.children)
            .filter { asset in asset.hasSuffix(".asset") && !registered.contains { Files.contains(asset, $0) } }
            .map { Finding(category: .simulators, path: $0, ageDays: Files.ageDays($0, now: o.now), tier: .info,
                           reason: "simulator runtime image that simctl no longer lists: a removal that stopped partway, or a download under way; only macOS can remove it",
                           action: .none) }
    }

    /// A device folder simctl does not list, with no device.plist and nothing but empty folders
    /// inside, unchanged for a day: the skeleton a deleted device leaves when something recreates
    /// its folders. CoreDevice's DeviceFS keeps asking CoreSimulator for such a device, twice a
    /// second, for as long as the folder exists.
    static let orphanDeviceReason = "empty folder of a deleted simulator"
    static let unusableDeviceReason = "is unusable: its runtime is no longer installed, so it cannot boot"

    /// A device `simctl list` marks unavailable (its runtime is gone), not booted and not leased:
    /// safe, removed with `simctl delete` for that device alone. A pin naming its folder still
    /// keeps it (Protection).
    static func unusableDevice(_ device: [String: Any], leased: Set<String>) -> Bool {
        guard let udid = device["udid"] as? String else { return false }
        return device["isAvailable"] as? Bool == false && device["state"] as? String != "Booted" && !leased.contains(udid)
    }

    private static func simulatorActivity(_ store: LeaseStore) -> [String: Date]? {
        let url = store.url.deletingLastPathComponent().appendingPathComponent("sim-seen.json")
        do { return try JSONDecoder().decode([String: Date].self, from: Data(contentsOf: url)) }
        catch CocoaError.fileReadNoSuchFile { return [:] }
        catch { return nil }
    }

    private static func stockSimulatorNames() -> Set<String> {
        guard let data = Shell.run("xcrun", ["simctl", "list", "devicetypes", "-j"]).output.data(using: .utf8),
           let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let types = root["devicetypes"] as? [[String: Any]] else { return [] }
        return Set(types.compactMap { $0["name"] as? String })
    }

    private static func simulatorDevices() -> [String: [[String: Any]]]? {
        guard let data = Shell.run("xcrun", ["simctl", "list", "devices", "-j"]).output.data(using: .utf8),
           let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let runtimes = root["devices"] as? [String: [[String: Any]]] else { return nil }
        return runtimes
    }

    private static func simulatorUse(_ devices: [[String: Any]]) -> SimUse? {
        guard let ps = SimHost.processes() else { return nil }
        var names: [String: String] = [:]
        for device in devices {
            if let id = device["udid"] as? String { names[id] = device["name"] as? String }
        }
        return SimPlanner.use(psOutput: ps, names: names)
    }

    /// Called with the lease lock held. An acquire or test may have started after the scan.
    static func canEraseSimulator(_ id: String, leases: [Lease], store: LeaseStore) -> Bool {
        guard let devices = simulatorDevices()?.values.flatMap({ $0 }),
              let device = devices.first(where: { $0["udid"] as? String == id }),
              let name = device["name"] as? String,
              let seen = simulatorActivity(store), let use = simulatorUse(devices) else { return false }
        let now = Date()
        let leased = Set(SimPlanner.active(leases, now: now).map(\.id))
        if name.hasPrefix(SimPlanner.poolPrefix) {
            return idlePoolDevice(device, leased: leased, driven: use.all, seen: seen, now: now, idle: SimLimits().idle)
        }
        return idleStockDevice(device, stock: stockSimulatorNames(), leased: leased, driven: use.all, seen: seen, now: now)
    }

    static func idlePoolDevice(_ device: [String: Any], leased: Set<String>, driven: Set<String>,
                               seen: [String: Date], now: Date, idle: TimeInterval) -> Bool {
        guard let udid = device["udid"] as? String, let name = device["name"] as? String,
              name.hasPrefix(SimPlanner.poolPrefix), device["state"] as? String == "Shutdown",
              (device["dataPathSize"] as? NSNumber)?.int64Value ?? 0 > 0,
              device["isAvailable"] as? Bool != false,
              !leased.contains(udid), !driven.contains(udid),
              let last = (device["lastUsedAt"] as? String).flatMap(ISO8601DateFormatter().date),
              now.timeIntervalSince(last) >= idle else { return false }
        if let seenAt = seen[udid], now.timeIntervalSince(seenAt) < idle { return false }
        return true
    }

    /// A stock simulator (named after its device type, so no project's own) that is shut down,
    /// unleased, driven by nothing now, and neither used (`lastUsedAt`) nor seen driven by the
    /// in-use verdict for `idle`: safe to erase. Erasing keeps the device, its name and its
    /// runtime, so whatever runs it by name still finds it; a journey installs its app again.
    static func idleStockDevice(_ device: [String: Any], stock: Set<String>, leased: Set<String>,
                                driven: Set<String>, seen: [String: Date], now: Date,
                                idle: TimeInterval = 24 * 3600) -> Bool {
        guard let udid = device["udid"] as? String, let name = device["name"] as? String,
              stock.contains(name), device["state"] as? String == "Shutdown",
              device["isAvailable"] as? Bool != false,
              !leased.contains(udid), !driven.contains(udid) else { return false }
        if let last = (device["lastUsedAt"] as? String).flatMap(ISO8601DateFormatter().date),
           now.timeIntervalSince(last) < idle { return false }
        if let last = seen[udid], now.timeIntervalSince(last) < idle { return false }
        return true
    }

    /// A named simulator nobody leases that has sat shut down and unused for `days`: someone made it
    /// with `simctl create` and left it. A person decides, so it is only ever `review`.
    static func ownerlessDevice(_ device: [String: Any], leased: Set<String>, driven: Set<String>?,
                                seen: [String: Date], now: Date, days: Int) -> Bool {
        guard let udid = device["udid"] as? String, device["state"] as? String == "Shutdown",
              !leased.contains(udid), let driven, !driven.contains(udid) else { return false }
        let idle = TimeInterval(days) * 86400
        if let last = (device["lastUsedAt"] as? String).flatMap(ISO8601DateFormatter().date),
           now.timeIntervalSince(last) < idle { return false }
        if let last = seen[udid], now.timeIntervalSince(last) < idle { return false }
        return true
    }

    /// When a simulator was made and the apps installed on it: what tells whose it was.
    static func madeFor(_ dataPath: String) -> String {
        let made = Files.born((dataPath as NSString).deletingLastPathComponent)
            .map { "made " + $0.formatted(.iso8601.year().month().day()) } ?? "made at an unknown time"
        let apps = Files.children(dataPath + "/Containers/Bundle/Application").flatMap(Files.children)
            .filter { $0.hasSuffix(".app") }.map { ($0 as NSString).lastPathComponent }.sorted()
        return made + (apps.isEmpty ? ", no apps installed" : ", with " + apps.prefix(4).joined(separator: ", "))
    }

    /// Findings listed whatever their size: a deleted simulator's empty folder (CoreDevice polls
    /// for it) and a device whose runtime is gone (a few MB each, but `simctl list` shows them all).
    static func listedWhateverSize(_ finding: Finding) -> Bool {
        finding.reason.hasPrefix(browserCloneReason) && finding.tier == .safe || finding.reason.hasPrefix(orphanDeviceReason) || (finding.category == .simulators && finding.reason.hasSuffix(unusableDeviceReason))
    }

    static func orphanDeviceFolder(_ path: String, known: Set<String>, now: Date) -> Finding? {
        let name = (path as NSString).lastPathComponent
        guard UUID(uuidString: name) != nil, !known.contains(name), isDirectory(path), !Files.isSymlink(path),
              !FileManager.default.fileExists(atPath: path + "/device.plist") else { return nil }
        var newest = Files.modified(path) ?? now
        guard let walker = FileManager.default.enumerator(atPath: path) else { return nil }
        var entries = 0
        while let relative = walker.nextObject() as? String {
            entries += 1
            let item = path + "/" + relative
            // Any file, link or deep tree: not a bare skeleton.
            guard entries <= 64, walker.level <= 6, isDirectory(item), !Files.isSymlink(item) else { return nil }
            if let date = Files.modified(item), date > newest { newest = date }
        }
        let idle = now.timeIntervalSince(newest)
        guard idle >= 86400 else { return nil }
        return Finding(category: .simulators, path: path, ageDays: Int(idle / 86400), tier: .safe,
                       reason: orphanDeviceReason + " (\(name)); simctl does not list it, and CoreDevice keeps polling for it",
                       action: .delete)
    }

    /// iOS writes a wallpaper snapshot on every boot and appearance change and deletes none.
    /// A cache: iOS draws the wallpaper again on the next boot. Only on a shut-down simulator.
    static func wallpaperCaches(_ dataPath: String, name: String, _ o: Options) -> [Finding] {
        let store = dataPath + "/Library/Application Support/PRBPosterExtensionDataStore"
        guard isDirectory(store),
              let walker = FileManager.default.enumerator(atPath: store) else { return [] }
        var found: [Finding] = []
        while let relative = walker.nextObject() as? String {
            if walker.level > 8 { walker.skipDescendants(); continue }
            guard (relative as NSString).lastPathComponent == "SnapshotCache.cachedb" else { continue }
            walker.skipDescendants()
            let path = store + "/" + relative
            found.append(Finding(category: .simulators, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .safe,
                                 reason: "wallpaper snapshots in shut-down simulator \(name); iOS never prunes them and redraws the wallpaper on next boot",
                                 action: .delete))
        }
        return found
    }

    private static func simulatorAge(_ days: Int?) -> String { days.map { "\($0) days" } ?? "its whole life" }

    // MARK: Caches, browsers, agents, models, containers

    static func caches(_ o: Options) -> [Finding] {
        let home = o.home.path
        var findings: [Finding] = []
        let known: [(String, String)] = [
            (".npm/_cacache", "npm download cache"), (".bun/install/cache", "bun download cache"),
            (".gradle/caches", "Gradle dependency and build cache"), (".cargo/registry", "Cargo crate downloads"),
            (".cocoapods/repos", "CocoaPods spec repos"), ("Library/Caches/Homebrew", "Homebrew downloads"),
            ("Library/Caches/CocoaPods", "CocoaPods download cache"), ("Library/Caches/pip", "pip download cache"),
            ("Library/Caches/Yarn", "Yarn download cache"), ("Library/Caches/ms-playwright", "Playwright browsers"),
            ("Library/Caches/org.swift.swiftpm", "SwiftPM download cache"), ("Library/pnpm/store", "pnpm store"),
        ]
        for (relative, label) in known where isDirectory(home + "/" + relative) {
            let path = home + "/" + relative
            // Builds read these without touching them, and offline builds cannot re-download,
            // so a cache is safe only after a long idle stretch. Protection also checks for running tools.
            let age = Files.ageDays(path, now: o.now, depth: 2)
            let idle = (age ?? 0) >= o.cacheDays || relative == "Library/Caches/Homebrew"
            findings.append(Finding(
                category: .caches, path: path, ageDays: age, tier: idle ? .safe : .review,
                reason: idle ? label + ", untouched for \(age ?? 0) days; re-downloaded on demand"
                             : label + ", added to within \(o.cacheDays) days; offline builds need it",
                action: .delete))
        }
        for path in Files.children(home + "/.cache") where isDirectory(path) && !path.hasSuffix("/huggingface") {
            findings.append(Finding(category: .caches, path: path, ageDays: Files.ageDays(path, now: o.now), tier: .review,
                                    reason: "tool cache under ~/.cache; usually regenerable", action: .delete))
        }
        return findings
    }

    /// A browser's downloaded on-device model, untouched this long, is safe: the browser fetches it again when it needs it.
    static let browserModelDays = 30

    static func browsers(_ o: Options) -> [Finding] {
        var findings: [Finding] = []
        let chromeRunning = Shell.run("/usr/bin/pgrep", ["-x", "Google Chrome"]).status == 0
        // A browser copies itself to <user temp>/../X/<bundle id>.code_sign_clone at each launch and
        // removes the copy when it quits; one that is killed (a headless run, say) leaves it.
        let clones = o.tmpDirs.flatMap { tmp in
            Files.children(tmp.deletingLastPathComponent().path + "/X").filter { $0.hasSuffix(".code_sign_clone") }
        }.flatMap(Files.children)
        if !clones.isEmpty {
            let starts = appStarts(now: o.now)
            findings += clones.map { browserClone($0, born: Files.born($0), starts: starts, now: o.now) }
        }
        let model = o.home.path + "/Library/Application Support/Google/Chrome/OptGuideOnDeviceModel"
        let modelAge = Files.ageDays(model, now: o.now)
        if isDirectory(model) {
            let stopped = Shell.run("/usr/bin/defaults", ["read", "com.google.Chrome", "GenAILocalFoundationalModelSettings"])
                .output.trimmingCharacters(in: .whitespacesAndNewlines) == "1"
            findings.append(Finding(
                category: .browsers, path: model, ageDays: modelAge,
                tier: (modelAge ?? 0) >= browserModelDays ? .safe : .review,
                reason: stopped
                    ? "Chrome's on-device AI model; the policy that stops its download is set, so it stays gone"
                    : "Chrome's on-device AI model; Chrome downloads it again unless `defaults write com.google.Chrome GenAILocalFoundationalModelSettings -int 1` is set first (turns off Chrome's built-in AI), then Chrome is restarted",
                action: chromeRunning ? .none : .delete))
        }
        return findings
    }

    /// One browser copy. Its contents share the installed app's disk blocks, so what it takes is
    /// its file records: counted as 1 MB, never as the app's size, which `clean --need` would
    /// otherwise believe it had freed.
    static func browserClone(_ path: String, born: Date?, starts: [Date]?, now: Date) -> Finding {
        var finding = Finding(category: .browsers, path: path, bytes: 1 << 20,
                              ageDays: born.map { max(0, Int(now.timeIntervalSince($0) / 86400)) }, tier: .safe,
                              reason: browserCloneReason + " from an earlier launch", action: .delete)
        func keep(_ why: String) {
            finding.tier = .info
            finding.action = .none
            finding.reason = browserCloneReason + ", kept: " + why
        }
        guard let starts else { keep("the process list (ps) failed"); return finding }
        guard let born, now.timeIntervalSince(born) >= 3600 else { keep("made within the hour"); return finding }
        // The copy is made as its browser starts.
        if starts.contains(where: { abs($0.timeIntervalSince(born)) <= 120 }) { keep("its browser still runs") }
        return finding
    }

    static let browserCloneReason = "browser's code-sign copy"

    /// When each running app's main process started, or nil when ps failed.
    static func appStarts(now: Date) -> [Date]? {
        let run = Shell.run("/bin/ps", ["-axo", "etime=,command="], timeout: 30)
        guard run.status == 0, !run.output.isEmpty else { return nil }
        return appStarts(psOutput: run.output, now: now)
    }

    static func appStarts(psOutput: String, now: Date) -> [Date] {
        psOutput.split(separator: "\n").compactMap { line -> Date? in
            let parts = line.split(separator: " ", maxSplits: 1, omittingEmptySubsequences: true)
            guard parts.count == 2, parts[1].contains(".app/Contents/MacOS/") else { return nil }
            return now.addingTimeInterval(-SimPlanner.elapsedSeconds(String(parts[0])))
        }
    }

    private static func fixed(_ o: Options, _ category: Category, _ items: [(String, Tier, String)]) -> [Finding] {
        items.compactMap { relative, tier, reason in
            let path = o.home.path + "/" + relative
            guard FileManager.default.fileExists(atPath: path) else { return nil }
            return Finding(category: category, path: path, ageDays: Files.ageDays(path, now: o.now), tier: tier,
                           reason: reason, action: tier == .info ? .none : .delete)
        }
    }

    static func agents(_ o: Options) -> [Finding] {
        openclaw(o) + fixed(o, .agents, [
            (".codex/sessions", .info, "Codex session transcripts"),
            (".codex/worktrees", .review, "Codex worktrees; check for unmerged work before removing"),
            (".codex/thread_history_1.sqlite", .info, "Codex thread history"),
            (".claude/projects", .info, "Claude Code session transcripts"),
            (".claude/spares", .review, "Claude Code spare checkouts"),
            ("Library/Application Support/Claude", .info, "Claude desktop app data, including session workspaces"),
            (".gemini", .info, "Gemini CLI data"),
            (".cursor", .info, "Cursor agent data"),
        ])
    }

    static func models(_ o: Options) -> [Finding] {
        fixed(o, .models, [
            (".lmstudio/models", .info, "LM Studio models; remove unused ones in LM Studio"),
            (".omlx/models", .info, "oMLX models"),
            (".omlx/cache", .review, "oMLX cache"),
            ("ComfyUI-Shared", .review, "ComfyUI model weights; a re-download is tens of GB"),
            (".ollama/models", .info, "Ollama models; remove with `ollama rm`"),
            (".cache/huggingface", .info, "Hugging Face model cache; prune with `hf cache delete`"),
        ])
    }

    static func containers(_ o: Options) -> [Finding] {
        fixed(o, .containers, [
            ("Library/Containers/com.docker.docker", .info, "Docker Desktop disk image; shrink with `docker system prune -a --volumes`"),
            (".orbstack", .info, "OrbStack data"),
            (".colima", .info, "Colima VM disks"),
            (".lima", .info, "Lima VM disks"),
            (".android/avd", .info, "Android emulator images"),
            ("Library/Android/sdk", .info, "Android SDK"),
        ])
    }
}

/// Which simulator runtimes the installed Xcode has moved past.
enum SimulatorRuntimes {
    /// `com.apple.platform.iphonesimulator` → `iphonesimulator`.
    static func platform(_ identifier: String?) -> String {
        (identifier ?? "").split(separator: ".").last.map(String.init) ?? ""
    }

    /// `27.0.1` → [27, 0, 1]; trailing zeros dropped so 27.0 and 27 compare equal.
    static func version(_ text: String) -> [Int] {
        var parts = text.split(separator: ".").compactMap { Int($0) }
        while parts.count > 1, parts.last == 0 { parts.removeLast() }
        return parts
    }

    /// A runtime may go without asking when it is older than the newest runtime of its platform,
    /// no installed Xcode SDK is its version, and no booted or leased simulator runs on it.
    static func superseded(version: [Int], newest: [Int], xcodeNeeds: Set<[Int]>, active: Bool) -> Bool {
        !active && version.lexicographicallyPrecedes(newest) && !xcodeNeeds.contains(version)
    }
}

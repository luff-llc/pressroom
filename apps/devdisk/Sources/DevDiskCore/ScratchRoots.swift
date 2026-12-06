import Foundation

/// Folders under a discovered root (`Options.scratchRoots`: where sessions claimed paths and
/// where Pressroom's lane builds came from). Worktrees and build output are judged by their own
/// rules; this one judges what else sits there: plain clones, bare repositories, and folders
/// that are not git at all.
extension Rules {
    /// Bare repositories that nothing uses are offered for review after this many idle days.
    static let bareRepoDays = 30

    static func scratchRoots(_ o: Options) -> [Finding] {
        guard !o.scratchRoots.isEmpty else { return [] }
        let pressroom = PressroomLeases.folder(home: o.home)
        let origins = Options.laneOrigins(pressroom: pressroom)
        let expired = expiredClaims(o, folder: pressroom)
        var children: [String] = []
        for root in o.scratchRoots where !isDirectory(root.path + "/.git") {
            for child in Files.children(root.path) where isDirectory(child) && !Files.isSymlink(child) {
                let name = (child as NSString).lastPathComponent
                if name == ".DS_Store" || neverOffered(name) != nil { continue }
                // A linked worktree: the worktree rule judges it.
                if FileManager.default.fileExists(atPath: child + "/.git"), !isDirectory(child + "/.git") { continue }
                children.append(child)
            }
        }
        return parallelMap(children) { child -> Finding? in
            if isDirectory(child + "/.git") { return plainRepo(child, o) }
            if isBareRepository(child) { return bareRepo(child, origins: origins, o) }
            return folder(child, expired: expired, o)
        }.compactMap { $0 }
    }

    // MARK: Plain clones

    /// Whether a plain clone can go: the worktree rules, plus everything a clone holds that a
    /// linked worktree leaves in its repository: branches, stashes and linked worktrees.
    static func repoState(_ path: String) -> WorktreeState {
        let worktrees = Shell.run("git", ["-C", path, "worktree", "list", "--porcelain"], timeout: 20)
        guard worktrees.status == 0 else { return .unsaved("a worktree check that failed") }
        let linked = worktrees.output.split(separator: "\n").filter { $0.hasPrefix("worktree ") }
            .dropFirst().filter { isDirectory(String($0.dropFirst(9))) }
        if !linked.isEmpty { return .unsaved("\(linked.count) linked worktree\(linked.count == 1 ? "" : "s")") }
        let remotes = Shell.run("git", ["-C", path, "remote"], timeout: 10)
        if remotes.status != 0 || remotes.output.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return .unsaved("no remote")
        }
        for (args, why) in [(["rev-list", "--count", "--branches", "--not", "--remotes"], "branches with unpushed commits"),
                            (["rev-list", "--count", "HEAD", "--not", "--remotes"], "commits that are not pushed")] {
            let count = Shell.run("git", ["-C", path] + args, timeout: 20)
            if count.status != 0 || count.output.trimmingCharacters(in: .whitespacesAndNewlines) != "0" { return .unsaved(why) }
        }
        let stashes = Shell.run("git", ["-C", path, "stash", "list"], timeout: 10)
        if stashes.status != 0 || !stashes.output.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return .unsaved("stashes")
        }
        return worktreeState(worktree: path, repo: path)
    }

    /// Days since a repository was last used: its folder, top-level entries, index, HEAD and reflog.
    static func repoAgeDays(_ path: String, gitDir: String, now: Date) -> Int? {
        let dates = [Files.modified(path)] + Files.children(path).prefix(200).map(Files.modified)
            + ["index", "HEAD", "FETCH_HEAD", "logs/HEAD"].map { Files.modified(gitDir + "/" + $0) }
        return dates.compactMap { $0 }.max().map { max(0, Int(now.timeIntervalSince($0) / 86400)) }
    }

    /// Never removed: devdisk deletes nothing git can see. Listed for review with what it holds,
    /// so whoever made it can remove it when it is done.
    static func plainRepo(_ path: String, _ o: Options) -> Finding {
        let age = repoAgeDays(path, gitDir: path + "/.git", now: o.now)
        var reason: String
        if (age ?? 0) < Pins.idleDays {
            reason = "plain clone with activity within \(Pins.idleDays) days"
        } else if case .unsaved(let why) = repoState(path) {
            reason = "plain clone has " + why
        } else {
            reason = "plain clone, clean, every commit pushed, idle \(age ?? 0) days; devdisk never deletes what git can see, so remove it by hand if it is done"
        }
        return Finding(category: .worktrees, path: path, ageDays: age, tier: .review, reason: reason, action: .none)
    }

    // MARK: Bare repositories

    static func isBareRepository(_ path: String) -> Bool {
        guard FileManager.default.fileExists(atPath: path + "/HEAD"), isDirectory(path + "/objects") else { return false }
        let bare = Shell.run("git", ["-C", path, "rev-parse", "--is-bare-repository"], timeout: 10)
        return bare.status == 0 && bare.output.trimmingCharacters(in: .whitespacesAndNewlines) == "true"
    }

    /// Never safe: a bare repository may be the only copy of what was pushed to it. Offered for
    /// review only when no worktree, pin or lane build uses it and it has been idle 30 days.
    static func bareRepo(_ path: String, origins: [String], _ o: Options) -> Finding {
        let age = repoAgeDays(path, gitDir: path, now: o.now)
        func kept(_ why: String) -> Finding {
            Finding(category: .worktrees, path: path, ageDays: age, tier: .info, reason: "bare repository kept: " + why, action: .none)
        }
        let listing = Shell.run("git", ["-C", path, "worktree", "list", "--porcelain"], timeout: 20)
        guard listing.status == 0 else { return kept("its worktree check failed") }
        let worktrees = listing.output.split(separator: "\n").filter { $0.hasPrefix("worktree ") }
            .dropFirst().map { String($0.dropFirst(9)) }
        if worktrees.contains(where: isDirectory) { return kept("worktrees use it") }
        let key = PressroomLeases.pathKey(path)
        if origins.contains(where: { origin in
            Files.contains(key, PressroomLeases.pathKey(origin))
                || linkedWorktreeRepository(origin).map { PressroomLeases.pathKey($0) == key } ?? false
        }) { return kept("a Pressroom lane build came from it") }
        if (age ?? 0) < bareRepoDays { return kept("used within \(bareRepoDays) days") }
        return Finding(category: .worktrees, path: path, ageDays: age, tier: .review,
                       reason: "bare repository nothing uses, idle \(age ?? 0) days; it may hold the only copy of what was pushed to it, and devdisk never deletes what git can see",
                       action: .none)
    }

    // MARK: Folders that are not git

    /// Scratch: review with its size and age, unless a claim of kind scratch or cache that named
    /// it, or a folder holding it, has expired and nothing changed in it since.
    /// Folder names that hold keys or credentials by convention.
    static let privateNames: Set<String> = ["keys", "secrets", "credentials", ".ssh", ".gnupg", "certs", "private"]

    static func folder(_ path: String, expired: [PressroomLeases.Lease], _ o: Options) -> Finding {
        let age = Files.ageDays(path, now: o.now, depth: 2)
        // Shut to everyone else, or named for keys: it may hold the only copy of a key.
        let mode = ((try? FileManager.default.attributesOfItem(atPath: path))?[.posixPermissions] as? Int) ?? 0
        if mode & 0o077 == 0 || privateNames.contains((path as NSString).lastPathComponent.lowercased()) {
            return Finding(category: .worktrees, path: path, ageDays: age, tier: .info,
                           reason: "kept: private folder (others have no access, or named for keys); never offered",
                           action: .none)
        }
        let key = PressroomLeases.pathKey(path)
        if let claim = expired.first(where: { Files.contains(PressroomLeases.pathKey($0.paths[0]), key) }),
           let modified = Files.newest(path, depth: 2), modified.timeIntervalSince1970 < Double(claim.expires) {
            return Finding(category: .worktrees, path: path, ageDays: age, tier: .safe,
                           reason: "scratch folder whose \(claim.kind) claim by \(Claims.baseHolder(claim.holder)) expired, unchanged since",
                           action: .delete)
        }
        return Finding(category: .worktrees, path: path, ageDays: age, tier: .review,
                       reason: "folder that is not git, beside claimed or built work; check it is scratch",
                       action: .delete)
    }

    /// devdisk claims of kind scratch or cache whose time ran out. Pressroom's loader drops
    /// expired leases, so the files are read as of the start of time and filtered here.
    static func expiredClaims(_ o: Options, folder: URL) -> [PressroomLeases.Lease] {
        PressroomLeases.load(from: folder, now: Date(timeIntervalSince1970: 0)).leases.filter { lease in
            guard let kind = Claims.claimKind(of: lease), kind == .scratch || kind == .cache else { return false }
            return Double(lease.expires) <= o.now.timeIntervalSince1970
        }
    }
}

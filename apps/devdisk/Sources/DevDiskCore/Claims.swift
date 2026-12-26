import Foundation

/// A session claims the scratch clones, build folders and worktrees it creates, and finishes
/// them when it is done. While a claim lives, no other session's cleanup may remove the path;
/// when the session ends, `finish` removes what it claimed. Claims are Pressroom leases.
public enum ClaimKind: String, Codable, CaseIterable, Sendable {
    /// Regenerable output: removed by `finish`.
    case build
    /// Temporary copies and working files: removed by `finish`.
    case scratch
    /// A git worktree: removed by `finish` only when clean and merged or pushed.
    case worktree
    /// A folder of reusable entries, such as a CI runner's worktrees or build caches. The folder
    /// stays; each direct child counts as used at the newer of its mtime and a `.devdisk-used`
    /// stamp inside it, and one unused for longer than the claim's keep-days is safe to remove.
    /// `finish` only drops the claim.
    case cache
}

public struct FinishResult: Codable, Sendable {
    public var path: String
    public var kind: ClaimKind
    /// `would-remove`, `removed`, `kept`, `gone`, `would-release`, `released` or `failed`.
    public var outcome: String
    public var detail: String
}

public enum Claims {
    static let prefix = "devdisk:"
    public static let defaultTTL: TimeInterval = 7 * 86400
    /// A cache claim is a rule for a folder, not a hold on work in progress, so it stands until
    /// released: ten years, the longest lease Pressroom gives.
    public static let cacheTTL: TimeInterval = 3650 * 86400

    /// The caller's owner id: `--owner`, else `$DEVDISK_OWNER`, else the agent session id.
    public static func defaultOwner(_ env: [String: String] = ProcessInfo.processInfo.environment) -> String? {
        if let owner = env["DEVDISK_OWNER"], !owner.isEmpty { return owner }
        if let id = env["CLAUDE_CODE_SESSION_ID"], !id.isEmpty { return "claude:" + id }
        if let id = env["CODEX_SESSION_ID"] ?? env["CODEX_THREAD_ID"], !id.isEmpty { return "codex:" + id }
        return nil
    }

    public static let defaultKeepDays = 3
    /// A cache claim carries its keep-days in its holder: `devdisk:OWNER[/SCOPE]#keep=N`.
    static let keepMarker = "#keep="
    /// A build or scratch claim carries the identity (device and inode) of what it claimed:
    /// `devdisk:OWNER[/SCOPE]#id=DEV:INO`. finish removes only that same folder.
    static let idMarker = "#id="

    /// The device and inode at `path`, not following a final link; nil for a link or nothing.
    static func identity(_ path: String) -> String? {
        var info = stat()
        guard lstat(path, &info) == 0, info.st_mode & S_IFMT != S_IFLNK else { return nil }
        return "\(info.st_dev):\(info.st_ino)"
    }

    /// The identity a claim recorded, or nil.
    static func recordedIdentity(_ holder: String) -> String? {
        guard let range = holder.range(of: idMarker) else { return nil }
        return String(holder[range.upperBound...].prefix { $0 != "#" })
    }

    static func live(_ store: ClaimStore) -> [PressroomLeases.Lease] {
        store.live().leases.filter { claimKind(of: $0) != nil }
    }

    /// Live claims whose folder is gone: removed by something other than `devdisk finish` (a
    /// session's own `git worktree remove`, say). They protect nothing; their owner drops them.
    static func gone(_ store: ClaimStore) -> [PressroomLeases.Lease] {
        live(store).filter { claim in
            var info = stat()
            return lstat(claim.paths[0], &info) != 0 && errno == ENOENT
        }
    }

    /// What `status` says about claims whose folder is gone: a count and the newest few, each
    /// with its owner, so whoever removed a claimed folder outside devdisk is found.
    static func goneLines(_ store: ClaimStore, shown: Int = 3) -> [String] {
        let gone = gone(store).sorted { $0.created > $1.created }
        guard !gone.isEmpty else { return [] }
        let owner = { (c: PressroomLeases.Lease) in String(c.holder.dropFirst(prefix.count).prefix { $0 != "#" }) }
        return ["\(gone.count) stale claim(s): the folder is gone but still claimed, so the claim protects nothing "
                + "(`devdisk claims` marks them; `devdisk finish` ends its owner's). Newest:"]
            + gone.prefix(shown).map { "  \($0.paths[0])  claimed by \(owner($0))" }
    }

    static func claimKind(of lease: PressroomLeases.Lease) -> ClaimKind? {
        guard lease.holder.hasPrefix(prefix), lease.paths.count == 1, lease.pid == nil,
              lease.mode == "in-use" else { return nil }
        return ClaimKind(rawValue: lease.kind)
    }

    /// The keep-days of a cache claim, or nil for any other lease.
    static func keepDays(of lease: PressroomLeases.Lease) -> Int? {
        guard claimKind(of: lease) == .cache else { return nil }
        guard let range = lease.holder.range(of: keepMarker) else { return defaultKeepDays }
        return Int(lease.holder[range.upperBound...]).map { max(0, $0) }
    }

    static func holder(_ owner: String, scope: String?) -> String {
        prefix + owner + (scope.map { "/" + $0 } ?? "")
    }

    /// The holder without a cache claim's keep-days.
    static func baseHolder(_ holder: String) -> String {
        holder.firstIndex(of: "#").map { String(holder[..<$0]) } ?? holder
    }

    /// How long after it is made a folder may still be claimed as build or scratch.
    public static let freshClaimWindow: TimeInterval = 86400

    /// Why `path` is not fresh enough to claim as build or scratch, or nil when it is. `finish`
    /// removes those whatever they hold, so only something made in the last day can be one:
    /// an existing checkout or folder cannot be relabelled as this session's scratch.
    static func notFresh(_ path: String, now: Date = Date()) -> String? {
        if Files.isSymlink(path) { return "\(path) is a symbolic link" }
        guard let born = (try? FileManager.default.attributesOfItem(atPath: path))?[.creationDate] as? Date else {
            return "cannot tell when \(path) was made"
        }
        let age = now.timeIntervalSince(born)
        return age > freshClaimWindow ? "\(path) was made \(formatDuration(age)) ago" : nil
    }

    /// The folder a path names, links resolved. A worktree claim records it, so the claim can be
    /// finished through any link to it, or none, and git removes the worktree where it really is.
    static func real(_ path: String) -> String {
        guard let resolved = realpath(path, nil) else { return path }
        defer { free(resolved) }
        return String(cString: resolved)
    }

    /// Replace a lease only once the new lease is safely in place.
    static func claim(_ paths: [String], kind: ClaimKind, holder: String, ttl: TimeInterval,
                      store: ClaimStore) throws -> [ClaimStore.Receipt] {
        try store.withLock {
            let current = store.live()
            if let file = current.unreadable.first { throw ClaimError("cannot read pressroom lease file \(file)") }
            // Every path is checked before any is claimed, so a refusal leaves nothing half done.
            var holders: [String: String] = [:]
            if kind == .build || kind == .scratch {
                for path in paths {
                    let key = PressroomLeases.pathKey(path)
                    guard let id = identity(path) else {
                        throw ClaimError("\(path) is a symbolic link or cannot be read: claim the folder it points to.")
                    }
                    holders[key] = baseHolder(holder) + idMarker + id
                    // A renewal of a build or scratch claim the same owner holds on the same
                    // folder; an old worktree or cache claim cannot be turned into one.
                    let renewing = current.leases.contains { lease in
                        let held = claimKind(of: lease)
                        return (held == .build || held == .scratch) && baseHolder(lease.holder) == baseHolder(holder)
                            && PressroomLeases.pathKey(lease.paths[0]) == key && recordedIdentity(lease.holder) == id
                    }
                    if let why = Rules.gitSees(path) {
                        throw ClaimError("\(why): finish removes a build or scratch folder whatever it holds, so "
                            + "nothing git can see is one. Claim a linked worktree with --kind worktree.")
                    }
                    if (try? String(contentsOfFile: path + "/.git", encoding: .utf8))?.hasPrefix("gitdir:") == true {
                        throw ClaimError("\(path) is a linked git worktree: claim it with --kind worktree, "
                            + "which finish removes only when clean and merged or pushed.")
                    }
                    if !renewing, let held = current.leases.first(where: { claimKind(of: $0) != nil && PressroomLeases.pathKey($0.paths[0]) == key }),
                       notFresh(path) != nil {
                        throw ClaimError("\(path) is already claimed as \(held.kind) by \(baseHolder(held.holder).dropFirst(prefix.count)): "
                            + "that owner gives it back with `devdisk finish`.")
                    }
                    if !renewing, let why = notFresh(path) {
                        throw ClaimError("\(why). Only what this session made in the last day can be claimed as \(kind.rawValue), "
                            + "because finish removes it whatever it holds. Claim a git worktree with --kind worktree "
                            + "(removed only when clean and merged or pushed).")
                    }
                }
            }
            var seen: Set<String> = []
            var receipts: [ClaimStore.Receipt] = []
            for path in paths {
                let key = PressroomLeases.pathKey(path)
                guard seen.insert(key).inserted else { continue }
                let receipt = try store.add(kind == .worktree ? real(path) : path, kind: kind,
                                            holder: holders[key] ?? holder, ttl: ttl)
                for old in current.leases where baseHolder(old.holder) == baseHolder(holder) && claimKind(of: old) != nil &&
                    PressroomLeases.pathKey(old.paths[0]) == key {
                    try store.release(old.id)
                }
                receipts.append(receipt)
            }
            return receipts
        }
    }

    /// Which of an owner's leases to finish or release.
    enum Selection {
        case all
        case scope(String?)
        case paths([String])

        func takes(_ claim: PressroomLeases.Lease, owner: String) -> Bool {
            let unscoped = Claims.holder(owner, scope: nil)
            let holder = Claims.baseHolder(claim.holder)
            let owned = holder == unscoped || holder.hasPrefix(unscoped + "/")
            switch self {
            case .all: return owned
            case .scope(let scope): return holder == Claims.holder(owner, scope: scope)
            case .paths(let paths):
                return owned && paths.contains { PressroomLeases.pathKey($0) == PressroomLeases.pathKey(claim.paths[0]) }
            }
        }
    }

    static func finish(owner: String, apply: Bool, options o: Options, store: ClaimStore,
                       selection: Selection, afterRemoval: (([String]) -> Void)? = nil) throws -> [FinishResult] {
        // What runs and what is pinned are read before the claim lock: on a loaded machine the
        // process list takes seconds, and every claim on the machine would wait behind it.
        let activity = o.activity ?? Activity.current(home: o.home)
        let index = Protection.InUseIndex(activity)
        let pins = o.pins ?? Pins.load(o)
        // The owner's worktrees are judged before the lock too: git can take seconds on each.
        var worktreeStates: [String: Rules.WorktreeState] = [:]
        if apply {
            let worktrees = live(store).filter { selection.takes($0, owner: owner) && claimKind(of: $0) == .worktree }
                .map { real($0.paths[0]) }
            for (path, state) in zip(worktrees, parallelMap(worktrees) { path -> Rules.WorktreeState? in
                Rules.linkedWorktreeRepository(path).map { Rules.worktreeState(worktree: path, repo: $0) }
            }) {
                if let state { worktreeStates[path] = state }
            }
        }
        func finishClaims() -> [FinishResult] {
            // One claim per folder: the owner's others on it end with it (a claim taken twice).
            var folders: Set<String> = []
            let mine = live(store).filter { selection.takes($0, owner: owner) }
                .filter { folders.insert(PressroomLeases.pathKey($0.paths[0])).inserted }
            if let unreadable = activity.unreadable {
                return mine.compactMap { claim in
                    claimKind(of: claim).map { FinishResult(path: claim.paths[0], kind: $0, outcome: "kept",
                                                            detail: "\(unreadable), so nothing can be known to be unused") }
                }
            }
            // Innermost first, with current leases checked separately for each path.
            // Named paths that are claims themselves, read before any of them is removed.
            var claimNames: Set<String> = []
            if case .paths(let named) = selection {
                claimNames = Set(named.filter { n in mine.contains { PressroomLeases.pathKey($0.paths[0]) == PressroomLeases.pathKey(n) } })
            }
            let whole = mine.sorted { $0.paths[0].count > $1.paths[0].count }.compactMap { claim -> FinishResult? in
                guard let kind = claimKind(of: claim) else { return nil }
                // A worktree claimed through a link before claims recorded the real folder is judged,
                // and removed, where it really is; the link that named it goes once it points nowhere.
                let given = claim.paths[0]
                let path = kind == .worktree ? real(given) : given
                func result(_ outcome: String, _ detail: String) -> FinishResult {
                    FinishResult(path: path, kind: kind, outcome: outcome, detail: detail)
                }
                if kind == .cache {
                    // The folder outlives the session that claimed it, and its entries are only
                    // cleaned while the claim stands: a session ending does not end it.
                    guard case .paths = selection else { return result("kept", "a cache claim stands until released") }
                    guard apply else { return result("would-release", "cache folder stays; only the claim ends") }
                    do { try store.release(claim.id); return result("released", "cache folder stays; the claim ended") }
                    catch { return result("failed", error.localizedDescription) }
                }
                guard FileManager.default.fileExists(atPath: path) else {
                    // Removed some other way: the claim protects nothing, so it ends here.
                    guard apply else { return result("gone", "already removed; the claim would end") }
                    let ids = store.live().leases.filter { lease in
                        claimKind(of: lease) != nil && baseHolder(lease.holder) == baseHolder(claim.holder)
                            && PressroomLeases.pathKey(lease.paths[0]) == PressroomLeases.pathKey(path)
                    }.map(\.id)
                    do { for id in Set(ids + [claim.id]) { try store.release(id) }; return result("gone", "already removed; the claim ended") }
                    catch { return result("failed", error.localizedDescription) }
                }
                // An app builds against it: the claim ends, the folder stays.
                if let by = pins.pinnedBy(path) {
                    guard apply else { return result("kept", "pinned by \(by); the claim would end") }
                    do { try store.release(claim.id); return result("kept", "pinned by \(by); the claim ended") }
                    catch { return result("failed", error.localizedDescription) }
                }
                let finding = Finding(category: .tmp, path: path, tier: .safe, reason: "", action: .delete)
                if let why = Cleaner.refusal(finding, o) { return result("kept", why) }
                // The exclusion list keeps devdisk from choosing folders on its own. A worktree its owner
                // claimed and now finishes leaves wherever it is, through git's own checks below, and
                // build output it claimed leaves unless a line names it.
                if kind != .worktree, let pattern = Protection.exclusionNaming(path, o) {
                    return result("kept", "protected by the exclusion list (\(pattern))")
                }
                let current = store.live()
                // The owner's other claims on this same folder (a claim taken twice) do not keep it.
                let same = Set(current.leases.filter { lease in
                    claimKind(of: lease) != nil && baseHolder(lease.holder) == baseHolder(claim.holder)
                        && PressroomLeases.pathKey(lease.paths[0]) == PressroomLeases.pathKey(path)
                }.map(\.id)).union([claim.id])
                if let why = Claims.blocker(path, except: same, current, index) { return result("kept", why) }
                guard current.leases.contains(where: { $0.id == claim.id }) else {
                    return result("kept", "the claim ended")
                }
                if index.working.contains(path) { return result("kept", "a running process is working inside it") }
                // What clean keeps for use, finish keeps too: a process naming it or working in its
                // project, a build tool reading it, a LaunchAgent running from it or its project.
                // Build output of a project (its parent holds a .git) is kept while a process works in
                // that project; anything else only for use of the path itself.
                let parent = (path as NSString).deletingLastPathComponent
                let category: Category = FileManager.default.fileExists(atPath: parent + "/.git") ? .artifacts : .tmp
                let asFinding = Finding(category: category, path: path, tier: .safe, reason: "", action: .delete)
                if let why = Protection.inUse(asFinding, index) ?? Protection.scheduledUse(asFinding, index, o) {
                    return result("kept", why)
                }
                // A build or scratch claim removes only the folder it claimed, and nothing git can see.
                if kind != .worktree {
                    guard let recorded = recordedIdentity(claim.holder) else {
                        return result("kept", "claimed before devdisk recorded what it claimed; claim it again")
                    }
                    guard identity(path) == recorded else {
                        return result("kept", "not the folder that was claimed (it was moved or replaced)")
                    }
                    if let why = Rules.gitSees(path) { return result("kept", why) }
                }

                let repo: String?
                if kind == .worktree {
                    guard let linked = Rules.linkedWorktreeRepository(path) else { return result("kept", "not a linked git worktree") }
                    // Judged before the lock; with --apply, removeWorktree looks again under it just
                    // before git removes it.
                    if case .unsaved(let unsaved) = worktreeStates[path] ?? Rules.worktreeState(worktree: path, repo: linked) {
                        return result("kept", "worktree has " + unsaved)
                    }
                    repo = linked
                } else {
                    repo = nil
                }
                let detail = repo.map { "clean worktree of " + $0 } ?? "claimed \(kind.rawValue) folder"
                guard apply else { return result("would-remove", detail) }

                guard Double(claim.expires) > Date().timeIntervalSince1970 else {
                    return result("kept", "the claim expired")
                }
                do { try store.release(claim.id) }
                catch { return result("failed", error.localizedDescription) }

                func restore(_ outcome: String, _ detail: String) -> FinishResult {
                    let remaining = Double(claim.expires) - Date().timeIntervalSince1970
                    guard remaining > 0 else { return result(outcome, detail) }
                    do {
                        _ = try store.add(path, kind: kind, holder: claim.holder, ttl: remaining)
                        return result(outcome, detail)
                    } catch {
                        return result("failed", "\(detail). Could not restore the claim: \(error.localizedDescription)")
                    }
                }

                if let why = Claims.blocker(path, except: same, store.live(), index) { return restore("kept", why) }
                // Removed below: the owner's other claims on it end with it.
                func endSame() { for id in same where id != claim.id { try? store.release(id) } }
                if kind != .worktree, identity(path) != recordedIdentity(claim.holder) {
                    return restore("kept", "not the folder that was claimed (it was moved or replaced)")
                }
                if let repo {
                    let removed = Rules.removeWorktree(path, repo: repo)
                    if removed.ok {
                        endSame()
                        // The link it was claimed or finished through, if one, now points nowhere.
                        var named = [given]
                        if case .paths(let paths) = selection { named += paths }
                        named.forEach(dropDanglingLink)
                    }
                    return removed.ok ? result("removed", "git worktree remove; " + removed.detail)
                        : restore(removed.detail.hasPrefix("kept") ? "kept" : "failed", removed.detail)
                }
                do {
                    try FileManager.default.removeItem(atPath: path)
                    endSame()
                    return result("removed", detail)
                } catch {
                    return restore("failed", error.localizedDescription)
                }
            }
            guard case .paths(let named) = selection else { return whole }
            return whole + insideClaims(named.filter { !claimNames.contains($0) }, index: index, pins: pins)
        }

        /// Paths named inside a claim the owner holds, not claims of their own: each is removed by the
        /// rules its claim would be, and the claim stays. Nothing another owner leases or pins goes, a
        /// worktree goes only through git, and nothing inside a claimed worktree goes at all.
        func insideClaims(_ named: [String], index: Protection.InUseIndex, pins: Pins) -> [FinishResult] {
            let owned = live(store).filter { Selection.all.takes($0, owner: owner) && claimKind(of: $0) != nil }
            let ownIDs = Set(owned.map(\.id))
            return named.compactMap { given -> FinishResult? in
                let key = PressroomLeases.pathKey(given)
                if owned.contains(where: { PressroomLeases.pathKey($0.paths[0]) == key }) { return nil }
                guard let parent = owned.filter({ Files.contains(PressroomLeases.pathKey($0.paths[0]), key) })
                    .max(by: { $0.paths[0].count < $1.paths[0].count }), let kind = claimKind(of: parent) else {
                    return FinishResult(path: given, kind: .scratch, outcome: "kept", detail: "not inside a claim this owner holds")
                }
                func result(_ outcome: String, _ detail: String) -> FinishResult {
                    FinishResult(path: given, kind: kind, outcome: outcome, detail: detail)
                }
                // Links resolved, it must still be inside its claim: a link never carries a removal out of it.
                let path = real(given)
                guard Files.contains(real(parent.paths[0]), path), path != real(parent.paths[0]) else {
                    return result("kept", "it resolves to \(path), outside the claim on \(parent.paths[0])")
                }
                guard FileManager.default.fileExists(atPath: path) else { return result("gone", "already removed; the claim on \(parent.paths[0]) stays") }
                if kind == .worktree {
                    return result("kept", "inside the claimed worktree \(parent.paths[0]): only the whole worktree leaves, through git")
                }
                if let by = pins.pinnedBy(path) { return result("kept", "pinned by \(by)") }
                let finding = Finding(category: .tmp, path: path, tier: .safe, reason: "", action: .delete)
                if let why = Cleaner.refusal(finding, o) { return result("kept", why) }
                if let pattern = kind == .cache ? Protection.exclusion(for: path, o) : Protection.exclusionNaming(path, o) {
                    return result("kept", "protected by the exclusion list (\(pattern))")
                }
                if let why = Claims.blocker(path, except: ownIDs, store.live(), index) { return result("kept", why) }
                if let why = Protection.inUse(finding, index) ?? Protection.scheduledUse(finding, index, o) { return result("kept", why) }
                if kind != .cache {
                    guard let recorded = recordedIdentity(parent.holder), identity(parent.paths[0]) == recorded else {
                        return result("kept", "\(parent.paths[0]) is not the folder that was claimed (it was moved or replaced)")
                    }
                }
                if let repo = Rules.linkedWorktreeRepository(path) {
                    if case .unsaved(let unsaved) = Rules.worktreeState(worktree: path, repo: repo) {
                        return result("kept", "worktree has " + unsaved)
                    }
                    guard apply else { return result("would-remove", "clean worktree of \(repo); the claim on \(parent.paths[0]) stays") }
                    let removed = Rules.removeWorktree(path, repo: repo)
                    return removed.ok ? result("removed", "git worktree remove; \(removed.detail); the claim on \(parent.paths[0]) stays")
                        : result(removed.detail.hasPrefix("kept") ? "kept" : "failed", removed.detail)
                }
                if let why = Rules.gitSees(path) { return result("kept", why) }
                guard apply else { return result("would-remove", "inside the \(kind.rawValue) claim on \(parent.paths[0]), which stays") }
                do {
                    try FileManager.default.removeItem(atPath: path)
                    return result("removed", "inside the \(kind.rawValue) claim on \(parent.paths[0]), which stays")
                } catch {
                    return result("failed", error.localizedDescription)
                }
            }
        }
        /// Only the link itself, and only once what it pointed to is gone: never a folder, never a target.
        func dropDanglingLink(_ link: String) {
            guard let type = try? FileManager.default.attributesOfItem(atPath: link)[.type] as? FileAttributeType,
                  type == .typeSymbolicLink, !FileManager.default.fileExists(atPath: link) else { return }
            unlink(link)
        }
        let results = apply ? try store.withLock(finishClaims) : finishClaims()
        let removed = results.filter { $0.outcome == "removed" }.map(\.path)
        if !removed.isEmpty { afterRemoval?(removed) }
        return results
    }

    static func unclaim(owner: String, selection: Selection, store: ClaimStore) throws -> Int {
        try store.withLock {
            let mine = live(store).filter { selection.takes($0, owner: owner) }
            for lease in mine { try store.release(lease.id) }
            return mine.count
        }
    }

    /// What keeps an owner's claimed folder when the owner finishes it, or nil. Another owner's
    /// claim on a folder around it never does: that owner removes the whole tree when it
    /// finishes. Another owner's claim inside it does only while that claim is live: unexpired
    /// (the lease files hold only those) and in use, meaning a running process works in it or
    /// names it, or something in it changed within the last hour. Any other lease keeps it.
    static func blocker(_ path: String, except own: Set<String>, _ leases: PressroomLeases,
                        _ index: Protection.InUseIndex, now: Date = Date()) -> String? {
        if let file = leases.unreadable.first { return "pressroom lease file \(file) cannot be read, and it might cover this" }
        let target = PressroomLeases.pathKey(path)
        for lease in leases.leases where !own.contains(lease.id) {
            let claim = claimKind(of: lease) != nil
            for raw in lease.paths {
                let leased = PressroomLeases.pathKey(raw)
                let around = Files.contains(leased, target) && leased != target
                let inside = Files.contains(target, leased) && leased != target
                if claim && around { continue }
                if claim && inside && !inUse(raw, index, now: now) { continue }
                if around || inside || leased == target {
                    return inside && claim
                        ? "\(lease.holder) still uses a claim inside it (\(lease.kind), \(raw))"
                        : "leased by \(lease.holder) through pressroom (\(lease.kind))"
                }
            }
        }
        return nil
    }

    /// Whether a running process works in or names a folder, or something in it changed within the hour.
    static func inUse(_ path: String, _ index: Protection.InUseIndex, now: Date) -> Bool {
        // The index holds paths as processes give them; claims compare without case.
        let key = PressroomLeases.pathKey(path)
        let named = { (set: Set<String>) in set.contains(path) || set.contains { PressroomLeases.pathKey($0) == key } }
        if named(index.working) || named(index.named) { return true }
        let recent = { (p: String) in (Files.modified(p).map { now.timeIntervalSince($0) < 3600 }) ?? false }
        return recent(path) || Files.children(path).prefix(500).contains(where: recent)
    }


}

struct ClaimError: LocalizedError {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

struct ClaimStore {
    struct Receipt: Codable {
        let id: String
        let expires: UInt64
    }

    let folder: URL
    let tool: String?

    func live() -> PressroomLeases { PressroomLeases.load(from: folder) }

    func withLock<T>(_ body: () throws -> T) throws -> T {
        guard tool != nil else { throw ClaimError(Rules.pressroomProblem() ?? "devdisk needs pressroom for claims") }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        // Protect concurrent claim renewals and finishes against each other. Pressroom still
        // owns the leases and checks its own mutations under its admission lock.
        let descriptor = open(folder.appendingPathComponent("devdisk-claims.lock").path, O_CREAT | O_RDWR | O_CLOEXEC, 0o600)
        guard descriptor >= 0 else { throw ClaimError("cannot open the claim lock") }
        defer { close(descriptor) }
        if flock(descriptor, LOCK_EX | LOCK_NB) != 0 {
            // Another devdisk holds it; say so when it is slow, so a long wait is never a mystery.
            let started = Date()
            guard flock(descriptor, LOCK_EX) == 0 else { throw ClaimError("cannot take the claim lock") }
            trace("waited for the claim lock", since: started)
            if Date().timeIntervalSince(started) > 5 {
                FileHandle.standardError.write(Data("devdisk: waited \(Int(Date().timeIntervalSince(started)))s for another devdisk's claim lock\n".utf8))
            }
        }
        return try body()
    }

    func add(_ path: String, kind: ClaimKind, holder: String, ttl: TimeInterval) throws -> Receipt {
        let output = try run(["lease", "add", "--json", "--kind", kind.rawValue, "--mode", "in-use",
                              "--ttl-hours", String(ttl / 3600), "--holder", holder, "--", path])
        guard let receipt = try? JSONDecoder().decode(Receipt.self, from: Data(output.utf8)) else {
            throw ClaimError("pressroom lease add did not return an id and expiry")
        }
        return receipt
    }

    func release(_ id: String) throws {
        _ = try run(["lease", "release", id])
    }

    private func run(_ args: [String]) throws -> String {
        guard let tool else { throw ClaimError(Rules.pressroomProblem() ?? "devdisk needs pressroom for claims") }
        var environment = ProcessInfo.processInfo.environment
        environment["PRESSROOM_HOME"] = folder.path
        var result = Shell.run(tool, args, timeout: 30, environment: environment, includeStderr: true)
        if result.status == -1 {
            // A daemon under heavy load can take longer than 30 s to answer; ask once more.
            result = Shell.run(tool, args, timeout: 60, environment: environment, includeStderr: true)
        }
        guard result.status == 0 else { throw ClaimError(Self.failure(args, result)) }
        return result.output
    }

    /// What went wrong, said plainly: a timeout, a signal or an exit code, with what pressroom said.
    static func failure(_ args: [String], _ result: ShellResult) -> String {
        let command = "pressroom " + args.prefix(2).joined(separator: " ")
        let said = result.output.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }
            .first { !$0.isEmpty }.map { ": " + $0 } ?? ""
        switch result.status {
        case -1: return "\(command) gave no answer in 30 s, nor in 60 s when asked again (is the daemon overloaded?)\(said)"
        case 127: return "\(command) could not be started\(said)"
        case 129...: return "\(command) was killed by signal \(result.status - 128)\(said)"
        default: return "\(command) exited \(result.status)\(said.isEmpty ? " and said nothing" : said)"
        }
    }
}

/// The disk claim commands use the Pressroom lease files, including when its daemon is away.
enum ClaimCommand {
    static let usage = """
    devdisk claim <path>... [--kind build|scratch|worktree|cache] [--keep-days 3] [--owner ID] [--scope NAME] [--ttl 7d]
        Take a Pressroom lease on each path this session created. The owner defaults to
        $DEVDISK_OWNER or the agent session id.
        A cache claim keeps the folder and judges its direct children: each counts as used at the
        newer of its mtime and a `.devdisk-used` stamp inside it (`touch DIR/.devdisk-used` when
        reusing one). A child unused for more than --keep-days, not leased by a job, and, if it is
        a git worktree, clean and pushed, is safe for `devdisk clean`. It stands until released
        (other claims last 7 days), and a session's `finish` leaves it.
        A subagent shares its session's id: it claims with --scope (or $DEVDISK_SCOPE), and
        finishes only that scope.
    devdisk claims [--owner ID] [--json]       list live claims
    devdisk unclaim [<path>...] [--owner ID]   drop claims, removing nothing
    devdisk release <path>... [--owner ID]
        Give up claims on these paths now, mid-session. Removes nothing, ever: the files stay.
    devdisk finish [<path>...] [--owner ID | --hook] [--scope NAME | --all] [--apply] [--json]
        Remove what the owner claimed (only the named paths, when given): build and scratch folders, and worktrees that are clean and
        merged or pushed. A dry run unless --apply. A named path inside one of the owner's build,
        scratch or cache claims goes by the same rules and the claim stays; inside a claimed
        worktree nothing goes but the whole worktree. With no scope, finishes the owner's
        unscoped claims. --all includes every scope. --hook reads the owner from a Claude Code
        SessionEnd hook on standard input and includes every scope.
        A build or scratch claim holding any git repository is kept. The daemon prunes builds made from what it removes when it
        needs room.
        Another owner's claim around a path never stops its owner finishing it. Another owner's
        claim inside it holds it only while in use (a process in it, or a change within the
        hour); otherwise the whole tree goes.
    """

    static func run(_ command: String, _ arguments: [String], store given: ClaimStore? = nil) -> Int32 {
        var args = arguments
        var paths: [String] = []
        var owner = Claims.defaultOwner()
        var kind = ClaimKind.build, givenTTL: TimeInterval?, apply = false, json = false, hook = false
        var keepDays: Int?
        var scope = ProcessInfo.processInfo.environment["DEVDISK_SCOPE"].flatMap { $0.isEmpty ? nil : $0 }
        var all = false
        let home = FileManager.default.homeDirectoryForCurrentUser
        let store = given ?? ClaimStore(folder: PressroomLeases.folder(home: home), tool: Rules.pressroomTool())
        func fail(_ message: String) -> Int32 {
            FileHandle.standardError.write(Data("devdisk: \(message)\n".utf8))
            return 2
        }
        while !args.isEmpty {
            let arg = args.removeFirst()
            func value() -> String? { args.isEmpty ? nil : args.removeFirst() }
            switch arg {
            case "--owner": owner = value()
            case "--kind":
                guard let raw = value(), let parsed = ClaimKind(rawValue: raw) else { return fail("--kind is build, scratch, worktree or cache") }
                kind = parsed
            case "--keep-days":
                guard let parsed = value().flatMap({ Int($0) }), parsed >= 0 else { return fail("--keep-days needs a whole number of days, 0 or more") }
                keepDays = parsed
            case "--ttl":
                guard let parsed = value().flatMap(parseDuration), parsed.isFinite, parsed > 0 else { return fail("--ttl needs a duration such as 7d") }
                givenTTL = parsed
            case "--scope":
                guard let raw = value(), !raw.isEmpty else { return fail("--scope needs a name") }
                scope = raw
            case "--all": all = true
            case "--apply": apply = true
            case "--json": json = true
            case "--hook": hook = true
            case "help", "--help": print(usage); return 0
            default:
                if arg.hasPrefix("--") { return fail("unknown option \(arg)") }
                let expanded = expandTilde(arg, home: home)
                paths.append(expanded.hasPrefix("/") ? expanded : FileManager.default.currentDirectoryPath + "/" + expanded)
            }
        }
        if hook {
            let input = FileHandle.standardInput.readDataToEndOfFile()
            guard let object = try? JSONSerialization.jsonObject(with: input) as? [String: Any],
                  let id = object["session_id"] as? String, !id.isEmpty else { return fail("--hook expects a hook's JSON with session_id on standard input") }
            owner = "claude:" + id
        }
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        encoder.dateEncodingStrategy = .iso8601

        if let owner, owner.isEmpty || owner.contains("/") || owner.contains("#") { return fail("owner must be nonempty and cannot contain / or #") }
        do {
            switch command {
            case "claim":
                guard store.tool != nil else { return fail(Rules.pressroomProblem() ?? "devdisk needs pressroom for claims") }
                guard let owner else { return fail("no owner: pass --owner or set DEVDISK_OWNER") }
                guard !paths.isEmpty else { return fail("claim needs at least one path") }
                for path in paths where !FileManager.default.fileExists(atPath: path) { return fail("\(path) does not exist") }
                if keepDays != nil && kind != .cache { return fail("--keep-days goes with --kind cache") }
                if let scope, scope.contains("#") { return fail("--scope cannot contain #") }
                var holder = Claims.holder(owner, scope: scope)
                if kind == .cache { holder += Claims.keepMarker + String(keepDays ?? Claims.defaultKeepDays) }
                // A git worktree named as a build folder is claimed as what it is: a worktree, which
                // finish removes only when clean and merged or pushed.
                let worktrees = kind == .build ? paths.filter { Rules.linkedWorktreeRepository($0) != nil } : []
                let others = paths.filter { !worktrees.contains($0) }
                let ttl = givenTTL ?? (kind == .cache ? Claims.cacheTTL : Claims.defaultTTL)
                var added: [(ClaimKind, ClaimStore.Receipt)] = []
                if !worktrees.isEmpty {
                    added += try Claims.claim(worktrees, kind: .worktree, holder: holder, ttl: ttl, store: store).map { (.worktree, $0) }
                }
                if !others.isEmpty {
                    added += try Claims.claim(others, kind: kind, holder: holder, ttl: ttl, store: store).map { (kind, $0) }
                }
                if json { print(String(decoding: try encoder.encode(added.map(\.1)), as: UTF8.self)) }
                else {
                    for path in worktrees {
                        print("note: \(path) is a git worktree, so it is claimed as a worktree (finish removes it only when clean and merged or pushed)")
                    }
                    let formatter = ISO8601DateFormatter()
                    for (claimed, lease) in added {
                        let end = formatter.string(from: Date(timeIntervalSince1970: Double(lease.expires)))
                        print("claimed \(claimed.rawValue) lease \(lease.id) for \(holder) until \(end)")
                    }
                }
            case "claims":
                let shown = Claims.live(store).filter { claim in
                    guard arguments.contains("--owner"), let owner else { return true }
                    return Claims.Selection.all.takes(claim, owner: owner)
                }
                if json { print(String(decoding: try encoder.encode(shown), as: UTF8.self)) }
                else if shown.isEmpty { print("no live claims") }
                else {
                    let gone = Set(Claims.gone(store).map(\.id))
                    for claim in shown {
                        let remaining = Double(claim.expires) - Date().timeIntervalSince1970
                        print("\(claim.kind)\t\(claim.holder)\t\(formatDuration(remaining)) left\t\(claim.paths[0])"
                              + (gone.contains(claim.id) ? "\t(gone)" : ""))
                    }
                }
            case "unclaim", "release":
                // Giving up a claim never removes anything; removal is finish's alone.
                guard let owner else { return fail("no owner: pass --owner or set DEVDISK_OWNER") }
                if command == "release" {
                    guard !paths.isEmpty else { return fail("release needs the claimed paths to give up") }
                    if apply { return fail("release never removes files; to remove a claimed path now: devdisk finish <path> --apply") }
                }
                let selection: Claims.Selection = paths.isEmpty ? .all : .paths(paths)
                let count = try Claims.unclaim(owner: owner, selection: selection, store: store)
                print("dropped \(count) claim(s); files left in place")
            case "finish":
                guard let owner else { return fail("no owner: pass --owner, --hook, or set DEVDISK_OWNER") }
                let selection: Claims.Selection = !paths.isEmpty ? .paths(paths) : (hook || all ? .all : .scope(scope))
                var options = Options()
                options.excludes = Protection.loadExcludes(home: options.home)
                let results = try Claims.finish(owner: owner, apply: apply, options: options, store: store,
                                                selection: selection)
                if json { print(String(decoding: try encoder.encode(results), as: UTF8.self)) }
                else if results.isEmpty {
                    if !hook { print(paths.isEmpty ? "nothing claimed by \(owner)" : "none of those is claimed by \(owner)") }
                } else {
                    for r in results { print("\(r.outcome)\t\(r.kind.rawValue)\t\(r.path)\t\(r.detail)") }
                }
                if results.contains(where: { $0.outcome == "failed" }) { return 1 }
            default:
                print(usage)
            }
        } catch {
            return fail(error.localizedDescription)
        }
        return 0
    }
}

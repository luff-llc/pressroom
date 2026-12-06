import Foundation

/// Folders under a cache claim (`devdisk claim DIR --kind cache --keep-days N`): the folder stays,
/// and each direct child is judged by when it was last used.
extension Rules {
    /// The stamp a reuser touches inside a child to mark it used.
    static let usedStamp = ".devdisk-used"

    static func cacheClaims(_ o: Options) -> [Finding] {
        let leases = o.pressroom ?? PressroomLeases.load(from: PressroomLeases.folder(home: o.home), now: o.now)
        var findings: [Finding] = []
        for lease in leases.leases {
            guard let keep = Claims.keepDays(of: lease) else { continue }
            let folder = lease.paths[0]
            for child in Files.children(folder) where !Files.isSymlink(child) {
                let name = (child as NSString).lastPathComponent
                if name == usedStamp || name == ".DS_Store" { continue }
                findings.append(cacheEntry(child, keepDays: keep, holder: lease.holder, o))
            }
        }
        return findings
    }

    /// When a cache entry was last used: the newer of its own mtime and its stamp's.
    static func lastUsed(_ path: String) -> Date? {
        [Files.modified(path), Files.modified(path + "/" + usedStamp)].compactMap { $0 }.max()
    }

    static func cacheEntry(_ path: String, keepDays: Int, holder: String, _ o: Options) -> Finding {
        let used = lastUsed(path) ?? o.now
        let idle = o.now.timeIntervalSince(used)
        let age = max(0, Int(idle / 86400))
        let owner = Claims.baseHolder(holder)
        guard idle > Double(keepDays) * 86400 else {
            return Finding(category: .caches, path: path, ageDays: age, tier: .info,
                           reason: "cache entry used \(formatDuration(idle)) ago; \(owner) keeps entries for \(keepDays) days",
                           action: .none)
        }
        if let repo = linkedWorktreeRepository(path) {
            let state = worktreeState(worktree: path, repo: repo)
            if case .unsaved(let unsaved) = state {
                return Finding(category: .caches, path: path, ageDays: age, tier: .review,
                               reason: "cache worktree unused for \(formatDuration(idle)), but it has " + unsaved,
                               action: .command(["git", "-C", repo, "worktree", "remove", path]))
            }
            return Finding(category: .caches, path: path, ageDays: age, tier: .safe,
                           reason: "cache worktree unused for \(formatDuration(idle)) (\(owner) keeps \(keepDays) days); \(state.note ?? "")",
                           action: .command(["git", "-C", repo, "worktree", "remove", path]))
        }
        return Finding(category: .caches, path: path, ageDays: age, tier: .safe,
                       reason: "cache entry unused for \(formatDuration(idle)) (\(owner) keeps \(keepDays) days)",
                       action: .delete)
    }
}

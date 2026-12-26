import Foundation

/// A snapshot of what is running, taken once per scan.
public struct Activity: Sendable {
    /// Full command lines of running processes.
    public var commands: [String]
    /// Working directories of this user's running processes.
    public var workingDirectories: [String]
    /// Paths named by this user's LaunchAgents: jobs that run on a timer and so may not be
    /// running at the moment of the scan.
    public var scheduled: [String]
    /// Paths of files this user's processes hold open. nil: not read yet; read only when a
    /// discovered root needs it.
    public var openFiles: [String]?
    /// Why running processes could not be listed, or nil. Without that list nothing can be
    /// known to be unused, so nothing is removed.
    public var unreadable: String?

    public init(commands: [String] = [], workingDirectories: [String] = [], scheduled: [String] = [],
                openFiles: [String]? = nil, unreadable: String? = nil) {
        self.unreadable = unreadable
        self.commands = commands
        self.workingDirectories = workingDirectories
        self.scheduled = scheduled
        self.openFiles = openFiles
    }

    /// The programs running processes were started from: the executable, or the script a shell
    /// or interpreter runs.
    var executables: [String] {
        let interpreters: Set<String> = ["sh", "bash", "zsh", "dash", "node", "python", "python3", "ruby", "perl"]
        return commands.flatMap { command -> [String] in
            let tokens = command.split(separator: " ").map(String.init)
            guard let first = tokens.first else { return [] }
            var found = first.hasPrefix("/") ? [first] : []
            if interpreters.contains((first as NSString).lastPathComponent),
               let script = tokens.dropFirst().first(where: { !$0.hasPrefix("-") }), script.hasPrefix("/") {
                found.append(script)
            }
            return found
        }
    }

    /// Every path this user's processes hold open, or nil when lsof gave nothing.
    static func readOpenFiles() -> [String]? {
        let output = Shell.run("/usr/sbin/lsof", ["-nP", "-u", String(getuid()), "-Fn"], timeout: 60).output
        let paths = output.split(separator: "\n").filter { $0.hasPrefix("n/") }.map { String($0.dropFirst()) }
        return paths.isEmpty ? nil : paths
    }

    static func current(home: URL) -> Activity {
        let listing = Shell.run("/bin/ps", ["-axo", "pid=,ppid=,command="], timeout: 30)
        let commands = othersCommands(psOutput: listing.output, pid: getpid())
        let directories = Files.readActiveDirectories()
        let unreadable = listing.status != 0 || listing.output.isEmpty ? "the process list (ps) failed"
            : directories == nil ? "the working folders of running processes (lsof) could not be read" : nil
        return Activity(commands: commands, workingDirectories: directories ?? [],
                        scheduled: scheduledPaths(home: home), unreadable: unreadable)
    }

    /// Command lines from `ps -axo pid=,ppid=,command=`, leaving out this process and the
    /// shells that launched it. `devdisk clean --path X` names X on its own command line, and
    /// so does the `sh -c "press disk clean --path X"` (or `devdisk …`) around it; neither is a
    /// use of X. press replaces itself with devdisk, so the shell names press, not devdisk.
    static func othersCommands(psOutput: String, pid: Int32) -> [String] {
        var rows: [Int32: (parent: Int32, command: String)] = [:]
        for line in psOutput.split(separator: "\n") {
            let parts = line.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: true)
            guard parts.count == 3, let id = Int32(parts[0]), let parent = Int32(parts[1]) else { continue }
            rows[id] = (parent, String(parts[2]))
        }
        var own: Set<Int32> = [pid]
        var cursor = rows[pid]?.parent
        // Only ancestors that carry this invocation; an editor or agent further up is a real process.
        while let id = cursor, let row = rows[id], !own.contains(id), carriesInvocation(row.command) {
            own.insert(id)
            cursor = row.parent
        }
        return rows.filter { !own.contains($0.key) }.map(\.value.command)
    }

    /// Whether an ancestor's command line is only this invocation: devdisk, or press passing a
    /// disk or sim command on, perhaps inside `sh -c`. A shell running anything else as well
    /// (`;`, `&&`, `|`, a new line) is a real use of what it names.
    static func carriesInvocation(_ command: String) -> Bool {
        guard !command.contains(where: { ";&|\n`$(<>".contains($0) }) else { return false }
        var words = command.split(separator: " ").map(String.init)
        // `sh -c "…"`, `zsh -c …`: what the shell was given.
        if let shell = words.first.map({ ($0 as NSString).lastPathComponent }),
           ["sh", "bash", "zsh", "dash"].contains(shell), words.count > 2, words[1] == "-c" {
            words = Array(words.dropFirst(2)).map { $0.trimmingCharacters(in: CharacterSet(charactersIn: "'\"")) }
        }
        guard let tool = words.first.map({ ($0 as NSString).lastPathComponent }) else { return false }
        if tool == "devdisk" { return true }
        return tool == "press" && words.count > 1 && ["disk", "sim"].contains(words[1])
    }

    /// Every absolute path that appears in a LaunchAgent's program, arguments or working directory.
    static func scheduledPaths(home: URL) -> [String] {
        var paths: [String] = []
        func collect(_ value: Any) {
            if let text = value as? String {
                for token in text.split(whereSeparator: { " =:,;'\"".contains($0) }) {
                    let path = expandTilde(String(token), home: home)
                    if path.hasPrefix("/") { paths.append(path) }
                }
            } else if let list = value as? [Any] {
                list.forEach(collect)
            } else if let dictionary = value as? [String: Any] {
                dictionary.values.forEach(collect)
            }
        }
        for file in Files.children(home.path + "/Library/LaunchAgents") where file.hasSuffix(".plist") {
            guard let data = FileManager.default.contents(atPath: file),
                  let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any] else { continue }
            for key in ["Program", "ProgramArguments", "WorkingDirectory", "EnvironmentVariables"] {
                if let value = plist[key] { collect(value) }
            }
        }
        return paths
    }

    /// Whether any running process was launched from one of these executables.
    func isRunning(_ tools: [String]) -> String? {
        for command in commands {
            let executable = command.split(separator: " ").first.map(String.init) ?? command
            let name = (executable as NSString).lastPathComponent
            if let tool = tools.first(where: { name == $0 }) { return tool }
        }
        return nil
    }
}

/// Keeps a scan from calling something safe while it is in use or the user has protected it.
/// Runs after every rule, so no rule can forget it.
enum Protection {
    /// Shared caches and the build tools that read them. Deleting one mid-build breaks the build.
    private static let toolFamilies: [(marker: String, tools: [String])] = [
        ("/.cargo/registry", ["cargo", "rustc", "rustdoc", "cargo-clippy", "clippy-driver"]),
        ("/.rustup", ["cargo", "rustc", "rustup"]),
        ("/Library/Caches/org.swift.swiftpm", ["swift-build", "swift-package", "swift-test", "xcodebuild", "swift-frontend"]),
        ("/Library/Caches/com.apple.dt.Xcode", ["xcodebuild", "Xcode", "swift-frontend"]),
        ("/Library/Developer/Xcode/DerivedData", ["xcodebuild", "Xcode", "swift-frontend", "XCBBuildService", "SWBBuildService"]),
        ("/Library/Developer/CoreSimulator/Caches", ["xcodebuild", "launchd_sim"]),
        ("/.bun/install/cache", ["bun"]),
        ("/.npm/_cacache", ["npm", "npx"]),
        ("/Library/Caches/Yarn", ["yarn"]),
        ("/Library/pnpm/store", ["pnpm"]),
        ("/.gradle/caches", ["gradle", "gradlew", "java"]),
        ("/Library/Caches/CocoaPods", ["pod"]),
        ("/.cocoapods/repos", ["pod"]),
        ("/Library/Caches/pip", ["pip", "pip3", "uv"]),
        ("/Library/Caches/Homebrew", ["brew"]),
        ("/Library/Caches/ms-playwright", ["playwright"]),
    ]

    /// Every directory a running process stands in or names, plus all of their parents, so
    /// "is anything using this folder or something inside it" is one set lookup per finding.
    struct InUseIndex {
        var working: Set<String> = []
        var named: Set<String> = []
        var scheduled: Set<String> = []
        var activity: Activity

        init(_ activity: Activity) {
            self.activity = activity
            for cwd in activity.workingDirectories { Self.addAncestors(of: cwd, to: &working) }
            for path in activity.scheduled { Self.addAncestors(of: path, to: &scheduled) }
            for command in activity.commands {
                // Absolute paths appear as their own argument or after `=` (as in -Ldependency=/path).
                for token in command.split(whereSeparator: { $0 == " " || $0 == "=" || $0 == ":" || $0 == "," }) where token.hasPrefix("/") {
                    Self.addAncestors(of: String(token), to: &named)
                }
            }
        }

        private static func addAncestors(of path: String, to set: inout Set<String>) {
            var cursor = Substring(path)
            while cursor.count > 1, set.insert(String(cursor)).inserted {
                guard let slash = cursor.lastIndex(of: "/"), slash > cursor.startIndex else { break }
                cursor = cursor[..<slash]
            }
        }
    }

    static func apply(_ findings: [Finding], _ o: Options, activity: Activity) -> [Finding] {
        let index = InUseIndex(activity)
        let leases = o.pressroom ?? PressroomLeases.load(from: PressroomLeases.folder(home: o.home), now: o.now)
        let pins = o.pins ?? Pins.load(o)
        let guards = RootGuards(o, activity: activity, index: index, leases: leases)
        let protected = findings.map { finding -> Finding in
            var finding = finding
            if let why = guards.installed(finding.path) {
                finding.tier = .info
                finding.action = .none
                finding.reason = "kept: " + why
                return finding
            }
            if finding.tier == .safe, let why = guards.busy(finding.path) {
                finding.tier = .review
                finding.reason = why
            }
            if let by = pins.pinnedBy(finding.path) {
                finding.tier = .info
                finding.action = .none
                finding.reason = "kept: pinned by \(by)"
                return finding
            }
            // Rebuildable output inside a pinned checkout: the normal rules, but 14 days idle.
            if finding.tier == .safe, let by = pins.insideCheckout(finding.path),
               (finding.ageDays ?? 0) < Pins.idleDays {
                finding.tier = .review
                finding.reason = "inside a checkout \(by) pins; used within \(Pins.idleDays) days"
            }
            if let lease = leases.covering(finding.path) {
                finding.tier = .info
                finding.action = .none
                finding.reason = "leased by \(lease.holder) through pressroom (\(lease.kind))"
                return finding
            }
            if finding.tier == .safe, let reason = leases.refusal(finding.path) {
                finding.tier = .review
                finding.reason = reason
            }
            if !o.excludes.isEmpty, let pattern = exclusion(for: finding.path, o) {
                finding.tier = .info
                finding.action = .none
                finding.reason = "protected by the exclusion list (\(pattern))"
                return finding
            }
            if finding.tier == .safe, let reason = inUse(finding, index) ?? scheduledUse(finding, index, o) {
                finding.tier = .review
                finding.reason = reason
            }
            return finding
        }
        // Without the process list nothing can be known to be unused: nothing safe is left, and
        // every protection above (exclusions, pins, leases) has already had its say.
        guard let unreadable = activity.unreadable else { return protected }
        return protected.map { finding in
            guard finding.tier != .info else { return finding }
            var finding = finding
            finding.tier = .info
            finding.action = .none
            finding.reason = "kept: \(unreadable), so nothing can be known to be unused"
            return finding
        }
    }

    /// Why a finding counts as in use, or nil.
    static func inUse(_ finding: Finding, _ index: InUseIndex) -> String? {
        let path = finding.path
        if index.working.contains(path) { return "a running process is working inside it" }
        // A build started from the project owns the project's build output.
        if finding.category == .artifacts {
            let project = (path as NSString).deletingLastPathComponent
            if index.working.contains(project) { return "a running process is working in this project" }
        }
        // Compilers and build tools name their output and cache folders in their arguments.
        if index.named.contains(path) { return "a running process refers to it on its command line" }
        for family in toolFamilies where path.contains(family.marker) {
            if let tool = index.activity.isRunning(family.tools) {
                return "\(tool) is running and may be reading it"
            }
        }
        return nil
    }

    /// Why a finding belongs to a job that runs on a timer, or nil. Such a job is usually not
    /// running during the scan, and it reads its dependencies without touching them.
    static func scheduledUse(_ finding: Finding, _ index: InUseIndex, _ o: Options) -> String? {
        if index.scheduled.contains(finding.path) { return "a LaunchAgent runs something inside it" }
        guard finding.category == .artifacts else { return nil }
        // Any folder between the project root and the build output that a job runs from.
        var cursor = Substring(finding.path)
        while let slash = cursor.lastIndex(of: "/"), slash > cursor.startIndex {
            cursor = cursor[..<slash]
            let folder = String(cursor)
            guard o.roots.contains(where: { $0.path != folder && Files.contains($0.path, folder) }) else { break }
            if index.scheduled.contains(folder) { return "a LaunchAgent runs from this project" }
        }
        return nil
    }

    /// The exclusion pattern that protects `path`, if any. A finding is protected when it
    /// matches a pattern, sits inside an excluded folder, or contains one.
    /// A line starting with `!` makes an exception: a path matching it, or inside it, is not
    /// protected by the other lines (`~/projects/app` with `!~/projects/app/target`).
    static func exclusion(for path: String, _ o: Options) -> String? {
        let exceptions = o.excludes.filter { $0.hasPrefix("!") }.map { String($0.dropFirst()) }
        for exception in exceptions where fnmatch(exception, path, 0) == 0 || Files.contains(exception, path) {
            return nil
        }
        for pattern in o.excludes where !pattern.hasPrefix("!") {
            if fnmatch(pattern, path, 0) == 0 { return pattern }
            // Literal part of the pattern, up to its first wildcard.
            let literal = String(pattern.prefix { !"*?[".contains($0) })
            let isLiteral = literal.count == pattern.count
            if isLiteral, Files.contains(pattern, path) { return pattern }
            if Files.contains(path, isLiteral ? pattern : (literal as NSString).deletingLastPathComponent),
               literal.count > path.count { return pattern }
            // A wildcard pattern also protects everything under what it matches.
            var cursor = Substring(path)
            while let slash = cursor.lastIndex(of: "/"), slash > cursor.startIndex {
                cursor = cursor[..<slash]
                if fnmatch(pattern, String(cursor), 0) == 0 { return pattern }
            }
        }
        return nil
    }

    /// The exclusion that keeps an owner from giving back a build or scratch folder it claimed when
    /// it was made. A line over a parent folder guards what others keep there, not the owner's own
    /// output; one that names the folder itself, or something inside it, still keeps it.
    static func exclusionNaming(_ path: String, _ o: Options) -> String? {
        let parent = (path as NSString).deletingLastPathComponent
        guard let pattern = exclusion(for: path, o) else { return nil }
        // Judged without the lines that already cover the parent folder.
        var narrower = o
        narrower.excludes = o.excludes.filter { line in
            guard !line.hasPrefix("!") else { return true }
            var alone = o
            alone.excludes = [line]
            return !covers(line, parent, alone)
        }
        return exclusion(for: path, narrower) == nil ? nil : pattern
    }

    /// Whether `pattern` protects `path` because it matches it or a folder above it, not because
    /// it names something inside.
    private static func covers(_ pattern: String, _ path: String, _ o: Options) -> Bool {
        guard exclusion(for: path, o) != nil else { return false }
        var cursor = path
        while cursor != "/", !cursor.isEmpty {
            if cursor == pattern || fnmatch(pattern, cursor, 0) == 0 { return true }
            cursor = (cursor as NSString).deletingLastPathComponent
        }
        return false
    }

    /// Reads one path or glob per line; `#` starts a comment and `~` means the home folder.
    static func loadExcludes(home: URL) -> [String] {
        let url = home.appendingPathComponent(".config/devdisk/exclude")
        guard let text = try? String(contentsOf: url, encoding: .utf8) else { return [] }
        return text.split(separator: "\n")
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty && !$0.hasPrefix("#") }
            .map { $0.hasPrefix("!") ? "!" + expandTilde(String($0.dropFirst()), home: home) : expandTilde($0, home: home) }
    }
}

/// Guards for discovered roots, which hold whatever sessions and tools left beside their work.
struct RootGuards {
    static let busyHours: Double = 24

    /// Discovered roots that something uses now, and why.
    var busyRoots: [String: String] = [:]
    /// Programs that run from a discovered root: a running process's executable or script, or a
    /// LaunchAgent's path.
    var programs: [String] = []
    var roots: [String] = []

    /// Folders under a live cache claim. Their children are judged one by one (their own use,
    /// their own open files), so the root-wide guard leaves them, and any root holding one, alone.
    var cacheFolders: [String] = []
    /// Open files of this user's processes; nil when they could not be read.
    var open: [String]?

    init(_ o: Options, activity: Activity, index: Protection.InUseIndex, leases: PressroomLeases) {
        roots = o.scratchRoots.map(\.path)
        guard !roots.isEmpty else { return }
        programs = (activity.executables + activity.scheduled).filter { path in roots.contains { Files.contains($0, path) } }
        cacheFolders = leases.leases.filter { Claims.keepDays(of: $0) != nil }.map { $0.paths[0] }
        open = activity.openFiles ?? Activity.readOpenFiles()
        let since = o.now.addingTimeInterval(-Self.busyHours * 3600)
        for root in roots {
            // A root holding a cache claim (~/luff-ci, ~/actions-runner) has its entries judged on their own.
            if cacheFolders.contains(where: { Files.contains(root, $0) }) { continue }
            if index.working.contains(root) { busyRoots[root] = "a running process is working in \(root)"; continue }
            if let child = Files.children(root).first(where: { child in
                (Files.newest(child, depth: 1) ?? .distantFuture) > since
            }) {
                busyRoots[root] = "\(child) changed within \(Int(Self.busyHours)) hours, so \(root) is in use"
                continue
            }
            guard let open else {
                busyRoots[root] = "open files could not be read, so \(root) may be in use"
                continue
            }
            if let file = open.first(where: { Files.contains(root, $0) }) {
                busyRoots[root] = "a running process holds \(file) open"
            }
        }
    }

    /// Why a path inside a discovered root is part of an installed tool, or nil: it holds a
    /// program that runs, or it is a folder that is not git in a root a program runs from.
    func installed(_ path: String) -> String? {
        guard let root = roots.first(where: { $0 != path && Files.contains($0, path) }) else { return nil }
        if let program = programs.first(where: { Files.contains(path, $0) }) {
            return "\(program) runs from here (a running process or LaunchAgent)"
        }
        // A program that runs from the root itself (a CI runner's service script) makes the root
        // an installed tool: its folders that are not git are the install.
        guard (path as NSString).deletingLastPathComponent == root, !Self.isGit(path),
              let program = programs.first(where: { ($0 as NSString).deletingLastPathComponent == root })
        else { return nil }
        return "part of the tool installed in \(root) (\(program) runs from it)"
    }

    func busy(_ path: String) -> String? {
        guard let root = roots.first(where: { Files.contains($0, path) }) else { return nil }
        if let reason = busyRoots[root] { return reason }
        // Judged on its own: something it holds is open (its cwd and job leases are checked elsewhere).
        guard let open else { return "open files could not be read, so it may be in use" }
        return open.first { Files.contains(path, $0) }.map { "a running process holds \($0) open" }
    }

    static func isGit(_ path: String) -> Bool {
        FileManager.default.fileExists(atPath: path + "/.git")
            || (FileManager.default.fileExists(atPath: path + "/HEAD") && isDirectory(path + "/objects"))
    }
}

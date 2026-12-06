import Foundation

/// Where the space is: a size tree that opens the big folders until every part over a threshold
/// is named, whether or not any rule knows about it.
public struct WhereNode: Codable, Sendable {
    public var path: String
    public var bytes: Int64
    public var children: [WhereNode]
    /// True when the time budget ran out inside this folder: `bytes` is then a lower bound.
    public var partial: Bool? = nil
}

/// A finished `where`: the tree, whether the budget cut it short, and every folder size measured.
public struct WhereScan: Sendable {
    public var tree: WhereNode
    public var finished: Bool
    public var seconds: Double
    /// Every folder down to the depth asked for whose walk finished, with its size.
    public var sizes: [String: Int64]
}

/// One saved scan, to compare the next against (`where --growth`).
public struct WhereSnapshot: Codable, Sendable {
    public var root: String
    public var at: Date
    public var sizes: [String: Int64]
}

public struct WhereGrowth: Codable, Sendable {
    public var path: String
    public var before: Int64
    public var after: Int64
    public var grew: Int64 { after - before }
}

public enum Where {
    /// Measures `root` in one pass: the folders two levels down are walked in parallel, each
    /// recording its own subfolders' sizes, so no folder is read twice. When `budget` seconds
    /// run out, walks stop where they are and the tree says which sizes are lower bounds.
    /// Other volumes are never entered (`du -x`), so mounts and the system volume are skipped.
    public static func scan(_ root: String, depth: Int, budget: TimeInterval?) -> WhereScan {
        let started = Date()
        let deadline = budget.flatMap { $0 > 0 ? Walker.deadline(in: $0) : nil }
        let top = entries(root)
        // Units of work: each folder two levels down, or one level down when depth is 1.
        var units: [String] = []
        var grandchildren: [String: [String]] = [:]
        for child in top where child.isDirectory {
            if depth > 1 {
                let grand = entries(child.path).filter(\.isDirectory).map(\.path)
                grandchildren[child.path] = grand
                units += grand
            } else {
                units.append(child.path)
            }
        }
        var measured: [String: Walker.Measurement] = [:]
        let lock = NSLock()
        DispatchQueue.concurrentPerform(iterations: units.count) { index in
            let m = Walker.measure(units[index], recordDepth: max(0, depth - 2), deadline: deadline)
            lock.lock()
            measured[units[index]] = m
            lock.unlock()
        }
        func looseFiles(_ folder: String) -> Int64 {
            entries(folder).filter { !$0.isDirectory }.reduce(0) { $0 + $1.bytes }
        }

        var sizes: [String: Int64] = [:]
        var partial: Set<String> = []
        for (unit, m) in measured {
            sizes.merge(m.recorded) { a, _ in a }
            if !m.complete { partial.insert(unit) }
        }
        var levelOne: [String: (bytes: Int64, complete: Bool)] = [:]
        for child in top where child.isDirectory {
            if depth > 1 {
                var bytes = looseFiles(child.path)
                var complete = true
                for grand in grandchildren[child.path] ?? [] {
                    bytes += measured[grand]?.total ?? 0
                    complete = complete && measured[grand]?.complete ?? false
                }
                levelOne[child.path] = (bytes, complete)
            } else {
                levelOne[child.path] = (measured[child.path]?.total ?? 0, measured[child.path]?.complete ?? false)
            }
        }
        var rootBytes = top.filter { !$0.isDirectory }.reduce(0) { $0 + $1.bytes }
        var rootComplete = true
        for (path, value) in levelOne {
            rootBytes += value.bytes
            rootComplete = rootComplete && value.complete
            if value.complete { sizes[path] = value.bytes } else { partial.insert(path) }
        }
        if rootComplete { sizes[root] = rootBytes }

        func node(_ path: String, level: Int) -> WhereNode {
            let bytes = level == 0 ? rootBytes : level == 1 ? levelOne[path]?.bytes ?? 0
                : measured[path]?.total ?? sizes[path] ?? 0
            let cut = level == 0 ? !rootComplete : partial.contains(path)
            var children: [WhereNode] = []
            if level < depth {
                if level == 0 {
                    children = top.map { $0.isDirectory ? node($0.path, level: 1)
                        : WhereNode(path: $0.path, bytes: $0.bytes, children: []) }
                } else if level == 1 {
                    children = (grandchildren[path] ?? []).map { node($0, level: 2) }
                } else {
                    children = entries(path).filter { $0.isDirectory && sizes[$0.path] != nil }
                        .map { node($0.path, level: level + 1) }
                }
            }
            return WhereNode(path: path, bytes: bytes, children: children.sorted { $0.bytes > $1.bytes },
                             partial: cut ? true : nil)
        }
        return WhereScan(tree: node(root, level: 0), finished: rootComplete,
                         seconds: (Date().timeIntervalSince(started) * 10).rounded() / 10, sizes: sizes)
    }

    /// The tree only, with no time budget.
    public static func tree(_ root: String, depth: Int, open: Int64) -> WhereNode {
        scan(root, depth: depth, budget: nil).tree
    }

    private struct Entry { var path: String; var isDirectory: Bool; var bytes: Int64 }

    /// A folder's entries, symlinks left out; a file's allocated size comes with it.
    private static func entries(_ folder: String) -> [Entry] {
        Files.children(folder).compactMap { path in
            var info = stat()
            guard lstat(path, &info) == 0 else { return nil }
            switch info.st_mode & S_IFMT {
            case S_IFDIR: return Entry(path: path, isDirectory: true, bytes: 0)
            case S_IFLNK: return nil
            default: return Entry(path: path, isDirectory: false, bytes: Int64(info.st_blocks) * 512)
            }
        }
    }

    // MARK: Growth between scans

    static func snapshotURL(root: String, home: URL) -> URL {
        let name = root.replacingOccurrences(of: "/", with: "_")
        return LeaseStore(home: home).url.deletingLastPathComponent()
            .appendingPathComponent("where").appendingPathComponent(name + ".json")
    }

    static func load(_ url: URL) -> WhereSnapshot? {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return (try? Data(contentsOf: url)).flatMap { try? decoder.decode(WhereSnapshot.self, from: $0) }
    }

    static func save(_ snapshot: WhereSnapshot, to url: URL) {
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        try? encoder.encode(snapshot).write(to: url, options: .atomic)
    }

    /// Folders that grew by at least `minimum` between two scans. Only folders both scans
    /// measured completely are compared; a folder new since the last scan counts from zero
    /// when its parent was measured then.
    public static func growth(from before: WhereSnapshot, to after: [String: Int64], minimum: Int64) -> [WhereGrowth] {
        after.compactMap { path, bytes in
            let old: Int64
            if let known = before.sizes[path] { old = known }
            else if before.sizes[(path as NSString).deletingLastPathComponent] != nil { old = 0 }
            else { return nil }
            return bytes - old >= minimum ? WhereGrowth(path: path, before: old, after: bytes) : nil
        }.sorted { $0.path < $1.path }
    }

    static func print(_ node: WhereNode, minimum: Int64, indent: String = "", out: inout [String]) {
        let mark = node.partial == true ? "+" : ""
        out.append("\((formatBytes(node.bytes) + mark).padding(toLength: 9, withPad: " ", startingAt: 0)) \(indent)\(indent.isEmpty ? node.path : (node.path as NSString).lastPathComponent)")
        let shown = node.children.filter { $0.bytes >= minimum }
        for child in shown { print(child, minimum: minimum, indent: indent + "  ", out: &out) }
        let rest = node.children.filter { $0.bytes < minimum }
        if !rest.isEmpty, node.children.count > shown.count {
            out.append("\(formatBytes(rest.reduce(0) { $0 + $1.bytes }).padding(toLength: 9, withPad: " ", startingAt: 0)) \(indent)  (\(rest.count) smaller)")
        }
    }

    static func printGrowth(_ rows: [WhereGrowth], root: String, out: inout [String]) {
        let base = root.split(separator: "/").count
        for row in rows {
            let level = row.path.split(separator: "/").count - base
            let name = level == 0 ? row.path : (row.path as NSString).lastPathComponent
            out.append("+\(formatBytes(row.grew))".padding(toLength: 10, withPad: " ", startingAt: 0)
                       + "\(formatBytes(row.after).padding(toLength: 9, withPad: " ", startingAt: 0)) "
                       + String(repeating: "  ", count: max(0, level)) + name)
        }
    }
}

import Foundation

/// What apps build against, as their `pins.toml` names it. A *checkout* (each `checkout = "…"`,
/// the checkout holding each `link = "…"` target, any `*_CHECKOUT` override in the environment)
/// is never removed as a whole, nor is any folder holding one; inside it, rebuildable output goes
/// by the normal rules, needing 14 days idle. An *exact* pin (a `link` target, and each path a pin
/// names: `xcframework = "build/reader-apple/…"`, `archive = "~/…"`) is kept with everything in
/// it and every folder holding it.
public struct Pins: Sendable {
    public enum Kind: Sendable { case checkout, exact }

    public struct Pin: Sendable {
        public let path: String
        public let by: String
        public let kind: Kind
        let key: String
        /// For a pin named relative to a checkout or the repository: the folders holding it are
        /// kept only up to that folder, which its own rules keep or not.
        let within: String?
        /// The folder whose pins.toml named it (nil for `$…_CHECKOUT`). A folder is never kept by
        /// pins named from inside itself: a worktree's own pins.toml does not pin the worktree.
        var source: String? = nil
    }

    public var pins: [Pin] = []

    /// Days a rebuildable folder inside a pinned checkout must lie idle before it is offered.
    public static let idleDays = 14

    /// Read `pins.toml` at the top of every project root's repositories and of their worktrees.
    public static func load(_ o: Options, environment: [String: String] = ProcessInfo.processInfo.environment) -> Pins {
        var result = Pins()
        func expand(_ raw: String) -> String {
            raw == "~" || raw.hasPrefix("~/") ? o.home.path + raw.dropFirst() : raw
        }
        var source: String?
        func add(_ raw: String, by: String, kind: Kind, within: String? = nil) {
            let path = expand(raw)
            guard path.hasPrefix("/") else { return }
            let key = PressroomLeases.pathKey(path)
            // A checkout that is the pinning folder itself, or holds it, pins nothing: a
            // worktree's pins.toml naming its own tree (or a link resolving into it).
            if kind == .checkout, let source, Files.contains(key, source) { return }
            result.pins.append(Pin(path: path, by: by, kind: kind, key: PressroomLeases.pathKey(path),
                                   within: within.map(PressroomLeases.pathKey), source: source))
        }
        var repos: [String] = []
        for root in o.roots {
            for dir in [root.path] + Files.children(root.path) where FileManager.default.fileExists(atPath: dir + "/pins.toml") {
                repos.append(dir)
            }
        }
        var seen = Set<String>()
        var tops = repos
        // Worktrees of a repository with pins may pin something else.
        for repo in repos {
            let listing = Shell.run("git", ["-C", repo, "worktree", "list", "--porcelain"], timeout: 10).output
            tops += listing.split(separator: "\n").filter { $0.hasPrefix("worktree ") }.map { String($0.dropFirst(9)) }
        }
        for top in tops where seen.insert(top).inserted {
            guard let text = try? String(contentsOfFile: top + "/pins.toml", encoding: .utf8) else { continue }
            let by = (top as NSString).lastPathComponent + "/pins.toml"
            source = PressroomLeases.pathKey(top)
            let entries = assignments(text)
            // A section's checkout, or its parent section's: [colophon.apple] builds in [colophon]'s.
            var checkouts: [String: String] = [:]
            for entry in entries where entry.key == "checkout" { checkouts[entry.section] = expand(entry.value) }
            func checkout(of section: String) -> String? {
                var name = section
                while true {
                    if let found = checkouts[name] { return found }
                    guard let dot = name.lastIndex(of: ".") else { return nil }
                    name = String(name[..<dot])
                }
            }
            for entry in entries {
                switch entry.key {
                case "checkout":
                    add(entry.value, by: by, kind: .checkout)
                case "link":
                    // The link is in the repository; what it points at is pinned, in its checkout.
                    let link = entry.value.hasPrefix("/") ? entry.value : top + "/" + entry.value
                    if let real = realpath(link, nil) {
                        let target = String(cString: real)
                        free(real)
                        let found = Shell.run("git", ["-C", target, "rev-parse", "--show-toplevel"], timeout: 10)
                        let toplevel = found.status == 0 ? found.output.trimmingCharacters(in: .whitespacesAndNewlines) : nil
                        if let toplevel { add(toplevel, by: by, kind: .checkout) }
                        // A link to the checkout itself pins the checkout, not all that is built in it.
                        if toplevel.map({ PressroomLeases.pathKey($0) != PressroomLeases.pathKey(target) }) ?? true {
                            add(target, by: by, kind: .exact, within: toplevel)
                        }
                    }
                default:
                    // Any other value that reads as a path names a pinned file: absolute, or
                    // relative to the section's checkout or to the repository itself.
                    let value = entry.value
                    guard value.contains("/"), !value.contains(" "), !value.contains("://"),
                          !value.hasPrefix("git@") else { continue }
                    if value.hasPrefix("/") || value.hasPrefix("~/") {
                        add(value, by: by, kind: .exact)
                        continue
                    }
                    for base in [checkout(of: entry.section), top].compactMap({ $0 }) {
                        let path = base + "/" + value
                        if FileManager.default.fileExists(atPath: path) { add(path, by: by, kind: .exact, within: base) }
                    }
                }
            }
        }
        source = nil
        for (name, value) in environment where name.hasSuffix("_CHECKOUT") && !value.isEmpty {
            add(value, by: "$" + name, kind: .checkout)
        }
        return result
    }

    /// `key = "value"` lines with the section they sit in; comments and other value types left out.
    static func assignments(_ text: String) -> [(section: String, key: String, value: String)] {
        var section = ""
        return text.split(separator: "\n").compactMap { line in
            let line = line.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("[") {
                section = line.trimmingCharacters(in: CharacterSet(charactersIn: "[] "))
                return nil
            }
            guard !line.hasPrefix("#"), let eq = line.firstIndex(of: "=") else { return nil }
            let key = line[..<eq].trimmingCharacters(in: .whitespaces)
            let rest = line[line.index(after: eq)...].trimmingCharacters(in: .whitespaces)
            guard rest.hasPrefix("\""), let end = rest.dropFirst().firstIndex(of: "\"") else { return nil }
            return (section, key, String(rest[rest.index(after: rest.startIndex)..<end]))
        }
    }

    /// Which pins.toml keeps `path`: it is, holds, or lies in an exact pin, or is or holds a
    /// pinned checkout.
    public func pinnedBy(_ path: String) -> String? {
        let key = PressroomLeases.pathKey(path)
        return pins.first { pin in
            if pin.source.map({ Files.contains(key, $0) }) ?? false { return false }
            if pin.kind == .exact && Files.contains(pin.key, key) { return true }
            guard Files.contains(key, pin.key) else { return false }
            // A folder holding the pin: kept, unless it is the folder the pin was named from or above it.
            return pin.within.map { key != $0 && Files.contains($0, key) } ?? true
        }?.by
    }

    /// The pins.toml whose checkout `path` lies inside, when the path itself is not pinned.
    public func insideCheckout(_ path: String) -> String? {
        let key = PressroomLeases.pathKey(path)
        return pins.first { pin in
            pin.kind == .checkout && key != pin.key && Files.contains(pin.key, key)
                && !(pin.source.map { Files.contains(key, $0) } ?? false)
        }?.by
    }
}

import Foundation

/// Slim pool simulators with simslim (https://github.com/MobAI-App/simslim, MIT, `brew install
/// mobai-app/tap/simslim`): it writes launchd disable overrides into the simulator's own
/// override store, so a booted iPhone runs about 80 processes instead of about 290. simslim
/// owns slimming; devdisk only calls it on a pool device that is shut down and unleased, and
/// keeps disk to itself (it never runs `simslim disk-clean`).
///
/// Slim or stock is part of the request: a lease is slim unless `--stock` or `DEVDISK_SIM_SLIM=0`
/// asks for stock. acquire prefers a free device already in that state, and turns one over
/// (`simslim on` or `simslim off`) only while it is shut down and nobody holds it. Every turn is
/// logged (`devdisk sim status --history <device>`). Erasing a device drops the overrides, so an
/// erased or new device is stock until a slim lease boots it. Without simslim installed a slim
/// lease gets a stock device, and says so in the log.
public enum SimFlavor: String, Codable, Sendable {
    case slim, stock
}

enum Slim {
    /// The profile, kept as `apps/devdisk/simslim/luff.json` too. What it keeps and why is
    /// in that file's description; everything else simslim manages is turned off.
    static let profile = """
    {
      "name": "luff",
      "description": "LUFF app tests: passkeys and associated domains (swcd, akd), push for live sync (apsd), StoreKit purchases (store daemons, AMS, passd, financed), Home Screen widgets and Live Activities (chronod, liveactivitiesd, and navd, without which the stock Maps widget floods the log). Keychain (securityd), AuthenticationServices and networking are not managed by simslim and stay on.",
      "keep": [
        "com.apple.swcd",
        "com.apple.akd",
        "com.apple.apsd",
        "com.apple.storekitd",
        "com.apple.itunesstored",
        "com.apple.amsaccountsd",
        "com.apple.amsengagementd",
        "com.apple.amsondevicestoraged",
        "com.apple.passd",
        "com.apple.financed",
        "com.apple.chronod",
        "com.apple.liveactivitiesd",
        "com.apple.navd"
      ]
    }

    """

    /// What a lease gets unless it asks: stock when `DEVDISK_SIM_SLIM=0`, else slim.
    static var defaultFlavor: SimFlavor {
        ProcessInfo.processInfo.environment["DEVDISK_SIM_SLIM"] == "0" ? .stock : .slim
    }

    /// Runs simslim with these arguments and returns its status; tests replace it.
    typealias Runner = (_ arguments: [String], _ timeout: TimeInterval) -> Int32

    static func simslim(_ arguments: [String], _ timeout: TimeInterval) -> Int32 {
        guard let tool = tool() else { return 127 }
        return Shell.run(tool, arguments, timeout: timeout).status
    }

    /// Where CoreSimulator keeps each device's launchd override store; tests point it elsewhere.
    nonisolated(unsafe) static var overrideRoot = "/private/var/tmp"

    static func tool() -> String? {
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        let folders = path.split(separator: ":").map(String.init).filter { $0.hasPrefix("/") }
        return (folders + ["/opt/homebrew/bin", "/usr/local/bin"]).map { $0 + "/simslim" }
            .first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    /// Writes the profile where simslim can read it, once per content.
    static func profilePath() -> String? {
        let folder = NSHomeDirectory() + "/Library/Caches/devdisk"
        let path = folder + "/simslim-luff.json"
        if (try? String(contentsOfFile: path, encoding: .utf8)) == profile { return path }
        do {
            try FileManager.default.createDirectory(atPath: folder, withIntermediateDirectories: true)
            try profile.write(toFile: path, atomically: true, encoding: .utf8)
            return path
        } catch {
            return nil
        }
    }

    /// Slims a shut-down iOS device and boots it (simslim writes the overrides offline, then
    /// boots once, and on a device already slim applies only what the profile changed). Logged
    /// when it turns a stock device slim. False when it did not; the caller then refuses it.
    static func boot(_ device: SimDevice, owner: String, timeout: TimeInterval, log: SlimLog,
                     run: Runner = simslim) -> Bool {
        guard device.runtime.contains("iOS"), let profile = profilePath() else { return false }
        let was = state(device)
        let seconds = Int(max(60, timeout))
        let ok = run(["on", device.udid, "--profile", profile, "--boot-timeout", "\(seconds)s"], TimeInterval(seconds + 60)) == 0
        if was != SimFlavor.slim.rawValue {
            log.append(.init(device: device, from: was ?? "stock", to: .slim, owner: owner,
                             reason: "slim lease, slimmed as it booted", ok: ok))
        }
        return ok
    }

    /// Turns a shut-down iOS device to `want` and leaves it shut down. True when it is now in
    /// that state (or has none, not being iOS). Never touches a booted device: the caller hands
    /// out only free devices, and this refuses a booted one whatever it is told.
    static func turn(_ device: SimDevice, to want: SimFlavor, owner: String, reason: String,
                     timeout: TimeInterval, log: SlimLog, run: Runner = simslim) -> Bool {
        guard let was = state(device), was != want.rawValue else { return true }
        guard !device.isBooted else { return false }
        let seconds = Int(max(60, timeout))
        var arguments = [want == .slim ? "on" : "off", device.udid]
        if want == .slim {
            guard let profile = profilePath() else { return false }
            arguments += ["--profile", profile]
        }
        arguments += ["--preserve-boot-state", "--boot-timeout", "\(seconds)s"]
        let ok = run(arguments, TimeInterval(seconds + 60)) == 0 && state(device) == want.rawValue
        log.append(.init(device: device, from: was, to: want, owner: owner, reason: reason, ok: ok))
        return ok
    }

    /// "slim" or "stock" from the override store CoreSimulator keeps for the device (read
    /// only); nil when it is not an iOS device.
    static func state(_ device: SimDevice) -> String? {
        guard device.runtime.contains("iOS") else { return nil }
        let path = "\(overrideRoot)/com.apple.CoreSimulator.SimDevice.\(device.udid)/disabled.plist"
        guard let data = FileManager.default.contents(atPath: path),
              let entries = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Bool]
        else { return "stock" }
        return entries.values.filter { $0 }.count >= 100 ? "slim" : "stock"
    }
}

/// Every slim and unslim devdisk does, one JSON object per line, beside the simulator leases.
public struct SlimLog: Sendable {
    public struct Entry: Codable, Equatable, Sendable {
        public var at: Date
        public var udid: String
        public var name: String
        public var from: String
        public var to: String
        public var owner: String
        public var reason: String
        public var ok: Bool

        init(device: SimDevice, from: String, to: SimFlavor, owner: String, reason: String, ok: Bool, at: Date = Date()) {
            self.at = at; udid = device.udid; name = device.name; self.from = from; self.to = to.rawValue
            self.owner = owner; self.reason = reason; self.ok = ok
        }
    }

    public let url: URL

    public init(url: URL) { self.url = url }

    func append(_ entry: Entry) {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.sortedKeys]
        guard var line = try? encoder.encode(entry) else { return }
        line.append(0x0A)
        if let handle = try? FileHandle(forWritingTo: url) {
            defer { try? handle.close() }
            _ = try? handle.seekToEnd()
            try? handle.write(contentsOf: line)
        } else {
            try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? line.write(to: url)
        }
    }

    /// The entries for a device, by name or UDID (case ignored), oldest first; all of them for nil.
    public func entries(for device: String? = nil) -> [Entry] {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let text = (try? String(contentsOf: url, encoding: .utf8)) ?? ""
        return text.split(separator: "\n").compactMap { try? decoder.decode(Entry.self, from: Data($0.utf8)) }
            .filter { entry in device.map { $0.caseInsensitiveCompare(entry.name) == .orderedSame
                || $0.caseInsensitiveCompare(entry.udid) == .orderedSame } ?? true }
    }
}

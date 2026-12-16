import Foundation

/// Slim pool simulators with simslim (https://github.com/MobAI-App/simslim, MIT, `brew install
/// mobai-app/tap/simslim`): it writes launchd disable overrides into the simulator's own
/// override store, so a booted iPhone runs about 80 processes instead of about 290. simslim
/// owns slimming; devdisk only calls it when it boots a pool device, and keeps disk to itself
/// (it never runs `simslim disk-clean`). Erasing a device drops the overrides, so a device
/// devdisk erased or created is slimmed again at its next boot. Without simslim, with
/// `DEVDISK_SIM_SLIM=0`, or when slimming fails, the device boots stock.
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

    static var enabled: Bool { ProcessInfo.processInfo.environment["DEVDISK_SIM_SLIM"] != "0" }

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
    /// boots once). False when it was not slimmed; the caller then boots it stock.
    static func boot(_ device: SimDevice, timeout: TimeInterval) -> Bool {
        guard enabled, device.runtime.contains("iOS"), let tool = tool(), let profile = profilePath() else { return false }
        let seconds = Int(max(60, timeout))
        let run = Shell.run(tool, ["on", device.udid, "--profile", profile, "--boot-timeout", "\(seconds)s"],
                            timeout: TimeInterval(seconds + 60))
        return run.status == 0
    }

    /// "slim" or "stock" from the override store CoreSimulator keeps for the device (read
    /// only); nil when it is not an iOS device.
    static func state(_ device: SimDevice) -> String? {
        guard device.runtime.contains("iOS") else { return nil }
        let path = "/private/var/tmp/com.apple.CoreSimulator.SimDevice.\(device.udid)/disabled.plist"
        guard let data = FileManager.default.contents(atPath: path),
              let entries = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Bool]
        else { return "stock" }
        return entries.values.filter { $0 }.count >= 100 ? "slim" : "stock"
    }
}

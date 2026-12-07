import Foundation

/// `devdisk sim run`: hold a pooled simulator for exactly as long as one command runs.
///
/// The command gets `SIMULATOR_UDID`, `DESTINATION` (`platform=iOS Simulator,id=…`) and
/// `DEVDISK_SIM_LEASE`. When it ends, passed or failed, or when devdisk is sent INT, TERM or HUP
/// (passed on to the command first), the apps that started in the simulator during the run are
/// terminated and the lease is released, which shuts the simulator down. A SIGKILL cannot be
/// caught: the lease then lapses at its TTL and `sim reap` frees it.
public struct SimRun {
    public var udid: String
    public var lease: String
    /// Bundle ids of the apps running in the simulator now.
    public var runningApps: () -> Set<String>
    public var terminate: (String) -> Void
    public var release: () -> Void
    /// Renews the lease, marking it active, so a quiet stretch of the command (a long build
    /// before the tests) never lets `reap` take the simulator away mid-run.
    public var renew: () -> Void = {}
    public var renewEvery: TimeInterval = 5 * 60
    /// How long a command passed a signal may take to exit before it is killed.
    public var grace: TimeInterval = 30

    public init(udid: String, lease: String, runningApps: @escaping () -> Set<String>,
                terminate: @escaping (String) -> Void, release: @escaping () -> Void) {
        self.udid = udid
        self.lease = lease
        self.runningApps = runningApps
        self.terminate = terminate
        self.release = release
    }

    static let signals: [Int32] = [SIGINT, SIGTERM, SIGHUP]

    /// Runs `command` and gives the simulator back. Returns the command's exit status, or
    /// 128 + the signal that ended it or devdisk.
    public func run(_ command: [String], environment base: [String: String] = ProcessInfo.processInfo.environment) -> Int32 {
        let before = runningApps()
        defer {
            for app in runningApps().subtracting(before).sorted() { terminate(app) }
            release()
        }
        var environment = base
        environment["SIMULATOR_UDID"] = udid
        environment["DESTINATION"] = "platform=iOS Simulator,id=\(udid)"
        environment["DEVDISK_SIM_LEASE"] = lease

        // devdisk outlives the command so it can clean up: it ignores the signals itself, hears
        // them through dispatch, and passes each on. The command starts with default handling.
        var previous: [Int32: sig_t?] = [:]
        for s in Self.signals { previous[s] = signal(s, SIG_IGN) }
        defer { for (s, handler) in previous { signal(s, handler) } }

        // The caller's shell cannot know the device yet: a single-quoted `$DESTINATION` or
        // `$SIMULATOR_UDID` in an argument gets the value here.
        let command = command.map { argument in
            ["SIMULATOR_UDID", "DESTINATION", "DEVDISK_SIM_LEASE"].reduce(argument) { text, name in
                text.replacingOccurrences(of: "${\(name)}", with: environment[name]!)
                    .replacingOccurrences(of: "$\(name)", with: environment[name]!)
            }
        }
        guard let pid = Self.spawn(command, environment: environment) else {
            FileHandle.standardError.write(Data("devdisk: could not start \(command.first ?? "")\n".utf8))
            return 127
        }
        let caught = Caught()
        let queue = DispatchQueue(label: "devdisk.sim-run.signals")
        let sources = Self.signals.map { s -> DispatchSourceSignal in
            let source = DispatchSource.makeSignalSource(signal: s, queue: queue)
            source.setEventHandler {
                if caught.first == nil { caught.first = s }
                kill(pid, s)
                queue.asyncAfter(deadline: .now() + grace) { kill(pid, SIGKILL) }
            }
            source.resume()
            return source
        }
        let renewal = DispatchSource.makeTimerSource(queue: queue)
        renewal.schedule(deadline: .now() + renewEvery, repeating: renewEvery)
        renewal.setEventHandler { renew() }
        renewal.resume()
        defer { sources.forEach { $0.cancel() }; renewal.cancel() }

        var status: Int32 = 0
        while waitpid(pid, &status, 0) == -1 && errno == EINTR {}
        let code: Int32 = (status & 0x7f) == 0 ? (status >> 8) & 0xff : 128 + (status & 0x7f)
        return queue.sync { caught.first.map { 128 + $0 } ?? code }
    }

    private final class Caught: @unchecked Sendable { var first: Int32? }

    private static func spawn(_ command: [String], environment: [String: String]) -> pid_t? {
        guard !command.isEmpty else { return nil }
        var attributes: posix_spawnattr_t?
        posix_spawnattr_init(&attributes)
        defer { posix_spawnattr_destroy(&attributes) }
        var defaults = sigset_t(), empty = sigset_t()
        sigemptyset(&defaults)
        sigemptyset(&empty)
        for s in signals { sigaddset(&defaults, s) }
        posix_spawnattr_setsigdefault(&attributes, &defaults)
        posix_spawnattr_setsigmask(&attributes, &empty)
        posix_spawnattr_setflags(&attributes, Int16(POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK))

        let argv = command.map { strdup($0) } + [nil]
        let envp = environment.map { strdup("\($0.key)=\($0.value)") } + [nil]
        defer { (argv + envp).forEach { free($0) } }
        var pid: pid_t = 0
        guard posix_spawnp(&pid, command[0], nil, &attributes, argv, envp) == 0 else { return nil }
        return pid
    }
}

extension SimPlanner {
    /// The app bundles running in the simulator `udid`: executables installed in it (under
    /// `data/Containers/Bundle/Application/`), app extensions left out. Keyed by pid, the
    /// value is the `.app` folder. Input is the output of `ps -axo pid=,ppid=,rss=,etime=,command=`.
    public static func apps(in udid: String, psOutput: String) -> [Int: String] {
        var apps: [Int: String] = [:]
        let marker = "/Devices/\(udid)/data/Containers/Bundle/Application/"
        for line in psOutput.split(separator: "\n") {
            let parts = line.split(separator: " ", maxSplits: 4, omittingEmptySubsequences: true)
            guard parts.count == 5, let pid = Int(parts[0]) else { continue }
            let executable = parts[4].split(separator: " ").first.map(String.init) ?? ""
            guard executable.contains(marker), !executable.contains(".appex/"),
                  let end = executable.range(of: ".app/") else { continue }
            apps[pid] = String(executable[..<end.lowerBound]) + ".app"
        }
        return apps
    }

    /// The newest `iPhone N Pro` on the newest installed iOS runtime that supports one. A runtime
    /// made for one device (`iOS-27-2-iPhone19-4`, which Xcode installs beside the general one
    /// with the same version) supports no Pro and is passed over, so the default is never lost to
    /// it and never falls back to an older phone on an older runtime. An older one, such as iPhone 17
    /// Pro on iOS 26, is used only when asked for by name or runtime.
    public static func defaultDeviceType(_ runtimes: [[String: Any]]) -> String? {
        func version(_ r: [String: Any]) -> [Int] { (r["version"] as? String ?? "").split(separator: ".").map { Int($0) ?? 0 } }
        return runtimes
            .filter { $0["isAvailable"] as? Bool == true && ($0["platform"] as? String ?? $0["name"] as? String ?? "").hasPrefix("iOS") }
            .compactMap { r -> ([Int], Int, String)? in
                let names = (r["supportedDeviceTypes"] as? [[String: Any]] ?? []).compactMap { $0["name"] as? String }
                guard let pro = newestIPhonePro(names), let n = Int(pro.split(separator: " ")[1]) else { return nil }
                return (version(r), n, pro)
            }
            .max { $0.0 == $1.0 ? $0.1 < $1.1 : $0.0.lexicographicallyPrecedes($1.0) }?.2
    }

    /// The newest `iPhone N Pro` among device type names.
    public static func newestIPhonePro(_ names: [String]) -> String? {
        names.compactMap { name -> (Int, String)? in
            let words = name.split(separator: " ")
            guard words.count == 3, words[0] == "iPhone", words[2] == "Pro", let n = Int(words[1]) else { return nil }
            return (n, name)
        }.max { $0.0 < $1.0 }?.1
    }
}

extension SimHost {
    /// Bundle ids of the apps running in the simulator `udid`.
    static func runningApps(_ udid: String) -> Set<String> {
        Set(SimPlanner.apps(in: udid, psOutput: processes() ?? "").values.compactMap { app in
            NSDictionary(contentsOfFile: app + "/Info.plist")?["CFBundleIdentifier"] as? String
        })
    }

    /// The default device type for `sim run` and the pool: see `SimPlanner.defaultDeviceType`.
    static func defaultDeviceType() -> String? {
        guard let data = Shell.run("xcrun", ["simctl", "list", "runtimes", "-j"], timeout: 60).output.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let runtimes = root["runtimes"] as? [[String: Any]] else { return nil }
        return SimPlanner.defaultDeviceType(runtimes)
    }
}

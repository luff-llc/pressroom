import Foundation

enum SimCommand {
    static let usage = """
    devdisk sim: share a small pool of simulators instead of creating one per task

    USAGE
      devdisk sim status  [--json]
      devdisk sim acquire --owner <id> --device-type <name> [--runtime <name>] [--boot] [--stock] [--ttl 1h]
                          [--wait [--timeout 30]] [--json]
      devdisk sim renew   (--lease <id> | --owner <id>) [--ttl 1h]
      devdisk sim release (--lease <id> | --udid <udid> | --owner <id> [--all]) [--erase] [--keep-booted]
      devdisk sim reap    [--apply] [--idle 2h] [--temp-age 1d] [--json]
      devdisk sim run     [--device-type <name>] [--runtime <name>] [--owner <id>] [--ttl 1h]
                          [--timeout 30] -- <command> [args…]

    acquire  hands out a pooled simulator (named devdisk-*), creating one only while the pool is
             below its cap. Prints the UDID; the lease id goes to standard error and --json.
             Every acquire is its own lease: an owner that already holds a simulator gets another
             one, never the same. Exit 3 means no capacity: the output names the leases holding
             it, so the caller can wait or ask them to release. --wait joins a line instead and
             blocks until a simulator is free, first come first served, for up to --timeout
             minutes (default 30). While anyone waits, an acquire without --wait is refused.
             A simulator in use is never handed out, leased or not: a test runner in it, or
             xcodebuild, xctest or simctl naming its UDID or name, drives it; with no lease it stays
             in use for $DEVDISK_SIM_GRACE (default 15m) after it was last driven, or after devdisk
             first saw it booted, so a queue keeps it between runs. Apps left running with nothing
             driving them hold an unleased simulator only for that grace; acquire then ends them
             and hands the device out. `status` shows the same verdict.
             acquire never shuts down a simulator that has no lease. When those fill the boot limit
             it names them and stops (with --wait, it says so and keeps waiting); once you know
             nobody needs them, `sim reap --apply` shuts down the ones left unused.
    renew    extends one lease (--lease) or every lease of an owner (--owner).
    release  ends a lease and shuts its simulator down; it stays in the pool for the next owner.
             A simulator still in use by another process is left running and untouched.
             --lease and --udid end exactly one lease. --owner ends the owner's only lease; when
             the owner holds several it refuses unless --all is given, because another run of the
             same owner may still be using one.
    run      acquires a simulator (--boot --wait), runs the command with SIMULATOR_UDID,
             DESTINATION ("platform=iOS Simulator,id=<udid>", for xcodebuild -destination) and
             DEVDISK_SIM_LEASE set (an argument holding a single-quoted '$DESTINATION' or
             '$SIMULATOR_UDID' gets the value too), renewing the lease while it runs, and gives the simulator back
             however the command ends: passed, failed, or devdisk sent INT, TERM or HUP (passed on
             to the command first). Giving it back terminates the apps that started in it during
             the run and releases the lease. A SIGKILL cannot be caught: the lease then lapses at
             --ttl and reap frees it. Exits with the command's status, or 128 + the signal.
             The device type defaults to the newest iPhone N Pro of the newest iOS runtime that has one;
             the owner to $DEVDISK_OWNER, $CLAUDE_CODE_SESSION_ID or $CODEX_THREAD_ID.
             Agents run it as `devdisk sim run`; press refuses it because it runs any command.
    reap     releases leases whose simulator has been idle (see below), shuts down unleased
             simulators booted longer than --idle, and deletes temporary (name contains temp/tmp)
             or unbootable ones. A dry run unless --apply is given.

    SLIM OR STOCK
      A lease is slim (simslim's LUFF profile) unless --stock, or DEVDISK_SIM_SLIM=0, asks for
      stock. acquire and run prefer a free device already in that state and turn one over only
      while it is shut down and nobody holds it; a booted device is never turned. Every slim and
      unslim is logged: `devdisk sim status --history <device>` shows a device's.

    LEASES
      A lease lasts --ttl, or $DEVDISK_SIM_TTL, default 1h; `renew` extends it.
      A lease whose simulator has had no app of its own or test running in it, and no xcodebuild,
      xctest or simctl naming it, for $DEVDISK_SIM_IDLE (default 20m) is released by reap, and by
      acquire when the pool or the boot limit is full. A lease whose simulator is in use is
      renewed whenever devdisk sees it, even past its end. devdisk sees use only when it runs,
      so renew a lease you mean to keep through a long pause.

    LIMITS
      --max-booted <n>   booted simulators allowed at once (default `sim_max_booted` in
                         ~/.pressroom/machine.conf, else $DEVDISK_MAX_BOOTED, else RAM/32GB)
      --pool-max <n>     pooled devices per device type and runtime (default 3)

    Leases are kept in ~/.local/state/devdisk/leases.json. The owner is any stable id for the
    session or task doing the work; it is what a coordinator uses to reach the holder.
    """

    private struct StatusRow: Codable {
        var device: SimDevice
        var usage: SimUsage?
        var owner: String?
        var lease: String?
        var leaseExpiresAt: Date?
        var lastActiveAt: Date?
        var inUse: Bool
        var slim: String?
    }

    private struct Status: Codable {
        var booted: Int
        var maxBooted: Int
        var memoryAvailablePercent: Int?
        var residentBytes: Int64
        var devices: [StatusRow]
    }

    private struct Acquired: Codable {
        var lease: String
        var udid: String
        var name: String
        var owner: String
        var booted: Bool
        var created: Bool
        var expiresAt: Date
        /// Idle leases this acquire released to make room.
        var releasedIdle: [Lease]
    }

    private struct Refusal: Codable, Error {
        var error: String
        var message: String
        var holders: [Lease]
        var unownedBooted: [String]
    }

    static func run(_ arguments: [String], store: LeaseStore = LeaseStore()) -> Int32 {
        guard let verb = arguments.first, verb != "help", verb != "--help" else {
            print(usage)
            return 0
        }
        var args = Array(arguments.dropFirst())
        var command: [String] = []
        if verb == "run" {
            guard let dash = args.firstIndex(of: "--"), dash + 1 < args.count else {
                FileHandle.standardError.write(Data("devdisk: sim run needs -- <command>\n".utf8))
                return 2
            }
            command = Array(args[(dash + 1)...])
            args = Array(args[..<dash])
        }
        var limits = SimLimits()
        var owner: String?, deviceType: String?, runtime: String?, udid: String?, leaseID: String?
        var json = false, boot = false, apply = false, erase = false, keepBooted = false, all = false
        var wait: TimeInterval?
        var flavor = Slim.defaultFlavor, history: String?
        let slimLog = SlimLog(url: store.url.deletingLastPathComponent().appendingPathComponent("sim-slim.log"))

        func fail(_ message: String) -> Int32 {
            FileHandle.standardError.write(Data("devdisk: \(message)\n".utf8))
            return 2
        }
        while !args.isEmpty {
            let flag = args.removeFirst()
            func value() -> String? { args.isEmpty ? nil : args.removeFirst() }
            switch flag {
            case "--json": json = true
            case "--boot": boot = true
            case "--stock": flavor = .stock
            case "--slim": flavor = .slim
            case "--history":
                guard let device = value() else { return fail("--history needs a device name or UDID") }
                history = device
            case "--apply": apply = true
            case "--erase": erase = true
            case "--keep-booted": keepBooted = true
            case "--wait": wait = wait ?? 30 * 60
            case "--timeout":
                guard let minutes = value().flatMap(Double.init), minutes > 0 else { return fail("--timeout needs minutes, such as 30") }
                wait = minutes * 60
            case "--all": all = true
            case "--owner": owner = value()
            case "--lease": leaseID = value()
            case "--device-type": deviceType = value()
            case "--runtime": runtime = value()
            case "--udid": udid = value()
            case "--ttl":
                guard let t = value().flatMap(parseDuration), t > 0 else { return fail("--ttl needs a duration such as 1h") }
                limits.leaseTTL = t
            case "--idle":
                guard let t = value().flatMap(parseDuration) else { return fail("--idle needs a duration such as 2h") }
                limits.idle = t
            case "--temp-age":
                guard let t = value().flatMap(parseDuration) else { return fail("--temp-age needs a duration such as 1d") }
                limits.tempAge = t
            case "--max-booted":
                guard let n = value().flatMap(Int.init), n > 0 else { return fail("--max-booted needs a positive number") }
                limits.maxBooted = n
            case "--pool-max":
                guard let n = value().flatMap(Int.init), n > 0 else { return fail("--pool-max needs a positive number") }
                limits.poolMax = n
            default: return fail("unknown option \(flag); run `press sim help`")
            }
        }
        let now = Date()
        if verb == "run" {
            boot = true
            wait = wait ?? 30 * 60
            json = false
            let env = ProcessInfo.processInfo.environment
            owner = owner ?? ["DEVDISK_OWNER", "CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"].lazy.compactMap { env[$0] }.first { !$0.isEmpty }
                ?? "sim-run-\(env["USER"] ?? "user")-\(getpid())"
            guard let type = deviceType ?? SimHost.defaultDeviceType() else {
                return fail("sim run found no iPhone Pro device type; pass --device-type")
            }
            deviceType = type
        }

        do {
            switch verb {
            case "status":
                if let history {
                    let entries = slimLog.entries(for: history)
                    if json { emit(entries); return 0 }
                    if entries.isEmpty { print("no slim or unslim recorded for \(history)"); return 0 }
                    let format = ISO8601DateFormatter()
                    for e in entries {
                        print("\(format.string(from: e.at))  \(e.name)  \(e.from) -> \(e.to)\(e.ok ? "" : " (failed)")  \(e.owner)  \(e.reason)")
                    }
                    return 0
                }
                let devices = SimHost.devices()
                let processes = SimHost.processes()
                let usage = SimPlanner.usage(psOutput: processes ?? "")
                let inUse = processes.flatMap { SimHost.inUse(store: store, limits: limits, devices: devices, psOutput: $0, now: now) } ?? []
                // Status is also an observation: record which leased simulators are in use now.
                let leases: [Lease] = try store.mutate { leases in
                    SimPlanner.observe(&leases, inUse: inUse, ttl: limits.leaseTTL, now: now)
                    return SimPlanner.active(leases, now: now)
                }
                let rows = devices.map { d -> StatusRow in
                    let lease = leases.first { $0.id == d.udid }
                    return StatusRow(device: d, usage: usage[d.udid], owner: lease?.owner, lease: lease?.leaseID,
                                     leaseExpiresAt: lease?.expiresAt, lastActiveAt: lease?.lastActiveAt,
                                     inUse: inUse.contains(d.udid), slim: d.isPooled ? Slim.state(d) : nil)
                }
                let status = Status(booted: devices.filter(\.isBooted).count, maxBooted: limits.maxBooted,
                                    memoryAvailablePercent: SimHost.memoryLevel(),
                                    residentBytes: usage.values.reduce(0) { $0 + $1.residentBytes }, devices: rows)
                if json { emit(status) } else { printStatus(status, now: now) }
                return 0

            case "acquire", "run":
                guard let owner, !owner.isEmpty else { return fail("acquire needs --owner") }
                guard let deviceType else { return fail("acquire needs --device-type, for example \"iPhone 18 Pro\"") }
                guard let resolved = SimHost.resolve(deviceType: deviceType, runtime: runtime) else {
                    return fail("no installed runtime supports device type \(deviceType)\(runtime.map { " on \($0)" } ?? "")")
                }
                func attempt() throws -> Result<Acquired, Refusal> {
                let now = Date()
                // Without the process list a free-looking simulator may be driven by a test: hand out nothing.
                guard let inUse = SimHost.inUse(store: store, limits: limits, now: now) else {
                    return .failure(Refusal(error: "ps-failed", message: "the process list (ps) failed, so no simulator can be known to be free",
                                            holders: [], unownedBooted: []))
                }
                // Selection and the lease write happen under one lock so two agents cannot take the same device.
                return try store.mutate { leases in
                    SimPlanner.observe(&leases, inUse: inUse, ttl: limits.leaseTTL, now: now)
                    leases.removeAll { $0.expiresAt <= now }
                    var released: [Lease] = []
                    // Use as last seen; the boot path below looks again before it ends an idle lease.
                    var seenInUse = inUse
                    // Their use was the lease's: the simulators of ended idle leases are free at once.
                    defer { SimHost.remember(Dictionary(released.map { ($0.id, Date.distantPast) }, uniquingKeysWith: { a, _ in a }), store: store) }
                    /// Ends idle leases once, the first time capacity runs out. Their simulators stay booted
                    /// and free, so the pick that follows can reuse one warm.
                    func releaseIdle() -> Bool {
                        guard released.isEmpty else { return false }
                        released = SimPlanner.idleLeases(leases, inUse: seenInUse, limits: limits, now: now)
                        leases.removeAll { lease in released.contains(lease) }
                        return !released.isEmpty
                    }
                    var devices = SimHost.devices()
                    var created = false
                    var device: SimDevice
                    func choose() -> Result<SimDevice?, Refusal> {
                        switch SimPlanner.pick(devices: devices, leases: leases, owner: owner, deviceType: resolved.type,
                                               runtime: resolved.runtime, limits: limits, now: now, inUse: inUse,
                                               want: flavor, flavor: Slim.state) {
                        case .reuse(let d):
                            return .success(d)
                        case .create(let name):
                            let made = SimHost.simctl("create", name, resolved.type, resolved.runtime)
                            let newID = made.output.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard made.status == 0, !newID.isEmpty else {
                                return .failure(Refusal(error: "create-failed", message: "simctl could not create \(name)", holders: [], unownedBooted: []))
                            }
                            devices = SimHost.devices()
                            guard let d = devices.first(where: { $0.udid == newID }) else {
                                return .failure(Refusal(error: "create-failed", message: "created \(name) but simctl does not list it", holders: [], unownedBooted: []))
                            }
                            created = true
                            return .success(d)
                        case .full(let holders):
                            if releaseIdle() { return .success(nil) }
                            return .failure(Refusal(error: "pool-full",
                                                    message: "all \(limits.poolMax) pooled \(deviceType) simulators are leased",
                                                    holders: holders, unownedBooted: []))
                        }
                    }
                    switch choose() {
                    case .failure(let refusal): return .failure(refusal)
                    case .success(let d?): device = d
                    case .success(nil):
                        switch choose() {
                        case .failure(let refusal): return .failure(refusal)
                        case .success(let d?): device = d
                        case .success(nil): return .failure(Refusal(error: "pool-full", message: "no pooled \(deviceType) simulator is free", holders: [], unownedBooted: []))
                        }
                    }
                    // Slim or stock is part of the request. A shut-down device in the other state is
                    // turned over now, before anyone holds it; a slim lease that boots is slimmed as
                    // it boots instead, which saves a boot.
                    let haveSlimslim = Slim.tool() != nil
                    let want: SimFlavor = flavor == .slim && !haveSlimslim ? .stock : flavor
                    if flavor == .slim, !haveSlimslim, Slim.state(device) == SimFlavor.stock.rawValue {
                        slimLog.append(.init(device: device, from: "stock", to: .slim, owner: owner,
                                             reason: "slim lease, but simslim is not installed: handed out stock", ok: false))
                    }
                    if !device.isBooted, !(boot && want == .slim),
                       !Slim.turn(device, to: want, owner: owner, reason: "\(want.rawValue) lease", timeout: limits.bootTimeout, log: slimLog) {
                        return .failure(Refusal(error: "turn-failed",
                                                message: "simslim could not turn \(device.name) \(want.rawValue); see `devdisk sim status --history \(device.name)`",
                                                holders: [], unownedBooted: []))
                    }
                    if boot, !device.isBooted {
                        var reason = SimPlanner.bootRefusal(devices: devices, memoryLevel: SimHost.memoryLevel(), limits: limits)
                        var secondLookFailed = false
                        if reason != nil {
                            // A simulator with no lease is never shut down here, however unused it looks: nobody
                            // can be asked about it, so the refusal names it and the caller decides (`reap`).
                            // Use is read again: a test may have started while this acquire waited for the lock.
                            // A failed second look releases no idle lease.
                            if let usedNow = SimHost.inUse(store: store, limits: limits) {
                                seenInUse.formUnion(usedNow)
                            } else {
                                secondLookFailed = true
                            }
                        }
                        if reason != nil, !secondLookFailed, releaseIdle() {
                            // An idle lease's simulator is already booted: take it instead of booting another.
                            if let warm = devices.first(where: { d in d.isBooted && d.isPooled && d.isAvailable
                                    && d.deviceType == resolved.type && d.runtime == resolved.runtime
                                    && !SimPlanner.active(leases, now: now).contains { $0.id == d.udid } }) {
                                device = warm
                                reason = nil
                            } else {
                                // Shut the released simulators down so the boot below fits.
                                for lease in released { SimHost.simctl("shutdown", lease.id) }
                                devices = SimHost.devices()
                                reason = SimPlanner.bootRefusal(devices: devices, memoryLevel: SimHost.memoryLevel(), limits: limits)
                            }
                        }
                        if let reason {
                            let live = SimPlanner.active(leases, now: now)
                            let booted = devices.filter(\.isBooted)
                            return .failure(Refusal(
                                error: "boot-refused", message: reason,
                                holders: live.filter { lease in booted.contains { $0.udid == lease.id } },
                                unownedBooted: booted.filter { d in !live.contains { $0.id == d.udid } }.map(\.name)))
                        }
                        if !device.isBooted {
                            // Not leased yet: a device that will not boot is reset and never handed out.
                            let booting = device
                            let booted = SimPlanner.bootWithRetry(
                                boot: {
                                    // A slim lease is slimmed as it boots; the same wait for SpringBoard
                                    // decides either way. A slim boot that failed is not handed out stock.
                                    if want == .slim, booting.runtime.contains("iOS") {
                                        guard Slim.boot(booting, owner: owner, timeout: limits.bootTimeout, log: slimLog) else {
                                            _ = SimHost.simctl("shutdown", booting.udid)
                                            return false
                                        }
                                    }
                                    return SimHost.bootAndWait(booting, timeout: limits.bootTimeout)
                                },
                                reset: { SimHost.simctl("shutdown", booting.udid); SimHost.simctl("erase", booting.udid) })
                            guard booted else {
                                let runtime = device.runtime.split(separator: ".").last.map(String.init) ?? device.runtime
                                let type = device.deviceType.split(separator: ".").last.map(String.init) ?? device.deviceType
                                return .failure(Refusal(
                                    error: "boot-failed",
                                    message: "device crash-looped at boot (runtime \(runtime), device type \(type)): \(device.name) did not bring up SpringBoard within \(formatDuration(limits.bootTimeout)), twice, the second time freshly erased; it is shut down and erased",
                                    holders: [], unownedBooted: []))
                            }
                            device.state = "Booted"
                        }
                    }
                    // A free device may still run apps from finished tests past their grace: end them,
                    // so the new holder starts clean.
                    if device.isBooted, !created {
                        for app in SimHost.runningApps(device.udid).sorted() { SimHost.simctl("terminate", device.udid, app) }
                    }
                    let expires = now.addingTimeInterval(limits.leaseTTL)
                    let id = Lease.newSimulatorID()
                    leases.removeAll { $0.kind == .simulator && $0.id == device.udid }
                    leases.append(Lease(owner: owner, kind: .simulator, id: device.udid, createdAt: now, expiresAt: expires,
                                        lease: id, lastActiveAt: now))
                    return .success(Acquired(lease: id, udid: device.udid, name: device.name, owner: owner, booted: device.isBooted,
                                             created: created, expiresAt: expires, releasedIdle: released))
                }
                }
                let queue = SimQueue(url: store.url.deletingLastPathComponent().appendingPathComponent("sim-queue.json"))
                let line = resolved.type + " " + resolved.runtime
                var outcome: Result<Acquired, Refusal>
                if let wait {
                    // Callers wait in line, first come first served, instead of polling.
                    let ticket = queue.join(line: line, owner: owner)
                    defer { queue.leave(ticket) }
                    let deadline = Date().addingTimeInterval(wait)
                    var told = false, explained = false
                    while true {
                        let ahead = queue.ahead(of: ticket)
                        if ahead.isEmpty {
                            outcome = try attempt()
                            if case .failure(let refusal) = outcome, ["pool-full", "boot-refused"].contains(refusal.error), Date() < deadline {
                                // Simulators without a lease do not free themselves: say so now, not at the end.
                                if !explained, !json, !refusal.unownedBooted.isEmpty {
                                    FileHandle.standardError.write(Data((lines(refusal) + "\n").utf8))
                                    explained = true
                                }
                            } else { break }
                        }
                        if Date() >= deadline {
                            outcome = .failure(Refusal(error: "wait-timeout", message: "waited \(formatDuration(wait)) for a \(deviceType) simulator; \(ahead.count) still ahead", holders: [], unownedBooted: []))
                            break
                        }
                        if !told && !json {
                            FileHandle.standardError.write(Data("devdisk: waiting for a \(deviceType) simulator (\(ahead.count) ahead)\n".utf8))
                            told = true
                        }
                        Thread.sleep(forTimeInterval: SimQueue.pollSeconds)
                    }
                } else if let first = queue.ahead(of: nil, line: line).first {
                    outcome = .failure(Refusal(error: "pool-full", message: "\(first.owner) and others are waiting in line for a \(deviceType) simulator; use --wait to join them", holders: [], unownedBooted: []))
                } else {
                    outcome = try attempt()
                }
                switch outcome {
                case .success(let acquired):
                    if verb == "run" {
                        FileHandle.standardError.write(Data("devdisk: running on \(acquired.name) (\(acquired.udid)), lease \(acquired.lease)\n".utf8))
                        // A renewal or release that fails turns a passing run into a failing one.
                        var leaseTrouble: [String] = []
                        var runner = SimRun(
                            udid: acquired.udid, lease: acquired.lease,
                            runningApps: { SimHost.runningApps(acquired.udid) },
                            terminate: { SimHost.simctl("terminate", acquired.udid, $0) },
                            release: { quietly { if run(["release", "--lease", acquired.lease], store: store) != 0 { leaseTrouble.append("release") } } })
                        runner.renew = { quietly { if run(["renew", "--lease", acquired.lease, "--ttl", "\(Int(limits.leaseTTL))s"], store: store) != 0 { leaseTrouble.append("renew") } } }
                        let code = runner.run(command)
                        if code == 0, !leaseTrouble.isEmpty {
                            return fail("the command passed, but the lease \(Set(leaseTrouble).sorted().joined(separator: " and ")) failed")
                        }
                        return code
                    }
                    if json { emit(acquired) } else {
                        print(acquired.udid)
                        var note = "devdisk: lease \(acquired.lease) on \(acquired.name) for \(formatDuration(limits.leaseTTL)); "
                            + "end it with `press sim release --lease \(acquired.lease)`"
                        for lease in acquired.releasedIdle {
                            note += "\ndevdisk: released idle lease \(lease.leaseID) (\(lease.owner)) to make room"
                        }
                        FileHandle.standardError.write(Data((note + "\n").utf8))
                    }
                    return 0
                case .failure(let refusal):
                    if json { emit(refusal) } else {
                        FileHandle.standardError.write(Data((lines(refusal) + "\n").utf8))
                    }
                    return 3
                }

            case "renew":
                guard leaseID != nil || owner != nil else { return fail("renew needs --lease or --owner") }
                let count: Int = try store.mutate { leases in
                    var n = 0
                    for i in leases.indices where leases[i].expiresAt > now
                        && (leaseID.map { leases[i].kind == .simulator && leases[i].leaseID == $0 } ?? (leases[i].owner == owner)) {
                        leases[i].expiresAt = now.addingTimeInterval(limits.leaseTTL)
                        if leases[i].kind == .simulator { leases[i].lastActiveAt = now }
                        n += 1
                    }
                    return n
                }
                print("renewed \(count) lease\(count == 1 ? "" : "s") for \(formatDuration(limits.leaseTTL))")
                return count > 0 ? 0 : 1

            case "release":
                guard leaseID != nil || udid != nil || owner != nil else { return fail("release needs --lease, --udid or --owner") }
                let outcome: Result<[Lease], Refusal> = try store.mutate { leases in
                    let sims = leases.filter { $0.kind == .simulator }
                    let match: [Lease]
                    if let leaseID {
                        match = sims.filter { $0.leaseID == leaseID }
                    } else if let udid {
                        match = sims.filter { $0.id == udid }
                    } else {
                        match = sims.filter { $0.owner == owner }
                        let live = SimPlanner.active(match, now: now)
                        if live.count > 1, !all {
                            return .failure(Refusal(
                                error: "several-leases",
                                message: "\(owner ?? "") holds \(live.count) simulator leases; release one with --lease, or all of them with --all",
                                holders: live, unownedBooted: []))
                        }
                    }
                    leases.removeAll { match.contains($0) }
                    return .success(match)
                }
                switch outcome {
                case .failure(let refusal):
                    if json { emit(refusal) } else {
                        var lines = ["devdisk: \(refusal.message)"]
                        for lease in refusal.holders {
                            lines.append("  lease \(lease.leaseID) on \(lease.id), \(formatDuration(lease.expiresAt.timeIntervalSince(now))) left")
                        }
                        FileHandle.standardError.write(Data((lines.joined(separator: "\n") + "\n").utf8))
                    }
                    return 2
                case .success(let released):
                    var marks: [String: Date?] = [:]
                    // Shut down and erase under the lease lock, so no acquire can take a simulator
                    // between the check that nothing holds it and the erase.
                    let lines: [String] = try store.mutate { leases in
                        // A simulator another lease still holds is left running and untouched.
                        let held = Set(SimPlanner.active(leases, now: now).map(\.id))
                        // Only a driver counts here: apps the leaseholder left behind go with the shutdown.
                        // Without the process list a driver cannot be ruled out: every simulator is left as it is.
                        let inUse = SimHost.use()?.driven
                        var lines: [String] = []
                        for lease in released {
                            let step = SimPlanner.giveBack(lease.id, leased: held, driven: inUse)
                            marks[lease.id] = .some(step.seen(now: Date(), keptBooted: keepBooted && !erase))
                            switch step {
                            case .stillLeased:
                                lines.append("released \(lease.leaseID) (\(lease.owner)); \(lease.id) is still leased, so it was left running")
                                continue
                            case .unknown:
                                lines.append("released \(lease.leaseID) (\(lease.owner)); the process list (ps) failed, so \(lease.id) was left as it is")
                                continue
                            case .stillDriven:
                                lines.append("released \(lease.leaseID) (\(lease.owner)); another process is still using \(lease.id), so it was left running with no lease; once that ends, `press sim reap --apply` shuts it down")
                                continue
                            case .free: break
                            }
                            if !keepBooted || erase { SimHost.simctl("shutdown", lease.id) }
                            if erase { SimHost.simctl("erase", lease.id) }
                            lines.append("released \(lease.leaseID) (\(lease.owner)) on \(lease.id)\(keepBooted && !erase ? "" : ", shut down")\(erase ? ", erased" : "")")
                        }
                        return lines
                    }
                    SimHost.remember(marks, store: store)
                    lines.forEach { print($0) }
                    if released.isEmpty { print("no matching lease") }
                    return 0
                }

            case "reap":
                // Without the process list no simulator can be known to be idle.
                guard let processes = SimHost.processes() else { return fail("the process list (ps) failed; nothing reaped") }
                let devices = SimHost.devices()
                guard let inUse = SimHost.inUse(store: store, limits: limits, devices: devices, psOutput: processes, now: now) else {
                    return fail("the process list (ps) failed; nothing reaped")
                }
                let (leases, idle): ([Lease], [Lease]) = try store.mutate { leases in
                    SimPlanner.observe(&leases, inUse: inUse, ttl: limits.leaseTTL, now: now)
                    let idle = SimPlanner.idleLeases(leases, inUse: inUse, limits: limits, now: now)
                    if apply {
                        leases.removeAll { $0.expiresAt <= now }
                        leases.removeAll { idle.contains($0) }
                    }
                    return (leases.filter { !idle.contains($0) }, idle)
                }
                // Their use was the lease's, so the second look below does not take them for new.
                if apply { SimHost.remember(Dictionary(idle.map { ($0.id, Date.distantPast) }, uniquingKeysWith: { a, _ in a }), store: store) }
                var actions = idle.map { lease in
                    ReapAction(udid: lease.id, name: devices.first { $0.udid == lease.id }?.name ?? lease.id, action: "release",
                               reason: "lease \(lease.leaseID) (\(lease.owner)) idle for \(formatDuration(now.timeIntervalSince(max(lease.createdAt, lease.lastActiveAt ?? lease.createdAt))))",
                               bytes: 0, residentBytes: 0, outcome: apply ? "done" : "planned")
                }
                var deviceActions = SimPlanner.reap(devices: devices, usage: SimPlanner.usage(psOutput: processes),
                                                    leases: leases, limits: limits, now: now, inUse: inUse)
                if apply {
                    // Act under the lease lock, against leases and use as they are now: an acquire may have
                    // leased a device, or a test started on one, since the plan was made.
                    try store.mutate { current in
                    let liveNow = SimPlanner.active(current, now: Date())
                    // A failed second look leaves every simulator alone.
                    let psNow = SimHost.processes()
                    let usedNow = psNow.flatMap { SimHost.inUse(store: store, limits: limits, psOutput: $0) } ?? []
                    for i in deviceActions.indices {
                        if psNow == nil || liveNow.contains(where: { $0.id == deviceActions[i].udid }) || usedNow.contains(deviceActions[i].udid) {
                            deviceActions[i].outcome = "skipped"
                            continue
                        }
                        let ok: Bool
                        if deviceActions[i].action == "shutdown" {
                            ok = SimHost.simctl("shutdown", deviceActions[i].udid).status == 0
                        } else {
                            ok = SimHost.simctl("delete", deviceActions[i].udid).status == 0
                        }
                        deviceActions[i].outcome = ok ? "done" : "failed"
                    }
                    }
                }
                actions += deviceActions
                if json { emit(actions) } else { printReap(actions, apply: apply) }
                return actions.contains { $0.outcome == "failed" } ? 1 : 0

            default:
                return fail("unknown sim command \(verb); run `press sim help`")
            }
        } catch {
            return fail("cannot save simulator leases: \(error.localizedDescription)")
        }
    }

    private static func lines(_ refusal: Refusal, now: Date = Date()) -> String {
        var lines = ["devdisk: no simulator available: \(refusal.message)"]
        for lease in refusal.holders {
            lines.append("  held by \(lease.owner) (lease \(lease.leaseID)) for another \(formatDuration(lease.expiresAt.timeIntervalSince(now))); ask them to run `press sim release --lease \(lease.leaseID)`")
        }
        if !refusal.unownedBooted.isEmpty {
            lines.append("  booted with no lease, so left alone: \(refusal.unownedBooted.joined(separator: ", ")); ask whoever may be using them, then `press sim reap` lists the unused ones and --apply shuts them down")
        }
        return lines.joined(separator: "\n")
    }

    /// Runs `body` with its standard output sent to standard error, so `sim run` leaves the
    /// command's output alone.
    private static func quietly(_ body: () -> Void) {
        fflush(stdout)
        let saved = dup(STDOUT_FILENO)
        dup2(STDERR_FILENO, STDOUT_FILENO)
        body()
        fflush(stdout)
        dup2(saved, STDOUT_FILENO)
        close(saved)
    }

    private static func emit<T: Encodable>(_ value: T) {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        if let data = try? encoder.encode(value) { print(String(decoding: data, as: UTF8.self)) }
    }

    private static func pad(_ text: String, _ width: Int) -> String {
        text.count >= width ? String(text.prefix(width)) : text + String(repeating: " ", count: width - text.count)
    }

    private static func printStatus(_ status: Status, now: Date) {
        let memory = status.memoryAvailablePercent.map { ", \($0)% of memory available" } ?? ""
        print("\(status.booted) of \(status.maxBooted) allowed simulators booted, \(formatBytes(status.residentBytes)) resident\(memory)\n")
        print("  \(pad("NAME", 34)) \(pad("STATE", 9)) \(pad("MEMORY", 8)) \(pad("PROCS", 6)) \(pad("SLIM", 5)) \(pad("UP", 7)) \(pad("DISK", 7)) \(pad("LAST USED", 10)) OWNER")
        for row in status.devices {
            let d = row.device
            let used = d.lastUsedAt.map { formatDuration(now.timeIntervalSince($0)) + " ago" } ?? "never"
            let owner = row.owner.map { "\($0) \(row.lease ?? "") (\(formatDuration((row.leaseExpiresAt ?? now).timeIntervalSince(now))) left\(row.inUse ? ", in use" : row.lastActiveAt.map { ", used \(formatDuration(now.timeIntervalSince($0))) ago" } ?? ""))" } ?? (row.inUse ? "- (in use, no lease)" : "-")
            print("  \(pad(d.name, 34)) \(pad(d.isAvailable ? d.state : "Unusable", 9)) \(pad(row.usage.map { formatBytes($0.residentBytes) } ?? "-", 8)) \(pad(row.usage.map { String($0.processes) } ?? "-", 6)) \(pad(row.slim ?? "-", 5)) \(pad(row.usage.map { formatDuration($0.bootedSeconds) } ?? "-", 7)) \(pad(formatBytes(d.dataBytes), 7)) \(pad(used, 10)) \(owner)")
        }
        print("\nMemory is summed per process, so shared pages are counted more than once.")
    }

    private static func printReap(_ actions: [ReapAction], apply: Bool) {
        if actions.isEmpty {
            print("Nothing to reap.")
            return
        }
        for a in actions {
            print("  \(pad(apply ? a.outcome : "would", 7)) \(pad(a.action, 9)) \(pad(a.name, 44)) \(a.reason)")
        }
        let disk = actions.filter { $0.action == "delete" }.reduce(Int64(0)) { $0 + $1.bytes }
        let memory = actions.filter { $0.action == "shutdown" }.reduce(Int64(0)) { $0 + $1.residentBytes }
        print("\n\(apply ? "Freed" : "Dry run: would free") about \(formatBytes(disk)) of disk and \(formatBytes(memory)) of resident memory.\(apply ? "" : " Re-run with --apply.")")
    }
}

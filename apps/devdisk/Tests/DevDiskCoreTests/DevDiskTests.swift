import XCTest
@testable import DevDiskCore

final class DevDiskTests: XCTestCase {
    private var base: URL!
    private let fm = FileManager.default

    override func setUpWithError() throws {
        let real = try XCTUnwrap(realpath(NSTemporaryDirectory(), nil))
        defer { free(real) }
        base = URL(fileURLWithPath: String(cString: real)).appendingPathComponent("devdisk-tests-\(UUID().uuidString)")
        try fm.createDirectory(at: base, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try? fm.removeItem(at: base)
    }

    /// Creates a directory holding one file, with both dated `daysOld` days in the past.
    @discardableResult
    /// A folder with one file in it. A `node_modules` gets a lockfile beside it unless `lockfile` is false.
    private func make(_ relative: String, daysOld: Int = 0, file: String = "data.bin", lockfile: Bool = true) throws -> String {
        let dir = base.appendingPathComponent(relative)
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        if lockfile, dir.lastPathComponent == "node_modules" {
            fm.createFile(atPath: dir.deletingLastPathComponent().appendingPathComponent("package-lock.json").path, contents: Data("{}".utf8))
        }
        let filePath = dir.appendingPathComponent(file).path
        fm.createFile(atPath: filePath, contents: Data(count: 8192))
        let date = Date().addingTimeInterval(-Double(daysOld) * 86400)
        try fm.setAttributes([.modificationDate: date], ofItemAtPath: filePath)
        try fm.setAttributes([.modificationDate: date], ofItemAtPath: dir.path)
        return dir.path
    }

    private func options(_ categories: Set<DevDiskCore.Category>) throws -> Options {
        var o = Options(home: base.appendingPathComponent("home"),
                        tmpDirs: [base.appendingPathComponent("tmp")],
                        roots: [base.appendingPathComponent("home/projects")],
                        categories: categories)
        o.minBytes = 0
        o.activity = Activity()
        try fm.createDirectory(at: o.home, withIntermediateDirectories: true)
        return o
    }

    func testParsing() {
        XCTAssertEqual(parseBytes("500M"), 500 << 20)
        XCTAssertEqual(parseBytes("2g"), 2 << 30)
        XCTAssertEqual(parseBytes("1024"), 1024)
        XCTAssertNil(parseBytes("lots"))
        XCTAssertEqual(parseDays("7d"), 7)
        XCTAssertNil(parseDays("-1"))
    }

    func testPressureThresholds() {
        let gb: Int64 = 1 << 30
        XCTAssertEqual(VolumeStatus.pressure(total: 1000 * gb, free: 15 * gb), "critical")
        XCTAssertEqual(VolumeStatus.pressure(total: 1000 * gb, free: 80 * gb), "low")
        XCTAssertEqual(VolumeStatus.pressure(total: 1000 * gb, free: 300 * gb), "ok")
    }

    func testArtifactsAreTieredByAgeAndMarker() throws {
        let o = try options([.artifacts])
        let old = try make("home/projects/app/node_modules", daysOld: 30)
        let fresh = try make("home/projects/web/node_modules", daysOld: 0)
        let cargo = try make("home/projects/crate/target", daysOld: 30)
        try make("home/projects/crate", file: "Cargo.toml")
        let notCargo = try make("home/projects/notes/target", daysOld: 30)

        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(old), .safe)
        XCTAssertEqual(tier(fresh), .review)
        XCTAssertEqual(tier(cargo), .safe)
        XCTAssertNil(tier(notCargo), "a folder named target without Cargo.toml is not an artifact")
        XCTAssertTrue(findings.allSatisfy { $0.bytes > 0 })
    }

    func testTmpEntriesBecomeSafeOnlyWhenOld() throws {
        let o = try options([.tmp])
        let old = try make("tmp/review-clone", daysOld: 10)
        let fresh = try make("tmp/active-clone", daysOld: 0)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == old }?.tier, .safe)
        XCTAssertEqual(findings.first { $0.path == fresh }?.tier, .review)
    }

    func testDeviceSupportKeepsNewestPerDevice() throws {
        let o = try options([.xcode])
        let support = "home/Library/Developer/Xcode/iOS DeviceSupport/"
        let older = try make(support + "iPhone18,1 27.0 (24A437)", daysOld: 40)
        let newer = try make(support + "iPhone18,1 27.0.1 (24A446)", daysOld: 5)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == older }?.tier, .safe)
        XCTAssertEqual(findings.first { $0.path == newer }?.tier, .info)
    }

    func testCleanIsDryRunUntilApplied() throws {
        let o = try options([.artifacts])
        let old = try make("home/projects/app/node_modules", daysOld: 30)
        let fresh = try make("home/projects/web/node_modules", daysOld: 0)
        let findings = Scanner.scan(o).findings

        var request = CleanRequest()
        request.categories = [.artifacts]
        let dry = Cleaner.clean(findings, request, options: o)
        XCTAssertEqual(dry.map(\.path), [old], "review-tier findings are not selected without allowReview")
        XCTAssertEqual(dry.first?.outcome, "would-remove")
        XCTAssertTrue(fm.fileExists(atPath: old))

        request.apply = true
        XCTAssertEqual(Cleaner.clean(findings, request, options: o).first?.outcome, "removed")
        XCTAssertFalse(fm.fileExists(atPath: old))
        XCTAssertTrue(fm.fileExists(atPath: fresh))

        request.paths = [fresh]
        request.categories = []
        request.allowReview = true
        XCTAssertEqual(Cleaner.clean(findings, request, options: o).first?.outcome, "removed")
        XCTAssertFalse(fm.fileExists(atPath: fresh))
    }

    func testCleanIgnoresPathsThatAreNotFindings() throws {
        let o = try options([.artifacts])
        let precious = try make("home/projects/app/src")
        var request = CleanRequest()
        request.paths = [precious]
        request.allowReview = true
        request.apply = true
        XCTAssertEqual(Cleaner.clean(Scanner.scan(o).findings, request, options: o).map(\.outcome), ["skipped"])
        XCTAssertTrue(fm.fileExists(atPath: precious))
    }

    func testDeleteRefusedOutsideHomeAndTmp() throws {
        let o = try options([])
        let outside = Finding(category: .caches, path: "/usr/local/lib", tier: .safe, reason: "", action: .delete)
        XCTAssertNotNil(Cleaner.refusal(outside, o))
        let home = Finding(category: .caches, path: o.home.path, tier: .safe, reason: "", action: .delete)
        XCTAssertNotNil(Cleaner.refusal(home, o))
        let inside = Finding(category: .caches, path: o.home.path + "/.npm/_cacache", tier: .safe, reason: "", action: .delete)
        XCTAssertNil(Cleaner.refusal(inside, o))
    }

    func testTotalsCountNestedFindingsOnce() {
        let parent = Finding(category: .worktrees, path: "/r/wt", bytes: 100, tier: .review, reason: "", action: .delete)
        let child = Finding(category: .artifacts, path: "/r/wt/node_modules", bytes: 60, tier: .safe, reason: "", action: .delete)
        let other = Finding(category: .artifacts, path: "/r/wt2/node_modules", bytes: 5, tier: .safe, reason: "", action: .delete)
        XCTAssertEqual(Scanner.totals([parent, child, other]), ["review": 100, "safe": 5])
    }

    // MARK: Simulators

    private func device(_ name: String, _ udid: String, state: String = "Shutdown", type: String = "T.iPhone-18-Pro",
                        available: Bool = true, lastUsedHoursAgo: Double? = nil) -> SimDevice {
        SimDevice(udid: udid, name: name, state: state, runtime: "R.iOS-27-0", deviceType: type, isAvailable: available,
                  dataBytes: 1 << 30, lastUsedAt: lastUsedHoursAgo.map { Date().addingTimeInterval(-$0 * 3600) })
    }

    private func lease(_ owner: String, _ udid: String, hours: Double = 4) -> Lease {
        Lease(owner: owner, kind: .simulator, id: udid, createdAt: Date(), expiresAt: Date().addingTimeInterval(hours * 3600))
    }

    /// A lease asks for slim or stock. acquire prefers a free device already in that state,
    /// turns over only a shut-down one, never a booted one, and logs every turn.
    func testALeaseGetsTheSlimOrStockItAskedFor() throws {
        let root = base.appendingPathComponent("overrides").path
        let saved = Slim.overrideRoot
        Slim.overrideRoot = root
        defer { Slim.overrideRoot = saved }
        func setState(_ udid: String, slim: Bool) {
            let folder = root + "/com.apple.CoreSimulator.SimDevice.\(udid)"
            try? fm.createDirectory(atPath: folder, withIntermediateDirectories: true)
            let entries = Dictionary(uniqueKeysWithValues: (0..<(slim ? 150 : 0)).map { ("com.apple.d\($0)", true) })
            let data = try! PropertyListSerialization.data(fromPropertyList: entries, format: .xml, options: 0)
            try! data.write(to: URL(fileURLWithPath: folder + "/disabled.plist"))
        }
        // simslim stand-in: `on` writes a slim override store, `off` a stock one.
        var calls: [[String]] = []
        let simslim: Slim.Runner = { arguments, _ in
            calls.append(arguments)
            setState(arguments[1], slim: arguments[0] == "on")
            return 0
        }
        let log = SlimLog(url: base.appendingPathComponent("sim-slim.log"))
        let slim = device("devdisk-iPhone-18-Pro-1", "U1")
        let stock = device("devdisk-iPhone-18-Pro-2", "U2")
        setState("U1", slim: true)
        setState("U2", slim: false)

        // A stock lease on a slim device ends up stock; a slim lease on a stock device ends up slim.
        XCTAssertTrue(Slim.turn(slim, to: .stock, owner: "gate", reason: "stock lease", timeout: 60, log: log, run: simslim))
        XCTAssertEqual(Slim.state(slim), "stock")
        XCTAssertEqual(calls.last?.prefix(2), ["off", "U1"])
        XCTAssertTrue(calls.last?.contains("--preserve-boot-state") ?? false, "left shut down")
        XCTAssertTrue(Slim.turn(stock, to: .slim, owner: "taupe", reason: "slim lease", timeout: 60, log: log, run: simslim))
        XCTAssertEqual(Slim.state(stock), "slim")
        XCTAssertEqual(calls.last?.prefix(2), ["on", "U2"])

        // Already in the wanted state: nothing runs, nothing is logged.
        let before = calls.count
        XCTAssertTrue(Slim.turn(stock, to: .slim, owner: "taupe", reason: "slim lease", timeout: 60, log: log, run: simslim))
        XCTAssertEqual(calls.count, before)

        // A booted device is never turned, whatever is asked.
        var running = slim
        running.state = "Booted"
        XCTAssertFalse(Slim.turn(running, to: .slim, owner: "x", reason: "slim lease", timeout: 60, log: log, run: simslim))
        XCTAssertEqual(calls.count, before)
        XCTAssertEqual(Slim.state(slim), "stock")

        // The log: device, from, to, owner, reason; by name or UDID.
        let entries = log.entries()
        XCTAssertEqual(entries.map { "\($0.name) \($0.from)->\($0.to) \($0.owner) \($0.reason) \($0.ok)" }, [
            "devdisk-iPhone-18-Pro-1 slim->stock gate stock lease true",
            "devdisk-iPhone-18-Pro-2 stock->slim taupe slim lease true",
        ])
        XCTAssertEqual(log.entries(for: "devdisk-iphone-18-pro-1").count, 1)
        XCTAssertEqual(log.entries(for: "U2").map(\.to), ["slim"])

        // pick prefers a free device already in the wanted state, booted first, and never hands out
        // a booted one in the other state.
        var limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        limits.poolMax = 3
        let flavors = ["A": "slim", "B": "stock", "C": "stock"]
        let a = device("devdisk-iPhone-18-Pro-1", "A", state: "Booted")
        let b = device("devdisk-iPhone-18-Pro-2", "B")
        let c = device("devdisk-iPhone-18-Pro-3", "C", state: "Booted")
        func pick(_ devices: [SimDevice], _ want: SimFlavor) -> String {
            switch SimPlanner.pick(devices: devices, leases: [], owner: "me", deviceType: "T.iPhone-18-Pro", runtime: "R.iOS-27-0",
                                   limits: limits, now: Date(), want: want, flavor: { flavors[$0.udid] }) {
            case .reuse(let d): return d.udid
            case .create(let name): return "create " + name
            case .full: return "full"
            }
        }
        XCTAssertEqual(pick([a, b, c], .stock), "C", "booted and stock")
        XCTAssertEqual(pick([a, b], .stock), "B", "shut down and stock before turning anything")
        XCTAssertEqual(pick([a, b, c], .slim), "A")
        XCTAssertEqual(pick([b, c], .slim), "B", "a shut-down stock device can be turned; the booted one cannot")
        XCTAssertEqual(pick([a], .stock), "create devdisk-iPhone-18-Pro-2", "the only free device is booted slim: make one")
        limits.poolMax = 1
        XCTAssertEqual(pick([a], .stock), "full", "or wait, at the cap")
    }

    func testPickReusesPoolBeforeCreating() {
        var limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        limits.poolMax = 2
        let now = Date()
        let pick = { (devices: [SimDevice], leases: [Lease]) in
            SimPlanner.pick(devices: devices, leases: leases, owner: "me", deviceType: "T.iPhone-18-Pro",
                            runtime: "R.iOS-27-0", limits: limits, now: now)
        }
        let mine = device("My iPhone", "U0")
        let one = device("devdisk-iPhone-18-Pro-1", "U1")
        let two = device("devdisk-iPhone-18-Pro-2", "U2", state: "Booted")

        XCTAssertEqual(pick([mine], []), .create(name: "devdisk-iPhone-18-Pro-1"), "devices devdisk did not create are never handed out")
        XCTAssertEqual(pick([mine, one, two], []), .reuse(two), "a warm device is preferred")
        XCTAssertEqual(pick([one, two], [lease("other", "U2")]), .reuse(one))
        XCTAssertEqual(pick([one, two], [lease("me", "U1")]), .reuse(two),
                       "an owner that already holds a device gets another one, never the same")
        if case .full(let holders) = pick([one, two], [lease("a", "U1"), lease("b", "U2")]) {
            XCTAssertEqual(holders.map(\.owner), ["a", "b"])
        } else {
            XCTFail("a fully leased pool at its cap must report its holders")
        }
        XCTAssertEqual(pick([one, two], [lease("a", "U1", hours: -1), lease("b", "U2")]), .reuse(one), "expired leases free the device")
    }

    func testBootRefusedOverLimits() {
        var limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        XCTAssertEqual(limits.maxBooted, 2)
        limits.minFreePercent = 20
        let booted = [device("a", "U1", state: "Booted"), device("b", "U2", state: "Booted")]
        XCTAssertNotNil(SimPlanner.bootRefusal(devices: booted, memoryLevel: 80, limits: limits))
        XCTAssertNotNil(SimPlanner.bootRefusal(devices: [booted[0]], memoryLevel: 10, limits: limits))
        XCTAssertNil(SimPlanner.bootRefusal(devices: [booted[0]], memoryLevel: 50, limits: limits))
    }

    func testReapPlan() {
        let limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        let devices = [
            device("iPhone 18 Pro", "IDLE", state: "Booted"),
            device("devdisk-iPhone-18-Pro-1", "LEASED", state: "Booted"),
            device("Fresh", "FRESH", state: "Booted"),
            device("App-Temp-abc", "OLDTEMP", lastUsedHoursAgo: 48),
            device("App-Temp-def", "NEWTEMP", lastUsedHoursAgo: 2),
            device("Template Phone", "NOTTEMP", lastUsedHoursAgo: 900),
            device("Orphan", "DEAD", available: false),
        ]
        let old = SimUsage(residentBytes: 5_000_000_000, processes: 300, bootedSeconds: 700_000)
        let fresh = SimUsage(residentBytes: 5_000_000_000, processes: 300, bootedSeconds: 600)
        let usage: [String: SimUsage] = ["IDLE": old, "LEASED": old, "FRESH": fresh]
        let plan = SimPlanner.reap(devices: devices, usage: usage, leases: [lease("me", "LEASED")], limits: limits, now: Date())
        let planned: [String] = plan.map { "\($0.udid):\($0.action)" }.sorted()
        XCTAssertEqual(planned, ["DEAD:delete", "IDLE:shutdown", "OLDTEMP:delete"])
    }

    func testProcessTreeAttribution() {
        let ps = """
            1     0   100 30-00:00:00 /sbin/launchd
          200     1  2048 08-05:36:06 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/093C6346-A281-4C2E-8D6F-A6E10BDEB4CE/data/var/run/launchd_bootstrap.plist
          201   200  1024    01:00:00 /path/SpringBoard.app/SpringBoard
          202   201  1024       05:00 /path/My App.app/My App --flag
          300     1  4096    00:10:00 /Applications/Safari.app/Contents/MacOS/Safari
        """
        let usage = SimPlanner.usage(psOutput: ps)
        XCTAssertEqual(usage.count, 1)
        let sim = usage["093C6346-A281-4C2E-8D6F-A6E10BDEB4CE"]
        XCTAssertEqual(sim?.processes, 3)
        XCTAssertEqual(sim?.residentBytes, 4096 * 1024)
        XCTAssertEqual(sim?.bootedSeconds, 711_366)
    }

    func testLeaseLengthsComeFromTheEnvironment() {
        let plain = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        XCTAssertEqual(plain.leaseTTL, 3600, "a lease lasts an hour by default")
        XCTAssertEqual(plain.leaseIdle, 1200)
        let set = SimLimits(memoryBytes: 64 << 30,
                            environment: ["DEVDISK_SIM_TTL": "45m", "DEVDISK_SIM_IDLE": "10m", "DEVDISK_MAX_BOOTED": "5"], conf: nil)
        XCTAssertEqual(set.leaseTTL, 2700)
        XCTAssertEqual(set.leaseIdle, 600)
        XCTAssertEqual(set.maxBooted, 5)
        let junk = SimLimits(memoryBytes: 64 << 30, environment: ["DEVDISK_SIM_TTL": "soon", "DEVDISK_MAX_BOOTED": "0"], conf: nil)
        XCTAssertEqual(junk.leaseTTL, 3600, "an unreadable value falls back to the default")
        XCTAssertEqual(junk.maxBooted, 2)

        // One cap for press and devdisk: machine.conf wins over the environment, which press strips.
        let conf = "# limits\ndisk_floor_gb = 20\nsim_max_booted = 3   # swap filled at 5\n"
        XCTAssertEqual(MachineConf.value("sim_max_booted", text: conf), "3")
        XCTAssertEqual(MachineConf.value("disk_floor_gb", text: conf), "20")
        XCTAssertNil(MachineConf.value("cleaner", text: conf))
        XCTAssertEqual(SimLimits(memoryBytes: 64 << 30, environment: ["DEVDISK_MAX_BOOTED": "5"],
                                 conf: MachineConf.value("sim_max_booted", text: conf)).maxBooted, 3)
        XCTAssertEqual(SimLimits(memoryBytes: 64 << 30, environment: [:], conf: "3").maxBooted, 3, "the same with press's clean environment")
        XCTAssertEqual(SimLimits(memoryBytes: 64 << 30, environment: ["DEVDISK_MAX_BOOTED": "5"], conf: "0").maxBooted, 5,
                       "an unusable conf value falls back")
    }

    /// A boot counts only once SpringBoard runs inside that device; a device that crash-loops is
    /// reset and tried once more, fresh, and is never left booted half-way.
    func testBootNeedsSpringBoardAndRetriesOnceFresh() {
        let up = "093C6346-A281-4C2E-8D6F-A6E10BDEB4CE", stuck = "0D25B934-5894-4F31-8D92-AA8AB62E7BB0"
        let ps = """
          200     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(up)/data/var/run/launchd_bootstrap.plist
          201   200  1024    01:00:00 /Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/System/Library/CoreServices/SpringBoard.app/SpringBoard
          300     1  2048       11:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(stuck)/data/var/run/launchd_bootstrap.plist
          301   300  1024       00:05 /Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/usr/libexec/intelligencetasksd
        """
        XCTAssertTrue(SimPlanner.springBoardRunning(udid: up, psOutput: ps))
        XCTAssertFalse(SimPlanner.springBoardRunning(udid: stuck, psOutput: ps), "another device's SpringBoard does not count")

        var boots = 0, resets = 0
        XCTAssertTrue(SimPlanner.bootWithRetry(boot: { boots += 1; return boots == 2 }, reset: { resets += 1 }))
        XCTAssertEqual([boots, resets], [2, 1], "one fresh retry after a reset")
        boots = 0; resets = 0
        XCTAssertFalse(SimPlanner.bootWithRetry(boot: { boots += 1; return false }, reset: { resets += 1 }))
        XCTAssertEqual([boots, resets], [2, 2], "two tries at most, and reset after the last, so nothing stays booted")
    }

    /// The empty skeleton a deleted simulator leaves is safe after a day; anything else in the
    /// device set is not this rule's.
    /// The mini listed 8 "Unusable" devices left on a removed runtime, about 17.5 MB each.
    func testUnusableSimulatorsAreSafeAndListedWhateverTheirSize() throws {
        let gone: [String: Any] = ["udid": "AAAA", "isAvailable": false, "state": "Shutdown",
                                   "availabilityError": "runtime profile not found"]
        XCTAssertTrue(Rules.unusableDevice(gone, leased: []))
        XCTAssertFalse(Rules.unusableDevice(gone, leased: ["AAAA"]), "a lease keeps it")
        var booted = gone
        booted["state"] = "Booted"
        XCTAssertFalse(Rules.unusableDevice(booted, leased: []), "a booted one is in use")
        var fine = gone
        fine["isAvailable"] = true
        XCTAssertFalse(Rules.unusableDevice(fine, leased: []))

        let folder = try make("home/Library/Developer/CoreSimulator/Devices/AAAA")
        let finding = Finding(category: .simulators, path: folder, bytes: 17_500_000, tier: .safe,
                              reason: "simulator iPhone 15 (iOS-17-5) " + Rules.unusableDeviceReason,
                              action: .command(["xcrun", "simctl", "delete", "AAAA"]))
        XCTAssertTrue(Rules.listedWhateverSize(finding), "17.5 MB is under the size minimum, but simctl shows them all")
        var other = finding
        other.reason = "simulator iPhone 15 (iOS-17-5) unused for 40 days"
        XCTAssertFalse(Rules.listedWhateverSize(other))
        if case .command(let argv) = finding.action { XCTAssertEqual(argv, ["xcrun", "simctl", "delete", "AAAA"], "that device only") }

        var o = try options([.simulators])
        o.pins = Pins.load(o, environment: ["SIM_CHECKOUT": folder])
        XCTAssertNotEqual(Protection.apply([finding], o, activity: Activity()).first?.tier, .safe, "a pin naming it keeps it")
        o.pins = Pins.load(o, environment: [:])
        XCTAssertEqual(Protection.apply([finding], o, activity: Activity()).first?.tier, .safe)
    }

    func testLeftoverBrowserCopiesAreSafeUnlessTheirBrowserRuns() {
        let now = Date(timeIntervalSince1970: 2_000_000_000)
        let ps = "  02:00:05 /Applications/Brave Browser.app/Contents/MacOS/Brave Browser --headless=new\n 03:00:00 /usr/bin/ssh x\n"
        let starts = Rules.appStarts(psOutput: ps, now: now)
        XCTAssertEqual(starts.count, 1)
        func tier(_ ago: TimeInterval, _ starts: [Date]?) -> Tier {
            Rules.browserClone("/x/X/com.brave.Browser.code_sign_clone/code_sign_clone.a", born: now.addingTimeInterval(-ago), starts: starts, now: now).tier
        }
        XCTAssertEqual(tier(7200, starts), .info, "made as the running browser started")
        XCTAssertEqual(tier(10_800, starts), .safe, "its browser is gone")
        XCTAssertEqual(tier(600, starts), .info, "made within the hour")
        XCTAssertEqual(tier(10_800, nil), .info, "with no process list nothing is known to be unused")
    }

    func testIdleStockSimulatorsAreSafeToEraseAndNothingElse() {
        let now = Date(timeIntervalSince1970: 2_000_000_000)
        let iso = ISO8601DateFormatter()
        let stock: Set<String> = ["iPhone Duo", "iPhone 18 Pro"]
        let duo: [String: Any] = ["udid": "D", "name": "iPhone Duo", "state": "Shutdown", "isAvailable": true,
                                  "lastUsedAt": iso.string(from: now.addingTimeInterval(-26 * 3600))]
        XCTAssertTrue(Rules.idleStockDevice(duo, stock: stock, leased: [], driven: [], seen: [:], now: now))
        XCTAssertFalse(Rules.idleStockDevice(duo, stock: stock, leased: ["D"], driven: [], seen: [:], now: now), "a lease keeps it")
        XCTAssertFalse(Rules.idleStockDevice(duo, stock: stock, leased: [], driven: ["D"], seen: [:], now: now), "driven now")
        XCTAssertFalse(Rules.idleStockDevice(duo, stock: stock, leased: [], driven: [], seen: ["D": now.addingTimeInterval(-3600)], now: now),
                       "seen driven within the day, though simctl's lastUsedAt is older")
        XCTAssertTrue(Rules.idleStockDevice(duo, stock: stock, leased: [], driven: [], seen: ["D": now.addingTimeInterval(-25 * 3600)], now: now))
        var recent = duo
        recent["lastUsedAt"] = iso.string(from: now.addingTimeInterval(-23 * 3600))
        XCTAssertFalse(Rules.idleStockDevice(recent, stock: stock, leased: [], driven: [], seen: [:], now: now), "used within the day")
        var booted = duo
        booted["state"] = "Booted"
        XCTAssertFalse(Rules.idleStockDevice(booted, stock: stock, leased: [], driven: [], seen: [:], now: now))
        var own = duo
        own["name"] = "Taupe iPhone"
        XCTAssertFalse(Rules.idleStockDevice(own, stock: stock, leased: [], driven: [], seen: [:], now: now), "a project's own simulator is not stock")
        var never = duo
        never["lastUsedAt"] = nil
        XCTAssertTrue(Rules.idleStockDevice(never, stock: stock, leased: [], driven: [], seen: [:], now: now), "never used")
    }

    func testALeasedOrRecentlyDrivenPoolDeviceIsNeverErased() {
        let now = Date(timeIntervalSince1970: 2_000_000_000)
        let iso = ISO8601DateFormatter()
        let idle: TimeInterval = 2 * 3600
        let pool: [String: Any] = ["udid": "P", "name": SimPlanner.poolPrefix + "iPhone-18-Pro-1", "state": "Shutdown",
                                   "dataPathSize": NSNumber(value: 4_000_000_000),
                                   "lastUsedAt": iso.string(from: now.addingTimeInterval(-3 * 3600))]
        XCTAssertTrue(Rules.idlePoolDevice(pool, leased: [], driven: [], seen: [:], now: now, idle: idle))
        XCTAssertFalse(Rules.idlePoolDevice(pool, leased: ["P"], driven: [], seen: [:], now: now, idle: idle), "leased")
        XCTAssertFalse(Rules.idlePoolDevice(pool, leased: [], driven: ["P"], seen: [:], now: now, idle: idle), "driven now")
        XCTAssertFalse(Rules.idlePoolDevice(pool, leased: [], driven: [], seen: ["P": now.addingTimeInterval(-600)], now: now, idle: idle),
                       "driven ten minutes ago without a lease")
        var recent = pool
        recent["lastUsedAt"] = iso.string(from: now.addingTimeInterval(-1800))
        XCTAssertFalse(Rules.idlePoolDevice(recent, leased: [], driven: [], seen: [:], now: now, idle: idle), "used within the idle time")
        var booted = pool
        booted["state"] = "Booted"
        XCTAssertFalse(Rules.idlePoolDevice(booted, leased: [], driven: [], seen: [:], now: now, idle: idle))
        var empty = pool
        empty["dataPathSize"] = nil
        XCTAssertFalse(Rules.idlePoolDevice(empty, leased: [], driven: [], seen: [:], now: now, idle: idle))
        empty["dataPathSize"] = NSNumber(value: 0)
        XCTAssertFalse(Rules.idlePoolDevice(empty, leased: [], driven: [], seen: [:], now: now, idle: idle), "nothing to free")
    }

    func testUnreadableSimulatorLeasesBlockMutation() throws {
        let store = LeaseStore(url: base.appendingPathComponent("leases.json"))
        try Data("broken".utf8).write(to: store.url)
        XCTAssertThrowsError(try store.mutate { _ in XCTFail("cannot assume an empty lease store") })
    }

    func testOrphanDeviceFolderOnlyWhenEmptyUnknownAndOld() throws {
        let devices = base.appendingPathComponent("Devices").path
        let old = Date().addingTimeInterval(-3 * 86400)
        func skeleton(_ udid: String, days: Bool = true) throws -> String {
            let path = devices + "/" + udid
            for sub in ["data/Containers/Data/Application", "data/Containers/Shared/AppGroup"] {
                try fm.createDirectory(atPath: path + "/" + sub, withIntermediateDirectories: true)
            }
            if days {
                for item in [path] + (fm.subpaths(atPath: path) ?? []).map({ path + "/" + $0 }) {
                    try fm.setAttributes([.modificationDate: old], ofItemAtPath: item)
                }
            }
            return path
        }
        let orphan = try skeleton("5A5C74D5-248B-48EC-BA62-B33C71179750")
        let known = try skeleton("173264FC-8ECA-4915-8D11-E97ACE9B0361")
        let fresh = try skeleton("3D4A3F07-4D63-46D5-AED0-D9C34FE28B9F", days: false)
        let withPlist = try skeleton("55CD005E-EE77-4DE4-A02C-8D2FDC0DFFAC")
        fm.createFile(atPath: withPlist + "/device.plist", contents: Data())
        let withFile = try skeleton("B17399FE-1733-4748-B798-361370840239")
        fm.createFile(atPath: withFile + "/data/Containers/Data/Application/note", contents: Data("x".utf8))
        try fm.setAttributes([.modificationDate: old], ofItemAtPath: withFile + "/data/Containers/Data/Application/note")
        let set: Set<String> = ["173264FC-8ECA-4915-8D11-E97ACE9B0361"]
        let now = Date()
        let found = Rules.orphanDeviceFolder(orphan, known: set, now: now)
        XCTAssertEqual(found?.tier, .safe)
        XCTAssertEqual(found?.action, .delete)
        for path in [known, fresh, withPlist, withFile, devices + "/device_set.plist"] {
            XCTAssertNil(Rules.orphanDeviceFolder(path, known: set, now: now), path)
        }
    }

    func testActivitySeesTestsAppsAndToolsButNotTheRuntime() {
        let busy = "093C6346-A281-4C2E-8D6F-A6E10BDEB4CE", runner = "11111111-2222-3333-4444-555555555555"
        let named = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE", quiet = "99999999-8888-7777-6666-555555555555"
        let ps = """
            1     0   100 30-00:00:00 /sbin/launchd
          200     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(busy)/data/var/run/launchd_bootstrap.plist
          201   200  1024    01:00:00 /Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/System/Library/CoreServices/SpringBoard.app/SpringBoard
          202   200  1024       05:00 /Users/x/Library/Developer/CoreSimulator/Devices/\(busy)/data/Containers/Bundle/Application/F00/Taupe.app/Taupe --uitesting
          300     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(runner)/data/var/run/launchd_bootstrap.plist
          301   300  1024       02:00 /Users/x/Library/Developer/CoreSimulator/Devices/\(runner)/data/Library/Something/TaupeUITests-Runner XCTRunner
          400     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(named)/data/var/run/launchd_bootstrap.plist
          401   400  1024    01:00:00 /Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/Applications/MobileCal.app/MobileCal
          500     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(quiet)/data/var/run/launchd_bootstrap.plist
          501   500  1024    01:00:00 /Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/Applications/Spotlight.app/Spotlight
          600     1  4096    00:03:00 /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild test -destination id=\(named)
          601     1  4096    00:03:00 /opt/homebrew/bin/devdisk sim release --udid \(quiet)
          602     1  4096    00:03:00 /bin/zsh -c echo \(quiet)
        """
        XCTAssertEqual(SimPlanner.use(psOutput: ps).all, [busy, runner, named],
                       "stock apps, devdisk itself and a shell that merely mentions a UDID are not use")
    }

    func testLeftoverWidgetsAndPanelWatchersAreNotUseSoReapReclaimsThem() {
        // Seen 6 Dec 2026: three pooled simulators booted with no lease, held only by a Taupe widget
        // extension left running after its tests, and a Claude simulator panel's notifyutil watcher.
        let widget = "173264FC-8ECA-4915-8D11-E97ACE9B0361", watched = "B17399FE-1733-4748-B798-361370840239"
        let leased = "722265F7-33EB-44C6-A90D-40E62E355422"
        let ps = """
          100     1  2048    02:14:49 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(widget)/data/var/run/launchd_bootstrap.plist
          101   100  1024    02:14:23 /Users/x/Library/Developer/CoreSimulator/Devices/\(widget)/data/Containers/Bundle/Application/7D5/Taupe.app/PlugIns/TaupeWidgets.appex/TaupeWidgets -BSServiceDomains {}
          200     1  2048    01:14:32 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(watched)/data/var/run/launchd_bootstrap.plist
          201  1327  1024    01:09:40 /Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/bin/simctl spawn \(watched) notifyutil -v -w com.apple.backboardd.orientation
          300     1  2048    02:43:51 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(leased)/data/var/run/launchd_bootstrap.plist
          301   300  1024       57:20 /Users/x/Library/Developer/CoreSimulator/Devices/\(leased)/data/Containers/Bundle/Application/CF3/Taupe.app/Taupe
        """
        let inUse = SimPlanner.use(psOutput: ps).all
        XCTAssertEqual(inUse, [leased], "a leftover widget extension and a notifyutil watcher are not use")
        let tricky = ps + """

          400     1  4096       03:00 /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild test -scheme spawn -testPlan notifyutil -destination id=\(watched)
          102   100  1024       01:00 /Users/x/Library/Developer/CoreSimulator/Devices/\(widget)/data/Containers/Bundle/Application/7D5/Taupe.app/Taupe --fixture /tmp/W.appex/Info.plist
        """
        XCTAssertEqual(SimPlanner.use(psOutput: tricky).all, [leased, watched, widget],
                       "an xcodebuild whose arguments look like a watcher, and an app whose arguments name an .appex, are use")

        let now = Date()
        func booted(_ name: String, _ udid: String) -> SimDevice {
            SimDevice(udid: udid, name: name, state: "Booted", runtime: "R", deviceType: "T", isAvailable: true, dataBytes: 0, lastUsedAt: nil)
        }
        let devices = [booted("devdisk-iPhone-18-Pro-1", widget), booted("devdisk-iPhone-17-Pro-1", watched),
                       booted("devdisk-iPhone-18-Pro-3", leased), booted("iPhone 18 Pro", "MINE")]
        let leases = [Lease(owner: "taupe-queue", kind: .simulator, id: leased, createdAt: now, expiresAt: now.addingTimeInterval(3600))]
        let limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        let usage = SimPlanner.usage(psOutput: ps)
        let reaped = SimPlanner.reap(devices: devices, usage: usage, leases: leases, limits: limits, now: now, inUse: inUse)
        XCTAssertEqual(reaped.map(\.udid), [widget, watched], "reap shuts unleased pooled devices down after the lease idle time")
        // With nothing using it, a device is still never taken while its lease is live.
        XCTAssertEqual(SimPlanner.reap(devices: devices, usage: usage, leases: leases, limits: limits, now: now).map(\.udid), [widget, watched])
    }

    func testIdleLeasesCountFromLastUse() {
        var limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        limits.leaseIdle = 1200
        let now = Date()
        func sim(_ id: String, age: Double, lastActive: Double? = nil) -> Lease {
            Lease(owner: "o", kind: .simulator, id: id, createdAt: now.addingTimeInterval(-age), expiresAt: now.addingTimeInterval(3600),
                  lease: "sim-\(id)", lastActiveAt: lastActive.map { now.addingTimeInterval(-$0) })
        }
        var leases = [sim("OLD", age: 1800), sim("NEW", age: 300), sim("USED", age: 1800, lastActive: 300),
                      sim("BUSY", age: 1800), sim("SEEN", age: 1800)]
        XCTAssertEqual(SimPlanner.idleLeases(leases, inUse: ["BUSY"], limits: limits, now: now).map(\.id), ["OLD", "SEEN"])
        SimPlanner.observe(&leases, inUse: ["SEEN"], ttl: 3600, now: now)
        XCTAssertEqual(SimPlanner.idleLeases(leases, inUse: [], limits: limits, now: now).map(\.id), ["OLD", "BUSY"],
                       "a lease seen in use counts its idle time from that moment")
        let older = Lease(owner: "o", kind: .simulator, id: "UDID-1", createdAt: now, expiresAt: now.addingTimeInterval(60))
        XCTAssertEqual(older.leaseID, "UDID-1", "a lease written before lease ids answers to its UDID")
    }

    func testADeviceInUseIsNeverHandedToAnotherRun() {
        // A test queue leased U1 an hour ago; its UI tests are still running when its lease ends.
        let limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        let now = Date()
        let one = device("devdisk-iPhone-18-Pro-1", "U1", state: "Booted")
        let two = device("devdisk-iPhone-18-Pro-2", "U2")
        let xcodebuild = "1 1 100 01:00:00 launchd_sim /Users/me/Library/Developer/CoreSimulator/Devices/U1-000000000000000000000000000000000/data/var/run/launchd_bootstrap.plist\n"
            + "2 99 100 59:00 /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild test -destination id=U1-000000000000000000000000000000000\n"
        let udid = "U1-000000000000000000000000000000000"
        let inUse = SimPlanner.use(psOutput: xcodebuild).all
        XCTAssertEqual(inUse, [udid])
        var leases = [Lease(owner: "taupe-queue", kind: .simulator, id: udid, createdAt: now.addingTimeInterval(-3700),
                            expiresAt: now.addingTimeInterval(-100), lease: "sim-q")]
        SimPlanner.observe(&leases, inUse: inUse, ttl: limits.leaseTTL, now: now)
        leases.removeAll { $0.expiresAt <= now }
        XCTAssertEqual(leases.map(\.leaseID), ["sim-q"], "a lease past its end is renewed while its device is in use")
        XCTAssertTrue(SimPlanner.idleLeases(leases, inUse: inUse, limits: limits, now: now).isEmpty)

        // Even with no lease left at all, the device something is using stays out of the pool.
        let busy = SimDevice(udid: udid, name: one.name, state: "Booted", runtime: one.runtime, deviceType: one.deviceType,
                             isAvailable: true, dataBytes: 0, lastUsedAt: nil)
        XCTAssertEqual(SimPlanner.pick(devices: [busy, two], leases: [], owner: "tawny-r4", deviceType: "T.iPhone-18-Pro",
                                       runtime: "R.iOS-27-0", limits: limits, now: now, inUse: inUse), .reuse(two))
        let usage = [udid: SimUsage(residentBytes: 1, processes: 1, bootedSeconds: 700_000)]
        XCTAssertTrue(SimPlanner.reap(devices: [busy], usage: usage, leases: [], limits: limits, now: now, inUse: inUse).isEmpty,
                      "a device in use is never shut down")
    }

    /// 7 Dec: Taupe's queue ran UI tests on pool devices with no lease, one short xcodebuild per
    /// test, and `sim run` handed one of them to Tawny between two runs. Then the queue stopped,
    /// leaving Taupe.app running in three devices with nothing driving them.
    func testUnleasedUseHoldsADeviceThroughGapsAndLeftoversOnlyForTheGrace() {
        let byName = "AAAAAAAA-0000-0000-0000-000000000001", gap = "AAAAAAAA-0000-0000-0000-000000000003"
        let names = [byName: "devdisk-iPhone-18-Pro-1", gap: "devdisk-iPhone-18-Pro-3",
                     "AAAAAAAA-0000-0000-0000-000000000010": "devdisk-iPhone-18-Pro-10"]
        let launchd = { (pid: Int, udid: String) in
            "\(pid) 1 2048 01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(udid)/data/var/run/launchd_bootstrap.plist\n" }
        let app = { (pid: Int, ppid: Int, udid: String, bundle: String) in
            "\(pid) \(ppid) 1024 02:00 /Users/x/Library/Developer/CoreSimulator/Devices/\(udid)/data/Containers/Bundle/Application/F/\(bundle)\n" }
        let running = launchd(100, byName) + launchd(300, gap)
            + "900 1 4096 00:11 /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild test-without-building -destination platform=iOS Simulator,name=devdisk-iPhone-18-Pro-1\n"
            + app(301, 300, gap, "TaupeUITests-Runner.app/TaupeUITests-Runner") + app(302, 300, gap, "Taupe.app/Taupe --uitesting")
        var use = SimPlanner.use(psOutput: running, names: names)
        XCTAssertEqual(use.driven, [byName, gap], "named by its name on the Mac, or a runner inside it")
        XCTAssertFalse(SimPlanner.use(psOutput: running.replacingOccurrences(of: "Pro-1\n", with: "Pro-10\n"), names: names)
                        .driven.contains(byName), "devdisk-iPhone-18-Pro-10 is not devdisk-iPhone-18-Pro-1")

        let limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        let t0 = Date()
        var seen: [String: Date] = [:]
        XCTAssertEqual(SimPlanner.inUse(use, leased: [], seen: &seen, now: t0, grace: limits.strayGrace), [byName, gap])

        // Between two queue runs nothing names or runs in either device.
        let between = launchd(100, byName) + launchd(300, gap)
        use = SimPlanner.use(psOutput: between, names: names)
        XCTAssertTrue(use.all.isEmpty)
        let inGap = SimPlanner.inUse(use, leased: [], seen: &seen, now: t0.addingTimeInterval(20), grace: limits.strayGrace)
        XCTAssertEqual(inGap, [byName, gap], "recently driven devices stay in use through the gap")
        func free(_ verdict: Set<String>) -> [String] {
            let devices = [byName, gap].map { SimDevice(udid: $0, name: names[$0]!, state: "Booted", runtime: "R", deviceType: "T",
                                                        isAvailable: true, dataBytes: 0, lastUsedAt: nil) }
            if case .reuse(let d) = SimPlanner.pick(devices: devices, leases: [], owner: "tawny", deviceType: "T", runtime: "R",
                                                    limits: limits, now: t0, inUse: verdict) { return [d.udid] }
            return []
        }
        XCTAssertEqual(free(inGap), [], "so acquire hands neither out")

        // The queue stops; Taupe.app is left running in the gap device, nothing drives it.
        let leftover = between + app(302, 300, gap, "Taupe.app/Taupe --uitesting")
        use = SimPlanner.use(psOutput: leftover, names: names)
        XCTAssertEqual(use.apps, [gap])
        XCTAssertTrue(use.driven.isEmpty)
        let at10 = SimPlanner.inUse(use, leased: [], seen: &seen, now: t0.addingTimeInterval(600), grace: limits.strayGrace)
        XCTAssertEqual(at10, [byName, gap], "within the grace both stay")
        let at16 = SimPlanner.inUse(use, leased: [], seen: &seen, now: t0.addingTimeInterval(960), grace: limits.strayGrace)
        XCTAssertEqual(at16, [], "15 minutes with no driver: a leftover app alone no longer holds it")
        XCTAssertEqual(free(at16), [byName], "both are free to acquire again")
        XCTAssertNotNil(seen[gap], "the record stays while the leftover runs, so the grace never restarts")
        XCTAssertNotNil(seen[byName], "and while the device is booted")
        _ = SimPlanner.inUse(SimUse(), leased: [], seen: &seen, now: t0.addingTimeInterval(961), grace: limits.strayGrace)
        XCTAssertTrue(seen.isEmpty, "a device that is shut down has no record")

        // Apps seen for the first time get the whole grace; a lease's own apps are its use.
        var fresh: [String: Date] = [:]
        XCTAssertEqual(SimPlanner.inUse(use, leased: [], seen: &fresh, now: t0, grace: 900), [byName, gap])
        XCTAssertEqual(SimPlanner.inUse(use, leased: [gap], seen: &fresh, now: t0.addingTimeInterval(5000), grace: 900), [gap])
        XCTAssertNil(fresh[gap], "a leased device keeps no unleased record")
    }

    /// 26 Dec: Taupe's check ended its lease while a log recorder still ran in the simulator, so
    /// `release` left it running and forgot it was used. 58 seconds later another session's
    /// acquire found it with no lease and no record, and shut it down.
    func testASimulatorLeftRunningAtReleaseKeepsItsGrace() {
        let udid = "173264FC-8ECA-4915-8D11-E97ACE9B0361"
        let launchd = "100 1 2048 17:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/\(udid)/data/var/run/launchd_bootstrap.plist\n"
        let recorder = "200 1 1024 16:00 /Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/bin/simctl spawn \(udid) log stream --level debug\n"
        let limits = SimLimits(memoryBytes: 64 << 30, environment: [:], conf: nil)
        let end = Date()
        let driven = SimPlanner.use(psOutput: launchd + recorder).driven
        XCTAssertEqual(SimPlanner.giveBack(udid, leased: [], driven: driven), .stillDriven)
        XCTAssertEqual(SimPlanner.giveBack(udid, leased: [udid], driven: driven), .stillLeased)
        XCTAssertEqual(SimPlanner.giveBack(udid, leased: [], driven: nil), .unknown)
        XCTAssertEqual(SimPlanner.giveBack(udid, leased: [], driven: []), .free)
        XCTAssertEqual(SimPlanner.GiveBack.unknown.seen(now: end, keptBooted: false), end)
        XCTAssertNil(SimPlanner.GiveBack.free.seen(now: end, keptBooted: false))

        // The recorder is gone too; the simulator is booted and nothing shows who had it.
        let idle = SimPlanner.use(psOutput: launchd)
        XCTAssertEqual(idle.booted, [udid])
        XCTAssertTrue(idle.all.isEmpty)
        let device = SimDevice(udid: udid, name: "devdisk-iPhone-18-Pro-1", state: "Booted", runtime: "R", deviceType: "T",
                               isAvailable: true, dataBytes: 0, lastUsedAt: nil)
        func reaped(_ inUse: Set<String>, _ now: Date) -> [String] {
            SimPlanner.reap(devices: [device], usage: [udid: SimUsage(residentBytes: 1, processes: 1, bootedSeconds: 7200)],
                            leases: [], limits: limits, now: now, inUse: inUse).map(\.udid)
        }
        // With the record release now leaves, and with none at all (a run that was killed, or one
        // that booted the simulator without a lease), the first look keeps it.
        let record = SimPlanner.GiveBack.stillDriven.seen(now: end, keptBooted: false)!
        for start in [[udid: record], [:]] {
            var seen = start
            let soon = end.addingTimeInterval(58)
            let first = SimPlanner.inUse(idle, leased: [], seen: &seen, now: soon, grace: limits.strayGrace)
            XCTAssertEqual(first, [udid])
            XCTAssertEqual(reaped(first, soon), [])
            if case .reuse = SimPlanner.pick(devices: [device], leases: [], owner: "stockpea", deviceType: "T", runtime: "R",
                                             limits: limits, now: soon, inUse: first) { XCTFail("nor is it handed to someone else") }
            let later = soon.addingTimeInterval(901)
            let after = SimPlanner.inUse(idle, leased: [], seen: &seen, now: later, grace: limits.strayGrace)
            XCTAssertEqual(reaped(after, later), [udid], "unused for the whole grace, reap may shut it down")
        }
        // Kept booted on purpose: free for the next acquire at once.
        var kept = [udid: SimPlanner.GiveBack.free.seen(now: end, keptBooted: true)!]
        XCTAssertEqual(SimPlanner.inUse(idle, leased: [], seen: &kept, now: end, grace: limits.strayGrace), [])
    }

    func testWaitersForASimulatorAreServedInOrder() throws {
        let queue = SimQueue(url: base.appendingPathComponent("state/sim-queue.json"))
        let line = "T.iPhone-18-Pro R.iOS-27-0"
        let first = queue.join(line: line, owner: "tawny")
        let second = queue.join(line: line, owner: "fawn")
        let other = queue.join(line: "T.iPad R.iOS-27-0", owner: "sepia")
        XCTAssertEqual(queue.ahead(of: first), [])
        XCTAssertEqual(queue.ahead(of: second).map(\.owner), ["tawny"])
        XCTAssertEqual(queue.ahead(of: other), [], "each device type and runtime has its own line")
        XCTAssertEqual(queue.ahead(of: nil, line: line).map(\.owner), ["tawny", "fawn"], "a caller without --wait sees the line")
        // A waiter whose process ended leaves the line by itself.
        let gone = Process()
        gone.executableURL = URL(fileURLWithPath: "/usr/bin/true")
        try gone.run()
        gone.waitUntilExit()
        let ghost = queue.join(line: line, owner: "ghost", pid: gone.processIdentifier)
        queue.leave(first)
        XCTAssertEqual(queue.ahead(of: second), [])
        XCTAssertFalse(queue.ahead(of: nil, line: line).contains(ghost))
    }

    func testReleaseByLeaseLeavesTheOwnersOtherLease() throws {
        let store = LeaseStore(url: base.appendingPathComponent("state/leases.json"))
        let now = Date()
        try store.mutate { leases in
            leases.append(Lease(owner: "fawn", kind: .simulator, id: "U1", createdAt: now, expiresAt: now.addingTimeInterval(3600), lease: "sim-a"))
            leases.append(Lease(owner: "fawn", kind: .simulator, id: "U2", createdAt: now, expiresAt: now.addingTimeInterval(3600), lease: "sim-b"))
        }
        XCTAssertEqual(SimCommand.run(["release", "--owner", "fawn", "--keep-booted"], store: store), 2,
                       "an owner-wide release refuses while the owner holds several simulators")
        XCTAssertEqual(store.read().count, 2)
        XCTAssertEqual(SimCommand.run(["renew", "--lease", "sim-b", "--ttl", "2h"], store: store), 0)
        let renewed = try XCTUnwrap(store.read().first { $0.lease == "sim-b" })
        XCTAssertGreaterThan(renewed.expiresAt, now.addingTimeInterval(7000))
        XCTAssertNotNil(renewed.lastActiveAt, "renewing counts as use")
        let other = try XCTUnwrap(store.read().first { $0.lease == "sim-a" })
        XCTAssertEqual(other.expiresAt.timeIntervalSince(now), 3600, accuracy: 1, "renew --lease touches one lease")
        XCTAssertNil(other.lastActiveAt)
        XCTAssertEqual(SimCommand.run(["release", "--lease", "sim-a", "--keep-booted"], store: store), 0)
        XCTAssertEqual(store.read().compactMap(\.lease), ["sim-b"])
        XCTAssertEqual(SimCommand.run(["release", "--owner", "fawn", "--keep-booted"], store: store), 0, "one lease left: --owner ends it")
        XCTAssertTrue(store.read().isEmpty)
        XCTAssertEqual(SimCommand.run(["renew", "--lease", "sim-a"], store: store), 1, "renewing an ended lease fails")
    }

    func testALeaseThatCannotBeSavedIsAnError() throws {
        let folder = base.appendingPathComponent("state-readonly")
        try fm.createDirectory(at: folder, withIntermediateDirectories: true)
        let store = LeaseStore(url: folder.appendingPathComponent("leases.json"))
        try fm.setAttributes([.posixPermissions: 0o500], ofItemAtPath: folder.path)
        defer { try? fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: folder.path) }
        XCTAssertThrowsError(try store.mutate { $0.append(self.lease("me", "U1")) })
        XCTAssertTrue(store.read().isEmpty)
    }

    func testAToolKilledByASignalDoesNotLookLikeExitOne() {
        // lsof exit 1 is an ordinary run; SIGHUP (signal 1) must not pass for it.
        XCTAssertEqual(Shell.run("/bin/sh", ["-c", "echo partial; kill -HUP $$"]).status, 129)
        XCTAssertEqual(Shell.run("/bin/sh", ["-c", "exit 1"]).status, 1)
    }

    func testNothingIsRemovedWhenRunningProcessesCannotBeListed() throws {
        var o = try options([.tmp])
        o.activity = Activity(unreadable: "the process list (ps) failed")
        let old = try make("tmp/old-scratch", daysOld: 30)
        let finding = Scanner.scan(o).findings.first { $0.path == old }
        XCTAssertEqual(finding?.tier, .info, finding?.reason ?? "")
        XCTAssertEqual(finding?.action, Action.none, "not even --allow-review can take it")
        let store = try claimStore(o)
        let fresh = try make("tmp/fresh-build")
        _ = try Claims.claim([fresh], kind: .build, holder: "devdisk:ps", ttl: 3600, store: store)
        let results = try Claims.finish(owner: "ps", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(results.map(\.outcome), ["kept"])
        XCTAssertTrue(fm.fileExists(atPath: fresh))
    }

    func testLeaseStoreRoundTrip() throws {
        let store = LeaseStore(url: base.appendingPathComponent("state/leases.json"))
        XCTAssertTrue(store.read().isEmpty)
        try store.mutate { $0.append(self.lease("me", "U1")) }
        XCTAssertEqual(store.read().map(\.owner), ["me"])
        try store.mutate { $0.removeAll() }
        XCTAssertTrue(store.read().isEmpty)
        XCTAssertEqual(parseDuration("30m"), 1800)
        XCTAssertEqual(parseDuration("1d"), 86400)
        XCTAssertNil(parseDuration("soon"))
    }

    // MARK: Measuring

    private func du(_ path: String) -> Int64 {
        let pipe = Pipe()
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/du")
        process.arguments = ["-sk", "-x", path]
        process.standardOutput = pipe
        try? process.run()
        let text = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        process.waitUntilExit()
        return (Int64(text.split(separator: "\t").first ?? "") ?? -1) * 1024
    }

    func testWalkerMatchesDuAndCountsHardLinksOnce() throws {
        let root = try make("tree/a/b/c")
        try make("tree/a/b/c/deep/deeper")
        try make("tree/a/sibling", file: "file with spaces and ünïcode.bin")
        let big = root + "/big.bin"
        fm.createFile(atPath: big, contents: Data(count: 3 << 20))
        try fm.linkItem(atPath: big, toPath: root + "/hardlink.bin")
        try fm.createSymbolicLink(atPath: root + "/link-out", withDestinationPath: "/usr")
        // An empty file and a directory with enough entries to need more than one name table row.
        fm.createFile(atPath: root + "/empty", contents: nil)
        for i in 0..<600 { fm.createFile(atPath: root + "/n\(i)", contents: Data(count: 100)) }

        let tree = base.appendingPathComponent("tree").path
        let watchPath = tree + "/a/b"
        let measured = Walker.measure(tree, watch: [watchPath])
        // du also counts the blocks of directories themselves; allow for that, nothing more.
        XCTAssertEqual(Double(measured.total), Double(du(tree)), accuracy: 64 * 1024)
        XCTAssertEqual(Double(measured.watched[watchPath] ?? -1), Double(du(watchPath)), accuracy: 64 * 1024)
        XCTAssertGreaterThan(measured.total, 3 << 20)
        XCTAssertLessThan(measured.total, 7 << 20, "the hard link must not be counted twice (that would be over 8 MB)")
        XCTAssertEqual(Walker.measure(tree + "/missing"), Walker.Measurement())
        XCTAssertGreaterThanOrEqual(Walker.measure(big).total, 3 << 20, "a plain file is measured directly")
    }

    func testSizerMeasuresNestedPathsInOnePass() throws {
        let outer = try make("nest/outer")
        let inner = try make("nest/outer/node_modules")
        fm.createFile(atPath: inner + "/blob", contents: Data(count: 2 << 20))
        let other = try make("nest/other")
        let sizes = Sizer.sizes([outer, inner, other])
        XCTAssertEqual(Set(sizes.keys), [outer, inner, other])
        XCTAssertGreaterThan(sizes[inner] ?? 0, 2 << 20)
        XCTAssertGreaterThanOrEqual(sizes[outer] ?? 0, sizes[inner] ?? 0)
    }

    func testSizeCacheReusesUntilPathChanges() throws {
        var o = try options([.artifacts])
        o.sizeCache = base.appendingPathComponent("state/sizes.json")
        let modules = try make("home/projects/app/node_modules", daysOld: 30)
        fm.createFile(atPath: modules + "/blob", contents: Data(count: 12 << 20))
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-30 * 86400)], ofItemAtPath: modules)

        XCTAssertEqual(Scanner.scan(o).sizesFromCache, 0)
        let second = Scanner.scan(o)
        XCTAssertEqual(second.sizesFromCache, 1)
        XCTAssertGreaterThan(second.findings.first?.bytes ?? 0, 12 << 20)

        fm.createFile(atPath: modules + "/new-entry", contents: Data(count: 1))
        XCTAssertEqual(Scanner.scan(o).sizesFromCache, 0, "a changed folder is measured again")
    }

    // MARK: Protection

    func testRunningBuildsKeepTheirCachesAndOutput() throws {
        var o = try options([.artifacts, .caches])
        let registry = try make("home/.cargo/registry", daysOld: 90)
        let target = try make("home/projects/crate/target", daysOld: 30)
        try make("home/projects/crate", file: "Cargo.toml")
        let modules = try make("home/projects/app/node_modules", daysOld: 30)
        let tier = { (o: Options, path: String) in Scanner.scan(o).findings.first { $0.path == path }?.tier }

        XCTAssertEqual(tier(o, registry), .safe)
        XCTAssertEqual(tier(o, target), .safe)

        o.activity = Activity(commands: ["/Users/x/.cargo/bin/cargo build --offline"])
        XCTAssertEqual(tier(o, registry), .review, "the registry is not safe while cargo runs anywhere")
        XCTAssertEqual(tier(o, modules), .safe, "an unrelated project is unaffected")

        o.activity = Activity(workingDirectories: [base.appendingPathComponent("home/projects/crate/src").path])
        XCTAssertEqual(tier(o, target), .review, "a process working in the project protects its build output")
        XCTAssertEqual(tier(o, registry), .safe)

        o.activity = Activity(commands: ["rustc --crate-name x -L dependency=\(target)/debug/deps"])
        XCTAssertEqual(tier(o, target), .review, "a compiler naming the folder protects it")
    }

    func testScheduledJobsKeepTheirProjectsBuildOutput() throws {
        var o = try options([.artifacts])
        let modules = try make("home/projects/pipeline/app/node_modules", daysOld: 60)
        let other = try make("home/projects/idle/node_modules", daysOld: 60)
        let agents = base.appendingPathComponent("home/Library/LaunchAgents")
        try fm.createDirectory(at: agents, withIntermediateDirectories: true)
        let job: [String: Any] = ["Label": "x.pipeline", "ProgramArguments": ["/bin/zsh", "-lc", "cd ~/projects/pipeline/jobs && bun run pull.ts"]]
        try PropertyListSerialization.data(fromPropertyList: job, format: .xml, options: 0)
            .write(to: agents.appendingPathComponent("x.pipeline.plist"))
        o.activity = Activity(scheduled: Activity.scheduledPaths(home: o.home))
        let found = Scanner.scan(o).findings
        XCTAssertEqual(found.first { $0.path == modules }?.tier, .review, "a timer job elsewhere in the project protects it")
        XCTAssertEqual(found.first { $0.path == other }?.tier, .safe)
    }

    func testOpenClawTiers() throws {
        let o = try options([.agents, .artifacts])
        let claw = "home/.openclaw"
        let oldBackup = try make("\(claw)/backups/update-20261001", daysOld: 40)
        let newBackup = try make("\(claw)/backups/repair-20261112", daysOld: 2)
        let oldTmp = try make("\(claw)/tmp/playwright-artifacts-AbC123", daysOld: 20)
        let newTmp = try make("\(claw)/tmp/sandbox-xYz789", daysOld: 1)
        let liveTmp = try make("\(claw)/tmp/node-compile-cache", daysOld: 20)
        let current = try make("\(claw)/runtime/2026.11.1-release", daysOld: 10)
        let previous = try make("\(claw)/runtime/2026.10.10-release", daysOld: 12)
        let spent = try make("\(claw)/runtime/2026.10.8-release", daysOld: 30)
        try fm.createSymbolicLink(atPath: base.path + "/\(claw)/runtime/current", withDestinationPath: "2026.11.1-release")
        try fm.createSymbolicLink(atPath: base.path + "/\(claw)/runtime/previous", withDestinationPath: previous)
        let profile = try make("\(claw)/browser/imported/user-data", daysOld: 50)
        let state = try make("\(claw)/agents/main/agent", daysOld: 0, file: "openclaw-agent.sqlite.pre-startup-migration-1.bak")
        let keys = try make("home/projects/chain/target/deploy", daysOld: 60, file: "program-keypair.json")
        try make("home/projects/chain", file: "Cargo.toml")

        let found = Scanner.scan(o).findings
        let tier = { (path: String) in found.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(oldBackup), .review)
        XCTAssertEqual(tier(newBackup), .info)
        XCTAssertEqual(tier(oldTmp), .safe)
        XCTAssertEqual(tier(newTmp), .review)
        XCTAssertNil(tier(liveTmp), "live scratch folders are never offered")
        XCTAssertEqual(tier(current), .info)
        XCTAssertEqual(tier(previous), .info)
        XCTAssertEqual(tier(spent), .safe)
        XCTAssertEqual(tier((profile as NSString).deletingLastPathComponent), .review)
        XCTAssertEqual(tier(state + "/openclaw-agent.sqlite.pre-startup-migration-1.bak"), .info)
        XCTAssertEqual(tier((keys as NSString).deletingLastPathComponent), .review, "a target folder with program keypairs is not regenerable")
    }

    func testAWorktreeGoesOnlyWhenNothingGitHoldsWouldBeLost() throws {
        let repo = base.appendingPathComponent("home/projects/pushed").path
        let remote = base.appendingPathComponent("pushed.git").path
        try fm.createDirectory(atPath: repo, withIntermediateDirectories: true)
        try fm.createDirectory(atPath: remote, withIntermediateDirectories: true)
        git("init", "-q", "--bare", in: remote)
        git("init", "-q", "-b", "main", in: repo)
        git("remote", "add", "origin", remote, in: repo)
        let write = { (dir: String, name: String, text: String) in
            try? text.write(toFile: dir + "/" + name, atomically: true, encoding: .utf8)
        }
        let commit = { (dir: String, message: String) in
            self.git("add", "-A", in: dir)
            self.git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", message, in: dir)
        }
        write(repo, "a.txt", "one\n")
        write(repo, ".gitignore", "ignored/\n")
        commit(repo, "c")
        git("push", "-q", "origin", "main", in: repo)
        git("fetch", "-q", "origin", in: repo)
        let wt = base.appendingPathComponent("tmp/r9-codex").path
        git("worktree", "add", "-q", "--detach", wt, in: repo)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .clean)

        // Any change is kept, even one already pushed elsewhere: no comparison, no --force.
        write(wt, "a.txt", "two\n")
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .unsaved("uncommitted changes or untracked files"))
        let other = base.appendingPathComponent("elsewhere").path
        git("clone", "-q", remote, other, in: base.path)
        write(other, "a.txt", "two\n")
        commit(other, "same")
        git("push", "-q", "origin", "HEAD:refs/heads/feature", in: other)
        git("fetch", "-q", "origin", in: repo)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .unsaved("uncommitted changes or untracked files"))
        XCTAssertFalse(Rules.removeWorktree(wt, repo: repo).ok)
        XCTAssertTrue(fm.fileExists(atPath: wt + "/a.txt"))
        git("checkout", "-q", "--", "a.txt", in: wt)

        // Files git was told not to look at: kept.
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            git("update-index", flag, "a.txt", in: wt)
            write(wt, "a.txt", "hidden\n")
            XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo),
                           .unsaved("files marked assume-unchanged or skip-worktree"), flag)
            git("update-index", flag.replacingOccurrences(of: "--", with: "--no-"), "a.txt", in: wt)
            git("checkout", "-q", "--", "a.txt", in: wt)
        }

        // An ignored folder holding a repository: kept, since git worktree remove would take it.
        try fm.createDirectory(atPath: wt + "/ignored/clone", withIntermediateDirectories: true)
        git("init", "-q", in: wt + "/ignored/clone")
        guard case .unsaved(let nested) = Rules.worktreeState(worktree: wt, repo: repo) else { return XCTFail("ignored clone") }
        XCTAssertTrue(nested.contains("holds a git repository"), nested)
        try fm.removeItem(atPath: wt + "/ignored")

        // A commit HEAD pointed at before, now only in the worktree's reflog: kept.
        write(wt, "b.txt", "lost?\n")
        commit(wt, "detached work")
        git("checkout", "-q", "--detach", "main", in: wt)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .unsaved("commits that are neither merged nor pushed"))
        git("push", "-q", "origin", "HEAD@{1}:refs/heads/saved", in: wt)
        git("fetch", "-q", "origin", in: repo)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .clean, "once pushed, nothing is lost")

        // An ignored file (a .env) may be the only copy: kept. .DS_Store is not.
        write(wt, "ignored-note.env", "SECRET=1\n")
        try "ignored/\n*.env\n.DS_Store\n".write(toFile: repo + "/.git/info/exclude", atomically: true, encoding: .utf8)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .unsaved("ignored files, such as ignored-note.env"))
        try fm.removeItem(atPath: wt + "/ignored-note.env")
        write(wt, ".DS_Store", "x")
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .clean)

        // A repository made inside a tracked folder whose files are unchanged: kept.
        try fm.createDirectory(atPath: wt + "/src", withIntermediateDirectories: true)
        write(wt + "/src", "main.c", "int main;\n")
        commit(wt, "src")
        git("push", "-q", "origin", "HEAD:refs/heads/src", in: wt)
        git("fetch", "-q", "origin", in: repo)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .clean)
        git("init", "-q", in: wt + "/src")
        guard case .unsaved(let inner) = Rules.worktreeState(worktree: wt, repo: repo) else { return XCTFail("inner repository") }
        XCTAssertTrue(inner.contains("holds a git repository"), inner)
        try fm.removeItem(atPath: wt + "/src/.git")

        // A commit held only by a ref private to this worktree: kept.
        write(wt, "c.txt", "private\n")
        commit(wt, "private")
        git("update-ref", "refs/worktree/keep", "HEAD", in: wt)
        git("checkout", "-q", "--detach", "HEAD~1", in: wt)
        git("reflog", "expire", "--expire=now", "--all", in: wt)
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo), .unsaved("commits that are neither merged nor pushed"))
        git("update-ref", "-d", "refs/worktree/keep", in: wt)

        // A filter the repository names never runs while devdisk looks.
        let marker = base.appendingPathComponent("filter-ran").path
        try "*.txt filter=probe\n".write(toFile: repo + "/.git/info/attributes", atomically: true, encoding: .utf8)
        git("config", "filter.probe.clean", "sh -c 'touch \(marker); cat'", in: repo)
        git("config", "filter.probe.process", "sh -c 'touch \(marker)'", in: repo)
        write(wt, "a.txt", "one\n")
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(5)], ofItemAtPath: wt + "/a.txt")
        guard case .unsaved(let filtered) = Rules.worktreeState(worktree: wt, repo: repo) else { return XCTFail("filtered files") }
        XCTAssertTrue(filtered.contains("filter program"), filtered)
        XCTAssertFalse(Rules.removeWorktree(wt, repo: repo).ok)
        XCTAssertTrue(Cleaner.trackedDeletions([CleanResult(path: wt + "/gone", bytes: 1, tier: .safe, outcome: "removed", detail: "")]).isEmpty)
        XCTAssertFalse(fm.fileExists(atPath: marker), "no filter program ran")
        try fm.removeItem(atPath: repo + "/.git/info/attributes")
        git("config", "--unset", "filter.probe.clean", in: repo)
        git("config", "--unset", "filter.probe.process", in: repo)

        // A driver named like an attribute state ("unset") is caught by its name.
        try "*.txt filter=unset\n".write(toFile: repo + "/.git/info/attributes", atomically: true, encoding: .utf8)
        git("config", "filter.unset.clean", "sh -c 'touch \(marker); cat'", in: repo)
        write(wt, "a.txt", "one\n")
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(9)], ofItemAtPath: wt + "/a.txt")
        XCTAssertEqual(Rules.worktreeState(worktree: wt, repo: repo),
                       .unsaved("a filter driver named unset, which devdisk never runs"))
        XCTAssertFalse(fm.fileExists(atPath: marker), "no filter program ran")
        try fm.removeItem(atPath: repo + "/.git/info/attributes")
        git("config", "--unset", "filter.unset.clean", in: repo)

        // Out of time: kept.
        XCTAssertNotEqual(Rules.worktreeState(worktree: wt, repo: repo, budget: 0), .clean)

        // Removal asks again, never forces.
        let removed = Rules.removeWorktree(wt, repo: repo)
        XCTAssertTrue(removed.ok, removed.detail)
        XCTAssertFalse(fm.fileExists(atPath: wt))
    }

    func testReleaseDropsTheClaimAndNeverRemovesFiles() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        let folder = try make("tmp/ablation", file: "transcript.jsonl")
        _ = try Claims.claim([folder], kind: .scratch, holder: "devdisk:eval", ttl: 3600, store: store)
        XCTAssertNotEqual(ClaimCommand.run("release", [folder, "--owner", "eval", "--apply"], store: store), 0,
                          "release refuses --apply: removing is finish's")
        XCTAssertEqual(Claims.live(store).count, 1)
        XCTAssertEqual(ClaimCommand.run("release", [folder, "--owner", "eval"], store: store), 0)
        XCTAssertTrue(fm.fileExists(atPath: folder + "/transcript.jsonl"), "the files stay")
        XCTAssertTrue(Claims.live(store).isEmpty, "the claim is gone")
    }

    func testAClaimWhoseFolderIsGoneIsReportedStale() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        let kept = try make("tmp/kept", file: "a")
        let removed = try make("tmp/removed-by-a-session", file: "a")
        _ = try Claims.claim([kept, removed], kind: .worktree, holder: "devdisk:sess#id=1", ttl: 3600, store: store)
        XCTAssertTrue(Claims.gone(store).isEmpty)
        try fm.removeItem(atPath: removed)
        XCTAssertEqual(Claims.gone(store).flatMap(\.paths), [removed], "only the claim whose folder went")
        XCTAssertEqual(Claims.goneLines(store).count, 2)
        XCTAssertTrue(Claims.goneLines(store)[1].hasSuffix("claimed by sess"), Claims.goneLines(store)[1])
        // finish ends a claim whose folder is gone, and leaves the other.
        _ = ClaimCommand.run("finish", [removed, "--owner", "sess", "--apply"], store: store)
        XCTAssertTrue(Claims.gone(store).isEmpty, "the stale claim ended")
        XCTAssertEqual(Claims.live(store).flatMap(\.paths), [kept])
    }

    func testFinishRemovesOnlyTheFolderThatWasClaimed() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let claimed = try make("tmp/claimed-build")
        _ = try Claims.claim([claimed], kind: .build, holder: "devdisk:id", ttl: 3600, store: store)
        // The claimed folder moves away and another takes its place.
        try fm.moveItem(atPath: claimed, toPath: claimed + "-moved")
        try make("tmp/claimed-build", file: "someone-elses.txt")
        let results = try Claims.finish(owner: "id", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(results.map(\.outcome), ["kept"], results.map(\.detail).joined(separator: "; "))
        XCTAssertTrue(fm.fileExists(atPath: claimed + "/someone-elses.txt"))

        // A symbolic link is never claimed as build or scratch.
        let link = base.appendingPathComponent("tmp/fresh-link").path
        try fm.createSymbolicLink(atPath: link, withDestinationPath: claimed + "-moved")
        XCTAssertThrowsError(try Claims.claim([link], kind: .scratch, holder: "devdisk:id", ttl: 3600, store: store))
    }

    func testNothingGitCanSeeIsBuildOrScratchOrCleaned() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = try make("tmp/checkout", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        try "out/\n".write(toFile: repo + "/.gitignore", atomically: true, encoding: .utf8)
        // New, unignored source in a checkout is the only copy of that work.
        let source = try make("tmp/checkout/src-new", file: "edit.swift")
        XCTAssertNotNil(Rules.gitSees(source))
        XCTAssertThrowsError(try Claims.claim([source], kind: .scratch, holder: "devdisk:g", ttl: 3600, store: store))
        let out = try make("tmp/checkout/out", file: "a.o")
        XCTAssertNil(Rules.gitSees(out), "ignored build output is not git's")
        // An object directory outside any repository (an alternate) is a store too.
        let objects = try make("tmp/alt-objects")
        try fm.createDirectory(atPath: objects + "/pack", withIntermediateDirectories: true)
        try fm.createDirectory(atPath: objects + "/info", withIntermediateDirectories: true)
        let fan = try make("tmp/alt-objects/ab")
        XCTAssertNotNil(Rules.gitSees(fan))
        XCTAssertNotNil(Rules.gitSees(objects))
        // Reached through a link into .git/objects.
        let link = base.appendingPathComponent("tmp/objects-link").path
        try fm.createSymbolicLink(atPath: link, withDestinationPath: repo + "/.git/objects")
        try fm.createDirectory(atPath: repo + "/.git/objects/cd", withIntermediateDirectories: true)
        XCTAssertNotNil(Rules.gitSees(link + "/cd"))

        // clean keeps an old scratch clone in a temp folder.
        let clone = try make("tmp/old-clone", daysOld: 30)
        git("init", "-q", in: clone)
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-30 * 86400)], ofItemAtPath: clone)
        var request = CleanRequest()
        request.categories = [.tmp]
        request.paths = [clone]
        request.allowReview = true
        request.apply = true
        let results = Cleaner.clean(Scanner.scan(o).findings, request, options: o)
        XCTAssertFalse(results.contains { $0.path == clone && $0.outcome == "removed" })
        XCTAssertTrue(fm.fileExists(atPath: clone + "/.git"))
    }

    // MARK: Split folders, pressroom, volume

    private func git(_ args: String..., in dir: String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/git")
        p.arguments = ["-C", dir] + args
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try? p.run()
        p.waitUntilExit()
    }

    func testReleaseOutputIsSplitAndReceiptsStay() throws {
        let o = try options([.artifacts])
        let app = base.appendingPathComponent("home/projects/app").path
        let oldArchive = try make("home/projects/app/build/releases/1.0-1/App.xcarchive", daysOld: 40)
        let newArchive = try make("home/projects/app/build/releases/1.1-2/App.xcarchive", daysOld: 35)
        let receipts = try make("home/projects/app/build/releases/1.0-1", file: "upload.json")
        let review = try make("home/projects/app/build/reviews/2026-10-01-search", daysOld: 40)
        let formatter = DateFormatter()
        formatter.dateFormat = "yyyy-MM-dd"
        let recentName = formatter.string(from: Date().addingTimeInterval(-5 * 86400))
        let olderName = formatter.string(from: Date().addingTimeInterval(-20 * 86400))
        let recent = try make("home/projects/app/build/reviews/\(recentName)-player", daysOld: 2)
        let touched = try make("home/projects/app/build/reviews/\(olderName)-search", daysOld: 2)
        try "build/\n".write(toFile: app + "/.gitignore", atomically: true, encoding: .utf8)
        git("init", "-q", in: app)

        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(app + "/build"), .info)
        XCTAssertEqual(tier(app + "/build/releases"), .info)
        XCTAssertEqual(tier(oldArchive), .safe)
        XCTAssertEqual(tier(newArchive), .review, "the newest archive of an app is kept even when old")
        XCTAssertEqual(tier(review), .safe, "a review folder is kept for 14 days")
        XCTAssertEqual(tier(recent), .review, "a review dated 5 days ago stays")
        XCTAssertEqual(tier(touched), .safe, "a review dated 20 days ago is old, even if it changed since")
        XCTAssertNil(tier(receipts), "a release folder holding receipts is never offered")
        var all = CleanRequest()
        all.categories = Set(DevDiskCore.Category.allCases)
        let chosen = Cleaner.select(findings, all).map(\.path)
        XCTAssertEqual(Set(chosen), [oldArchive, review, touched], "a safe clean takes the old archive and old reviews, nothing beside them")
    }

    func testUploadReceiptDecidesArchive() throws {
        let o = try options([.artifacts])
        let app = base.appendingPathComponent("home/projects/app").path
        let processed = try make("home/projects/app/build/releases/2.0-5/ios/App.xcarchive", daysOld: 1)
        let pending = try make("home/projects/app/build/releases/2.0-6/ios/App.xcarchive", daysOld: 1)
        for (archive, verified) in [(processed, true), (pending, false)] {
            let receipt = #"{"status":"uploaded","processing_verified":\#(verified),"archive":"\#(archive)","ipa_sha256":"ab"}"#
            try receipt.write(toFile: (archive as NSString).deletingLastPathComponent + "/upload.json", atomically: true, encoding: .utf8)
        }
        try "build/\n".write(toFile: app + "/.gitignore", atomically: true, encoding: .utf8)
        git("init", "-q", in: app)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == processed }?.tier, .safe, "uploaded and processed: the receipt is the evidence")
        XCTAssertEqual(findings.first { $0.path == pending }?.tier, .review, "processing not verified yet")

        // A later verify step records processing beside the receipt instead of editing it.
        let verified = #"{"status":"VALID","asc_build_id":"1","observed_utc":"2026-11-20T20:00:00Z"}"#
        try verified.write(toFile: (pending as NSString).deletingLastPathComponent + "/processing.json", atomically: true, encoding: .utf8)
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == pending }?.tier, .safe, "processing.json with VALID counts")
    }

    func testRoomCountsWhatMacOSPurgesOnDemand() {
        let gb: Int64 = 1 << 30
        // The MacBook on 7 Dec: 22.8 GB free, 58.1 GB counting purgeable, a 20 GB floor, and a
        // UI run that needs 7 GB more. It used to refuse; macOS frees purgeable data as it writes.
        let macbook = VolumeStatus(totalBytes: 926 * gb, freeBytes: 22 * gb + 8 * gb / 10,
                                   freeIncludingPurgeableBytes: 58 * gb, pressure: "critical")
        XCTAssertEqual(macbook.roomBytes, 58 * gb)
        let plan = RoomPlan.plan(need: 7 * gb, floor: 20 * gb, volume: macbook) { XCTFail("no scan when there is room"); return ScanReport(volume: macbook, roots: [], findings: [], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0) }
        XCTAssertTrue(plan.enough)
        XCTAssertEqual(plan.freeBytes, 58 * gb)
        // Past what purging can give, it is still short, by the rest.
        let short = RoomPlan.plan(need: 40 * gb, floor: 20 * gb, volume: macbook) {
            ScanReport(volume: macbook, roots: [], findings: [], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        }
        XCTAssertFalse(short.enough)
        XCTAssertEqual(short.shortfallBytes, 2 * gb)
        // The gate on 16 Dec: 22.4 GB free, 30.8 GB counting purgeable, the MacBook's 20 GB floor.
        // 12 GB is short by 1.2 GB because of the floor, not because purgeable went uncounted.
        let gate = VolumeStatus(totalBytes: 926 * gb, freeBytes: 224 * gb / 10, freeIncludingPurgeableBytes: 308 * gb / 10, pressure: "critical")
        let twelve = RoomPlan.plan(need: 12 * gb, floor: 20 * gb, volume: gate) {
            ScanReport(volume: gate, roots: [], findings: [], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        }
        XCTAssertEqual(twelve.freeBytes, 308 * gb / 10, "purgeable counts")
        XCTAssertEqual(twelve.shortfallBytes, 12 * gb - (308 * gb / 10 - 20 * gb))
        XCTAssertTrue(RoomPlan.plan(need: 10 * gb, floor: 20 * gb, volume: gate) {
            XCTFail("no scan when there is room")
            return ScanReport(volume: gate, roots: [], findings: [], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        }.enough,
                      "10 GB fits only because purgeable counts: 22.4 - 20 alone is 2.4")
        // A volume that reports no purgeable figure goes by what is free now.
        let plain = VolumeStatus(totalBytes: 460 * gb, freeBytes: 18 * gb, freeIncludingPurgeableBytes: 0, pressure: "critical")
        XCTAssertEqual(plain.roomBytes, 18 * gb)
    }

    /// A short `status --need` answers within its wall whatever the scan does: the shortfall
    /// always, what the scan found if it finished, and what was cut short.
    func testAShortStatusAnswersWithinItsBudget() {
        let gb: Int64 = 1 << 30
        let volume = VolumeStatus(totalBytes: 900 * gb, freeBytes: 11 * gb, freeIncludingPurgeableBytes: 11 * gb, pressure: "critical")
        let started = Date()
        let stuck = RoomPlan.plan(need: 40 * gb, floor: 20 * gb, volume: volume, wall: 0.5) {
            Thread.sleep(forTimeInterval: 5)
            return ScanReport(volume: volume, roots: [], findings: [], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        }
        XCTAssertLessThan(Date().timeIntervalSince(started), 2, "the wall, not the scan, decides when it answers")
        XCTAssertFalse(stuck.enough, "still short: status exits 3")
        XCTAssertEqual(stuck.shortfallBytes, 49 * gb)
        XCTAssertEqual(stuck.unfinished, ["scan"])
        XCTAssertTrue(stuck.findings.isEmpty)

        // A scan its own budget cut short still gives what it found, and says what it left out.
        var partial = ScanReport(volume: volume, roots: [], findings: [
            Finding(category: .tmp, path: "/old", bytes: 3 * gb, ageDays: 9, tier: .safe, reason: "", action: .delete),
        ], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        partial.unfinished = ["caches", "sizes"]
        let cut = RoomPlan.plan(need: 40 * gb, floor: 20 * gb, volume: volume, wall: 5) { partial }
        XCTAssertEqual(cut.findings.map(\.path), ["/old"])
        XCTAssertEqual(cut.unfinished, ["caches", "sizes"])
        XCTAssertFalse(cut.enough)
    }

    /// Big output written today that nothing covers is named with its owner when one session,
    /// job or process works in it, and as unclaimed otherwise: never a guess.
    func testBigUnclaimedOutputNamesItsLikelyOwner() {
        let gb: Int64 = 1 << 30
        let volume = VolumeStatus(totalBytes: 900 * gb, freeBytes: 11 * gb, freeIncludingPurgeableBytes: 11 * gb, pressure: "critical")
        let report = ScanReport(volume: volume, roots: [], findings: [
            Finding(category: .artifacts, path: "/w/growing", bytes: 30 * gb, ageDays: 0, tier: .review, reason: "", action: .delete),
            Finding(category: .artifacts, path: "/w/leased", bytes: 30 * gb, ageDays: 0, tier: .info, reason: "leased", action: .none),
            Finding(category: .artifacts, path: "/w/old", bytes: 30 * gb, ageDays: 4, tier: .review, reason: "", action: .delete),
            Finding(category: .artifacts, path: "/w/small", bytes: gb, ageDays: 0, tier: .review, reason: "", action: .delete),
        ], totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        let plan = RoomPlan.plan(need: 40 * gb, floor: 20 * gb, volume: volume, wall: 5) { report }
        XCTAssertEqual(plan.unclaimed.map(\.path), ["/w/growing"], "only big, written today and covered by nothing")

        let shell = Owners.Process(pid: 10, parent: 1, command: "/bin/zsh", cwd: "/home", session: "claude:abc")
        let build = Owners.Process(pid: 11, parent: 10, command: "/usr/bin/swift", cwd: "/w/growing/sub", session: nil)
        XCTAssertEqual(Owners.likely("/w/growing", processes: [shell, build], jobs: [:]), "claude:abc",
                       "the session a process inside runs for")
        let job = Owners.Process(pid: 20, parent: 1, command: "/opt/homebrew/bin/pressroom", cwd: "/x", session: nil)
        let cargo = Owners.Process(pid: 21, parent: 20, command: "/usr/bin/cargo", cwd: "/w/growing", session: nil)
        XCTAssertEqual(Owners.likely("/w/growing", processes: [job, cargo], jobs: [20: "codex:t1"]), "pressroom job codex:t1")
        let lone = Owners.Process(pid: 30, parent: 1, command: "/usr/bin/xcodebuild", cwd: "/w/growing", session: nil)
        XCTAssertEqual(Owners.likely("/w/growing", processes: [lone], jobs: [:]), "process 30 (xcodebuild)")
        XCTAssertNil(Owners.likely("/w/growing", processes: [shell, build, lone], jobs: [:]), "two owners: unclaimed")
        XCTAssertNil(Owners.likely("/w/growing", processes: [shell], jobs: [:]), "nobody inside: unclaimed")
        XCTAssertNil(Owners.likely("/w/grow", processes: [build], jobs: [:]), "a sibling with a shared prefix is not inside")
    }

    /// Instruments and xctrace recordings in the temp folder are cache: safe after 24 hours
    /// untouched with no tracer holding them, and the temp rule leaves them to that rule.
    func testInstrumentsRecordingsInTheTempFolderAreCache() throws {
        let now = Date()
        let old = now.addingTimeInterval(-25 * 3600)
        let path = "/T/Launch_Taupe.trace"
        let safe = Rules.trace(path, newest: old, held: [], now: now)
        XCTAssertEqual(safe.tier, .safe)
        XCTAssertEqual(safe.category, .caches)
        XCTAssertEqual(Rules.trace(path, newest: now.addingTimeInterval(-23 * 3600), held: [], now: now).tier, .review,
                       "under 24 hours")
        let held = Rules.trace(path, newest: old, held: [(pid: 4, command: "xctrace", path: path + "/run1/data")], now: now)
        XCTAssertEqual(held.tier, .review)
        XCTAssertTrue(held.reason.contains("xctrace"))
        XCTAssertEqual(Rules.trace(path, newest: old, held: [(pid: 4, command: "xctrace", path: "/T/Launch_Taupe.trace2")], now: now).tier,
                       .safe, "a file outside the bundle does not hold it")
        XCTAssertEqual(Rules.trace(path, newest: old, held: nil, now: now).tier, .review, "unreadable: never safe")

        var o = try options([.tmp, .caches])
        o.activity = Activity()
        try make("tmp/Record.trace", daysOld: 2, file: "data")
        let ktrace = base.appendingPathComponent("tmp/kernel.ktrace").path
        XCTAssertTrue(fm.createFile(atPath: ktrace, contents: Data("k".utf8)))
        try fm.setAttributes([.modificationDate: old], ofItemAtPath: ktrace)
        let report = Scanner.scan(o)
        let traces = report.findings.filter { $0.path.hasSuffix(".trace") || $0.path.hasSuffix(".ktrace") }
        XCTAssertEqual(Set(traces.map { ($0.path as NSString).lastPathComponent }), ["Record.trace", "kernel.ktrace"],
                       report.findings.map(\.path).joined(separator: ", "))
        XCTAssertTrue(traces.allSatisfy { $0.category == .caches && $0.tier == .safe }, traces.map(\.reason).joined(separator: "; "))
    }

    func testRoomPlanAndCleanNeedSelectOldestSafeFindings() {
        let gb: Int64 = 1 << 30
        let volume = VolumeStatus(totalBytes: 900 * gb, freeBytes: 22 * gb, freeIncludingPurgeableBytes: 22 * gb, pressure: "critical")
        let findings = [
            Finding(category: .tmp, path: "/old", bytes: gb, ageDays: 12, tier: .safe, reason: "", action: .delete),
            Finding(category: .artifacts, path: "/unknown", bytes: 10 * gb, tier: .safe, reason: "", action: .delete),
            Finding(category: .caches, path: "/review", bytes: 9 * gb, ageDays: 99, tier: .review, reason: "", action: .delete),
            Finding(category: .browsers, path: "/newer", bytes: 3 * gb, ageDays: 7, tier: .safe, reason: "", action: .delete),
        ]
        let report = ScanReport(volume: volume, roots: [], findings: findings, totals: [:], belowMinimum: [:], sizesFromCache: 0, seconds: 0)
        XCTAssertTrue(RoomPlan.plan(need: gb, floor: 20 * gb, volume: volume) { report }.enough)
        let plan = RoomPlan.plan(need: 6 * gb, floor: 20 * gb, volume: volume) { report }
        XCTAssertFalse(plan.enough)
        XCTAssertEqual(plan.shortfallBytes, 4 * gb)
        XCTAssertEqual(plan.findings.map(\.path), ["/old", "/newer"])
        XCTAssertTrue(plan.coverable)
        let scoped = RoomPlan.plan(need: 6 * gb, floor: 20 * gb, volume: volume,
                                   scanOptions: ["--root", "~/work", "--min-size", "1G", "--exclude", "~/keep"]) { report }
        XCTAssertEqual(scoped.command, ["devdisk", "clean", "--need", String(4 * gb), "--root", "~/work", "--min-size", "1G",
                                        "--exclude", "~/keep", "--apply"], "the suggested clean scans as the plan did")
        XCTAssertEqual(shellQuoted("--need"), "--need")
        XCTAssertEqual(shellQuoted("/tmp/$(touch x)"), "'/tmp/$(touch x)'")
        XCTAssertEqual(shellQuoted("it's"), "'it'\\''s'")

        var request = CleanRequest()
        request.needBytes = 5 * gb
        request.categories = Set(Category.allCases)
        request.allowReview = true
        let results = Cleaner.clean(findings, request, options: Options())
        XCTAssertEqual(results.map(\.path), ["/old", "/newer", "/unknown"])
        XCTAssertEqual(CleanReport(results: results).freedBytes, 0, "dry runs free nothing")
        request.categories = [.browsers]
        XCTAssertEqual(Cleaner.clean(findings, request, options: Options()).map(\.path), ["/newer"],
                       "a need limited to a category takes nothing from another")
    }

    func testANamedPathThatIsKeptSaysWhy() {
        let findings = [
            Finding(category: .simulators, path: "/sims/busy", bytes: 5, tier: .info, reason: "in use by a process", action: .none),
            Finding(category: .tmp, path: "/tmp/mine", bytes: 5, tier: .review, reason: "used today", action: .delete),
            Finding(category: .tmp, path: "/tmp/old", bytes: 5, tier: .safe, reason: "", action: .delete),
        ]
        var request = CleanRequest()
        request.paths = ["/sims/busy", "/tmp/mine", "/tmp/old", "/tmp/unknown"]
        let kept = Cleaner.kept(findings, request)
        XCTAssertEqual(kept.map(\.path), ["/sims/busy", "/tmp/mine", "/tmp/unknown"])
        XCTAssertEqual(kept.map(\.outcome), ["skipped", "skipped", "skipped"])
        XCTAssertEqual(kept.map(\.detail), ["kept (info): in use by a process", "kept (review): used today",
                                            "not something a scan lists"])
    }

    func testKeyedCacheKeepsNewestKeys() throws {
        let o = try options([.tmp])
        let cache = "tmp/app-build-cache"
        let newest = try make("\(cache)/aaa", daysOld: 0)
        try make("\(cache)/bbb", daysOld: 0)
        let older = try make("\(cache)/ccc", daysOld: 2)
        let oldest = try make("\(cache)/ddd", daysOld: 5)
        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(base.appendingPathComponent(cache).path), .info)
        XCTAssertEqual(tier(newest), .review)
        XCTAssertEqual(tier(older), .safe)
        XCTAssertEqual(tier(oldest), .safe)
    }

    func testScratchpadsFollowSessionActivity() throws {
        let o = try options([.tmp])
        let idle = try make("tmp/claude-501/project/session-idle/scratchpad", daysOld: 10)
        let live = try make("tmp/claude-501/project/session-live/scratchpad", daysOld: 10)
        try make("home/.claude/projects/project", file: "session-live.jsonl")
        for session in [idle, live] {
            try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-10 * 86400)],
                                 ofItemAtPath: (session as NSString).deletingLastPathComponent)
        }
        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == (path as NSString).deletingLastPathComponent }?.tier }
        XCTAssertEqual(tier(idle), .safe)
        XCTAssertEqual(tier(live), .review, "a session whose transcript changed today keeps its scratchpad")
    }

    func testPressroomLeasesProtectPaths() throws {
        var o = try options([.artifacts])
        let leased = try make("home/projects/app/node_modules", daysOld: 30)
        let other = try make("home/projects/web/node_modules", daysOld: 30)
        let leases = base.appendingPathComponent("home/.pressroom/leases")
        try fm.createDirectory(at: leases, withIntermediateDirectories: true)
        let expires = Int(Date().timeIntervalSince1970) + 3600
        let lease = #"{"version":"pressroom.lease/1","id":"j1","holder":"agent:taupe","kind":"worktree","mode":"in-use","paths":["\#(base.appendingPathComponent("home/projects/app").path)"],"created":1,"expires":\#(expires)}"#
        try lease.write(to: leases.appendingPathComponent("j1.json"), atomically: true, encoding: .utf8)

        var findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == leased }?.tier, .info, "a path inside a leased worktree is left alone")
        XCTAssertEqual(findings.first { $0.path == other }?.tier, .safe)

        let duplicate = lease.replacingOccurrences(of: #""id":"j1""#, with: #""id":"broken","\u0069d":"broken""#)
        try duplicate.write(to: leases.appendingPathComponent("broken.json"), atomically: true, encoding: .utf8)
        findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == other }?.tier, .review, "an unreadable lease could cover anything")

        // A lease taken after the scan still stops the removal.
        try fm.removeItem(at: leases.appendingPathComponent("broken.json"))
        findings = Scanner.scan(o).findings
        let late = lease.replacingOccurrences(of: "projects/app", with: "projects/web")
            .replacingOccurrences(of: "j1", with: "j2")
        try late.write(to: leases.appendingPathComponent("j2.json"), atomically: true, encoding: .utf8)
        o.pressroom = nil
        var request = CleanRequest()
        request.categories = [.artifacts]
        request.apply = true
        let results = Cleaner.clean(findings, request, options: o)
        XCTAssertEqual(results.first { $0.path == other }?.outcome, "skipped")
        XCTAssertTrue(fm.fileExists(atPath: other))
    }

    func testVolumeSummaryShowsBothFreeFigures() {
        let gb: Int64 = 1 << 30
        let v = VolumeStatus(totalBytes: 926 * gb, freeBytes: 20 * gb, freeIncludingPurgeableBytes: 35 * gb,
                             pressure: VolumeStatus.pressure(total: 926 * gb, free: 20 * gb))
        XCTAssertEqual(v.summary, "20.0G free (35.0G counting purgeable) of 926.0G, pressure: critical")
    }

    func testExclusionExceptions() throws {
        var o = try options([.artifacts])
        let project = base.appendingPathComponent("home/projects/crate").path
        let target = try make("home/projects/crate/target", daysOld: 30)
        try make("home/projects/crate", file: "Cargo.toml")
        o.excludes = [project]
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == target }?.tier, .info)
        o.excludes = [project, "!" + target]
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == target }?.tier, .safe, "an exception reopens target/")
    }

    /// A scratch lease store with a CLI double for the two Pressroom lease mutations.
    private func claimStore(_ o: Options) throws -> ClaimStore {
        let tool = base.appendingPathComponent("pressroom-fixture")
        try #"""
        #!/bin/sh
        set -eu
        dir="$PRESSROOM_HOME/leases"
        mkdir -p "$dir"
        [ "$1" = lease ]
        case "$2" in
        add)
            [ "$3" = --json ] && [ "$4" = --kind ] && [ "$6" = --mode ] && [ "$7" = in-use ]
            [ "$8" = --ttl-hours ] && [ "${10}" = --holder ] && [ "${12}" = -- ]
            id="fixture-$$"
            expires=$(($(date +%s) + 3600))
            printf '{"version":"pressroom.lease/1","id":"%s","holder":"%s","kind":"%s","mode":"in-use","paths":["%s"],"created":1,"expires":%s}\n' \
                "$id" "${11}" "$5" "${13}" "$expires" > "$dir/$id.json"
            printf '{"id":"%s","expires":%s}\n' "$id" "$expires"
            ;;
        release)
            rm "$dir/$3.json"
            if [ -f "$PRESSROOM_HOME/racing.json" ]; then
                mv "$PRESSROOM_HOME/racing.json" "$dir/racing.json"
            fi
            ;;
        *) exit 1 ;;
        esac
        """#.write(to: tool, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: tool.path)
        return ClaimStore(folder: o.home.appendingPathComponent(".pressroom"), tool: tool.path)
    }

    func testClaimRenewsAPathAndProtectsFindingsInEveryCategory() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        // Made now: build and scratch claims are only for what was made in the last day.
        let scratch = try make("tmp/session-a-clone")
        let holder = Claims.holder("a", scope: "work")
        let old = try Claims.claim([scratch, scratch], kind: .scratch, holder: holder, ttl: 3600, store: store)
        let renewed = try Claims.claim([scratch], kind: .build, holder: holder, ttl: 7200, store: store)
        XCTAssertEqual(old.count, 1)
        XCTAssertEqual(Claims.live(store).map(\.id), renewed.map(\.id))
        XCTAssertNotEqual(old.first?.id, renewed.first?.id)
        let live = Claims.live(store).first?.holder ?? ""
        XCTAssertEqual(Claims.baseHolder(live), "devdisk:a/work")
        XCTAssertEqual(Claims.recordedIdentity(live), Claims.identity(scratch), "the claim records the folder it names")

        var options = o
        options.pressroom = store.live()
        let findings = DevDiskCore.Category.allCases.map {
            Finding(category: $0, path: scratch, tier: .safe, reason: "", action: .delete)
        }
        let protected = Protection.apply(findings, options, activity: Activity())
        XCTAssertTrue(protected.allSatisfy { $0.tier == .info && $0.action == .none })
    }

    func testFinishAndReleaseRespectScopesAndKeepCoveredClaims() throws {
        var o = try options([.tmp])
        let store = try claimStore(o)
        let general = try make("tmp/general")
        let scoped = try make("tmp/scoped")
        let covered = try make("tmp/covered")
        let excluded = try make("tmp/excluded")
        let working = try make("tmp/working")
        let race = try make("tmp/race")
        o.excludes = [excluded]
        o.activity = Activity(workingDirectories: [working])
        let holder = Claims.holder("a", scope: nil)
        _ = try Claims.claim([general, covered, excluded, working, race], kind: .build, holder: holder, ttl: 3600, store: store)
        _ = try Claims.claim([scoped], kind: .scratch, holder: Claims.holder("a", scope: "work"), ttl: 3600, store: store)
        _ = try store.add(covered, kind: .build, holder: "another-tool", ttl: 3600)

        let dry = try Claims.finish(owner: "a", apply: false, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(dry.filter { $0.outcome == "would-remove" }.map(\.path).sorted(), [general, race].sorted())
        XCTAssertTrue(fm.fileExists(atPath: general))
        var handed: [String] = []
        let scopedResult = try Claims.finish(owner: "a", apply: true, options: o, store: store,
                                             selection: .scope("work"), afterRemoval: { handed += $0 })
        XCTAssertEqual(scopedResult.map(\.outcome), ["removed"])
        XCTAssertEqual(handed, [scoped])
        XCTAssertFalse(fm.fileExists(atPath: scoped))

        let expiry = Int(Date().timeIntervalSince1970) + 3600
        let racing = #"{"version":"pressroom.lease/1","id":"racing","holder":"agent:late","kind":"build","mode":"in-use","paths":["\#(race)"],"created":1,"expires":\#(expiry)}"#
        try racing.write(to: store.folder.appendingPathComponent("racing.json"), atomically: true, encoding: .utf8)
        let raceResult = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .paths([race]))
        XCTAssertEqual(raceResult.map(\.outcome), ["kept"])
        XCTAssertTrue(fm.fileExists(atPath: race))

        let released = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .paths([general]))
        XCTAssertEqual(released.map(\.outcome), ["removed"])
        XCTAssertFalse(fm.fileExists(atPath: general))
        let kept = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(Set(kept.filter { $0.outcome == "kept" }.map(\.path)), [covered, excluded, working, race])
        XCTAssertEqual(Set(Claims.live(store).flatMap(\.paths)), [covered, excluded, working, race])
    }

    func testNodeModulesWithoutALockfileNeedsReview() throws {
        let o = try options([.artifacts])
        let pinned = try make("home/projects/web/node_modules", daysOld: 30)
        try make("home/projects/web", file: "package-lock.json")
        let loose = try make("home/projects/sketch/node_modules", daysOld: 30, lockfile: false)
        try make("home/projects/sketch", file: "package.json")
        // A package in a workspace: the lockfile is at the workspace root.
        try make("home/projects/mono", file: "pnpm-lock.yaml")
        let member = try make("home/projects/mono/packages/app/node_modules", daysOld: 30, lockfile: false)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == pinned }?.tier, .safe)
        XCTAssertEqual(findings.first { $0.path == loose }?.tier, .review, "no lockfile: a reinstall may differ")
        XCTAssertEqual(findings.first { $0.path == member }?.tier, .safe, "the workspace's lockfile pins it")
    }

    func testWranglerStateAndTestResultsAreNeverOffered() throws {
        let o = try options([.artifacts])
        let wrangler = try make("home/projects/worker/.wrangler", daysOld: 60)
        let results = try make("home/projects/app/Tests.xcresult", daysOld: 60)
        let inside = try make("home/projects/worker/.wrangler/tmp/node_modules", daysOld: 60)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == wrangler }?.tier, .info)
        XCTAssertEqual(findings.first { $0.path == results }?.tier, .info)
        XCTAssertNil(findings.first { $0.path == inside }, "nothing inside is looked at")
    }

    func testWallpaperSnapshotsInAShutDownSimulator() throws {
        let o = try options([.simulators])
        let data = try make("home/sim/UDID/data", daysOld: 0)
        let cache = try make("home/sim/UDID/data/Library/Application Support/PRBPosterExtensionDataStore/61/Extensions/x/descriptors/y/SnapshotCache.cachedb", daysOld: 0)
        try make("home/sim/UDID/data/Library/Application Support/PRBPosterExtensionDataStore/61/Extensions/x/descriptors/y/SnapshotCache.cachedb", file: "snap.heic")
        let found = Rules.wallpaperCaches(data, name: "iPhone 17", o)
        XCTAssertEqual(found.map(\.path), [cache])
        XCTAssertEqual(found.first?.tier, .safe)
        XCTAssertTrue(Rules.wallpaperCaches(base.appendingPathComponent("home/none").path, name: "x", o).isEmpty)
    }

    func testCleanReportsTrackedFilesItDeleted() throws {
        let repo = base.appendingPathComponent("home/projects/tracked").path
        try fm.createDirectory(atPath: repo + "/build", withIntermediateDirectories: true)
        try "x".write(toFile: repo + "/build/kept.txt", atomically: true, encoding: .utf8)
        git("init", "-q", "-b", "main", in: repo)
        git("add", "build/kept.txt", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init", in: repo)
        try fm.removeItem(atPath: repo + "/build")
        let removed = CleanResult(path: repo + "/build", bytes: 1, tier: .safe, outcome: "removed", detail: "")
        let warnings = Cleaner.trackedDeletions([removed])
        XCTAssertEqual(warnings.count, 1)
        XCTAssertTrue(warnings[0].contains("build/kept.txt"), warnings[0])
        XCTAssertTrue(Cleaner.trackedDeletions([CleanResult(path: repo + "/build", bytes: 1, tier: .safe, outcome: "would-remove", detail: "")]).isEmpty)
    }

    func testFinishKeepsDirtyWorktree() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        let repo = base.appendingPathComponent("home/projects/repo").path
        try fm.createDirectory(atPath: repo, withIntermediateDirectories: true)
        git("init", "-q", "-b", "main", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init", in: repo)
        let wt = base.appendingPathComponent("tmp/wt").path
        git("worktree", "add", "-q", "-b", "feature", wt, in: repo)
        try "change".write(toFile: wt + "/new.txt", atomically: true, encoding: .utf8)
        _ = try Claims.claim([wt], kind: .worktree, holder: "devdisk:a", ttl: 3600, store: store)
        let results = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(results.first?.outcome, "kept")
        XCTAssertTrue(fm.fileExists(atPath: wt + "/new.txt"))

        try fm.removeItem(atPath: wt + "/new.txt")
        XCTAssertEqual(try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .all).first?.outcome, "removed",
                       "a clean worktree whose commit is on main leaves through git")
        XCTAssertFalse(fm.fileExists(atPath: wt))
    }

    func testNestedClaimsFromTwoOwnersDoNotHoldEachOtherUp() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = base.appendingPathComponent("home/projects/tawny").path
        try fm.createDirectory(atPath: repo, withIntermediateDirectories: true)
        git("init", "-q", "-b", "main", in: repo)
        try "build/\n.build/\n".write(toFile: repo + "/.gitignore", atomically: true, encoding: .utf8)
        git("add", ".gitignore", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init", in: repo)
        let wt = base.appendingPathComponent("tmp/r5-codex").path
        git("worktree", "add", "-q", "--detach", wt, in: repo)
        let scratch = wt + "/build/reader-apple.qfLw4oCe"
        let packageBuild = wt + "/packages/TawnyKit/.build"
        for dir in [scratch, packageBuild] {
            try fm.createDirectory(atPath: dir, withIntermediateDirectories: true)
            try "x".write(toFile: dir + "/out.o", atomically: true, encoding: .utf8)
        }
        // One owner claims the worktree; another claims scratch folders inside it.
        _ = try Claims.claim([wt], kind: .worktree, holder: "devdisk:tawny-r5", ttl: 3600, store: store)
        _ = try Claims.claim([scratch], kind: .scratch, holder: "devdisk:codex:tawny-round5", ttl: 3600, store: store)
        _ = try Claims.claim([packageBuild], kind: .build, holder: "devdisk:codex:tawny-round5", ttl: 3600, store: store)

        // The inner claims are in use (changed just now): the worktree waits for them.
        let waiting = try Claims.finish(owner: "tawny-r5", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(waiting.map(\.outcome), ["kept"])
        XCTAssertTrue(waiting[0].detail.contains("still uses a claim inside it"), waiting[0].detail)

        // The inner owner finishes its own claims; the outer claim does not stop it.
        let inner = try Claims.finish(owner: "codex:tawny-round5", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(inner.map(\.outcome), ["removed", "removed"], inner.map(\.detail).joined(separator: "; "))
        XCTAssertFalse(fm.fileExists(atPath: scratch) || fm.fileExists(atPath: packageBuild))

        // An inner claim nobody uses any more (nothing changed for two hours, no process in
        // it) does not hold the worktree: the outer finish removes the whole tree.
        try fm.createDirectory(atPath: scratch, withIntermediateDirectories: true)
        try "x".write(toFile: scratch + "/out.o", atomically: true, encoding: .utf8)
        _ = try Claims.claim([scratch], kind: .scratch, holder: "devdisk:codex:tawny-round5", ttl: 3600, store: store)
        let stale = Date().addingTimeInterval(-7200)
        for path in [scratch, scratch + "/out.o"] {
            try fm.setAttributes([.modificationDate: stale], ofItemAtPath: path)
        }
        let outer = try Claims.finish(owner: "tawny-r5", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(outer.map(\.outcome), ["removed"], outer.map(\.detail).joined(separator: "; "))
        XCTAssertFalse(fm.fileExists(atPath: wt))
    }

    /// Clones and scratch beside claimed or built work: found without configuration, and judged
    /// as plain clones, bare repositories and folders that are not git.
    func testDiscoveredRootsJudgeClonesBareReposAndScratch() throws {
        var o = try options([.worktrees])
        let home = o.home.path
        let leases = home + "/.pressroom/leases"
        try fm.createDirectory(atPath: leases, withIntermediateDirectories: true)
        func claim(_ id: String, _ path: String, kind: String, expires: Double) throws {
            try #"{"version":"pressroom.lease/1","id":"\#(id)","holder":"devdisk:claude:t","kind":"\#(kind)","mode":"in-use","paths":["\#(path)"],"created":1,"expires":\#(UInt64(expires))}"#
                .write(toFile: leases + "/\(id).json", atomically: true, encoding: .utf8)
        }
        let now = Date().timeIntervalSince1970
        let live = try make("home/ci/live")
        try claim("c1", live, kind: "scratch", expires: now + 86400)
        let slot = try make("home/.pressroom/lanes/colophon/rust-1.99.1/slot-0")
        try make("home/luff-ci/wt/colophon-a")
        try #"{"k":{"origin":"\#(home)/luff-ci/wt/colophon-a"}}"#.write(toFile: slot + "/pressroom-origins.json", atomically: true, encoding: .utf8)
        try make("home/projects/elsewhere/x")
        let found = Options.discoveredRoots(home: o.home, existing: o.roots, pressroom: URL(fileURLWithPath: home + "/.pressroom"))
        XCTAssertEqual(Set(found.map(\.path)), [home + "/ci", home + "/luff-ci/wt"])

        // A remote outside the home, and clones of it under ~/ci.
        let remote = base.appendingPathComponent("remote.git").path
        let seed = try make("seed")
        git("init", "-q", "-b", "main", in: seed)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "one", in: seed)
        git("clone", "-q", "--bare", seed, remote, in: base.path)
        func clone(_ name: String) -> String {
            git("clone", "-q", remote, home + "/ci/" + name, in: base.path)
            return home + "/ci/" + name
        }
        func age(_ path: String, gitDir: String) throws {
            let old = Date().addingTimeInterval(-40 * 86400)
            for item in [path] + Files.children(path) + ["index", "HEAD", "FETCH_HEAD", "logs/HEAD"].map({ gitDir + "/" + $0 })
                where fm.fileExists(atPath: item) {
                try fm.setAttributes([.modificationDate: old], ofItemAtPath: item)
            }
        }
        let clean = clone("clean")
        let branch = clone("branch")
        git("checkout", "-q", "-b", "side", in: branch)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "two", in: branch)
        git("checkout", "-q", "main", in: branch)
        let stashed = clone("stashed")
        try "x".write(toFile: stashed + "/notes.txt", atomically: true, encoding: .utf8)
        git("add", "notes.txt", in: stashed)
        git("-c", "user.email=t@t", "-c", "user.name=t", "stash", "-q", in: stashed)
        let recent = clone("recent")
        let mirror = home + "/ci/mirror.git"
        git("clone", "-q", "--bare", remote, mirror, in: base.path)
        for path in [clean, branch, stashed] { try age(path, gitDir: path + "/.git") }
        try age(mirror, gitDir: mirror)
        let notes = try make("home/ci/notes", daysOld: 40)
        let keys = try make("home/ci/stash-of-keys", daysOld: 40)
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: keys)
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-40 * 86400)], ofItemAtPath: keys)
        let scratch = try make("home/ci/old-scratch", daysOld: 40)
        try claim("c2", scratch, kind: "scratch", expires: now - 10 * 86400)

        o.scratchRoots = found
        o.roots += found
        o.activity = Activity(openFiles: [])
        o.minBytes = 1 << 30

        // Fresh work in ~/ci (the live claim, the recent clone) keeps all of it out of safe.
        let busy = Scanner.scan(o)
        let held = busy.findings.first { $0.path == scratch }
        XCTAssertEqual(held?.tier, .review)
        XCTAssertTrue(held?.reason.contains("changed within 24 hours") ?? false, held?.reason ?? "missing")

        // Once nothing there is fresh, a process working in it still does.
        let old = Date().addingTimeInterval(-40 * 86400)
        try age(recent, gitDir: recent + "/.git")
        for item in [live] + Files.children(live) { try fm.setAttributes([.modificationDate: old], ofItemAtPath: item) }
        o.activity = Activity(workingDirectories: [notes], openFiles: [])
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == scratch }?.tier, .review)
        o.activity = Activity(openFiles: [notes + "/data.bin"])
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == scratch }?.tier, .review)

        o.activity = Activity(openFiles: [])
        let report = Scanner.scan(o)
        func finding(_ path: String) -> Finding? { report.findings.first { $0.path == path } }
        // Every child of a discovered root is listed, whatever its size.
        XCTAssertNotNil(finding(notes))
        XCTAssertEqual(finding(keys)?.tier, .info)
        // Git can see a clone, so devdisk lists it and never removes it, however clean.
        XCTAssertEqual(finding(clean)?.tier, .review, finding(clean)?.reason ?? "missing")
        XCTAssertEqual(finding(clean)?.action, Action.none)
        XCTAssertTrue(finding(clean)?.reason.hasPrefix("plain clone, clean, every commit pushed") ?? false)
        XCTAssertEqual(finding(branch)?.tier, .review)
        XCTAssertEqual(finding(branch)?.reason, "plain clone has branches with unpushed commits")
        XCTAssertEqual(finding(stashed)?.reason, "plain clone has stashes")
        XCTAssertEqual(finding(mirror)?.tier, .review, finding(mirror)?.reason ?? "missing")
        XCTAssertEqual(finding(mirror)?.action, Action.none)
        XCTAssertEqual(finding(notes)?.tier, .review)
        XCTAssertEqual(finding(scratch)?.tier, .safe, finding(scratch)?.reason ?? "missing")
        XCTAssertEqual(finding(live)?.tier, .info)
        XCTAssertNil(finding(remote))

        var request = CleanRequest()
        request.paths = [clean, scratch]
        request.apply = true
        let results = Cleaner.clean(report.findings, request, options: o)
        XCTAssertNil(results.first { $0.path == clean }, "a clone is never chosen")
        XCTAssertTrue(fm.fileExists(atPath: clean))
        XCTAssertEqual(results.first { $0.path == scratch }?.outcome, "removed")
        XCTAssertFalse(fm.fileExists(atPath: scratch))
    }

    /// A tool installed in a discovered root (a CI runner) is never offered, not even for review.
    func testInstalledToolInADiscoveredRootIsKept() throws {
        var o = try options([.worktrees])
        let runner = o.home.path + "/actions-runner"
        let bin = try make("home/actions-runner/bin", daysOld: 40, file: "Runner.Listener")
        let externals = try make("home/actions-runner/externals", daysOld: 40, file: "node")
        let diag = try make("home/actions-runner/_diag", daysOld: 40)
        try make("home/actions-runner", daysOld: 40, file: "runsvc.sh")
        let old = Date().addingTimeInterval(-40 * 86400)
        try fm.setAttributes([.modificationDate: old], ofItemAtPath: runner)
        let loose = try make("home/ci/pressroom-rel", daysOld: 40, file: "pressroom")
        let notes = try make("home/ci/notes", daysOld: 40)
        o.scratchRoots = [URL(fileURLWithPath: runner), URL(fileURLWithPath: o.home.path + "/ci")]
        o.roots += o.scratchRoots
        o.minBytes = 1 << 30
        for activity in [Activity(commands: ["/bin/bash \(runner)/runsvc.sh", "\(bin)/Runner.Listener run"], openFiles: []),
                         Activity(scheduled: [runner + "/runsvc.sh"], openFiles: [])] {
            o.activity = activity
            let report = Scanner.scan(o)
            for path in [externals, diag] {
                let finding = report.findings.first { $0.path == path }
                XCTAssertEqual(finding?.tier, .info, path)
                XCTAssertTrue(finding?.reason.hasPrefix("kept: part of the tool installed in") ?? false, finding?.reason ?? path)
            }
            XCTAssertEqual(report.findings.first { $0.path == bin }?.tier, .info)
        }
        // A program running from one folder keeps that folder, not its neighbours.
        o.activity = Activity(commands: ["\(loose)/pressroom daemon"], openFiles: [])
        let report = Scanner.scan(o)
        XCTAssertEqual(report.findings.first { $0.path == loose }?.tier, .info)
        XCTAssertEqual(report.findings.first { $0.path == notes }?.tier, .review)
    }

    /// A cache claim inside a discovered root keeps its own rules: an entry quiet past its
    /// keep-days goes even while a sibling is fresh and CI stays busy around it.
    func testCacheEntriesIgnoreTheRootWideGuard() throws {
        var o = try options([.caches, .worktrees])
        let home = o.home.path
        let leases = home + "/.pressroom/leases"
        try fm.createDirectory(atPath: leases, withIntermediateDirectories: true)
        let quiet = try make("home/luff-ci/wt/colophon-old", daysOld: 4)
        let fresh = try make("home/luff-ci/wt/colophon-new")
        try make("home/luff-ci/cargo-target")
        try #"{"version":"pressroom.lease/1","id":"c1","holder":"devdisk:luff-ci-runner#keep=3","kind":"cache","mode":"in-use","paths":["\#(home)/luff-ci/wt"],"created":1,"expires":\#(UInt64(Date().timeIntervalSince1970 + 86400))}"#
            .write(toFile: leases + "/c1.json", atomically: true, encoding: .utf8)
        o.scratchRoots = [URL(fileURLWithPath: home + "/luff-ci")]
        o.roots += o.scratchRoots
        o.activity = Activity(openFiles: [])
        var report = Scanner.scan(o)
        let entry = report.findings.first { $0.path == quiet && $0.category == .caches }
        XCTAssertEqual(entry?.tier, .safe, entry?.reason ?? "missing")
        XCTAssertEqual(report.findings.first { $0.path == fresh && $0.category == .caches }?.tier, .info)

        // Its own open file still keeps it.
        o.activity = Activity(openFiles: [quiet + "/data.bin"])
        report = Scanner.scan(o)
        XCTAssertEqual(report.findings.first { $0.path == quiet && $0.category == .caches }?.tier, .review)
    }

    /// The runner's install is kept, but entries of its cache-claimed _work folder still go by
    /// their own keep-days: the install rule never reaches inside the claim.
    func testRunnerWorkEntriesStayCacheJudged() throws {
        var o = try options([.caches, .worktrees])
        let home = o.home.path
        let runner = home + "/actions-runner"
        let leases = home + "/.pressroom/leases"
        try fm.createDirectory(atPath: leases, withIntermediateDirectories: true)
        let externals = try make("home/actions-runner/externals", daysOld: 40, file: "node")
        let stale = try make("home/actions-runner/_work/colophon", daysOld: 5)
        let fresh = try make("home/actions-runner/_work/taupe")
        try make("home/actions-runner", file: "runsvc.sh")
        try #"{"version":"pressroom.lease/1","id":"c1","holder":"devdisk:luff-ci-runner#keep=3","kind":"cache","mode":"in-use","paths":["\#(runner)/_work"],"created":1,"expires":\#(UInt64(Date().timeIntervalSince1970 + 86400))}"#
            .write(toFile: leases + "/c1.json", atomically: true, encoding: .utf8)
        o.scratchRoots = [URL(fileURLWithPath: runner)]
        o.roots += o.scratchRoots
        o.activity = Activity(commands: ["/bin/bash \(runner)/runsvc.sh"], scheduled: [runner + "/runsvc.sh"], openFiles: [])
        let report = Scanner.scan(o)
        func finding(_ path: String) -> Finding? { report.findings.first { $0.path == path && $0.category == .caches } ?? report.findings.first { $0.path == path } }
        XCTAssertEqual(finding(externals)?.tier, .info)
        XCTAssertEqual(finding(runner + "/_work")?.tier, .info)
        XCTAssertEqual(finding(stale)?.tier, .safe, finding(stale)?.reason ?? "missing")
        XCTAssertEqual(finding(fresh)?.tier, .info)
    }

    /// Tawny's round 6: four clean worktrees were kept "pinned by r6-*/pins.toml", by their own
    /// pins. A folder is never kept by a pins.toml inside it; pins from elsewhere still count.
    func testAWorktreesOwnPinsNeverPinIt() throws {
        let o = try options([.tmp])
        let app = try make("home/projects/tawny")
        try "".write(toFile: app + "/pins.toml", atomically: true, encoding: .utf8)
        git("init", "-q", "-b", "main", in: app)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "c", in: app)
        let ask = base.appendingPathComponent("home/projects/tawny-wt/r6-ask").path
        let listen = base.appendingPathComponent("home/projects/tawny-wt/r6-listen").path
        git("worktree", "add", "-q", "-b", "r6-ask", ask, in: app)
        git("worktree", "add", "-q", "-b", "r6-listen", listen, in: app)
        for wt in [ask, listen] {
            try fm.createDirectory(atPath: wt + "/spec/tawny", withIntermediateDirectories: true)
            try fm.createDirectory(atPath: wt + "/packages", withIntermediateDirectories: true)
            try fm.createSymbolicLink(atPath: wt + "/packages/Spec", withDestinationPath: wt + "/spec")
        }
        let own = """
        [self]
        checkout = "~/projects/tawny-wt/r6-ask"
        link = "packages/Spec"
        [concordance]
        catalog = "spec/tawny"
        """
        try own.write(toFile: ask + "/pins.toml", atomically: true, encoding: .utf8)
        // The main checkout pins r6-listen as the checkout it builds against.
        try "[suite]\ncheckout = \"~/projects/tawny-wt/r6-listen\"\n".write(toFile: app + "/pins.toml", atomically: true, encoding: .utf8)

        let pins = Pins.load(o, environment: [:])
        XCTAssertNil(pins.pinnedBy(ask), "its own pins.toml does not keep it")
        XCTAssertNil(pins.insideCheckout(ask + "/build"), "nor makes what is inside it a pinned checkout's")
        XCTAssertEqual(pins.pinnedBy(ask + "/spec/tawny"), "r6-ask/pins.toml", "inside it, its pins still protect what they name")
        XCTAssertEqual(pins.pinnedBy(listen), "tawny/pins.toml", "a pin from another checkout still counts")
        XCTAssertEqual(pins.pinnedBy(base.appendingPathComponent("home/projects/tawny-wt").path), "tawny/pins.toml",
                       "a folder holding another checkout's pin is kept by it")
    }

    func testCheckoutsAnAppPinsAreNeverRemoved() throws {
        var o = try options([.tmp])
        let store = try claimStore(o)
        let pinned = try make("home/projects/colophon-wt/fawn-39a42a48")
        let linked = try make("home/projects/colophon-wt/linked")
        try make("home/projects/colophon-wt/linked/sdk/apple")
        let loose = try make("home/projects/colophon-wt/loose")
        let app = try make("home/projects/fawn")
        try fm.createDirectory(atPath: app + "/packages", withIntermediateDirectories: true)
        try fm.createSymbolicLink(atPath: app + "/packages/ColophonSDK", withDestinationPath: linked + "/sdk/apple")
        try """
        [colophon]
        # The local checkout used offline. COLOPHON_SDK_CHECKOUT overrides it.
        checkout = "~/projects/colophon-wt/fawn-39a42a48"

        [colophon.apple]
        xcframework = "sdk/apple/ColophonFFI.xcframework"
        link = "packages/ColophonSDK"

        [reader.apple]
        xcframework = "build/reader-apple/ReaderFFI.xcframework"
        build = "scripts/build-apple.sh in the checkout"
        """.write(toFile: app + "/pins.toml", atomically: true, encoding: .utf8)
        let framework = try make("home/projects/colophon-wt/fawn-39a42a48/sdk/apple/ColophonFFI.xcframework")
        let reader = try make("home/projects/fawn/build/reader-apple/ReaderFFI.xcframework")
        let otherBuild = try make("home/projects/fawn/build/dd")
        let target = try make("home/projects/colophon-wt/fawn-39a42a48/target")
        let pins = Pins.load(o, environment: ["SUITE_JOIN_CHECKOUT": base.appendingPathComponent("elsewhere").path])
        XCTAssertEqual(pins.pinnedBy(pinned), "fawn/pins.toml", "a pinned checkout is never removed whole")
        XCTAssertEqual(pins.pinnedBy(base.appendingPathComponent("home/projects/colophon-wt").path), "fawn/pins.toml",
                       "nor is a folder holding one")
        XCTAssertEqual(pins.pinnedBy(framework + "/Info.plist"), "fawn/pins.toml", "a pinned artifact and what is in it")
        XCTAssertEqual(pins.pinnedBy(reader), "fawn/pins.toml", "relative to the repository itself")
        XCTAssertEqual(pins.pinnedBy(app + "/build"), "fawn/pins.toml", "a folder holding a pinned artifact")
        XCTAssertNil(pins.pinnedBy(app), "a repository is not kept by what its own pins name inside it")
        XCTAssertEqual(pins.pinnedBy(linked), "fawn/pins.toml", "holds what a link points at")
        XCTAssertEqual(pins.pinnedBy(base.appendingPathComponent("elsewhere").path), "$SUITE_JOIN_CHECKOUT")
        XCTAssertNil(pins.pinnedBy(target), "rebuildable output inside a checkout is not pinned")
        XCTAssertNil(pins.pinnedBy(otherBuild))
        XCTAssertEqual(pins.insideCheckout(target), "fawn/pins.toml")
        XCTAssertNil(pins.pinnedBy(loose))

        // A session claimed all three; at its end the pinned two stay, unclaimed.
        o.pins = pins
        _ = try Claims.claim([pinned, linked, loose], kind: .scratch, holder: "devdisk:s", ttl: 3600, store: store)
        let results = try Claims.finish(owner: "s", apply: true, options: o, store: store, selection: .all)
        let by = Dictionary(uniqueKeysWithValues: results.map { ($0.path, $0) })
        XCTAssertEqual(by[pinned]?.outcome, "kept")
        XCTAssertEqual(by[pinned]?.detail, "pinned by fawn/pins.toml; the claim ended")
        XCTAssertEqual(by[linked]?.outcome, "kept")
        XCTAssertEqual(by[loose]?.outcome, "removed")
        XCTAssertTrue(fm.fileExists(atPath: pinned) && fm.fileExists(atPath: linked))
        XCTAssertTrue(Claims.live(store).isEmpty, "the claims ended")

        // A scan offers nothing pinned.
        o.pressroom = store.live()
        let found = Protection.apply([Finding(category: .worktrees, path: linked, tier: .safe, reason: "", action: .delete)],
                                     o, activity: Activity())
        XCTAssertEqual(found.first?.tier, .info)
        XCTAssertEqual(found.first?.reason, "kept: pinned by fawn/pins.toml")
        // Output inside a pinned checkout goes by the normal rules, once idle for 14 days.
        let output = { (age: Int) in
            Protection.apply([Finding(category: .artifacts, path: target, ageDays: age, tier: .safe, reason: "", action: .delete)],
                             o, activity: Activity()).first
        }
        XCTAssertEqual(output(9)?.tier, .review)
        XCTAssertEqual(output(9)?.reason, "inside a checkout fawn/pins.toml pins; used within 14 days")
        XCTAssertEqual(output(20)?.tier, .safe)
    }

    func testWhereOpensLargeFoldersAndHiddenCollapses() throws {
        try make("home/projects/big/a", file: "x.bin")
        try make("home/projects/big/b", file: "y.bin")
        try make("home/projects/small", file: "z.bin")
        let root = base.appendingPathComponent("home/projects").path
        let tree = Where.tree(root, depth: 3, open: 12 << 10)
        let big = tree.children.first { $0.path.hasSuffix("/big") }
        XCTAssertEqual(tree.children.first?.path, big?.path, "largest first")
        XCTAssertEqual(big?.children.count, 2, "a folder over the threshold is opened")
        XCTAssertEqual(tree.children.first { $0.path.hasSuffix("/small") }?.children.count, 0)
        XCTAssertEqual(tree.bytes, tree.children.reduce(0) { $0 + $1.bytes })
        XCTAssertEqual(Hidden.collapse(["/a/b/c", "/a/b", "/x", "/a/bc"]), ["/x", "/a/b", "/a/bc"])
    }

    func testStaleDeviceSupportNeedsReview() throws {
        let o = try options([.xcode])
        let old = try make("home/Library/Developer/Xcode/visionOS DeviceSupport/RealityDevice14,1 1.1.1 (21O224)", daysOld: 400)
        let current = try make("home/Library/Developer/Xcode/iOS DeviceSupport/iPhone19,2 27.2 (24B119)", daysOld: 10)
        let findings = Scanner.scan(o).findings
        XCTAssertEqual(findings.first { $0.path == old }?.tier, .review, "the only set for a device, but over 180 days old")
        XCTAssertEqual(findings.first { $0.path == current }?.tier, .info)
    }

    func testOwnInvocationIsNotAUseOfThePathsItNames() {
        let ps = """
          100     1 /Applications/Claude.app/Contents/MacOS/Claude --project /tmp/work/site
          200   100 /bin/zsh -c devdisk clean --path /tmp/work/site --apply
          300   200 devdisk clean --path /tmp/work/site --apply
          400     1 node /tmp/work/site/server.js
        """
        let commands = Activity.othersCommands(psOutput: ps, pid: 300)
        XCTAssertEqual(commands.count, 2, "this process and the shell that carries its command are left out")
        XCTAssertTrue(commands.contains { $0.hasPrefix("node ") }, "another process naming the path still protects it")
        XCTAssertTrue(commands.contains { $0.contains("Claude") }, "an ancestor that is not this invocation still counts")
    }

    func testInvocationThroughPressIsNotAUseOfThePathsItNames() {
        let ps = """
          100     1 /Applications/Claude.app/Contents/MacOS/Claude --project /tmp/work/site
          200   100 /bin/zsh -c press disk clean --path /tmp/work/site --apply
          300   200 /Applications/Pressroom.app/Contents/MacOS/devdisk clean --path /tmp/work/site --apply
        """
        let commands = Activity.othersCommands(psOutput: ps, pid: 300)
        XCTAssertEqual(commands, ["/Applications/Claude.app/Contents/MacOS/Claude --project /tmp/work/site"],
                       "the shell that ran press disk carries this invocation")
    }

    func testAShellDoingMoreThanThisInvocationStillCounts() {
        let ps = """
          200     1 /bin/zsh -c press disk clean --path /tmp/work/site --apply; node /tmp/work/site/server.js
          300   200 /Applications/Pressroom.app/Contents/MacOS/devdisk clean --path /tmp/work/site --apply
        """
        let commands = Activity.othersCommands(psOutput: ps, pid: 300)
        XCTAssertEqual(commands.count, 1, "a shell that also runs the site is a use of it")
    }

    func testOnlyACommandOfItsOwnCarriesThisInvocation() {
        XCTAssertTrue(Activity.carriesInvocation("/bin/zsh -c press disk clean --path /tmp/a --apply"))
        XCTAssertTrue(Activity.carriesInvocation("/opt/homebrew/bin/devdisk sim release --udid X"))
        XCTAssertFalse(Activity.carriesInvocation("vim /tmp/a/press disk notes"))
        XCTAssertFalse(Activity.carriesInvocation("node server.js --name devdisk-demo /tmp/a"))
        XCTAssertFalse(Activity.carriesInvocation("/bin/sh -c press disk clean --path /tmp/a > /tmp/a/log"))
    }

    func testFinishKeepsAClaimedCloneWithUnsavedWorkOrThatAProcessNames() throws {
        var o = try options([.tmp])
        let store = try claimStore(o)
        let clone = try make("tmp/scratch-clone")
        let named = try make("tmp/served-folder")
        o.activity = Activity(commands: ["node \(named)/server.js"])
        _ = try Claims.claim([clone, named], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store)
        // A repository made after the claim.
        XCTAssertEqual(Shell.run("git", ["-C", clone, "init", "-q"]).status, 0)
        let results = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(results.map(\.outcome), ["kept", "kept"], results.map(\.detail).joined(separator: "; "))
        XCTAssertTrue(fm.fileExists(atPath: clone), "an untracked file is unsaved work")
        XCTAssertTrue(fm.fileExists(atPath: named), "a running process names it")
    }

    func testFinishKeepsAFolderHoldingACheckoutWithUnsavedWork() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let outer = try make("tmp/scratch-outer")
        let committed = try make("tmp/scratch-committed", file: "a.txt")
        _ = try Claims.claim([outer, committed], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store)
        let nested = try make("tmp/scratch-outer/deep/clone")
        XCTAssertEqual(Shell.run("git", ["-C", nested, "init", "-q"]).status, 0)
        for args in [["init", "-q"], ["add", "a.txt"],
                     ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-qm", "one"]] {
            XCTAssertEqual(Shell.run("git", ["-C", committed] + args).status, 0, args.joined(separator: " "))
        }
        let results = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(results.map(\.outcome), ["kept", "kept"], results.map(\.detail).joined(separator: "; "))
        XCTAssertTrue(fm.fileExists(atPath: nested), "a nested checkout with an untracked file is unsaved work")
        XCTAssertTrue(fm.fileExists(atPath: committed), "a commit on no remote branch is unsaved work")
    }

    func testALinkedWorktreeIsClaimedOnlyAsAWorktreeAndDetachedWorkIsKept() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = try make("tmp/origin-repo", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        git("add", "a.txt", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init", in: repo)
        let wt = base.appendingPathComponent("tmp/linked-wt").path
        git("worktree", "add", "-q", "--detach", wt, in: repo)
        XCTAssertThrowsError(try Claims.claim([wt], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store))

        // A clone whose only commit sits on a detached HEAD, inside a scratch folder.
        let outer = try make("tmp/scratch-detached")
        _ = try Claims.claim([outer], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store)
        let clone = outer + "/clone"
        git("clone", "-q", repo, clone, in: outer)
        git("checkout", "-q", "--detach", in: clone)
        try "b".write(toFile: clone + "/b.txt", atomically: true, encoding: .utf8)
        git("add", "b.txt", in: clone)
        git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "detached", in: clone)
        let results = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(results.map(\.outcome), ["kept"], results.map(\.detail).joined(separator: "; "))
        XCTAssertTrue(fm.fileExists(atPath: clone + "/b.txt"))

        // A fresh checkout whose history a linked worktree elsewhere shares, and a bare repository.
        let shared = try make("tmp/scratch-shared")
        let bare = try make("tmp/scratch-bare")
        _ = try Claims.claim([shared, bare], kind: .scratch, holder: "devdisk:b", ttl: 3600, store: store)
        git("clone", "-q", repo, shared + "/main", in: shared)
        git("worktree", "add", "-q", "--detach", base.appendingPathComponent("tmp/elsewhere-wt").path, in: shared + "/main")
        git("clone", "-q", "--bare", repo, bare + "/mirror.git", in: bare)
        let more = try Claims.finish(owner: "b", apply: true, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(more.map(\.outcome), ["kept", "kept"], more.map(\.detail).joined(separator: "; "))
    }

    func testAnOwnersWorktreeLeavesFromAnExcludedRootEvenClaimedTwiceOrAsBuild() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = try make("tmp/wt-origin", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        git("add", "a.txt", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init", in: repo)
        let root = try make("tmp/excluded-wt-root")
        o.excludes = [root]
        let wt = root + "/sdk-check"
        git("worktree", "add", "-q", "--detach", wt, in: repo)

        // Named as a build folder, a worktree is claimed as a worktree.
        XCTAssertEqual(ClaimCommand.run("claim", [wt, "--kind", "build", "--owner", "w"], store: store), 0)
        XCTAssertEqual(Claims.live(store).map { Claims.claimKind(of: $0) }, [.worktree])
        // The same owner holding a second claim on it does not keep it.
        _ = try store.add(wt, kind: .worktree, holder: "devdisk:w", ttl: 3600)
        XCTAssertEqual(Claims.live(store).count, 2)
        // Another owner's exclusion-list folder stays out of reach: only a claimed worktree leaves.
        let results = try Claims.finish(owner: "w", apply: true, options: o, store: store, selection: .paths([wt]))
        XCTAssertEqual(Set(results.map(\.outcome)), ["removed"], results.map(\.detail).joined(separator: "; "))
        XCTAssertFalse(fm.fileExists(atPath: wt), "clean and merged, it left through git from under the excluded root")
        XCTAssertTrue(Claims.live(store).isEmpty, "both claims ended")
        XCTAssertTrue(fm.fileExists(atPath: root), "the excluded root itself stays")
    }

    /// A worktree claimed through a link to it is finished through the link or through its real
    /// path, removed by git at its real path; the link goes with it and nothing else does.
    func testAWorktreeClaimedThroughALinkFinishesByEitherPath() throws {
        // "old": a claim recorded with the link path, as devdisk before 0.11.16 stored it.
        for finishBy in ["link", "real", "old"] {
            var o = try options([.tmp])
            o.activity = Activity()
            let store = try claimStore(o)
            let repo = try make("tmp/link-origin-\(finishBy)", file: "a.txt")
            git("init", "-q", "-b", "main", in: repo)
            git("add", "a.txt", in: repo)
            git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init", in: repo)
            let checkouts = try make("tmp/Checkouts-\(finishBy)")
            let real = checkouts + "/wt"
            git("worktree", "add", "-q", "--detach", real, in: repo)
            let link = try make("tmp/links-\(finishBy)") + "/wt"
            try fm.createSymbolicLink(atPath: link, withDestinationPath: real)

            if finishBy == "old" {
                _ = try store.add(link, kind: .worktree, holder: "devdisk:w", ttl: 3600)
            } else {
                XCTAssertEqual(ClaimCommand.run("claim", [link, "--kind", "worktree", "--owner", "w"], store: store), 0)
                XCTAssertEqual(Claims.live(store).first?.paths.first, Claims.real(real), "the claim records the real folder")
            }
            let named = finishBy == "real" ? real : link
            let results = try Claims.finish(owner: "w", apply: true, options: o, store: store, selection: .paths([named]))
            XCTAssertEqual(results.map(\.outcome), ["removed"], "finish by \(finishBy): " + results.map(\.detail).joined(separator: "; "))
            XCTAssertFalse(fm.fileExists(atPath: real), "git removed the real worktree")
            XCTAssertTrue(Claims.live(store).isEmpty, "the claim ended")
            XCTAssertTrue(fm.fileExists(atPath: checkouts), "the worktree's parent stays")
            if finishBy != "real" {
                XCTAssertNil(try? fm.destinationOfSymbolicLink(atPath: link), "the link that named it went with it")
            }
            XCTAssertTrue(fm.fileExists(atPath: repo + "/a.txt"), "the main checkout stays")
        }
    }

    /// A link inside a claimed folder that points outside it is removed as a link: what it points
    /// to stays, wherever it is.
    /// An owner finishes part of its own claim: the named paths go by the claim's rules, several in
    /// one call, and the claim stays. Another's lease inside, a link out, and anything inside a
    /// claimed worktree stay.
    func testFinishingAPathInsideAClaimLeavesTheClaim() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let build = try make("tmp/part-build")
        let a = try make("tmp/part-build/a")
        let b = try make("tmp/part-build/b")
        let leasedByOther = try make("tmp/part-build/c")
        let outside = try make("tmp/elsewhere-part/keep", file: "precious.txt")
        _ = try Claims.claim([build], kind: .build, holder: "devdisk:p", ttl: 3600, store: store)
        _ = try store.add(leasedByOther, kind: .build, holder: "another-tool", ttl: 3600)
        try fm.createSymbolicLink(atPath: build + "/out", withDestinationPath: outside)

        let dry = try Claims.finish(owner: "p", apply: false, options: o, store: store, selection: .paths([a, b]))
        XCTAssertEqual(dry.map(\.outcome), ["would-remove", "would-remove"], dry.map(\.detail).joined(separator: "; "))
        let results = try Claims.finish(owner: "p", apply: true, options: o, store: store,
                                        selection: .paths([a, b, leasedByOther, build + "/out", "/nowhere/x"]))
        XCTAssertEqual(results.map(\.outcome), ["removed", "removed", "kept", "kept", "kept"], results.map(\.detail).joined(separator: "; "))
        XCTAssertFalse(fm.fileExists(atPath: a))
        XCTAssertFalse(fm.fileExists(atPath: b))
        XCTAssertTrue(fm.fileExists(atPath: leasedByOther), "another owner's lease inside stays")
        XCTAssertTrue(results[2].detail.contains("another-tool"))
        XCTAssertTrue(fm.fileExists(atPath: outside + "/precious.txt"), "a link never carries a removal out of the claim")
        XCTAssertTrue(results[4].detail.contains("not inside a claim"))
        XCTAssertTrue(fm.fileExists(atPath: build), "the claimed folder stays")
        XCTAssertEqual(Claims.live(store).filter { $0.holder.hasPrefix("devdisk:p") }.count, 1, "and so does its claim")

        // Inside a claimed worktree nothing goes but the whole worktree, through git.
        let repo = try make("tmp/part-origin", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        git("add", "a.txt", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init", in: repo)
        let wt = base.appendingPathComponent("tmp/part-wt").path
        git("worktree", "add", "-q", "--detach", wt, in: repo)
        XCTAssertEqual(ClaimCommand.run("claim", [wt, "--kind", "worktree", "--owner", "p"], store: store), 0)
        let inWorktree = try Claims.finish(owner: "p", apply: true, options: o, store: store, selection: .paths([wt + "/a.txt"]))
        XCTAssertEqual(inWorktree.map(\.outcome), ["kept"])
        XCTAssertTrue(fm.fileExists(atPath: wt + "/a.txt"))
    }

    func testALinkOutOfAClaimedFolderIsNeverFollowed() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let outside = try make("tmp/elsewhere/keep", file: "precious.txt")
        let scratch = try make("tmp/scratch-with-link")
        _ = try Claims.claim([scratch], kind: .scratch, holder: "devdisk:l", ttl: 3600, store: store)
        try fm.createSymbolicLink(atPath: scratch + "/out", withDestinationPath: outside)
        let results = try Claims.finish(owner: "l", apply: true, options: o, store: store, selection: .scope(nil))
        XCTAssertEqual(results.map(\.outcome), ["removed"], results.map(\.detail).joined(separator: "; "))
        XCTAssertFalse(fm.fileExists(atPath: scratch))
        XCTAssertTrue(fm.fileExists(atPath: outside + "/precious.txt"), "the link's target stays")
        XCTAssertTrue(fm.fileExists(atPath: (outside as NSString).deletingLastPathComponent), "and its parent")

        // A claim made through a link to a folder outside is the folder's, not the link's.
        let viaLink = try make("tmp/links-out") + "/to-elsewhere"
        try fm.createSymbolicLink(atPath: viaLink, withDestinationPath: outside)
        XCTAssertThrowsError(try Claims.claim([viaLink], kind: .scratch, holder: "devdisk:l", ttl: 3600, store: store),
                             "a build or scratch claim is never taken through a symbolic link")
        XCTAssertTrue(fm.fileExists(atPath: outside + "/precious.txt"))
    }

    func testABuildOrScratchClaimHoldingAnyRepositoryIsKept() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = try make("tmp/upstream", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        git("add", "a.txt", in: repo)
        git("-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init", in: repo)
        let outer = try make("tmp/scratch-clean-clone")
        let plain = try make("tmp/scratch-plain")
        _ = try Claims.claim([outer, plain], kind: .scratch, holder: "devdisk:c", ttl: 3600, store: store)
        git("clone", "-q", repo, outer + "/deep/node_modules/clone", in: outer)
        XCTAssertThrowsError(try Claims.claim([outer], kind: .scratch, holder: "devdisk:z", ttl: 3600, store: store),
                             "a folder holding a repository is refused as a claim")
        let results = try Claims.finish(owner: "c", apply: true, options: o, store: store, selection: .scope(nil))
        let by = Dictionary(uniqueKeysWithValues: results.map { ($0.path, $0.outcome) })
        XCTAssertEqual(by[outer], "kept", "even a clean, pushed clone, at any depth")
        XCTAssertEqual(by[plain], "removed")
    }

    func testNothingInsideARepositorysOwnStoreIsBuildOrScratch() throws {
        var o = try options([.tmp])
        o.activity = Activity()
        let store = try claimStore(o)
        let repo = try make("tmp/store-repo", file: "a.txt")
        git("init", "-q", "-b", "main", in: repo)
        let objects = repo + "/.git/objects/ab"
        try fm.createDirectory(atPath: objects, withIntermediateDirectories: true)
        XCTAssertThrowsError(try Claims.claim([objects], kind: .scratch, holder: "devdisk:d", ttl: 3600, store: store))
        XCTAssertThrowsError(try Claims.claim([repo + "/.git"], kind: .build, holder: "devdisk:d", ttl: 3600, store: store))
        let bare = try make("tmp/store-bare")
        git("init", "-q", "--bare", bare + "/m.git", in: bare)
        let inBare = bare + "/m.git/objects/cd"
        try fm.createDirectory(atPath: inBare, withIntermediateDirectories: true)
        XCTAssertThrowsError(try Claims.claim([inBare], kind: .scratch, holder: "devdisk:d", ttl: 3600, store: store))
        XCTAssertNotNil(Rules.insideRepositoryStore(inBare))
        XCTAssertNil(Rules.insideRepositoryStore(repo + "/build"), "build output beside .git is a project's, not its store")
    }

    func testAnOldWorktreeClaimCannotBeRenewedAsScratch() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        let old = try make("tmp/old-checkout", daysOld: 5)
        _ = try Claims.claim([old], kind: .worktree, holder: "devdisk:a", ttl: 3600, store: store)
        XCTAssertThrowsError(try Claims.claim([old], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store))
    }

    func testOnlyWhatWasMadeInTheLastDayCanBeClaimedAsBuildOrScratch() throws {
        let o = try options([.tmp])
        let store = try claimStore(o)
        let fresh = try make("tmp/fresh-clone")
        let old = try make("tmp/someone-elses-checkout")
        try fm.setAttributes([.creationDate: Date().addingTimeInterval(-3 * 86400)], ofItemAtPath: old)
        XCTAssertThrowsError(try Claims.claim([fresh, old], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store))
        XCTAssertTrue(Claims.live(store).isEmpty, "a refusal claims nothing, not even the fresh path")
        XCTAssertThrowsError(try Claims.claim([old], kind: .build, holder: "devdisk:a", ttl: 3600, store: store))
        XCTAssertNoThrow(try Claims.claim([old], kind: .worktree, holder: "devdisk:a", ttl: 3600, store: store),
                         "a worktree claim is removed only when clean and pushed, so age does not matter")
        let first = try Claims.claim([fresh], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store)
        XCTAssertEqual(first.count, 1)
        try fm.setAttributes([.creationDate: Date().addingTimeInterval(-3 * 86400)], ofItemAtPath: fresh)
        XCTAssertNoThrow(try Claims.claim([fresh], kind: .scratch, holder: "devdisk:a", ttl: 3600, store: store),
                         "the same owner renews its own claim after a day")
        XCTAssertThrowsError(try Claims.claim([fresh], kind: .scratch, holder: "devdisk:b", ttl: 3600, store: store),
                             "another owner cannot take it over as scratch")
    }

    func testFreshCachesNeedReview() throws {
        let o = try options([.caches])
        let registry = try make("home/.cargo/registry/cache/index.crates.io", daysOld: 2)
        let parent = (registry as NSString).deletingLastPathComponent
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-90 * 86400)], ofItemAtPath: parent)
        let finding = Scanner.scan(o).findings.first { $0.path.hasSuffix(".cargo/registry") }
        XCTAssertEqual(finding?.tier, .review, "a crate downloaded two levels down counts as recent use")
    }

    func testExclusionListProtectsPathsAndGlobs() throws {
        var o = try options([.artifacts, .tmp])
        let kept = try make("home/projects/wt/h1-build/node_modules", daysOld: 30)
        let other = try make("home/projects/app/node_modules", daysOld: 30)
        let review = try make("tmp/review-colophon05c", daysOld: 10)
        let plain = try make("tmp/unrelated", daysOld: 10)
        o.excludes = [base.appendingPathComponent("home/projects/wt").path, base.path + "/tmp/review-colophon05*"]
        let findings = Scanner.scan(o).findings
        let finding = { (path: String) in findings.first { $0.path == path } }
        XCTAssertEqual(finding(kept)?.tier, .info)
        XCTAssertEqual(finding(kept)?.action, Action.none)
        XCTAssertEqual(finding(review)?.tier, .info)
        XCTAssertEqual(finding(other)?.tier, .safe)
        XCTAssertEqual(finding(plain)?.tier, .safe)

        var request = CleanRequest()
        request.categories = [.artifacts, .tmp]
        request.paths = [kept]
        request.allowReview = true
        request.apply = true
        let removed = Cleaner.clean(findings, request, options: o).map(\.path)
        XCTAssertFalse(removed.contains(kept), "an excluded path cannot be removed even when named")
        XCTAssertTrue(fm.fileExists(atPath: kept))

        // A finding that contains a protected path is protected too.
        o.excludes = [review + "/data.bin"]
        XCTAssertEqual(Scanner.scan(o).findings.first { $0.path == review }?.tier, .info)
    }

    func testTmpWorktreeLeavesThroughGit() throws {
        let o = try options([.tmp])
        let wt = try make("tmp/review-wt", daysOld: 10)
        try "gitdir: /repos/main/.git/worktrees/review-wt\n".write(toFile: wt + "/.git", atomically: true, encoding: .utf8)
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-10 * 86400)], ofItemAtPath: wt + "/.git")
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-10 * 86400)], ofItemAtPath: wt)
        let finding = Scanner.scan(o).findings.first { $0.path == wt }
        XCTAssertEqual(finding?.action, .command(["git", "-C", "/repos/main", "worktree", "remove", wt]))
    }

    func testAScanCutShortNeverLooksLikeGrowth() {
        let monday = Date(timeIntervalSince1970: 2_000_000_000), tuesday = monday.addingTimeInterval(86400)
        let gb: Int64 = 1 << 30
        // Monday's scan ran out of time: /r and /r/big are unknown, /r/small and its folders known.
        let first = WhereSnapshot(root: "/r", at: monday, sizes: ["/r/small": gb, "/r/small/a": gb, "/r/small/a/x": gb], depth: 3)
        let whole: [String: Int64] = ["/r": 9 * gb, "/r/big": 6 * gb, "/r/big/new": 6 * gb, "/r/small": 3 * gb,
                                      "/r/small/a": gb, "/r/small/a/x": gb, "/r/small/b": 2 * gb, "/r/small/a/x/deep": gb]
        let grew = Where.growth(from: first, to: whole, minimum: 1)
        XCTAssertEqual(grew.map(\.path), ["/r/small", "/r/small/b"], "what Monday never measured is not growth")
        XCTAssertEqual(grew.last?.before, 0, "new inside a folder whose subfolders were listed")

        // Tuesday's was cut short too: what it did not finish keeps Monday's size and Monday's time.
        let second = WhereSnapshot(root: "/r", at: tuesday, sizes: ["/r/small/a": 2 * gb], depth: 3, previous: first)
        XCTAssertEqual(second.folders["/r/small"]?.at, monday)
        XCTAssertEqual(second.folders["/r/small/a"]?.at, tuesday)
        XCTAssertNil(second.folders["/r/small/a/x"], "gone when its parent was listed again")
        XCTAssertEqual(Where.growth(from: second, to: ["/r/small": 2 * gb], minimum: 1).first?.since, monday)
    }

    func testAnOwnerGivesBackItsBuildFolderUnderAnExcludedParent() throws {
        var o = try options([.tmp])
        let store = try claimStore(o)
        let mine = try make("tmp/sessions/me/build")
        let named = try make("tmp/sessions/me/named")
        let holding = try make("tmp/sessions/me/holding")
        let parent = (((mine as NSString).deletingLastPathComponent) as NSString).deletingLastPathComponent
        o.excludes = [parent, named, holding + "/keep"]
        o.activity = Activity()
        _ = try Claims.claim([mine, named, holding], kind: .build, holder: Claims.holder("a", scope: nil), ttl: 3600, store: store)
        XCTAssertNotNil(Protection.exclusion(for: mine, o), "devdisk still never offers it on its own")
        let done = try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(done.filter { $0.outcome == "removed" }.map(\.path), [mine])
        XCTAssertTrue(fm.fileExists(atPath: named), "a line that names the folder keeps it")
        XCTAssertTrue(fm.fileExists(atPath: holding), "and so does one that names something inside it")
        // Another owner's claim is not one to give back.
        let theirs = try make("tmp/sessions/me/theirs")
        _ = try Claims.claim([theirs], kind: .build, holder: Claims.holder("b", scope: nil), ttl: 3600, store: store)
        XCTAssertEqual(try Claims.finish(owner: "a", apply: true, options: o, store: store, selection: .paths([theirs])).filter { $0.outcome == "removed" }.count, 0)
        XCTAssertTrue(fm.fileExists(atPath: theirs))
    }

    func testANamedSimulatorLeftUnusedIsOnlyEverForReview() {
        let now = Date(timeIntervalSince1970: 2_000_000_000)
        let device: [String: Any] = ["udid": "L", "name": "My iPhone", "state": "Shutdown",
                                   "lastUsedAt": ISO8601DateFormatter().string(from: now.addingTimeInterval(-8 * 86400))]
        func left(_ d: [String: Any], leased: Set<String> = [], driven: Set<String>? = [], seen: [String: Date] = [:]) -> Bool {
            Rules.ownerlessDevice(d, leased: leased, driven: driven, seen: seen, now: now, days: 7)
        }
        XCTAssertTrue(left(device))
        XCTAssertFalse(left(device, leased: ["L"]))
        XCTAssertFalse(left(device, driven: ["L"]))
        XCTAssertFalse(left(device, driven: nil), "no process list, nothing known to be idle")
        XCTAssertFalse(left(device, seen: ["L": now.addingTimeInterval(-86400)]))
    }

    func testWhereRecordsSizesAndShowsWhatGrew() throws {
        try make("home/data/logs/app", file: "a.bin")
        try make("home/data/logs/app/deep/deeper", file: "b.bin")
        try make("home/data/cache", file: "c.bin")
        let root = base.appendingPathComponent("home").path
        let first = Where.scan(root, depth: 4, budget: 60)
        XCTAssertTrue(first.finished)
        XCTAssertEqual(first.sizes[root], first.tree.bytes)
        XCTAssertNotNil(first.sizes[root + "/data/logs/app/deep"], "folders down to the depth asked are recorded")
        XCTAssertEqual(first.sizes[root + "/data"], (first.sizes[root + "/data/logs"] ?? 0) + (first.sizes[root + "/data/cache"] ?? 0))

        let url = base.appendingPathComponent("state/where.json")
        Where.save(WhereSnapshot(root: root, at: Date(), sizes: first.sizes, depth: 4), to: url)
        let before = try XCTUnwrap(Where.load(url))
        fm.createFile(atPath: root + "/data/logs/app/grown.bin", contents: Data(count: 1 << 20))
        try make("home/data/logs/new", file: "n.bin")
        let second = Where.scan(root, depth: 4, budget: 60)
        let grew = Where.growth(from: before, to: second.sizes, minimum: 512 << 10).map(\.path)
        XCTAssertEqual(grew, [root, root + "/data", root + "/data/logs", root + "/data/logs/app"])
        XCTAssertFalse(grew.contains(root + "/data/cache"))
        XCTAssertEqual(Where.growth(from: before, to: second.sizes, minimum: 1).first { $0.path == root + "/data/logs/new" }?.before, 0,
                       "a new folder counts from zero")

        // Out of time, a scan stops and says its sizes are lower bounds; nothing cut is recorded.
        let cut = Where.scan(root, depth: 4, budget: 0.000_001)
        XCTAssertFalse(cut.finished)
        XCTAssertEqual(cut.tree.partial, true)
        XCTAssertNil(cut.sizes[root])
        XCTAssertFalse(Walker.measure(root, deadline: Walker.clock()).complete)
        XCTAssertTrue(Walker.measure(root, deadline: Walker.deadline(in: 60)).complete)
    }

    func testWorktreeIsSafeOnlyWhenNothingWouldBeLost() throws {
        let repo = base.appendingPathComponent("home/projects/repo").path
        let remote = base.appendingPathComponent("remote.git").path
        try fm.createDirectory(atPath: repo, withIntermediateDirectories: true)
        try fm.createDirectory(atPath: remote, withIntermediateDirectories: true)
        git("init", "-q", "--bare", in: remote)
        git("init", "-q", "-b", "main", in: repo)
        git("remote", "add", "origin", remote, in: repo)
        let commit = { (dir: String) in self.git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "c", in: dir) }
        commit(repo)
        let wt = { (name: String) -> String in
            let path = self.base.appendingPathComponent("tmp/" + name).path
            self.git("worktree", "add", "-q", "--detach", path, in: repo)
            return path
        }
        let clean = wt("clean")
        XCTAssertNil(Rules.unsavedWork(worktree: clean, repo: repo), "clean, and its commit is the main checkout's")

        let detached = wt("detached")
        commit(detached)
        XCTAssertEqual(Rules.unsavedWork(worktree: detached, repo: repo), "commits that are neither merged nor pushed",
                       "a commit only a detached HEAD reaches would be lost")
        git("push", "-q", "origin", "HEAD:refs/heads/kept", in: detached)
        git("fetch", "-q", "origin", in: repo)
        XCTAssertNil(Rules.unsavedWork(worktree: detached, repo: repo), "once pushed, nothing is lost")

        let untracked = wt("untracked")
        git("config", "status.showUntrackedFiles", "no", in: repo)
        try "notes".write(toFile: untracked + "/notes.txt", atomically: true, encoding: .utf8)
        XCTAssertEqual(Rules.unsavedWork(worktree: untracked, repo: repo), "uncommitted changes or untracked files",
                       "untracked files count even when the repository hides them from status")

        // The temporary-folder rule asks the same question of an old worktree.
        let old = Date().addingTimeInterval(-10 * 86400)
        for path in [clean, untracked] {
            for child in try fm.contentsOfDirectory(atPath: path) + [""] {
                try fm.setAttributes([.modificationDate: old], ofItemAtPath: path + "/" + child)
            }
        }
        let findings = Scanner.scan(try options([.tmp])).findings
        XCTAssertEqual(findings.first { $0.path.hasSuffix("/tmp/clean") }?.tier, .safe)
        XCTAssertEqual(findings.first { $0.path.hasSuffix("/tmp/untracked") }?.tier, .review)
    }

    func testACacheClaimFreesOnlyEntriesUnusedPastItsKeepDays() throws {
        var o = try options([.caches])
        let store = try claimStore(o)
        let cache = base.appendingPathComponent("home/ci/wt").path
        let stale = try make("home/ci/wt/stale", daysOld: 5)
        let fresh = try make("home/ci/wt/fresh", daysOld: 1)
        let stamped = try make("home/ci/wt/stamped", daysOld: 5)
        fm.createFile(atPath: stamped + "/.devdisk-used", contents: nil)
        try fm.setAttributes([.modificationDate: Date().addingTimeInterval(-5 * 86400)], ofItemAtPath: stamped)
        let jobbed = try make("home/ci/wt/jobbed", daysOld: 5)
        let deep = try make("home/ci/wt/fresh/target", daysOld: 9)

        // A detached worktree of a bare mirror counts as pushed when its commit is on a branch there.
        let mirror = base.appendingPathComponent("home/ci/repos/app.git").path
        let seed = base.appendingPathComponent("seed").path
        try fm.createDirectory(atPath: seed, withIntermediateDirectories: true)
        git("init", "-q", "-b", "main", in: seed)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "c", in: seed)
        git("clone", "-q", "--mirror", seed, mirror, in: base.path)
        let pushed = cache + "/pushed", local = cache + "/local"
        git("worktree", "add", "-q", "--detach", pushed, "main", in: mirror)
        git("worktree", "add", "-q", "--detach", local, "main", in: mirror)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "only here", in: local)
        XCTAssertEqual(Rules.linkedWorktreeRepository(pushed), mirror)
        let old = Date().addingTimeInterval(-5 * 86400)
        for path in [pushed, local] { try fm.setAttributes([.modificationDate: old], ofItemAtPath: path) }

        _ = try Claims.claim([cache], kind: .cache, holder: Claims.holder("ci", scope: nil) + "#keep=3", ttl: 3600, store: store)
        _ = try store.add(jobbed, kind: .build, holder: "pressroom-job", ttl: 3600)
        o.pressroom = store.live()
        XCTAssertEqual(o.pressroom?.leases.compactMap(Claims.keepDays), [3])

        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(stale), .safe, "unused for 5 days, kept for 3")
        XCTAssertEqual(tier(fresh), .info, "used yesterday")
        XCTAssertEqual(tier(stamped), .info, "the stamp says it was used today")
        XCTAssertEqual(tier(jobbed), .info, "a job's lease keeps it")
        XCTAssertEqual(tier(pushed), .safe)
        XCTAssertEqual(tier(local), .review, "a commit only this worktree has would be lost")
        let deepFinding = Finding(category: .caches, path: deep, tier: .safe, reason: "", action: .delete)
        XCTAssertEqual(Protection.apply([deepFinding], o, activity: Activity()).first?.tier, .info,
                       "below a direct child, the claim still protects")
        XCTAssertNotNil(o.pressroom?.covering(cache), "the folder itself stays claimed")

        let done = try Claims.finish(owner: "ci", apply: true, options: o, store: store, selection: .all)
        XCTAssertEqual(done.map(\.outcome), ["kept"], "a session ending leaves the rule for its cache standing")
        XCTAssertTrue(fm.fileExists(atPath: stale), "finish never removes a cache folder")
        XCTAssertEqual(Claims.live(store).map { $0.paths[0] }, [cache])
        let named = try Claims.finish(owner: "ci", apply: true, options: o, store: store, selection: .paths([cache]))
        XCTAssertEqual(named.map(\.outcome), ["released"])
        XCTAssertTrue(Claims.live(store).isEmpty)
    }

    /// A tool that stops reading early (git stopped at its timeout) once killed the whole cleaner.
    func testAToolThatDoesNotReadItsInputDoesNotEndDevdisk() {
        let result = Shell.run("/usr/bin/true", [], input: Data(count: 8 << 20))
        XCTAssertEqual(result.status, 0)
        usleep(200_000) // the writing thread meets the closed pipe
    }

    func testARuntimeImageLeftByAFailedRemovalIsReported() throws {
        let o = try options([.simulators])
        let assets = base.appendingPathComponent("AssetsV2").path
        let kept = assets + "/com_apple_MobileAsset_iOSSimulatorRuntime/aa.asset"
        let stray = assets + "/com_apple_MobileAsset_iOSSimulatorRuntime/bb.asset"
        for path in [kept, stray] { try fm.createDirectory(atPath: path + "/AssetData/Restore", withIntermediateDirectories: true) }
        let found = Rules.strayRuntimeImages(registered: [kept + "/AssetData"], assets: assets, o)
        XCTAssertEqual(found.map(\.path), [stray])
        XCTAssertEqual(found.first?.tier, .info)
    }

    /// The mini's CI cache: `~/luff-ci/wt/<repo>-<sha>` are detached worktrees of bare mirrors in
    /// `~/luff-ci/repos`, each holding ignored build output and the `.devdisk-used` stamp its reuser
    /// touched. A clean one past the claim's keep days is safe and `clean --apply` removes it
    /// through `git worktree remove` (no --force); one with a changed tracked file is kept.
    func testCacheClaimedCIWorktreesWithTheStampStayRemovable() throws {
        var o = try options([.caches])
        let store = try claimStore(o)
        let seed = base.appendingPathComponent("seed").path
        try fm.createDirectory(atPath: seed, withIntermediateDirectories: true)
        try "target/\n".write(toFile: seed + "/.gitignore", atomically: true, encoding: .utf8)
        try "a\n".write(toFile: seed + "/a.txt", atomically: true, encoding: .utf8)
        git("init", "-q", "-b", "main", in: seed)
        git("add", ".", in: seed)
        git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "c", in: seed)
        let mirror = base.appendingPathComponent("home/luff-ci/repos/colophon.git").path
        try fm.createDirectory(atPath: base.appendingPathComponent("home/luff-ci/repos").path, withIntermediateDirectories: true)
        git("clone", "-q", "--mirror", seed, mirror, in: base.path)
        let cache = base.appendingPathComponent("home/luff-ci/wt").path
        try fm.createDirectory(atPath: cache, withIntermediateDirectories: true)
        let clean = cache + "/colophon-aaaaaaaaaaaa", dirty = cache + "/colophon-bbbbbbbbbbbb"
        let old = Date().addingTimeInterval(-5 * 86400)
        for wt in [clean, dirty] {
            git("worktree", "add", "-q", "--detach", wt, "main", in: mirror)
            try fm.createDirectory(atPath: wt + "/target/debug", withIntermediateDirectories: true)
            fm.createFile(atPath: wt + "/target/debug/app", contents: Data(count: 4096))
            fm.createFile(atPath: wt + "/" + Rules.usedStamp, contents: nil)
            try fm.setAttributes([.modificationDate: old], ofItemAtPath: wt + "/" + Rules.usedStamp)
        }
        try "changed\n".write(toFile: dirty + "/a.txt", atomically: true, encoding: .utf8)
        for wt in [clean, dirty] { try fm.setAttributes([.modificationDate: old], ofItemAtPath: wt) }

        _ = try Claims.claim([cache], kind: .cache, holder: Claims.holder("ci", scope: nil) + "#keep=3", ttl: 3600, store: store)
        o.pressroom = store.live()
        let findings = Scanner.scan(o).findings
        let tier = { (path: String) in findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(clean), .safe, "clean, its commit on the mirror's branch, unused for 5 days")
        XCTAssertEqual(tier(dirty), .review, "a changed tracked file is work")

        var request = CleanRequest()
        request.categories = [.caches]
        request.apply = true
        let results = Cleaner.clean(findings, request, options: o)
        XCTAssertEqual(results.first { $0.path == clean }?.outcome, "removed")
        XCTAssertFalse(fm.fileExists(atPath: clean))
        XCTAssertNil(results.first { $0.path == dirty && $0.outcome == "removed" })
        XCTAssertTrue(fm.fileExists(atPath: dirty + "/a.txt"))
        let list = Shell.run("git", ["-C", mirror, "worktree", "list"]).output
        XCTAssertFalse(list.contains(clean), "git forgot the removed worktree")
        XCTAssertTrue(list.contains(dirty))
    }

    func testSimRunGivesTheSimulatorBackHoweverTheCommandEnds() throws {
        let ps = """
          200     1  2048    01:00:00 launchd_sim /Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/var/run/launchd_bootstrap.plist
          210   200  9000       05:00 /Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/Containers/Bundle/Application/AB/Fawn.app/Fawn --uitesting
          211   200  1000       05:00 /Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/Containers/Bundle/Application/AB/Fawn.app/PlugIns/W.appex/W
          212   200  4000       05:00 /Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/Containers/Bundle/Application/CD/FawnUITests-Runner.app/FawnUITests-Runner
          310     1  9000       05:00 /Users/x/Library/Developer/CoreSimulator/Devices/UDID-2/data/Containers/Bundle/Application/EF/Other.app/Other
        """
        XCTAssertEqual(Set(SimPlanner.apps(in: "UDID-1", psOutput: ps).values), [
            "/Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/Containers/Bundle/Application/AB/Fawn.app",
            "/Users/x/Library/Developer/CoreSimulator/Devices/UDID-1/data/Containers/Bundle/Application/CD/FawnUITests-Runner.app",
        ], "apps of that device only, extensions left out")
        XCTAssertEqual(SimPlanner.newestIPhonePro(["iPhone 16 Pro", "iPhone 17 Pro Max", "iPhone 17 Pro", "iPhone 17e", "iPad Pro 13"]),
                       "iPhone 17 Pro")
        func runtime(_ id: String, _ version: String, _ types: [String]) -> [String: Any] {
            ["identifier": id, "version": version, "platform": "iOS", "isAvailable": true,
             "supportedDeviceTypes": types.map { ["name": $0] }]
        }
        XCTAssertEqual(SimPlanner.defaultDeviceType([
            runtime("iOS-27-2-iPhone19-4", "27.2", ["iPhone Duo"]),
            runtime("iOS-27-2", "27.2", ["iPhone 18 Pro", "iPhone 18", "iPad Pro 13"]),
            runtime("iOS-27-1", "27.1", ["iPhone 17 Pro"]),
        ]), "iPhone 18 Pro", "a Duo-only runtime of the newest version is passed over")

        let out = base.appendingPathComponent("env.txt").path
        var running: Set<String> = ["already.there"]
        var terminated: [String] = [], released = 0
        func runner() -> SimRun {
            SimRun(udid: "UDID-1", lease: "sim-abc",
                   runningApps: { running },
                   terminate: { terminated.append($0) },
                   release: { released += 1 })
        }
        // Passes: the command sees the device; an app it started is terminated, one there before is not.
        let pass = runner().run(["/bin/sh", "-c", "printf '%s|%s|%s' \"$SIMULATOR_UDID\" \"$DESTINATION\" \"$DEVDISK_SIM_LEASE\" > \(out)"])
        XCTAssertEqual(pass, 0)
        XCTAssertEqual(try String(contentsOfFile: out, encoding: .utf8), "UDID-1|platform=iOS Simulator,id=UDID-1|sim-abc")
        XCTAssertEqual(released, 1)
        XCTAssertEqual(runner().run(["/bin/sh", "-c", "printf %s \"$1\" > \(out)", "sh", "-destination=$DESTINATION/${SIMULATOR_UDID}"]), 0)
        XCTAssertEqual(try String(contentsOfFile: out, encoding: .utf8), "-destination=platform=iOS Simulator,id=UDID-1/UDID-1",
                       "single-quoted names in arguments get the values")

        var r = runner()
        var calls = 0
        r.runningApps = { calls += 1; return calls == 1 ? [] : ["org.luff.fawn"] }
        XCTAssertEqual(r.run(["/bin/sh", "-c", "exit 7"]), 7, "a failing command's status comes back")
        XCTAssertEqual(terminated, ["org.luff.fawn"])
        XCTAssertEqual(released, 3)

        // devdisk is sent HUP (here by the command itself, as a closing terminal would): the
        // command is passed it and ends, and the simulator still goes back.
        for (signal, code) in [(SIGHUP, 129), (SIGTERM, 143), (SIGINT, 130)] {
            let start = Date()
            XCTAssertEqual(runner().run(["/bin/sh", "-c", "kill -\(signal) $PPID; exec sleep 30"]), Int32(code))
            XCTAssertLessThan(Date().timeIntervalSince(start), 10, "the command was passed the signal, not waited out")
        }
        XCTAssertEqual(released, 6)
        var action = sigaction()
        sigaction(SIGTERM, nil, &action)
        XCTAssertNil(action.__sigaction_u.__sa_handler.map { unsafeBitCast($0, to: Int.self) }.flatMap { $0 == 0 ? nil : $0 },
                     "default handling is restored afterwards")
    }

    func testBuildOutputInAnIdleRepositoryIsSafe() throws {
        let o = try options([.artifacts])
        let app = base.appendingPathComponent("home/projects/idle").path
        let plain = try make("home/projects/idle/dist", daysOld: 1)
        let part = try make("home/projects/idle/build/host-tests", daysOld: 1)
        let formatter = DateFormatter()
        formatter.dateFormat = "yyyy-MM-dd"
        let review = try make("home/projects/idle/build/reviews/\(formatter.string(from: Date()))-today", daysOld: 0)
        try "build/\ndist/\n".write(toFile: app + "/.gitignore", atomically: true, encoding: .utf8)
        git("init", "-q", "-b", "main", in: app)
        let past = Date().addingTimeInterval(-20 * 86400)
        let commit = Process()
        commit.executableURL = URL(fileURLWithPath: "/usr/bin/git")
        commit.arguments = ["-C", app, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "c"]
        commit.environment = ["GIT_COMMITTER_DATE": "@\(Int(past.timeIntervalSince1970)) +0000", "PATH": "/usr/bin:/bin"]
        try commit.run()
        commit.waitUntilExit()
        let tier = { (path: String) in Scanner.scan(o).findings.first { $0.path == path }?.tier }
        XCTAssertEqual(tier(plain), .review, "the index changed today")

        try fm.setAttributes([.modificationDate: past], ofItemAtPath: app + "/.git/index")
        XCTAssertEqual(Rules.repoIdleDays(app, now: Date()), 20)
        XCTAssertEqual(tier(plain), .safe, "nobody has worked here for 20 days")
        XCTAssertEqual(tier(part), .safe)
        XCTAssertEqual(tier(review), .review, "a review from today stays, however idle the repository")
    }

    func testAPressroomOlderThanTwoIsNeverUsed() {
        XCTAssertEqual(Rules.pressroomVersion("pressroom 0.2.2\n"), [0, 2, 2])
        XCTAssertNil(Rules.pressroomVersion("pressroom: unknown command version\n"), "0.1 has no version command")
        XCTAssertTrue(Rules.isUsable([0, 2, 2]))
        XCTAssertTrue(Rules.isUsable([1, 0]))
        XCTAssertFalse(Rules.isUsable([0, 1, 0]))
        XCTAssertFalse(Rules.isUsable(nil))
    }

    func testAnOldSimulatorRuntimeXcodeNoLongerUsesIsSafe() {
        let v = SimulatorRuntimes.version
        let xcode: Set<[Int]> = [v("27.2")]
        XCTAssertTrue(SimulatorRuntimes.superseded(version: v("27.0"), newest: v("27.2"), xcodeNeeds: xcode, active: false))
        XCTAssertFalse(SimulatorRuntimes.superseded(version: v("27.2"), newest: v("27.2"), xcodeNeeds: xcode, active: false),
                       "the newest runtime stays")
        XCTAssertFalse(SimulatorRuntimes.superseded(version: v("27.0"), newest: v("27.2"), xcodeNeeds: xcode, active: true),
                       "a booted or leased simulator runs on it")
        XCTAssertFalse(SimulatorRuntimes.superseded(version: v("27.0"), newest: v("27.2"), xcodeNeeds: [v("27.0"), v("27.2")], active: false),
                       "an installed Xcode still builds for it")
        XCTAssertEqual(v("27.0"), v("27"))
        XCTAssertEqual(SimulatorRuntimes.platform("com.apple.platform.iphonesimulator"), "iphonesimulator")
    }
}

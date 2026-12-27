# The local contract, version 1

What the daemon on one machine promises to the things on that machine: agents and people
who run work, and tools that clean up. Version `pressroom.local/1`; lease files are
`pressroom.lease/1`. Tested by `tests/end_to_end.rs`. Checked once by a separate agent on
2026-11-15; what it found and what was done is in `docs/review/2026-11-15-slice-1.md`.

This covers one machine. The report to Galley is `report-v1.md`; work placed from another
machine is `job-v1.md`; enrolment, grants and power are later contracts.

## Files

Everything is under `$PRESSROOM_HOME`, else `~/.pressroom`, readable by its user only.

| Path | What |
|---|---|
| `machine.conf` | What the owner declared. `key = value` lines. An unknown key or a bad value stops the daemon; it never falls back to a looser limit. |
| `sock` | The daemon's socket, mode 600 |
| `daemon.pid` | The running daemon's process. One daemon per home; a second refuses to start and exits 1, or 0 with `--if-not-running` (for login agents, which must not retry). A live daemon is never replaced, even when its socket does not answer the newcomer; only a file left by a process that is gone (or whose number now runs another program) is replaced. |
| `leases/<id>.json` | One file per live lease |
| `lanes/<repo>/<toolchain>/<n>/` | Cache lanes. `<repo>` and `<toolchain>` are canonical (rules 29 to 31). Beside `target/`: `pressroom-uses.json`, `pressroom-origins.json`, `pressroom-size` (rules 32 to 35). |
| `checkouts/`, `scratch/`, `results/` | Other managed folders |
| `events.log` | One JSON line per job start, end, refusal, supersession or stop, leased path found missing, cleaner run and fall in free disk |

`machine.conf` settings, all optional:

| Key | Default | Meaning |
|---|---|---|
| `name` | the host name | |
| `kind` | `workstation` | `workstation` (a person's own machine), `worker` or `server` |
| `share_present` | `0.5` | Share of threads offered while the person is using the machine |
| `share_away` | `0.75` | Share while they are away; the only share on a worker |
| `away_after_minutes` | `5` | Minutes without input before the person counts as away |
| `memory_reserve_gb` | a quarter of memory | Memory never offered |
| `disk_floor_gb` | `20` | Free disk kept below what work may write (rule 37) |
| `disk_undeclared_gb` | `0` | What work with a lane or a device slot is counted at when it gives no `--disk-gb` (rule 37) |
| `cleaner` | the `devdisk` beside `pressroom` | Absolute path to the disk cleanup program, normally devdisk (rules 38 and 39; agent-v1.md rule A15) |
| `disk_alert` | | Absolute path of a program to run, with one line of text as its argument, when disk is low (rule 39) or cannot be read (rule 37) |
| `grace_hours` | `24` | A path changed more recently than this is not removable |
| `managed` | | A further folder a cleanup tool may touch. Repeatable. |
| `cap` | `hold` | `hold`: a running job is held to its grant by the best means here (rule 23). `stop`: held by stopping, even where a scope would work. `measure`: its use is measured and charged (rule 24), not held. |
| `sim_max_booted` | RAM / 32 GB, at least 1 | Booted simulators allowed at once. Read by devdisk's simulator pool (`press sim`, `devdisk sim`); pressroom only checks it is a whole number above 0. `DEVDISK_MAX_BOOTED` counts only when this is unset. |
| `lane_budget_gb` | 15 a slot, at most a tenth of the disk | The most one lane's slots may hold together. Over it, older builds and those of the least recently used work trees are pruned (rules 32 to 35). Above 0. Unset, each lane's budget is 15 GB for each of its slots, and never more than a tenth of the disk the home is on. |
| `cap_memory` | `offer` | The memory a job may not pass where memory can be held (rule 23): `offer`, all the memory offered, so the reserve is never taken; or `grant`, what the job asked for. |
| `device_slots` | `1` | How many jobs that run an emulator or simulator (`--device`, rule 27) may run at once. `0` refuses them. |
| `galley`, `galley_credential`, `galley_sender` | | Where and how to send the report to Galley. All three or none (`report-v1.md`). |

A `#` starts a comment at the start of a line or after a space. The daemon reads
`machine.conf` when it starts; restart it after a change.

Whether a person is present is measured on macOS only. Where it cannot be told, a
workstation counts its person as present.

## Rules

**Admission.**

1. The machine offers a number of threads (its threads times the share that applies,
   at least one, or none while its person holds it, rule 19) and an amount of memory
   (its memory less the reserve).
2. Work is admitted only while what is already admitted plus the new work fits the offer,
   and while those plus load on the machine that pressroom did not admit fit the machine.
   So outside load is taken first from the threads the machine keeps back (its person's
   share), and comes off the offer only once it passes them. Outside load is the
   processor in use, measured over the last few seconds, less what pressroom admitted.
   The load average stands in only where processor use cannot be measured: it also counts
   threads waiting on something else, and on a desktop runs several times above use.
3. Work asking for more threads than the offer is given the offer. Work is given what is
   free if that is at least half of what it asked. It is never given more than is free.
4. Work asking for more memory than the offer is refused, not queued.
5. Waiting work is ordered by class (`waiting`, then `gate`, then `batch`), then by
   arrival. Only the first in line may be admitted, with one exception: work held back
   only for room (threads, memory, or disk by rule 37) may be passed by later work that
   fits now, until it has been passed six times or has waited twenty minutes. Then it holds new
   starts again until it fits. Its wait says how often it has been passed and when it
   will hold the queue.
6. Every wait has a reason in plain words, shown to the asker and in `status`. An asker
   that stays connected but stops reading for two seconds loses its place in line.
7. With no daemon, `run` does not run the command. It exits 69.

**Lanes.**

8. A job that asks for a lane gets a folder no other running job has, the lowest-numbered
   free one for that repository and toolchain. The lane stays after the job, warm. Which
   repository and toolchain that is: rules 29 to 31.
9. A lane that a tool is removing is not given out.

**Leases.**

10. A lease names paths, a holder, a kind and an end. It is live until its end time, and,
    if it names a process, only while that process exists.
11. A lease covers a path that is a leased path, is inside one, or contains one. Paths
    are compared after symbolic links and `..` are resolved the way the system resolves
    them. On macOS, case is ignored.
12. A job's leases (its lane, and what it named with `--lease`) are written before the
    command starts and removed when the job ends, however long it runs. They name the
    `run` process, which must exist when the job is admitted, so they also end if it dies. They cannot be released from outside the job.
13. A path being removed (rule 17) cannot be leased. A job that depends on it, or whose
    lanes are inside it, waits.

36. `lease add` may omit a process. A lease lasts the `ttlSecs` it asks for, up to 3650 days;
    a longer one is refused in words, never shortened. Such a lease stands until its end or `lease release ID`.
    With a daemon both commands use the socket, so rules 12 and 13 apply. Without a daemon
    they work on the lease files directly, using the same atomic writes. The daemon honors
    every live lease file it reads, including those written while it was away. A job's lease
    remains protected from external release even after a daemon restart. `lease add --json`
    prints `{"id","expires"}`. `leases --json` lists live leases in their file format.

**Cleanup.** A tool may remove a path only if all of these hold:

14. It is inside a managed folder, and is not a managed folder itself.
15. No live lease covers it.
16. It was last changed longer ago than the grace time.
17. The tool holds a delete lease on it, taken with `delete-begin`, which checks 14 to 16
    at that moment and under the same lock as admission.

If any lease file cannot be read, every removal is refused until the file is fixed or
removed: it might be the lease on that path. Unreadable includes a path with `.` or `..`
in it and the same key written twice.

`may-delete` checks 14 to 16 from the files alone and needs no daemon. It is for asking.
A tool that is about to remove something uses `delete-begin`.

For a shared pool simulator, Devdisk may plan an erase only when it is shut down,
has data, has no lease or active driver, and both its last use and any recorded
activity are outside the idle interval. Before erasing, Devdisk checks again under
the simulator lease lock. If it cannot establish that the device is idle, it skips it.

**When something leased vanishes anyway.**

18. After the command ends, `run` checks each path it leased with `--lease` that existed
    when the command started. If one is gone it says so, the daemon records `leased_path_removed`, and if
    the command also failed, `run` exits 75 in place of the command's own code: a fault
    of the machine, not of the code.

**What the person says.** Added 2026-11-15 for the menu bar item (`apps/menubar`).

19. The person can say "I need the whole machine" (`hold`): nothing new is admitted, and
    work waits with that reason. Work already running goes on.
    Work that could never fit is still refused, not held.
20. The person can say "take it all, I am away" (`give`): every thread is offered, as if
    the share were 1, and the person counts as away. The memory reserve still applies.
21. Either lasts until its end (1 minute to 7 days), until the person says `auto`, or
    until a new `hold` or `give` replaces it. `give` also ends once the machine sees
    input more than a minute after it was said: the person is back, and their own use
    comes first. A restart of the daemon forgets it. Each is written to `events.log`
    (`person_says`, and `person_says_ended` when it runs out).

**When the daemon is replaced.** `pressroom service restart` replaces it through the service
manager (launchd's `works.luff.pressroom`, by `bootout` then `bootstrap`; or the systemd user
unit `pressroom`), and only while nothing runs or waits; it refuses otherwise. A daemon started
by hand or by an agent is not the machine's daemon (one per home).

22. A daemon that stops forgets what it admitted, and keeps its line in `line.json`
    (each waiting `run`'s process and when it first queued). Work that was waiting is
    not failed by that: its `run` looks for a daemon for up to two minutes and joins the
    new one's line in the place it had, with its first queue time. For three minutes
    after it starts, a daemon holds each such place while that `run` lives and has not
    rejoined, so the line keeps its order; then the place lapses. `pressroom service
    restart` waits only for running work to end. Work that was running goes on undisturbed;
    the new daemon did not admit it, so it counts as outside load (rule 2) until it ends,
    and its leases, which are files, still stand.

**Holding a job to its grant.** Added 2026-11-16, after a night when six admitted jobs
holding 12 threads between them put a laptop's load average at 385.

23. A running job is held to the threads it was granted, by one of two means:
    - **On Linux, where the cpu controller is delegated to the user** (`systemd-run --user
      --scope` works), the command runs in a transient scope with a `CPUQuota` of its
      threads times 100% and a `MemoryMax` of the memory cap (`cap_memory`). The kernel
      holds everything in the scope, whatever it starts, `nohup` and double forks
      included.
    - **Elsewhere (macOS, and Linux without delegation),** `run` measures the processor
      its job uses twenty times a second. Once the job has used more than its grant, with
      a fifth of a second's worth to spare, `run` stops its processes (`SIGSTOP`) until
      the grant has caught up, then continues them (`SIGCONT`). Over any second the job
      averages no more than its grant. Memory is measured, not held.

    The job's processes are the command, which runs in a process group of its own; every
    descendant of it; everything in the process group of any of those, since only the
    job's own processes make such groups (a tool that runs each command in a group of its
    own, as Codex does, and a daemon that forks twice inside it, are found this way); and
    every process `run` has seen, even after its parent has gone. With `cap = measure` a
    job is measured and charged but not held.
24. The daemon charges each running job the larger of its grant and what it was last
    measured to use, in threads (rounded) and in memory, when it admits work (rules 2 and
    3). `run` measures every two seconds: in a Linux scope, from the scope's own counters
    (memory is its working set: what it holds less file cache it is not using);
    elsewhere, by adding up the processor time and memory (resident on Linux, footprint on
    macOS) of the job's processes, with the time of children that have ended. `status` shows use against grant and flags a
    job that is over: more than a quarter, and at least half a thread, above its
    threads, or above its memory.
25. A job is told on its standard error, in one plain line each: when it is first held
    back (it tried to use more than its grant and now runs slower), when the system ended
    a process of it for passing the memory cap, and when it cannot be held here and is
    only measured. The daemon writes the same to `events.log` (`held`, `memory_ended`,
    `not_held`, and `on_its_own` for rule 26), and the job's `ended` event says how it was
    held (`means`) and for how many seconds it was held back (`heldSecs`: the time it was
    stopped; for a scope, the tenths of a second in which the kernel throttled it at all,
    which is more). A job held by a scope counts as held back over a report when it was
    throttled in at least half the periods it ran in. Pressroom never ends a job itself.
26. A `run` started inside a running job is part of that job. It knows it is inside one
    from `PRESSROOM_JOB` and `PRESSROOM_JOB_PID` (the outer `run`), which a `run` sets
    only when its daemon knows this rule, since an older one would queue the inner run
    behind the job it is part of. It is admitted at once, charged nothing, given at most
    the outer job's threads, and gets its own lane and leases as usual. It holds nothing
    itself; the outer job's hold holds it. So a whole tool run, `pressroom run -- codex
    exec …`, is one job: the builds the tool starts through pressroom inside it neither
    wait for the machine nor take more of it. If the outer job ends first, the daemon
    makes each run inside it a job of its own at that moment, charged, holding a device
    slot if it asked for one; its `run` sees the outer `run` gone within a twentieth of a
    second and holds it from then on by stopping. A `PRESSROOM_JOB` that names no running
    job is ignored.
27. A job that runs an Android emulator or an iOS or visionOS simulator says so with
    `--device`. Only `device_slots` such jobs run at once, one by default; the next waits,
    and says which job holds the slot. The device's own processes count as the job's
    where they are its descendants (an emulator), and as outside load (rule 2) where the
    system starts them (a simulator).
28. A `run` tells the daemon how it holds its job as soon as the command starts, and,
    before it stops anything it has not told of, every process group of the job and the
    job's processes outside them. If a `run` ends without saying how its job ended (it
    was killed), the daemon continues all of those, so nothing is left stopped. If the job was
    stopped at that moment, the system also sends its process group `SIGHUP` and then
    `SIGCONT`, as it does any stopped group left without its parent: most programs end on
    the first. A job that was running at that moment goes on, no longer held.

**Which lane.** Added 2026-11-22, after three copies of one repository's lane, each a
full Cargo target of 17 to 23 GB and a cold build, were made in two days by agents that
spelled the same lane three ways.

29. **One toolchain, one spelling.** A Rust toolchain's lane is `rust-` and its channel,
    without the host: `1.99.1`, `rust-1.99.1` and `1.99.1-aarch64-apple-darwin` are all
    `rust-1.99.1`; `stable` is `rust-stable`; `nightly-2026-01-01-<host>` is
    `rust-nightly-2026-01-01`. The daemon makes the toolchain of every `run` request
    canonical, so every client gets it. A name that is not a rustup name (`xcode-16`,
    `default`) is kept as given. With no `--toolchain`, `run` tells it from where the
    work runs: `RUSTUP_TOOLCHAIN`; else the nearest `rust-toolchain` or
    `rust-toolchain.toml` in the folder or above it (the first where a folder has both);
    else, where there is a `Cargo.toml` in the folder or above it, rustup's active
    toolchain for the folder, asked without letting it install one. Else, when the
    repository already has exactly one lane named for a Rust toolchain, that one, so a
    job started from outside the work tree keeps its repository's lane. Else `default`.
30. **The lane follows the repository, not the task.** Inside a git repository, `run`
    uses the repository's name for the lane, whatever `--lane` says: the last part of the
    `origin` remote's address, without `.git`; with no `origin`, the name of the folder
    that holds the repository's common git directory, which all its worktrees share. So
    `--lane colophon-join` in a worktree of `colophon` gets `colophon`'s lane. A cargo
    command (its program is named `cargo`) with no `--lane` and no `CARGO_TARGET_DIR` of
    its own gets the repository's lane too. Outside a repository the `--lane` given
    stands, and a job without one gets no lane. Different build kinds of one repository
    that must not share a folder say so with `--toolchain` (`--toolchain xcode`).
31. Whenever the lane is not what was literally asked for (another name, another
    spelling, a toolchain told from the folder), `run` says so in one line on its
    standard error before it waits: `pressroom: using lane colophon/rust-1.99.1 (--lane
    colophon-join is not this repository)`. Lanes made under older spellings stay where
    they are; pressroom never moves or removes them. `pressroom status` names the lane
    folders that look like a copy of another (the same toolchain spelled another way;
    `default` beside a Rust toolchain of the same repository; a repository named after
    another and a dash, with the same toolchain), from the folder names alone.
    `pressroom lanes` lists every lane folder with its size on disk and the same notes,
    reading the folders and needing no daemon; with `--json`,
    `[{"repo","toolchain","path","sizeGb","duplicateOf","why"}]`, the last two null for
    a folder that looks like no other, and `budgetGb` and `pruneOnNeedGb` (rule 33);
    `--no-size` skips measuring, leaving `sizeGb` and `pruneOnNeedGb` null. Pruning
    gives a lane of the same repository under another toolchain spelling no budget
    (rule 33);
    removing the folder itself is the person's call, through `delete-begin` like any
    other path.

**Keeping lanes in bounds.** Added 2026-11-24, after one repository's lane held 65 GB in
four slots and grew back within hours of being cleaned. Cargo keeps every build of a
workspace crate it ever made, keyed by a hash that includes the folder it was built from,
and removes none; so a lane shared by many worktrees keeps a copy of the workspace for
each, and for each version of it, long after the worktree is gone.

32. **What a slot holds.** A slot's build output is made of sets, each left by one build:
    a Cargo unit (its `.fingerprint/<package>-<hash>` folder and every file in `deps`,
    `examples` and `build` that carries the hash), one `incremental/<crate>-<id>`
    folder, or the object files one build of a library crate left in `deps` with no hash in
    their names (`<crate>.<unit>.<build>.rcgu.o`). Target folders inside the target
    (`apple/<triple>/...`) are read too. A set's origin is the workspace folder it was built from, read from its own
    files: the `.d` file names the sources relative to the workspace, and the compiled
    output names them with the workspace in front. A set built from a registry or git
    dependency, or whose origin cannot be read, or whose origin would be fewer than three
    folders deep, has none. A registry or git dependency's unit is kept for the units of
    its slot built on it (each unit's fingerprint names those of the units it was built
    on). An origin, or that none was found, is read once and stands while the set's files
    are unchanged. Each `run` given a lane records in the
    slot's `pressroom-uses.json` the work tree it ran in and when. Pressroom's records in a
    slot (`pressroom-uses.json`, `pressroom-origins.json`, `pressroom-size`) are left alone
    when unchanged and rewritten in place, so keeping them never makes the slot look
    recently changed (rule 16).
33. **What pruning removes,** from a slot it holds (rule 34), whole sets only:
    - every set whose origin no longer exists ("no such file"; any other error keeps it,
      and so does an origin no folder of which, below the top level, exists: that is a
      misreading, not a worktree that went),
      or lies inside a folder given up with `prune --origin`, whatever the budget;
    - every dependency unit no set that stays in its slot is built on ("unneeded"),
      whatever the budget, again after each step below, so a dependency goes with the
      last build that used it. One whose own fingerprint cannot be read is kept;
    - while the lane's slots together hold more than `lane_budget_gb`: first older builds,
      oldest first (a unit with the same origin, package, target, profile, features and
      flags as a newer one in any slot; an incremental folder older than another of the
      same crate and origin); then, the least recently used first, all the sets of one
      origin at a time (its latest use recorded in any slot, else its newest file), never
      the origin of the job that asks, and each set no origin can be read from (its newest
      file; "untraced"). It stops once the lane is within budget. Were untraced sets kept,
      they would be all that is left in a lane, and no budget could hold.
    Every lane has a budget: `lane_budget_gb`, else the default (15 GB a slot, at most a
    tenth of the disk). A lane that is the same repository's under another spelling of
    its toolchain, or `default` beside a named Rust toolchain (rule 31), has a budget of
    zero, and a free slot of it goes whole, records and all, then the slot folder, then
    the lane folder if it is empty: a copy has nothing a named lane does not rebuild. A
    lane named for a task keeps its own budget. Otherwise the slot itself stays.
34. **A slot is pruned only while held**: by the job it was given, before its command
    starts (rule 35), or by `pressroom prune --apply`, which asks the daemon for a `prune`
    lease on one free slot at a time (`prune-begin`, under the lock admission gives slots
    out under) and skips a slot a job or lease holds, or by the daemon itself (rules 40 to
    42). A slot with a `prune` lease is not given out (rule 41). Before removing each path the tool checks its lease
    still stands, and stops if not. The grace time (rule 16) does not apply inside a
    lane: only build output goes, which the next build makes again.
35. **The budget at admission.** The daemon says what the lane's budget is when it
    admits a job with a lane (`laneBudgetGb`). If the lane's slots together are over
    it, the job prunes its own slot by rule 33 before its command starts and says so in
    one line: `pressroom: lane colophon/rust-1.99.1/0: pruned 6.2 GB of older builds and
    builds of other work trees (budget 40 GB)`. Slots other than its own count at the
    size last measured (`pressroom-size`, written by each job with a budget when it ends
    and by each prune), and lose nothing: `prune` takes them when they are free. If the
    lane is still over, the job runs anyway, and says so.

`pressroom prune [--lane REPO[/TOOLCHAIN]] [--origin PATH]... [--budget-gb N] [--apply]
[--json]` reads every slot and lists, by reason and origin, what would go and how many GB;
it reads only, and needs no daemon, unless `--apply`. `--budget-gb` stands in for
`lane_budget_gb`, to see what a budget would do. With `--json`, `[{"slot","lane","sizeGb",
"heldBy","noOriginGb","wouldFreeGb" or "freedGb","error","picks":[{"why","origin","gb",
"sets"}]}]`, `why` being `gone`, `older`, `unused`, `untraced`, `unneeded` or `copy` (a whole slot of a lane
that copies another).

**Disk admission and cleanup.**

37. Work is admitted only when free disk, less `disk_floor_gb`, less what running work was
    promised and has yet to use, covers `--disk-gb`, the amount the work will write. On macOS free disk counts purgeable
    data, which macOS evicts as soon as a write needs the space: the larger of `df` and
    `devdisk free` from the devdisk beside `pressroom`. Work inside an admitted job counts
    as part of that job (rule 26). A disk wait reports the free space,
    floor and amount the work needs, and which jobs the promised disk is kept for.

    **A job's disk is kept for it until it ends**, above the floor and in the same figure as
    the floor, so in purgeable data too where macOS has it. A wait that promises alone cause
    names the jobs and starts no cleaner: their end gives the room.

    The promise shrinks only as the job itself fills the disk. A fall is how much less is
    free than at the last good reading, by `df` or with purgeable data counted, whichever fell
    more, since what macOS evicts for a job shows only in the second. It is shared among the
    jobs that wrote meanwhile, in proportion to what each wrote, and never more than it wrote;
    what no job wrote (rule 46) takes its share too, and work inside a job counts as that
    job's (rule 26). While nothing falls, files rewritten in place, or written and removed,
    use up nothing. Disk taken by anything else uses up nothing. When a job ends, what is left of its
    promise is freed at the next good reading. What a job wrote is what its `run` says or what
    the daemon saw, whichever is more.

    **A reading that fails deletes nothing.** A reading is whole when `df` answered and, on
    macOS, `devdisk free` ended without error within ten seconds, with one full line, not
    over 1 GB under `df`; with no devdisk beside `pressroom` there, none is whole. On any
    other, work may wait, but no fall is counted, no cleaner or lane prune starts for free
    disk, and no low-disk warning is given. `status` says so (`diskRead`). After twelve in a row, about a
    minute, the daemon records `disk_not_read` and runs `disk_alert`, if set: once, and at
    most once an hour.

    Work that gives no `--disk-gb` is promised nothing and needs only the floor, except that
    work with a lane or a device slot is counted at `disk_undeclared_gb`. `--disk-gb 0` is an
    answer: that work is counted at nothing and does not wait for others' promises.

    A job that takes more than it said records `disk_over` with `declaredBytes` and
    `tookBytes`, once, and `status` shows it. It is not stopped.

    Promises to jobs whose `run` still lives outlast a restart of the daemon
    (`reserved.json`, written within five seconds of a change), at what was left then. The
    process is known by its number and when it started. A failed write records
    `reserved_not_saved`.
38. When configured, the daemon runs `CLEANER clean --need BYTES --budget 300s --apply --json` directly,
    with `PRESSROOM_HOME` pointing to this daemon's home. It runs one cleaner at a time,
    in the background outside the admission lock, and kills it after 15 minutes. `BYTES`
    is the shortfall left after the lane prune (rule 40), plus 5 GB: safe findings cost
    nothing to lose, and a disk left at its floor is short again at once. The daemon reads `freedBytes` from the cleaner's JSON output and
    measures free disk again. Each run records `cleaner_ran` with `needBytes`, `freedBytes`,
    `exit` and `secs`. With no cleaner set and no devdisk beside `pressroom`, work waits for room.
39. Work held back by disk that is short even without counting promises (rule 37) triggers the cleaner when it first waits, then again
    only when something may have changed: free disk moved by 1 GB either way, or a job
    ended, and never sooner than two minutes after the last run; with no change, it looks
    again after ten minutes. A measurement below the floor also triggers a run, with no work
    waiting, and another while it stays below: when free disk has fallen by a further 1 GB
    since the last run ended, or an hour has passed. A run triggered by a job below the floor
    counts as the last run.
    **Low disk.** When a measurement finds half the floor or less free, the daemon records
    `disk_low` with `freeBytes`, `floorBytes`, `lostBytes` over `overSecs` (up to the last
    hour), and `writers` (rule 46), and runs `disk_alert`, if set, with one line saying so. Once, until a measurement
    reaches the floor again. The program has a minute; a failure records `disk_alert_failed`.
    A disk wait shows how much it needs above the floor and how much is free, how much is
    being freed and for how long, then what was freed, how much is still needed and when
    the next check is.
40. Before the cleaner, the daemon prunes its own lanes, as `prune --apply` does (rules 33
    and 34): one free slot at a time, the least recently used first, each under a `prune` lease (holder `pressroom:disk`),
    skipping a slot a job or lease holds. Disk being short, older builds go whatever the
    budget; whole worktrees' builds go only over the lane's budget (rule 33). It records
    `lanes_pruned` with `needBytes`, `freedBytes` and `secs`, then runs the cleaner for
    what is still short, if anything. This happens with no cleaner configured too. Slots
    that jobs hold are trimmed around their work trees (rule 42). Still short after the
    cleaner, it prunes the same way with every lane's budget lowered in turn (10, 5, 2,
    then 0 GB) until the rest is free, taking no more than the rest from any lane, and records `lanes_pruned_below_budget`. The cleaner
    runs with `PRESSROOM_CLEANER=1` so it does not ask for lanes itself; run on its own,
    `devdisk clean --need N --apply` asks for whatever its safe findings leave short with
    `pressroom prune --need-gb N --apply`, which sends the daemon `room` with `needBytes`:
    the daemon prunes as above and records `lanes_pruned_for_room`. Lanes are pruned only by
    the daemon; a dry run reads only.
41. **Trim on release.** When a job with a lane ends and the lane's slots together hold
    more than its budget (each at its last measured size), the daemon puts a `prune`
    lease (holder `pressroom:trim`) on the job's slot before the job's own lease on it
    goes, so no one is given it untrimmed. Releases in one lane share one pass. Between
    slots it takes newly released slots first (rule 33), then other free slots, then
    slots jobs hold (rule 42). If a rule 42 trim is already under way, it finishes
    before the full trim of that slot begins. Other ready slots proceed meanwhile.
    Queued and active reservations renew like jobs. Each slot is released as soon as its
    trim ends. Scans run outside the admission lock. Each pass records
    `lane_trimmed` with `lane`, `freedBytes` and `secs`. A job is
    given the lowest-numbered slot of its lane that exists and that no job holds and no
    lease covers; if there is none, but a slot is being pruned, it waits for that slot
    ("lane slot … is being trimmed to its budget") rather than start a new one from
    nothing; only when every slot is in use does it get a new one.
42. **Trimming inside a held slot.** `run` names the work tree it builds from in its
    lane request (`lane.tree`). The daemon's own prunes (rules 40 and 41) may take a
    `prune` lease on a slot a job holds, beside the job's lease, when that job named its
    work tree; the reply says the tree and when the job started. In that slot only sets
    whose origin is known and is neither inside nor around the job's work tree go, and
    none changed since the job started; sets with no origin stay. `pressroom prune` from
    the command line never does this. When the job ends, its slot is not given out while
    the lease stands.

## Superseded runs

43. `run --line KEY --commit SHA` identifies the line and commit being run. Supply both
    flags or neither. With neither flag, read `EDITION_RUN_LINE` and `EDITION_RUN_COMMIT`
    as a pair. A line is `<repo>:<branch>` with both parts nonempty and only ASCII
    letters, digits and `._-/:`. A commit is 40 hexadecimal digits, compared without
    regard to case. Both fields appear on running and waiting jobs in `status`.
44. The daemon remembers the current commit and the last 32 commits superseded on each
    line since it started, including commits whose jobs have finished. A request for a
    remembered superseded commit is refused with exit 76 and the reason
    `<sha8> was replaced by <sha8> on <line>`. It leaves the current jobs and their queue
    positions intact. A request for a new commit supersedes every running or waiting
    request on that line with a different commit. Same-commit requests keep their places.
    A superseded waiter is refused and a superseded running job is sent SIGTERM to its process
    groups, then SIGKILL after ten seconds if anything remains. An admitted job still
    starting consumes its stop before running or ends its process group as soon as it
    starts. Its slot and grant remain held until it ends. Both callers exit 76 and
    print `superseded by <first eight digits of SHA> on <line>`. The daemon records a
    `superseded` event for each affected request.
45. `stop --line KEY [--commit SHA]` stops all requests on that exact line, restricted
    to that commit when supplied. Untagged requests are never selected. It uses the
    same procedure and exit code as rule 44, with the reason `stopped on <line>` and
    a `stopped` event. The reply lists the IDs of newly stopped requests, including
    waiters. It acknowledges the stop request while job termination is in progress.

**Who wrote.** Added 2026-12-27.

46. Every five seconds the daemon reads how much each process has had written to disk, and
    adds what is new to the job the process belongs to, or else to its program, the folder it
    works in, and the outermost program it was started from (`under`: a terminal, an app, an
    agent). It keeps no arguments and reads no environment. Each time free disk is 1 GB lower
    than at its highest since the last record, by `df` or with purgeable data counted, it
    records `disk_fell` with `freeBytes` (by `df`), `roomBytes` (purgeable data counted),
    `lostBytes` (the larger fall), `overSecs`, `wroteBytes` (by everything seen) and
    `writers`, the five that wrote most in that time: `{"wroteBytes","job","holder","label"}` or
    `{"wroteBytes","program","folder","under"}`, `program` null for those too small or too
    short-lived to look up. Writes before free disk was last at its highest cost no room and
    are not named. A slow fall may cover days, as `overSecs` says. `disk_low` carries those who wrote in the last hour, counted by the
    minute, while the disk was below its highest; the `disk_alert`
    line names the first, and `status` lists them.

## Lease file

```json
{"version":"pressroom.lease/1","id":"j-1763240000-7-lane","holder":"agent:builder-a",
 "kind":"cache","mode":"in-use","paths":["/home/galley/.pressroom/lanes/colophon/rust-1.99.1/0"],
 "created":1763240000,"expires":1763844800,"pid":4242}
```

| Field | |
|---|---|
| `id` | Letters, digits, `-`, `_`. The file is `<id>.json`. |
| `holder` | Who holds it. A label in this version, not a verified identity. |
| `kind` | `cache`, `worktree`, `toolchain`, `registry`, `result`, `scratch`, `build`, `delete`, or `prune` (rule 34) |
| `mode` | `in-use` or `warm` |
| `paths` | Absolute, no `.` or `..`, symbolic links resolved |
| `created`, `expires` | Unix seconds |
| `pid` | Optional. The lease is dead once this process is gone. |

A reader that does not use the `pressroom` command applies rule 10 itself: skip a file
whose `expires` has passed or whose `pid` no longer exists. Files are written whole and
renamed into place, so a reader never sees half of one.

## The socket

One JSON object per line. The first line from the client names an `op`.

| `op` | Client sends | Daemon answers |
|---|---|---|
| `run` | `holder`, `label`, `class`, `threads`, `memoryGb`, `pid`, optional `diskGb` (number; left out, the work did not say, rule 37), `lane` (`repo`, `toolchain`; the daemon makes `toolchain` canonical, rule 29, and takes `repo` as sent), `leases` (paths), `leaseKind`, `device` (true for rule 27), `within` (the outer job, rule 26), `line` and `commit` (paired, rule 43) | Zero or more `{"state":"waiting","reason","ahead"}`, then `{"state":"admitted","job","threads","lanePath","leases","cap","capMemoryGb","within"}`, or `{"state":"refused","reason"}` with `"exit":76` for rules 44 and 45. After admission, the daemon may send `{"state":"stopped","reason"}` on the same connection. `cap` is `hold` or `measure`; `within` is the outer job or null. The job lasts while the connection is open. While it runs the client sends `{"op":"use","means","pgid","groups","pids"}` when the command starts and before a stop (rule 28), the same with `"threads","memoryGb","held","heldSecs"` every two seconds (rule 24) and, where it can be seen, `"wroteBytes"`, what its processes have had written to disk in all (rule 37), and `{"op":"event","event","text"}` for rule 25. It ends the job with `{"op":"done","exit","missing","heldSecs","means"}`. |
| `stop` | `line`, optional `commit` (rules 43 to 45) | `{"ok":true,"stopped":["job-id", ...]}` |
| `status` | | The machine, what is running, what waits and why, live leases |
| `lease` | `holder`, `kind`, `mode`, `paths`, `ttlSecs`, optional `pid` | `{"ok":true,"id","expires"}` |
| `release` | `id` | `{"ok":true,"existed"}` |
| `delete-begin` | `holder`, `paths` (one), `ttlSecs`, optional `pid` | `{"ok":true,"id","expires"}`, or refused with the reason |
| `delete-end` | `id` | `{"ok":true,"existed"}` |
| `person-says` | `mode` (`hold`, `give` or `auto`), `forSecs` (whole, 60 to 604800; only for `hold` and `give`), optional `holder` | `{"ok":true,"mode","until"}`; `until` is null for `auto` |

### What `status` answers

One object. Numbers in GB may have fractions; seconds are whole.

`pressroom status` waits 4 seconds for the daemon. When it gets no answer in time it shows the
daemon's last snapshot (`status.json` in the pressroom home, refreshed every 30 seconds and on
every answered status) with `stale: true` and `snapshotAgeSecs`, and says so first. With no
snapshot either, it exits 69.

| Field | |
|---|---|
| `protocol` | `pressroom.local/1` |
| `version` | The daemon's own version, such as `0.2.2` |
| `name`, `kind`, `os`, `arch` | The machine. `kind` is `workstation` or `worker` (`server` reads as `worker`). |
| `threads`, `memoryGb` | What the machine has |
| `offeredThreads`, `offeredMemoryGb` | What it offers now (rule 1) |
| `personPresent` | Whether its person counts as present, after what they said |
| `personSays` | Null, or `{"mode","holder","since","until"}` while a `hold` or `give` stands |
| `usedThreads`, `usedMemoryGb` | What admitted work holds |
| `busyThreads` | Threads' worth of processor in use over the last few seconds, by anything; null where it cannot be measured |
| `load1`, `outsideLoad` | Load average, and the whole busy threads pressroom did not admit (rule 2) |
| `diskFreeGb`, `diskRealFreeGb`, `diskFloorGb`, `diskReservedGb` | Free disk with purgeable data counted, free disk now as `df` says it (null when it could not be read), the floor kept for admission, and how much of the free disk is promised to running work (rule 37) |
| `diskRead` | Whether the last reading of free disk was whole (rule 37); if not, `diskFreeGb` is too small and nothing is cleaned for it |
| `diskWriters` | Who wrote in the last hour while the disk was below its highest, the five largest, as in rule 46 |
| `cleaner` | Null, or `{"needBytes","forSecs"}` while the cleaner runs (rules 38 and 39) |
| `toolchains` | `[{"name","version"}]`, for `rustc`, `cargo`, `bun`, `node` and `xcode`: the first copy that answers, on the daemon's PATH, then in `/opt/homebrew/bin`, `/usr/local/bin`, and under the home folder `.local/bin`, `.cargo/bin`, `.local/share/mise/shims`, `.bun/bin`, and the newest `.rustup/toolchains/*/bin` and `.nvm/versions/node/*/bin` |
| `managed` | The managed folders |
| `running` | `[{"job","holder","label","class","threads","memoryGb","lane","pid","forSecs","useThreads","useMemoryGb","over","diskGb","diskReservedGb","diskTookGb","held","heldSecs","means","device","within","line","commit"}]`; `lane`, `pid`, `useThreads`, `useMemoryGb`, `means`, `within`, `line` and `commit` may be null. `useThreads` and `useMemoryGb` are what it was last measured to use (rule 24); `over` flags it; `diskGb` is what it said it would write, null when it did not say, `diskReservedGb` what is still kept for it and `diskTookGb` what it has taken (rule 37); `held` is whether it was being held back at the last measure; `means` is how it is held: `scope`, `stop`, `measure` (measured only), or `within` (by its outer job) |
| `cap`, `deviceSlots`, `devicesInUse` | The `cap` setting, and the device slots (rule 27) and how many are taken |
| `waiting` | `[{"job","holder","label","class","threads","reason","forSecs","line","commit"}]`, in the order they will be admitted; `line` and `commit` may be null |
| `leases` | Live leases, each as its lease file |
| `unreadableLeases` | Names of lease files that cannot be read |

A client ignores fields it does not know; later versions may add some.

A refusal is `{"ok":false,"state":"refused","reason":"..."}`. A request that cannot be
read, or has a field of the wrong type, is refused in the same way; no field is quietly
replaced by a default. A connection that sends nothing for ten seconds is closed.

## Exit codes of `pressroom run`

| Code | Meaning |
|---|---|
| the command's own | It ran. A command ended by a signal gives 128 plus the signal. |
| 64 | Wrong arguments |
| 69 | No daemon, or refused |
| 75 | The command failed and something it leased had been removed |
| 76 | The job was superseded or stopped by line |
| 127 | The command could not be started (126 or 127 for batch work, which starts through `nice`) |

## What version 1 does not do

- **It cannot keep disk from work that never asks.** A download, a simulator or a build
  started outside it can take what a job was promised. New work then waits, since free disk
  is measured, and the cleaner runs below the floor (rule 39), but a job already running can
  still find the disk full. The floor is the buffer.
- **What a job took is an estimate.** Disk is measured every five seconds and a process that
  lives less than a twentieth of a second is not seen, so a promise can stay larger than the
  job still needs. Held by a Linux scope, a job's writes are seen only every five seconds.
- **The writers named are likely, not proven, causes of a fall.** Bytes written are not bytes
  kept: a program that rewrites one file counts each time. Copies that share blocks, purgeable
  data and snapshots change free disk with little or nothing written. Processes of other users
  and of the system are not seen, nor is one that starts and ends between two readings. Where
  `lostBytes` is well above `wroteBytes`, the cause is one of these.

- **It cannot stop work started outside it.** It counts that load against the machine
  (rule 2) and shows it in `status`, with the programs using the most processor, so its
  own work backs off when the machine is full.
- **A hold covers the job's own processes only** (rule 23). In a Linux scope, what the
  job has someone else start escapes it: a service started through systemd or D-Bus
  (including another `systemd-run --user`), a container run by a system daemon such as
  Docker's, and work handed to a server that was already running (a Gradle or Bazel
  daemon started earlier or by another job, a tool's own background server). On macOS,
  and on Linux without delegation, so does a process that starts a session or group of
  its own (`setsid`) and whose parent ends before `run` has seen it, within a twentieth
  of a second; a process of another user (`sudo`); and anything launchd starts for the
  job: the iOS simulator runs under launchd, so it is outside load, not the job's. What
  escapes is counted as outside load (rule 2), not charged to the job.
- **Stopping is coarse.** A job held by stopping runs in bursts of a twentieth of a second
  or so and then waits, and one held by a scope is throttled in tenths of a second. A test
  that measures time can fail under its hold, as it would on a busy machine. Ask for the
  threads a suite really uses.
- **The thread count is still a hint to the tools.** The job is told it through
  `PRESSROOM_THREADS`, `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `MAKEFLAGS` and
  `CMAKE_BUILD_PARALLEL_LEVEL`, and batch work runs at lower priority. A tool that starts
  sixteen threads on a grant of two is held to two and runs slower than if it had started
  two. Xcode needs `-jobs "$PRESSROOM_THREADS"`.
- **What a job leaves running after its command ends is no longer held,** except in a
  Linux scope, which lasts as long as anything in it: `run` returns when the command
  does, as before. A run inside the job is the exception (rule 26).
- **Past 8,192 processes a job is held by its process groups only.** Processes beyond
  that are stopped with their groups but not measured, and a group first made by one of
  them is not found. The job is told.
- **Memory is held on Linux only.** On macOS a job above its memory is charged and
  flagged (rule 24), not stopped.
- **Rule 18 cannot tell who removed a path.** A job that removes what it leased and then
  fails is also reported as a fault of the machine.
- **A `run` that is killed outright frees its place at once,** even if the command it
  started is still going. In a Linux scope that command is still held; elsewhere it goes
  on unheld, or, if it was stopped at that moment, the system hangs it up (rule 28).
- **Holders are labels.** Anything running as the daemon's user can use the socket, and
  the process a job names is taken on trust beyond being alive. That includes
  `person-says`: an agent running as the person's user could say `give`. The events log
  records who said it.
  Identity and grants come with enrolment.
- **It does not judge "stuck".** `status` shows how long a job has run and how busy the
  machine is.
- **The grace time looks at the path itself,** not at everything inside it.
- **Many idle connections can use up the daemon's file handles** for up to ten seconds.
- **Linux is tested on two machines only,** both with the cpu controller delegated.
  Holding by stopping is tested on Linux with `cap` forced to it, not on a machine without
  delegation.
- No power, no energy figure, no data classes. The report to Galley is `report-v1.md`.

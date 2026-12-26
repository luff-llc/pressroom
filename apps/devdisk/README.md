# devdisk

A small macOS CLI that explains where local development ate the disk and reclaims the part
that is safe to reclaim. It is built for coding agents as much as for people: every command
has `--json`, removal is a dry run by default, and only paths the scanner itself found can be
removed.

devdisk is part of Pressroom (`../../README.md`) and ships inside its release. Agents run
it through `press`, the command they may run without asking: `press disk status`,
`press disk clean --need 4G --apply`, `press sim acquire …`. The examples below say
`devdisk`; through press, put `press disk` in its place, and `press sim` for `devdisk sim`.

## Install

```sh
brew install luff-llc/tap/pressroom
```

Or from source (this folder):

```sh
swift build -c release
cp .build/release/devdisk ~/.local/bin/
```

Requires macOS 13 or later and a Swift 5.9+ toolchain. No dependencies.

## Use

```sh
devdisk status                 # free space and pressure: ok | low | critical
devdisk scan                   # what is using space, by category and tier
devdisk scan --category tmp --category xcode --json
devdisk clean --all-safe       # dry run of everything in the safe tier
devdisk clean --all-safe --apply
devdisk clean --need 4G --apply --json  # oldest safe findings first, enough to cover 4 GB
devdisk clean --need 8G --category caches --apply  # the same from caches and build lanes only; simulators stay
devdisk clean --path /private/tmp/old-review-clone --allow-review --apply
devdisk status --need 4G       # room for a job writing 4 GB above pressroom's floor? if not, what to clean
devdisk where ~ --min-size 3G  # size tree that opens every folder over 3 GB, rule or no rule
devdisk where --growth          # folders that grew, each since it was last fully measured; 60 s budget by default
devdisk hidden                 # in use on the volume minus everything readable: root-only space, Spotlight
devdisk claim <path> --kind build   # mark what this session created; `devdisk finish --all --apply` removes it
devdisk finish <path> --apply  # remove one claimed path now (a dry run without --apply)
devdisk release <path>         # drop the claim, leave the files
devdisk guide                  # conventions to paste into AGENTS.md / CLAUDE.md
```

### Freeing space when work needs it

Set `cleaner = /absolute/path/to/devdisk` in `~/.pressroom/machine.conf`. When a job
submitted with `pressroom run --disk-gb 4 -- …` waits for disk, or free space falls below
the floor, Pressroom asks devdisk to free the shortfall. `devdisk clean --need SIZE`
selects the oldest safe findings across categories until their measured sizes cover SIZE
in bytes or units such as `4G`, then asks Pressroom to prune free build lanes for the rest.
`--category` limits it to the categories named; the lanes count as `caches`. A path named
with `--path` that is kept is listed with the reason. Use `--apply` to remove them. With `--json`, the report
includes `freedBytes` and the result for each finding. While the disk stays below the floor,
Pressroom asks again after losing another 1 GB, or after an hour. Set
`disk_alert = /absolute/path/to/program` there to be told, once, when half the floor is left:
the program gets one line of text.

`where` and `hidden` answer "what is taking the space" when no rule knows about it. `hidden`
walks the whole Data volume (a couple of minutes) and compares it with what APFS reports in
use; the gap is space only root can read (Spotlight's index, system logs, other users), and it
prints a `sudo du` command to size those folders. Walks never download iCloud-only files.

Sizes are measured with `getattrlistbulk` (one system call per directory instead of one per
file) and remembered for an hour in `~/.local/state/devdisk/sizes.json`. A remembered size is
reused only while the folder's own modification time is unchanged; `--no-cache` re-measures
everything. Tiers and ages are always computed fresh.

## Tiers

| Tier | Meaning | Removed by |
| --- | --- | --- |
| `safe` | Regenerable and not recently used | `clean --apply` |
| `review` | Probably removable, needs a decision | `clean --allow-review --apply` |
| `info` | Explains the space; not devdisk's to remove | never |

## Categories

| Category | What it finds |
| --- | --- |
| `tmp` | Your entries in `/private/tmp` and `$TMPDIR`. Safe after 3 idle days unless a process is working inside. |
| `artifacts` | `node_modules`, Cargo `target`, SwiftPM `.build`, `.next`, `Pods`, `DerivedData` under project roots. Safe after 7 idle days. Git-ignored `build`/`dist`/`out` folders are always `review`. |
| `worktrees` | Git worktrees of repos in the project roots. Safe only when clean, merged or pushed, and idle; removed with `git worktree remove`. |
| `xcode` | DerivedData, superseded device-support symbols (newest per device is kept), archives, caches. |
| `simulators` | Simulator devices and runtimes, removed through `xcrun simctl`. |
| `caches` | npm, bun, Gradle, Cargo, CocoaPods, Homebrew, pip, Yarn, SwiftPM, `~/.cache`. |
| `browsers` | Copies of itself a Chromium browser left when it was killed (`code_sign_clone`), over an hour old and with no browser still running from them. |
| `agents` | Codex, Claude, Gemini and Cursor transcripts and worktrees; OpenClaw scratch files, spent runtimes, rollback snapshots and idle browser profiles. Projects under `~/.openclaw/workspace/projects` are scanned like any other root. |
| `models` | LM Studio, oMLX, Ollama and Hugging Face model stores. |
| `containers` | Docker, OrbStack, Colima, Lima, Android emulator images. |

Project roots default to whichever of `~/projects`, `~/code`, `~/Developer`, `~/src`, `~/work`,
`~/repos`, `~/dev`, `~/git` exist. Added to them, with no configuration: the folders holding claimed paths and the
work trees Pressroom's lane builds came from (`~/ci`, `~/luff-ci/wt`). Under those, plain
clones and bare repositories are listed for review with what they hold (unpushed branches,
stashes, idle days) and never removed, since devdisk deletes nothing git can see; folders that are not git are review, or safe when an expired scratch or cache
claim named them and they have not changed since. Every child of such a root is listed whatever its size. Nothing in one
is safe while a child or loose file there changed within 24 hours, or a process works in it or
holds a file in it open. A root holding a cache claim skips that root-wide guard: each entry is judged
on its own use, open files and job lease, so old entries go while CI stays busy. A folder a running program or LaunchAgent runs from, the folders of a
tool installed in the root (a CI runner), and private folders (mode 700, or named `keys` and
the like) are kept and never offered. `--root` or `DEVDISK_ROOTS=a:b` replaces
all of this.

## Simulators

Each booted simulator runs a few hundred processes; two of them can hold most of a 64 GB
machine. `devdisk sim` replaces "create a new simulator per task" with a small shared pool.

For a test run, let devdisk hold the simulator for exactly as long as the command:

```sh
devdisk sim run --device-type "iPhone 17 Pro" -- \
  xcodebuild test -project apple/Fawn.xcodeproj -scheme Fawn -destination '$DESTINATION'
```

`run` acquires with `--boot --wait`, sets `SIMULATOR_UDID`, `DESTINATION`
(`platform=iOS Simulator,id=<udid>`) and `DEVDISK_SIM_LEASE` for the command, renews the lease
while it runs (an argument holding a single-quoted `$DESTINATION` or `$SIMULATOR_UDID` gets the
value, since the calling shell cannot know it yet), and however the command ends (passed, failed, INT, TERM or HUP, which it passes
on first) terminates the apps that started in the simulator and releases the lease. A SIGKILL
cannot be caught; the lease lapses at its TTL and `reap` frees it. It exits with the command's
status. press refuses `sim run` because it runs any command: call `devdisk sim run` and let the
harness judge the command it wraps.

By hand:

```sh
devdisk sim status
UDID=$(devdisk sim acquire --owner "$SESSION_ID" --device-type "iPhone 18 Pro" --boot)  # lease id on stderr
trap 'devdisk sim release --udid "$UDID"' EXIT
devdisk sim renew   --lease sim-1a2b3c4d          # or --owner "$SESSION_ID" for all of yours
devdisk sim release --lease sim-1a2b3c4d [--erase] # or --udid, or --owner [--all]
devdisk sim reap            # dry run; add --apply
```

- `acquire` only hands out devices it created (named `devdisk-*`), so personal simulators and
  their data are never given to an agent. It creates a new one only below `--pool-max` (3).
- Every acquire is a lease of its own, with its own id (`sim-…`, printed on standard error and in
  `--json`). An owner that already holds a simulator gets a different one, so two runs under one
  owner never share a device and one's `release --erase` cannot end the other's run.
- `release --lease` and `release --udid` end exactly one lease. `release --owner` ends the owner's
  only lease and refuses when it holds several, unless `--all` is given. A simulator another lease
  still holds is never shut down or erased.
- `--boot` is refused when `--max-booted` simulators are already up (`sim_max_booted` in
  `~/.pressroom/machine.conf`, so press and devdisk agree; else `$DEVDISK_MAX_BOOTED`; else RAM / 32 GB) or less than 20% of memory is available.
- An iOS device that `--boot` starts is slimmed first with [simslim](https://github.com/MobAI-App/simslim)
  (`brew install mobai-app/tap/simslim`) and the profile in `simslim/luff.json`: about 80 processes
  and 2 GB instead of about 290 and 6 GB, with passkeys and associated domains, push and StoreKit
  kept. simslim owns slimming; devdisk never runs its disk commands. Without simslim, with
  `DEVDISK_SIM_SLIM=0`, or when slimming fails, the device boots stock. `status` shows SLIM per
  pooled device, read from the overrides CoreSimulator applies at the next boot.
- Exit code 3 means no capacity. The output (and `--json`) lists the leases holding simulators
  and any booted without a lease, so a coordinator can ask the holder to release.
- `acquire` never shuts down a simulator that has no lease. When those fill the boot limit it
  names them and stops, or with `--wait` says so and keeps waiting; `sim reap --apply` is how you
  say they can go. A booted simulator without a lease counts as in use for `$DEVDISK_SIM_GRACE`
  (default 15m) after it was last driven or, with no record of it, after devdisk first saw it.
- Leases last `--ttl`, or `$DEVDISK_SIM_TTL`, default 1h; `renew` extends one (`--lease`) or all of
  an owner's (`--owner`). They live in `~/.local/state/devdisk/leases.json`.
- A lease whose simulator shows no use for `$DEVDISK_SIM_IDLE` (default 20m) is released by `reap`,
  and by `acquire` when the pool or the boot limit is full. Use means an app installed into the
  simulator (a test runner included) is running in it, or `xcodebuild`, `xctest` or `simctl` on the
  Mac names its UDID. devdisk sees use only when it runs (`status`, `acquire`, `reap`, `renew`), so a
  short check between two runs can go unseen; renew a lease you mean to keep through a pause.
  The released simulator stays booted and free, so the next acquire gets it warm.
- `reap` also shuts down unleased simulators booted longer than `--idle` (2h; data is kept) and
  deletes unbootable ones and temporary ones (name contains `temp`/`tmp`) unused for `--temp-age` (1d).

## Protecting work in progress

Disk claims are Pressroom leases. `devdisk claim` requires Pressroom and defaults to
seven days. Claim the same path again with the same owner and scope to renew it.
`devdisk finish --apply` handles the owner's unscoped claims. Use `--scope NAME` for
one scope or `--all` for every scope. Kept paths retain their claims.

A folder of reusable entries, such as a CI runner's worktrees or build caches, takes a
cache claim: `devdisk claim DIR --kind cache --keep-days 3`. The folder stays claimed until
`devdisk release DIR`, whatever session claimed it; each direct child counts as used at the newer of its mtime and a `.devdisk-used`
stamp inside it (`touch DIR/ENTRY/.devdisk-used` when reusing one). A child unused for more
than the keep-days, not leased by a running job and, if it is a git worktree, clean with its
commit merged or pushed (for a bare mirror, on one of its branches), is safe for
`devdisk clean`. `finish` leaves the claim standing. Never claim copies that cannot be
fetched again as cache.

Upgrading from devdisk 0.9, in this order, once per machine:

```sh
brew upgrade luff-llc/tap/pressroom luff-llc/tap/devdisk   # pressroom 0.2.2+, devdisk 0.10.1+
pressroom service restart                                  # the daemon onto the new version, once idle
python3 -I scripts/convert-claims-0.10.py                  # old claims become Pressroom leases
```

The script checks the pressroom command, the running daemon and devdisk first and says what
to do if one is too old. It keeps each claim's owner, scope and remaining time (up to
Pressroom's ten-year limit), and can be run again: a claim replaces the same holder's lease.
devdisk refuses a pressroom older than 0.2 and names the copies it passed over.

A finding is never `safe` while it is in use. After every scan devdisk checks the running
processes and demotes a finding to `review` when:

- a process has its working directory inside it, or inside the project that owns a build folder;
- a process names it on its command line (compilers and build tools pass their output paths);
- it is a shared cache and a tool that reads it is running (`~/.cargo/registry` with `cargo` or
  `rustc`, the SwiftPM and Xcode caches with `xcodebuild` or `swift-build`, and so on).

Shared download caches are also `review` until nothing has been added to them for 30 days,
because offline builds need them and reads leave no trace.

Build output is also kept out of the safe tier when a LaunchAgent runs from the same project,
since a job on a timer is rarely running at the moment of the scan.

For anything that must survive between builds, list it in `~/.config/devdisk/exclude`, one path
or glob per line (`#` for comments, `~` for home), or pass `--exclude`. Excluded findings show
as `info` and cannot be removed, even when named with `--path`. A finding that contains an
excluded path is protected too.

Temp folders that are git worktrees are removed with `git worktree remove`, so the repository's
worktree list stays true and git refuses if there are uncommitted changes.

## Safety

- `clean` re-scans and removes only findings from that scan. A `--path` that is not a finding is ignored.
- Direct deletes are refused outside the home and temp directories, and for symbolic links.
- Worktrees and simulators are removed by `git` and `simctl`, which apply their own checks.
- Every removal is appended to `~/Library/Logs/devdisk.log`.

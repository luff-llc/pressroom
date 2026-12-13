# Pressroom

The machines agents run work on. One small gatekeeper runs on each machine. Nothing heavy
starts without it; it knows what the machine offers and how busy it is; and it keeps the
list of what is in use, so that a cleanup tool can see what it must leave alone.

This repository is the daemon and its contracts. The design is in the Galley repository
(`docs/design/2026-11-15-device-capacity.md`). **Status:** the local half, the report to
Galley, and the first slice of placing work on other machines.

## Agents: `press`, the allowlist

`press` is the one command an agent may run on a machine without asking anyone. It offers
Pressroom's commands that only read (status, leases, lanes), and devdisk's disk and
simulator commands as `press disk …` and `press sim …`. Never `run` (it runs any command),
`person` (the person's own say over their machine), `service`, `lease`, `prune`, `measure`,
`place` or
recipes (they run code from the agent's tree outside its harness), or cleaning review findings. A harness
allows `press` whole; `press allowlist` prints the rule for each harness (Claude Code, Codex,
and those that allow a program by its path). Contract: `contracts/agent-v1.md`.

```sh
press status
press disk status --need 4G
press disk clean --need 4G --apply
UDID=$(press sim acquire --owner "$SESSION_ID" --device-type "iPhone 18 Pro" --boot)
press help                            # everything it offers, and what it never will
```

press runs only the `pressroom` and `devdisk` beside it, with an environment of its own:
the caller's `PATH`, `HOME` and devdisk's settings never reach them. Do not allow
`pressroom` or `devdisk` in a harness: `press` is the rule.

devdisk lives in this repository (`apps/devdisk`, Swift, macOS) and ships in the same
release: `pressroom`, `press` and `devdisk` sit side by side in the app.

## Install

On a Mac with Apple silicon, the menu bar app with the daemon inside it:

```sh
brew install luff-llc/tap/pressroom
```

Open Pressroom once. It starts the daemon at login unless one is already running, and links
the `pressroom` and `press` commands. devdisk comes inside it and is the daemon's cleaner
unless `machine.conf` names another. On Linux, build from source (below) and use `deploy/pressroom.service`.

Upgrade with `brew upgrade luff-llc/tap/pressroom`, not `reinstall`. Homebrew unlinks the old
version before linking the new one, so `press`, `pressroom` and `devdisk` are missing for a
moment. The daemon waits up to 30 s for its cleaner to come back. A script or CI step that runs
unattended should do the same, rather than fail:

```sh
for _ in $(seq 30); do command -v devdisk >/dev/null && break; sleep 1; done
```

## Use

```sh
pressroom daemon                      # once per machine, as the user that runs the work

pressroom run --threads 8 --memory-gb 8 --disk-gb 4 --lane colophon --toolchain rust-1.99.1 \
    --lease ~/.cargo/registry --lease-kind registry \
    -- cargo test --workspace --offline

pressroom status                      # what is running, what waits and why
```

`run` waits until the machine has room, says why it is waiting, then runs the command
with the thread count it was given (`CARGO_BUILD_JOBS` and the like), in a build folder
of its own (`CARGO_TARGET_DIR`), holding a lease on that folder and on anything named
with `--lease`. `pressroom help` lists everything.

One repository and toolchain is one lane, however they are spelled. `--toolchain 1.99.1`,
`rust-1.99.1` and `1.99.1-aarch64-apple-darwin` are all `rust-1.99.1`, and with no
`--toolchain` it is read from `RUSTUP_TOOLCHAIN`, the repository's `rust-toolchain.toml`,
or rustup. Inside a git repository the lane is named after the repository, whatever
`--lane` says (`--lane colophon-join` in a worktree of `colophon` gets `colophon`'s
lane), and a plain `cargo` command gets it without `--lane`. `run` says so in one line when
it changes what it was given. Lanes made under older spellings are left alone;
`pressroom status` names them and `pressroom lanes` shows their sizes. Rules 29 to 31.

Cargo never removes a build from a target folder, and its hash includes the folder it was
built from, so a lane shared by many worktrees fills with copies of the workspace.
`pressroom prune` traces every build in a lane back to the worktree it came from and
removes those whose worktree is gone; with `lane_budget_gb` in `machine.conf`, a lane over
budget also loses older builds, then the builds of the worktrees used least recently, and a
job given a slot of such a lane prunes that slot before it starts. Only slots no job holds
are touched. `pressroom prune --budget-gb 40` shows what a budget would free, reading only.
Rules 32 to 35.

The job is held to the threads it was given, whatever it starts: on Linux in a systemd
scope with a processor quota, on macOS by stopping and continuing it when it runs ahead
of its grant. `status` shows what each job really uses against what it was given. A
`pressroom run` inside a job is part of that job, so `pressroom run -- codex exec ...` is
one job however many builds the tool starts. A job that runs an emulator or simulator
says `--device`; one runs at a time. Rules 23 to 28 of the contract.

## Long sessions, short reservations

A job that waits on something that is not this machine gives its threads back. Quiet for a
minute (under half a thread, nothing started inside it through `pressroom run`), it is
charged only what it uses, and other work starts in its place; `status` says so. Its next
`pressroom run` takes them back once they are free, waiting behind no one and holding up
no one. A session that knows it waits says so now:

```sh
press idle --for review          # or: pressroom idle --for instructions
```

So `pressroom run -- codex exec …` is fine for a whole session: it holds the machine
only while it works. Rules 46 and 47.

## Disk admission and leases

`run --disk-gb` declares what a job will write above the free-space floor. Pressroom asks
the devdisk shipped beside it (or the program `cleaner = /absolute/path` in
`~/.pressroom/machine.conf` names) to free the shortfall when the head of the queue waits on disk or when
measured free disk drops below the floor. `status` shows cleanup in progress and any
remaining shortfall. The daemon measures actual free space before admitting work.
Without a cleaner configured, work waits for room. Rules 37 to 39.

```sh
pressroom lease add --kind build --ttl-hours 168 --holder agent:builder --json /path/to/output
pressroom leases --json
pressroom lease release ID
```

Lease add and release work with or without the daemon. A lease with no process stands
until it expires or is released. devdisk stores disk claims in these same lease files.
Rules 10 to 13 and 36.

For a cleanup tool:

```sh
id=$(pressroom delete-begin /path/under/a/managed/folder) && rm -rf /path/... ; pressroom delete-end "$id"
```

`delete-begin` exits 1 and says why when the path must be kept. A tool that knows nothing
of pressroom can read `~/.pressroom/leases/*.json` directly. The rules are in
[contracts/local-v1.md](contracts/local-v1.md).

## Placing work on other machines

`pressroom place` runs one kind of work on another machine and brings the results back.
The machines it may use are listed in `machines.conf`; each one runs only the recipes its
owner put in its `recipes/` folder. A request names a recipe and fills in its parameters.
It never carries a command.

```sh
pressroom place --repo demo --kind host --param script=scripts/test-x.py
```

It snapshots the folder as a git tree, asks every machine what it offers, says why each
can or cannot take the work, sends the chosen one only the objects it lacks, and waits.
The job is local work there, admitted and held like any other, in its repository's lane.
Its log and results land in `pressroom-results/<id>`, and `place` exits with the job's own
code. The rules are in [contracts/job-v1.md](contracts/job-v1.md); the design, including
how hosted runners fit, in [docs/design/placement.md](docs/design/placement.md).

## Seen in Galley

With `galley`, `galley_credential` and `galley_sender` set in `machine.conf`, the daemon
sends Galley a report every 20 seconds: what `status` measures, in whole numbers. It sends
it by running Galley's `galley-machine-report` with the report on standard input. The
sender signs with the machine's own key, the way any agent does. The daemon opens no port.
Galley shows the machine on the board's Machines tab. The rules are in
[contracts/report-v1.md](contracts/report-v1.md).

## In the menu bar

`apps/menubar` is a macOS menu bar item that shows what `status` shows and lets the person
hold the machine or give it all for a while (`pressroom person hold|give|auto`). It is a
client of the socket only. See [apps/menubar/README.md](apps/menubar/README.md).

## What it would have changed on 14 November

- Four builds on one laptop, load above 30: the second build waits, and says so.
- A slow suite taken for a hung one: `status` shows it running and how busy the machine is.
- Stale binaries from one build folder shared by several worktrees: one lane per build.
- A cache removed under an offline build: the lease says keep, and if it is removed
  anyway the job fails as a fault of the machine, with the path named.

## Limits

Read "What version 1 does not do" in the contract. The main one: it governs only what is
started through it, and a job's hold covers only its own processes, not work it hands to
a server that was already running.

## Build

Rust 1.99.1, no dependencies. `cargo test` runs the unit tests and the end-to-end tests,
which start a real daemon on a scratch folder in `/tmp`.

Example service files are in `deploy/`. Nothing installs them.

## Licence

Apache-2.0. Copyright 2026 LUFF LLC.

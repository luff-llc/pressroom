# The agent contract, version 1

What an agent may do on a machine without asking anyone, and the one command that holds
it: `press`. Tested by `tests/press.rs`, the unit tests in `src/bin/press.rs`, and devdisk's
tests in `apps/devdisk/Tests`. Checked by Codex on 2026-12-06
(`luff-project-handoff/reviews/2026-12-06-press-codex.md`, then `-2.md` to `-7.md` for the
fix rounds);
rules A6, A8, A10 to A14, A16 and A17 are what those checks changed.

Mike, 6 December 2026: "for pressroom & devdisk, combine them together so that we can grant
all the agents the access to the tools it need without us approving it. that's our
whitelist." devdisk now lives in this repository (`apps/devdisk`) and ships inside the
same release as `pressroom`.

## Why a second command

An agent harness allows commands by their first words (Claude Code's `Bash(pressroom *)`,
Codex's `prefix_rule`) or by the program's path (OpenClaw's exec approvals, Antigravity's
allow list). Neither can tell `pressroom status` from `pressroom run -- ANYTHING`, and
`run` runs any command it is given. So an allow rule for `pressroom` allowed everything.

`press` is a separate program that offers only what an agent may do unasked. A harness
allows `press` whole, by path or by name, and needs no other rule for this machine's tools.
What `press` offers is the allowlist; changing the allowlist is changing this file, then
`src/bin/press.rs`, then its test.

## Rules

**What press is.**

A1. `press` is its own executable file, never a link to `pressroom` or `devdisk`, so that
    a harness that resolves links and allows by path allows `press` alone.
A2. It runs `pressroom` and `devdisk` only from the folder `press` itself is in (after links
    are resolved), never from `PATH`. If either is missing there, the verb that needs it
    exits 69 and says which file it looked for.
A3. Everything an agent may run is in one table in `src/bin/press.rs`. `press help` and
    `press allowlist` print it, and the rules for each harness are made from it, never
    written by hand.
A4. Whether a command is allowed is decided by its first two words, each a word of its own
    (`press disk clean`, not `press 'disk clean'`), with one exception, A8.
A5. Anything not in the table is refused with exit 64, naming the verb and what to do
    instead. A refusal runs nothing.

**What is in the table.**

A6. From `pressroom`: `status`, `version`, `lanes`, `leases`, `may-delete`, `job show`,
    `job fetch` and `job recipes`, each passed on unchanged. They only read and remove
    nothing; `lanes` runs `df` and `job fetch` runs `tar`, from the fixed `PATH` of A13.
A7. From `devdisk`, as `press disk VERB` (`help`, `status`, `scan`, `where`, `hidden`,
    `guide`, `clean`, `claim`, `claims`, `release`, `finish`, `version`) and `press sim VERB`
    (`help`, `status`, `acquire`, `renew`, `release`, `reap`; not `run`, which runs any
    command and so stays with the caller's harness as `devdisk sim run`). devdisk removes only what its
    own scan found, keeps what any lease covers, and is a dry run without `--apply`.
    `disk release` gives up claims and never removes a file, with or without `--apply`;
    removing a claimed path is `disk finish`'s alone (`finish PATH --apply` for one now).
A8. Some options are the owner's and refused (exit 64): under `disk clean`, `--allow-review`
    (review findings need a person's decision), `--root`, `--exclude` (an exclusion can
    un-protect a path), `--older-than` and `--tmp-older-than`; under `disk claim`,
    `--kind cache` and `--keep-days`; under every `sim` verb, `--idle`, `--temp-age`,
    `--max-booted` and `--pool-max`. An option is refused as `--opt`, `--opt=value` and,
    for `--kind cache`, `--kind=cache`.
A9. `press allowlist [--json]` and `press help` read nothing and change nothing.
A9a. `press idle [--for WHAT] [--job ID]`, passed on unchanged: the caller's job gives its
     threads back while it waits (local rule 47). It removes nothing and runs nothing, and
     it can only give capacity back: a run inside the job takes it again once it is free.

**What is never in the table.**

A10. `pressroom run` (it runs any command), `pressroom person` (the person's own say over
     their machine, local rules 19 to 21), `pressroom service` (a restart drops the
     person's hold), `lease`, `delete-begin`, `delete-end` (a lease with a devdisk holder is
     a claim, which would skip A17; agents claim through `press disk claim`), `prune` (its
     bookkeeping follows links; the daemon prunes when work needs room), `measure`, `daemon`
     and `job probe` (they find toolchains in folders an agent can write, and run them to ask
     their version), `pressroom job run`, `job exec` and `job ssh` (the machine-to-machine
     half of placed work), and anything that pushes, merges, closes, publishes or deploys.
A11. `pressroom place`, and recipes run through it. A recipe's command is the owner's, but
     what it runs comes from the agent's tree (a test script, a build file, git's own
     filters while the snapshot is taken), and it runs outside the agent's harness, which
     for Codex means outside its sandbox. Placed work joins the allowlist once a job runs
     as a user of its own with no reach to the daemon's socket.

**Running what it passes on.**

A12. `press` replaces itself with the program it runs (exec), so exit codes, signals and
     standard streams are the program's own. A closed output pipe is not an error.
A13. The program gets an environment of press's making, not the caller's: `PATH` is
     press's own folder, then `/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin`;
     `HOME` comes from the user database, never `$HOME`; and of the caller's variables
     only `USER`, `LOGNAME`, `LANG`, `LC_*`, `TERM`, `NO_COLOR`,
     `PRESSROOM_HOLDER`, `PRESSROOM_JOB`, `DEVDISK_OWNER`, `DEVDISK_SCOPE`, the agent
     session ids devdisk reads, and `*_CHECKOUT` (which only add devdisk protections) pass.
     `PRESSROOM_HOME`, `DEVDISK_ROOTS`, `DEVDISK_STATE_DIR`, the simulator limits and
     `TMPDIR` (devdisk treats what is in it as temporary) never pass, so an owner who sets
     custom devdisk roots or a state folder in their shell sets them for themselves, not for
     press; a debug build passes `PRESSROOM_HOME`, for tests.

**What it cannot yet tell.**

A14. Who is asking is what the caller says (`--holder`, `--owner`, the session id). An agent
     can release a lease, claim or simulator lease that another session holds. What was
     claimed then gets only the protection devdisk's own rules give it (idle days, a
     process at work inside, clean and pushed for a worktree), as when a claim expires,
     and another run's simulator can end. Holders become checked when they are
     Galley floor members with keys of their own.

**Where it ships.**

A15. The macOS release carries `pressroom`, `press` and `devdisk` side by side in
     `Pressroom.app/Contents/MacOS/`, and the Homebrew cask links `pressroom` and `press`
     onto `PATH`. `devdisk` is not linked: agents reach it through `press`.
A16. With no `cleaner` in `machine.conf`, or no `machine.conf` at all, the daemon uses the
     `devdisk` beside its own executable when there is one (local rule 38). A `cleaner`
     that is set always wins.

**What devdisk adds for press.**

A17. devdisk deletes nothing git can see, except a clean linked worktree through
     `git worktree remove` without `--force`. Git can see a path when it is or is inside a
     repository's store (a `.git` folder, a bare repository, or an object directory with
     `pack` and `info`, which alternates can put anywhere), when it is inside a checkout that
     does not ignore it or tracks a file in it, or when it holds any of those at any depth
     (past 100,000 folders the walk stops and the path is kept). Both spellings of the path,
     as given and with links resolved, are checked. This holds for `finish`, for `clean`
     (dry run included) and for a claim of kind `build` or `scratch`, which is refused.
     A `build` or `scratch` claim is taken only for a folder made within the last day
     (not a symbolic link), or as a renewal of the same folder by the owner that holds it.
     It records the folder's device and inode, and `finish` removes only that same folder,
     checking again just before removal; a folder moved or put in its place is kept.
     A linked worktree counts as clean only when every commit its HEAD has pointed at (its
     whole reflog) and every ref private to it (`refs/worktree/`, `refs/bisect/`) is merged
     into the main checkout's HEAD or pushed, no file is marked assume-unchanged or
     skip-worktree, it has no submodules, `git status` (untracked files all listed) is
     empty, it holds no ignored file but `.DS_Store` (ignored folders are build output), and
     no folder in it holds a repository. Git itself then refuses a worktree changed since. `finish` and `clean`
     also keep a path for the uses `clean` keeps a finding for (a process naming it or
     working inside it, a build tool reading it, a LaunchAgent running from it, and, when
     its parent is a git checkout, a process or LaunchAgent at work in that project).
     Neither prunes pressroom's lanes; the daemon does when it needs room, including when
     `clean --need --apply` is still short after its own findings and asks it for the rest
     (`prune --need-gb --apply` sends the daemon `room`; local rule 40). `sim release`
     shuts down and erases under the pool's lock. A shell that ran `press disk …` counts as
     carrying devdisk's own invocation only when its command is that and nothing else.
     devdisk runs git with `core.fsmonitor` off, no hooks, no transport
     (`protocol.allow=never`), no lazy fetch, no signature programs and no `GIT_*` variable
     from the caller. It never runs
     `git status` or `git worktree remove` in a checkout where a tracked file has a `filter`
     attribute (read with `git check-attr`, which runs nothing), or whose config names a filter
     driver `unset` or `unspecified` (which check-attr cannot tell from no filter): such a
     worktree is kept. It
     never hashes working files, and finds tracked files a clean deleted with
     `git ls-files --deleted`, which compares by name alone. When the process list (`ps`) or
     the working folders of running processes (`lsof`) cannot be read, nothing is safe:
     `clean` offers nothing (not even for review), `finish` keeps every claim, `sim reap`
     stops, also when its second look just before acting fails, `sim release` leaves its
     simulators running and unerased, and `sim acquire` hands out nothing and shuts no stray
     down. lsof exiting 1 (some process unreadable) is an ordinary run; a timeout, a signal
     or no output is the failure. A simulator
     lease that cannot be saved is an error, never a success, and `sim run` fails when its
     command passed but a renewal or release did not. A pool device erased because it would
     not boot stays erased even when the lease then cannot be saved: pool data is disposable. Under press, devdisk runs only the `pressroom` beside it,
     and fails rather than search when that one is missing its execute bit.
     Accepted, on Mike's word (6 December 2026: "I think you understand what's ok to delete,
     so let's have you use your best judgement for that"), as rarer than the cleanup they
     would cost: a git object directory laid out without `pack` and `info`; a checkout set up
     only through `GIT_DIR` or `core.worktree`, with no `.git` marker; something moved into a
     claimed or found folder between the last check and its removal; a repository inside a
     pool simulator's data (pool simulators are disposable); a simulator acquired between
     a scan and its erase by `clean`; and a process working in a scratch folder that lsof
     could not read on a run that still exited 1 with other folders listed (lsof's exit 1
     cannot tell that apart from an ordinary run). The daemon's own lane prune is outside press.

**The rule a harness writes.**

A18. `press allowlist` names press's absolute path first, then the bare name. The bare name
     is resolved through the caller's `PATH`, so a harness that allows it trusts that no
     agent has put another `press` earlier on that `PATH`; the absolute path does not.

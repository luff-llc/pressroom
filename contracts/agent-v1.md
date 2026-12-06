# The agent contract, version 1

What an agent may do on a machine without asking anyone, and the one command that holds
it: `press`. Tested by `tests/press.rs`, the unit tests in `src/bin/press.rs`, and devdisk's
tests in `apps/devdisk/Tests`. Checked by Codex on 2026-12-06
(`luff-project-handoff/reviews/2026-12-06-press-codex.md`); rules A8, A10 to A14, A16 and A17
are what that check changed.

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

A6. From `pressroom`: `status`, `version`, `lanes`, `measure`, `leases`, `lease add`,
    `lease release`, `may-delete`, `delete-begin`, `delete-end`, `prune`, `job probe`,
    `job show`, `job fetch`, `job recipes` and `daemon`, each passed on unchanged. None of
    them runs a command, and what they remove is only what leases allow (local rules 32 to
    35).
A7. From `devdisk`, as `press disk VERB` (`help`, `status`, `scan`, `where`, `hidden`,
    `guide`, `clean`, `claim`, `claims`, `release`, `finish`, `version`) and `press sim VERB`
    (`help`, `status`, `acquire`, `renew`, `release`, `reap`). devdisk removes only what its
    own scan found, keeps what any lease covers, and is a dry run without `--apply`.
A8. `press disk clean` refuses `--allow-review` (review findings need a person's decision),
    `--root` and `--exclude` (roots and exclusions are the owner's settings, and an
    exclusion can un-protect a path). Safe findings only.
A9. `press allowlist [--json]` and `press help` read nothing and change nothing.

**What is never in the table.**

A10. `pressroom run` (it runs any command), `pressroom person` (the person's own say over
     their machine, local rules 19 to 21), `pressroom service` (a restart drops the
     person's hold), `pressroom job run`, `job exec` and `job ssh` (the machine-to-machine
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
     press's own folder, then `/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`;
     `HOME` comes from the user database, never `$HOME`; and of the caller's variables
     only `USER`, `LOGNAME`, `LANG`, `LC_*`, `TERM`, `NO_COLOR`, `TMPDIR`,
     `PRESSROOM_HOLDER`, `PRESSROOM_JOB`, `DEVDISK_OWNER`, `DEVDISK_SCOPE`, the agent
     session ids devdisk reads, and `*_CHECKOUT` (which only add devdisk protections) pass.
     `PRESSROOM_HOME`, `DEVDISK_ROOTS`, `DEVDISK_STATE_DIR` and the simulator limits are
     the owner's and never pass; a debug build passes `PRESSROOM_HOME`, for tests.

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

A17. A claim of kind `build` or `scratch`, which `finish` removes whatever it holds, is
     taken only for a path made within the last day, or as a renewal by the owner that
     already holds it. An existing checkout can be claimed only as `worktree` (removed only
     when clean and merged or pushed) or `cache`. A shell that ran `press disk …` counts as
     carrying devdisk's own invocation only when it runs nothing else.

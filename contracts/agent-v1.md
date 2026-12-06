# The agent contract, version 1

What an agent may do on a machine without asking anyone, and the one command that holds
it: `press`. Tested by `tests/press.rs` and the unit tests in `src/bin/press.rs`.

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
allows `press` whole, by name or by path, and needs no other rule for this machine's tools.
What `press` offers is the allowlist; changing the allowlist is changing this file, then
`src/bin/press.rs`, then its test.

## Rules

**What press is.**

A1. `press` is its own executable file, never a link to `pressroom` or `devdisk`, so that
    a harness that resolves links and allows by path allows `press` alone.
A2. It runs `pressroom` and `devdisk` only from the folder `press` itself is in (after links
    are resolved), never from `PATH`. If either is missing there, the verb that needs it
    exits 69 and says which file it looked for.
A3. Everything an agent may run is in one table in `src/bin/press.rs`. `press allowlist`
    prints it, and the rules for each harness are made from it, never written by hand.
A4. Whether a command is allowed is decided by its first two words (`press disk clean`),
    with one exception, A8. A harness that matches on leading words can therefore allow
    `press` exactly as `press` itself would.
A5. Anything not in the table is refused with exit 64, naming the verb and what to do
    instead. A refusal runs nothing.

**What is in the table.**

A6. From `pressroom`: `status`, `version`, `lanes`, `measure`, `leases`, `lease add`,
    `lease release`, `may-delete`, `delete-begin`, `delete-end`, `prune`, `place`,
    `job probe`, `job show`, `job fetch`, `job recipes`, `service restart` and `daemon`.
    Each is passed on unchanged. None of them runs a command an agent wrote: `place` runs
    an owner's recipe (job-v1.md rule 2), `prune` and `delete-*` touch only what the
    leases allow (local rules 32 to 35), `service restart` waits until the machine is idle.
    `place` and `do` refuse `--results`: placed results come back to `pressroom-results/ID`
    in the current folder, never to a folder the agent names.
A7. From `devdisk`, as `press disk VERB` (`status`, `scan`, `where`, `hidden`, `guide`,
    `clean`, `claim`, `claims`, `release`, `finish`, `version`) and `press sim VERB`
    (`status`, `acquire`, `renew`, `release`, `reap`). devdisk removes only what its own
    scan found, keeps what any lease covers, and is a dry run without `--apply`.
A8. `press disk clean --allow-review` is allowed only when every selection is a `--path`:
    one finding the agent names, as devdisk's guide tells agents to do for what they made
    in that task. With `--all-safe`, `--category` or `--need` it is refused (A5).
A9. `press do KIND [--param NAME=VALUE]... [--env NAME=VALUE]...` runs the recipe for the
    repository the current folder is in and that kind on this machine, as `pressroom
    place --here` (job-v1.md rule 14). The recipe's owner decides the command; the agent fills in
    only what the recipe's patterns allow. Recipes are how the owner adds a tool, a build or
    a release step to the allowlist without changing `press`.
A10. `press allowlist [--json]` and `press help` read nothing and change nothing.

**What is never in the table.**

A11. `pressroom run` (it runs any command), `pressroom person` (the person's own say over
     their machine, local rules 19 to 21), `pressroom job run`, `job exec` and `job ssh`
     (the machine-to-machine half of placed work), and anything that pushes, merges,
     closes, publishes or deploys. What the owner keeps for themselves stays outside
     `press`, and harness rules for it are the owner's, not this contract's.

**Running what it passes on.**

A12. `press` replaces itself with the program it runs (exec), so exit codes, signals,
     standard streams and the job's place in pressroom's accounting are the program's own.
A13. When it runs `devdisk`, `press` puts its own folder first on `PATH`, so that devdisk
     finds the `pressroom` that shipped with it.

**Where it ships.**

A14. The macOS release carries `pressroom`, `press` and `devdisk` side by side in
     `Pressroom.app/Contents/MacOS/`, and the Homebrew cask links `pressroom` and `press`
     onto `PATH`. `devdisk` is not linked: agents reach it through `press`.
A15. With no `cleaner` in `machine.conf`, the daemon uses the `devdisk` beside its own
     executable when there is one (local rule 38). A `cleaner` that is set always wins.

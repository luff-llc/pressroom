enum Guide {
    static let text = """
    ## Disk hygiene (press disk, press sim)

    Run these through `press`, the one command agents may run without asking: `press disk …`
    and `press sim …` are devdisk, `press status` and `press leases` are pressroom. `press help`
    lists everything it offers.

    This machine runs many agent sessions in parallel. Each one that leaves a clone, a build
    folder or a worktree behind costs gigabytes, and nobody else knows it is safe to remove.

    Before heavy work (a fresh clone, a full build, a new simulator or worktree):
    - Before work that writes a known amount, run `press disk status --need 4G`, for example.
      It exits 0 when the work fits above Pressroom's floor, or 3 with the oldest safe findings
      that would make room. Run a suggested cleanup only with the user's go-ahead unless your
      instructions already allow cleaning safe findings.
    - Declare the amount with `pressroom run --disk-gb 4 -- …`. With
      the devdisk that ships with Pressroom (or `cleaner = …` in `~/.pressroom/machine.conf`),
      Pressroom asks devdisk to free the shortfall when work waits on disk or free space drops
      below the floor.

    While working:
    - Put scratch clones and build output under the session's own temp directory, never loose in
      `/tmp` or the home folder. Give the directory a name that says which task owns it.
    - Do not copy a repository to review it. Use `git worktree add`, which shares the object store.
    - Share build caches instead of rebuilding per checkout: one `CARGO_TARGET_DIR`, one Xcode
      DerivedData, the package manager's global store.
    - Run cargo builds through `pressroom run --lane <repo> --toolchain <the pinned toolchain>
      --holder claude:$CLAUDE_CODE_SESSION_ID`, so output lands in pressroom's shared lane and the
      job is attributed to you. Leaving out `--toolchain` creates a second full lane.
    - Claim every scratch clone, build folder and worktree right after creating it (build and
      scratch only within a day of making it; an older checkout only as worktree):
      `press disk claim <path> --kind scratch|build|worktree`. Your session id is the owner. Each
      path gets its own Pressroom lease, which lasts 7 days and is renewed by claiming again
      with the same owner and scope.
    - A subagent shares its session's id. As a subagent, claim with `--scope <your task>` and
      finish with `press disk finish --scope <your task> --apply`, never `--all`.

    Simulators (each booted one runs hundreds of processes and tens of GB of memory):
    - Never run `xcrun simctl create` or boot a simulator directly. Get one with
      `press sim acquire --owner <your session or task id> --device-type "iPhone 18 Pro" --boot`,
      which prints a UDID from a shared pool. Each acquire is a lease of its own, even under one
      owner, so two runs never share a simulator.
    - Exit code 3 means no capacity. The message names the leases holding simulators: wait, or
      ask that session to release. Do not work around it by creating your own.
    - Release exactly what you acquired as soon as the simulator work is done, in a trap so it
      runs on failure too: `press sim release --udid "$UDID"` (or `--lease <id>`). `--owner`
      refuses while the owner holds several, so one run cannot end another's.
    - A lease lasts 1 hour and is released early after 20 minutes with nothing running in the
      simulator. Run `press sim renew --lease <id>` (or `--owner <id>`) through a long pause.
    - Add `--erase` on release if you installed test data the next owner should not see.

    When the task is done:
    - Remove each worktree as soon as it is merged: `press disk finish <path> --apply`. Mid-session is fine.
      `press disk release <path>` only drops your claim and never removes files.
    - Removing one yourself (`git worktree remove`, `rm`)? Run `press disk finish <path> --apply` on it
      right after, so its claim ends; otherwise the claim stays, protects nothing, and `devdisk status`
      lists it as stale. A worktree claimed as build is recorded as worktree.
    - At the end of the session itself, run `press disk finish --all --apply` (a subagent: `--scope`).
      It removes what you claimed: build and scratch folders, and worktrees that are clean and
      merged or pushed (others are kept and listed). You know they are finished; no later tool can
      know that as cheaply. A SessionEnd hook may also run it for you. A build or scratch
      claim on anything git can see (a repository, or unignored files in a checkout) is always
      kept: claim a worktree as worktree, and ask before removing a clone. Builds leave pressroom's lanes when the daemon needs the room.
    - Release what you hold: `press sim release --owner <id> --all`, `pressroom lease release <id>` (ask first; it is not in press).
    - Keep evidence small: keep logs, screenshots and reports, not the build tree that produced them.

    Builds that stay small:
    - Build Xcode projects into one git-ignored folder in the project:
      `xcodebuild … -derivedDataPath DerivedData.noindex`. The `.noindex` ending keeps Spotlight out.
    - Reuse one named simulator per project and shut it down after each task; erase it rather than
      creating another.

    Protecting work in progress:
    - devdisk never calls something safe while a process is working inside it, names it on its
      command line, or a build tool that reads it (cargo, xcodebuild, swift-build, bun) is running.
    - For anything you are still using, claim it (`press disk claim`). The exclusion list
      `~/.config/devdisk/exclude` is the user's: use it only when asked. A `!path` line there
      makes an exception inside an excluded folder.
      A line over a parent folder does not stop you finishing a build or scratch folder you
      claimed there; a line that names the folder itself does.

    Cleaning up:
    - `press disk scan --json` lists findings with a `tier`. `safe` is regenerable and unused;
      `press disk clean --category <name> --apply` removes it without asking.
    - `review` findings need a person's decision; `press` does not remove them. Report each to
      the user with its size. For something you made, claim it when you make it and let
      `press disk finish` remove it.
    - Never delete `info` findings (models, transcripts, container images) on your own initiative.
    - Do not use `rm -rf` on paths from memory. Remove through devdisk so the path is re-checked
      and the removal is logged in `~/Library/Logs/devdisk.log`.
    """
}

# Agent guide

Pressroom is the gatekeeper for the machines agents run work on. Read `README.md`, then
`contracts/local-v1.md`. The design and its decisions live in the Galley repository
(`docs/design/2026-11-15-device-capacity.md`, `DECISIONS.md`); before designing anything, read
Galley's `docs/design-principles.md`.

**The rules are a test:** `cargo test --test repo_rules` checks that every locked crate is on
the allowlist in `docs/references.md`, and that no secrets or build output are tracked. A rule
that can be checked goes there, not here.

What no check can do:

- **The contract is the product.** Change `contracts/` first, then the code, then the
  test that shows it. Never loosen a rule silently. No GPL code, even as a reference.
- **Fail towards keeping.** Where the code cannot tell whether something is in use, it
  says it is.
- **Privacy.** No host names or addresses of real machines in this repository. Use made-up
  names in examples and tests.
- **Start heavy work through pressroom** once a daemon runs on the machine you are on.
- **Commits.** Stage files by name after `git status`; never `git add -A`.

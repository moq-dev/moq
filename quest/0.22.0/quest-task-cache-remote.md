# [XS] Let the merge queue reuse trusted task-cache passes

## Goal

A merge-queue candidate (`queue-build.yml`) reuses a pass a trusted agent recorded for the same inputs, over the tailnet task cache, instead of running that non-Rust check (JS/TS, Go, C/C++, and repository lints) again. `just check` and `just ci` already share passes between agents' hosts.

Non-goals: Rust `cargo nextest` / `swole test` caching (owned by [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md)); the cache server itself (owned by host dotfiles).

## Plan

- `sh/dispatch.sh`'s `cached()` sends a selected module to `quest test` only outside GitHub Actions; admit the queue's build there. It must work before the host change lands and on `release`, whose recipes date from the last cut.
- The queue runs on `public` runner slots, which kixel-ai/dotfiles' `ci-slot/` gives neither the task cache's settings nor a `/tasks/` route. Give them the route read-only and without a token (the server answers anonymous reads for public repositories). The queue never uploads.
- Cargo configuration above the checkout is part of a digest, so a pass from a worktree nested in another checkout (`.worktrees/`) misses in one that is not. The runner's Cargo home must match the agents' too.
- Check that an agent's pass hits in a queue build, and record non-Rust CPU-seconds before and after in `## Validation`.

Public API: none. Wire: none.

## Waiting

- Maintainer: may the merge queue accept passes that agents recorded instead of running those checks itself? Every agent host holds the cache's write token, so an agent's pass would become merge evidence with no independent run behind it, and a digest that leaves out a file a check reads would no longer be caught before landing. On 2026-12-21 a JavaScript candidate spent about 480 of its 528 CPU-seconds on cacheable modules, while two Rust candidates (1,325 and 3,306 CPU-seconds) spent almost none.
  - Keep the queue uncached and delete this quest (Recommended) - keeps one independent run of every selected check, and most queue CPU is Rust, which this cannot save
  - Reuse agents' passes read-only - saves up to about two minutes on a JavaScript candidate, but trusts every agent host and opens a cache route to the `public` slots

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent CPU-reduction program

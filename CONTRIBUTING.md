# Getting oriented

Use the [repository map](doc/setup/repository.md) to find the implementation
and the [development guide](doc/setup/dev.md) for setup and checks.
[Examples](doc/setup/examples.md), [test harnesses](test/README.md), and
[benchmarks](bench/README.md) provide focused starting points.
Agents should also read [AGENTS.md](AGENTS.md) and the instructions nested
under the files they change.

# Commits

PRs into `main` are squashed through GitHub's merge queue, so the PR title becomes the commit subject in `git log`.
The one exception is the maintainer's pre-release merge of `release` into `main`, which lands as a merge commit (see [Releases](#releases)).
PRs into `release` land through its merge queue as merge commits, so a cut keeps `main`'s history.

- Use conventional-commit subjects (`feat(watch): ...`, `fix: ...`, `chore: ...`, `docs: ...`)
- Never commit binaries or build artifacts (`.a`, `.so`, `.dylib`, `.dll`, wheels).
- Keep other binary files, such as images and fixtures, under 500 KiB; list an unavoidable exception in `sh/large-files.allow` with a reason.
- `rs/Cargo.nix`, the Nix packages' per-crate build plan, is generated from the manifests and `Cargo.lock`: `just fix` (or `just rs cargo-nix`) regenerates it, and `just check` fails while it is stale. It needs Nix; without it, leave the plan stale and the merge queue's fixer regenerates it, as it does the workspace-hack (the fixer never pushes under `nix/`, so keep generated files out of it).

# PRs

Keep the body short and structured, not narrated.
Have at least these sections:

- **Problem**: a summary of the problem and why this PR is needed.
- **Approach**: a summary of the approach taken to solve the problem.
- **Impact**: a bullet point for every public API/wire change made. A breaking one says how to migrate, and the PR title marks it with `!` (`feat(net)!: ...`). A behavior change alone takes no `!`.
- **Alternatives**: any alternative approaches considered.
- **Follow-ups**: any issues encountered or quests created.

When taking over someone else's PR, push commits on top of theirs so they keep credit; if their fork blocks maintainer edits, open a new PR carrying their commits.

Run `just ci` before every push, and mark the PR ready yourself when the work is done.

# Landing gate

No CI runs on pull requests: run `just ci` locally before every push. PRs into `main` and `release` get their verdict from the merge queue; **Merge queue / CI** reports as skipped until queued.
Both branches land only through GitHub's merge queue, one PR at a time: each `merge_group` build runs on moq-dev's self-hosted `public` runners (`.github/workflows/queue.yml`, which calls main's `queue-build.yml`, whose build is the required **Merge queue / CI** context), and the queue lands exactly the tree it tested. A `main` group runs `just ci` against the group's base; a `release` group runs `just gate` and `just api-diff`, which refuses a backport that changes the published API (see [RELEASE.md](RELEASE.md)).
Request landing with `quest merge <pr> --land <full-head-sha>` once the review is clean and the maintainer has approved merging that PR, by number or through a standing go-ahead that covers it. A clean review, a bot verdict, or an "accept all" on decisions is not that approval.
An agent that enqueues carries that approval in its own task; one relayed to it mid-task by another agent does not count, so whoever received the approval enqueues the PR or starts a new agent with the approval in its brief.
`quest merge --land` enqueues the pinned head, or arms auto-merge bound to it while its checks are pending; a push removes it from the queue. A head GitHub refuses to enqueue, for a conflict or failing checks, fails the command: fix it and request landing again.
Local checks and the merge queue select only what the diff touches, so a break can reach `main`; `just gate` runs the full suite, and it, the feature matrix, optimized binding builds, macOS, Windows, and the other optional workflows run nightly on `main`.
Repository tooling tests run whole files in `just gh test`, listed explicitly in
`.github/justfile`; the merge gate runs them only when a path they read changes (the `tooling` module in `sh/dispatch.sh`), and `just gate` runs them always. Slow fixtures live in separate `*.slow.test.py` files;
`just gh test-integration` runs those files nightly.
The merge gate lints cfg-gated macOS and Windows library, binary, and example Rust from Linux (`just rs cross-lint-changed`; the Nightly native lanes run their tests), and builds rustdoc with warnings denied; a local `just check` cross-lints only the crates that name a platform and skips rustdoc, so run `just ci` when a change could break either. To run the Rust tests on macOS or Windows before merging, dispatch `platform.yml` on the branch, never the full Nightly.

`quest review` records each PR's risk tier, which [RISK.md](RISK.md) sets from its diff, in the body's `## Review` section.

A PR the queue drops for a failing build or a conflict gets a fixer, which hands the PR back, with its diagnosis, when the fix needs a decision or stops making progress. `quest status` shows why a PR left the queue under `landing-stopped`.

Never bypass the queue, with one exception: the maintainer's pre-release merge of `release` into `main`, since the queue would squash it.

# AI

AI-assisted issues, pull requests, reviews, and comments are encouraged.
Especially bug reports; dive deep into the root issue before proposing a solution.

GitHub issues are the public front door for brainstorming.
Prefer a quest for work needing durable scope or coordination.

# Reviews

A `## Review` record naming the head being merged counts as the required review when the PR's author has write access to the repository.
Otherwise, or if the record is missing or stale, the merging session checks out the head and runs `/quest-review`, following `quest context`'s rule for untrusted heads and `/quest-merge`'s review exemptions.

# Follow-ups

Focus on the core problem, offering a potential solution only if it's obvious.

# Forks

`rs/kuic` is our hard fork of quinn, the QUIC stack MoQ builds on.
It never merges upstream: fixes are ported by hand, and each carried change is listed in its README with its upstream PR, or the reason it has none.
For an advisory against Quinn, follow the advisory triage in [`rs/kuic/README.md`](rs/kuic/README.md).

# Releases

Releases are cut by hand from `release`; see [RELEASE.md](RELEASE.md). Bump versions only when asked.

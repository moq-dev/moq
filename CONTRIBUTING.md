# Getting oriented

Use the [repository map](doc/setup/repository.md) to find the implementation
and the [development guide](doc/setup/dev.md) for setup and checks.
[Examples](doc/setup/examples.md), [test harnesses](test/README.md), and
[benchmarks](bench/README.md) provide focused starting points.
Agents should also read [AGENTS.md](AGENTS.md) and the instructions nested
under the files they change.

# AI

**LLM-generated PRs only please.** If any code seems too organic, we'll invoke Claude to strip it of any personality. Bonus points if you explain your (human) use-case for any issues.

To get started:

1. [Set up Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md), then open your agent at the root of your checkout or fork.
2. Pick the skill that fits (in Codex, type `$` instead of `/`):
   - `/quest-start <quest>` claims and implements one task from [`quest/`](quest/) in its own PR. `quest unblocked --unclaimed` lists the ready ones.
   - `/quest-run` loops, starting ready quests and advancing your open PRs.
   - `/quest-iterate <pr>` addresses feedback on a PR you already opened.
3. For a bug fix with no quest, open a PR directly, then have your agent run `/quest-review` on it.

Issues, reviews, and comments from people or agents are welcome.
GitHub issues are the public front door for bug reports and brainstorming; dive deep into the root issue before proposing a solution.

# Commits

PRs into `main` are squashed through GitHub's merge queue, so the PR title becomes the commit subject in `git log`.
The one exception is the maintainer's pre-release merge of `release` into `main`, which lands as a merge commit (see [Releases](#releases)).
PRs into `release` land through its merge queue as merge commits, so a cut keeps `main`'s history.

- Use conventional-commit subjects (`feat(watch): ...`, `fix: ...`, `chore: ...`, `docs: ...`)
- Never commit binaries or build artifacts (`.a`, `.so`, `.dylib`, `.dll`, wheels).
- Keep other binary files, such as images and fixtures, under 500 KiB; list an unavoidable exception in `sh/large-files.allow` with a reason.
- Nix packages read the checked-in manifests and `Cargo.lock` directly through `rustPlatform.importCargoLock`. There is no generated per-crate plan to refresh. `quest land` can still refresh standalone `Cargo.lock` files after a queue drop (`quest.toml`'s `[land.generated]`), while the root lock and `workspace-hack` remain reviewed inputs. Pin every git dependency to its full 40-character `rev` so a moved pin never reuses a stale source.

# Local feedback

Use `just rs fast <crate> [filter]` for a package-scoped Rust inner loop and `just js fast <package> [filter]` for a focused JavaScript loop. Both keep checks scoped to the package being edited. Run `just check` for the changed workspace and `just ci` before pushing.

# PRs

If you're an outside contributor proposing a new feature or a change to the public API or wire format, please [open an issue](https://github.com/moq-dev/moq/issues/new) first so we can discuss the approach.
For bug fixes or work already tracked in [`quest/`](quest/), you can open a PR directly.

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
Both branches land only through GitHub's merge queue, one PR at a time: each `merge_group` build runs on moq-dev's self-hosted runners, arm64 for `main` and x86-64 for `release` (`.github/workflows/queue.yml`, which calls main's `queue-build.yml`, whose build is the required **Merge queue / CI** context), and the queue lands exactly the tree it tested. A `main` group runs `just ci` against the group's base; a `release` group runs `just gate`, the isolated `no-async`, `net-fuzz`, and `media-defaults` builds, and `just api-diff`, which refuses a backport that changes the published API (see [RELEASE.md](RELEASE.md)).

While `version.json` sets `phase` to `additive`, a scoped `just ci` against `main` runs `just api-diff --deny --changed=BASE` locally and in the queue. It checks only the published APIs and runtime floors the diff can affect. `just check` and `just ci --all` skip this step.
Rust comparisons need network access to crates.io. For JavaScript and runtime floors, fetch the release source with `git fetch origin +refs/heads/release:refs/remotes/origin/release`. JavaScript may also need to download dependencies. Find the report in `target/api-diff/report.md`.

FFI comparisons need GitHub release assets and GNU GCC to strip comments from headers. Run `gh auth login` or set `GH_TOKEN` with read access. On macOS, `gcc` usually runs Clang. Put GNU GCC on `PATH` as `gcc` ahead of Clang or run `just ci` on Linux.

A PR lands without a maintainer's pick once its review is clean on the current head and nothing below holds it: the coordinating agent runs `quest merge <pr> --land <full-head-sha> --auto`.
The maintainer must approve merging the PR, by number or through a standing go-ahead that covers it, when it:

- is high risk under [RISK.md](RISK.md), or is irreversible or widens a trust boundary, such as a release cut or a weaker gate;
- has an open decision, or changes direction from a settled plan; or
- is held by a review lock or a request to ask first.

A clean review, a bot verdict, or an "accept all" on decisions is not that approval. Once given, land the PR with the same command without `--auto`.
An agent that enqueues such a PR carries the approval in its own task; one relayed to it mid-task by another agent does not count, so whoever received the approval enqueues the PR or starts a new agent with the approval in its brief.

`quest merge --land` enqueues the pinned head, or arms auto-merge bound to it while its checks are pending; a push removes it from the queue. A head GitHub refuses to enqueue, for a conflict or failing checks, fails the command: fix it and request landing again.
Local checks and the merge queue select only what the diff touches, so a break can reach `main`; `just gate` runs the full suite, and Weekly release runs it on `main` (on x86-64, which `main`'s queue does not build) with the all-features tests. The rest of the feature matrix (`just rs features`, which includes the browser crates on `wasm32-wasip1`), optimized binding builds, macOS, Windows, and the other optional workflows run nightly on `main`.
Repository tooling tests run whole files. `sh/gh/tooling-tests.py` finds each `*.test.{py,ts,sh}` under `sh/` and the other directories it names; add any file outside `sh/` that a new one reads to its `tooling` task in `quest.toml`, which caches it locally.
Run the full suite with `just gh test`.
The merge gate (`just ci`, `CI_STRICT=1`) lints the library, binary, and example Rust of affected crates that name a platform for macOS and Windows from Linux (`just rs cross-lint-changed`; the Nightly native lanes build every crate and run the tests), builds rustdoc with warnings denied, runs the isolated Rust checks (`send-depth`, `frame-drop`), and enables the workspace dead-code, full Biome, and GitHub policy checks. A local `just check` skips those strict checks to keep the edit loop fast, except workflow edits still select their local GitHub policy check, so run `just ci` before pushing. To run the Rust tests on macOS or Windows before merging, dispatch `platform.yml` on the branch, never the full Nightly.

`quest review` records each PR's risk tier, which [RISK.md](RISK.md) sets from its diff, in the body's `## Review` section.

A PR the queue drops for a failing build or a conflict gets a fixer, which hands the PR back, with its diagnosis, when the fix needs a decision or stops making progress. `quest status` shows why a PR left the queue under `landing-stopped`.

Never bypass the queue, with one exception: the maintainer's pre-release merge of `release` into `main`, since the queue would squash it.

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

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
- `quest land` can still refresh standalone `Cargo.lock` files after a queue drop (`quest.toml`'s `[land.generated]`), while the root lock and `workspace-hack` remain reviewed inputs.

# Local feedback

Use `just rs fast <crate> [filter]` for a package-scoped Rust inner loop and `just js fast <package> [filter]` for a focused JavaScript loop. Both keep checks scoped to the package being edited. Run `just check` for the changed workspace and `just ci` before pushing.

# PRs

If you're an outside contributor proposing a new feature or a change to the public API or wire format, please [open an issue](https://github.com/moq-dev/moq/issues/new) first so we can discuss the approach.
For bug fixes or work already tracked in [`quest/`](quest/), you can open a PR directly.

Keep the body short and structured, following `quest context pr`:

- **Validation**: checks and verification run, and for nontrivial changes the assumption that makes them safe and how far you proved it.
- **Models**: keep `Size:` here; add no `Implementer:` line.
- **Caused by**: for fixes and redos, name the culprit PR with `quest pr caused-by`, verified by blame, or say why none caused it.
- **Impact**: list every public API or wire change. For a break, explain migration and mark the PR title with `!` (`feat(net)!: ...`). A behavior change alone takes no `!`.
- **Follow-ups**: any issues encountered or quests created.

When taking over someone else's PR, push commits on top of theirs so they keep credit; if their fork blocks maintainer edits, open a new PR carrying their commits.

Run `just ci` before every push, and mark the PR ready yourself when the work is done.

# Landing gate

No CI runs on pull requests: run `just ci` locally before every push. PRs into `main` and `release` get their verdict from the merge queue; **Merge queue / CI** reports as skipped until queued.
Both branches land only through GitHub's merge queue, one PR at a time: each `merge_group` build runs on moq-dev's self-hosted runners, arm64 for `main` and x86-64 for `release` (`.github/workflows/queue.yml`, which calls main's `queue-build.yml`, whose build is the required **Merge queue / CI** context), and the queue lands exactly the tree it tested. A `main` group runs `just ci` against the group's base; a `release` group runs `just gate`, the isolated `net-fuzz` and `media-defaults` builds, and `just api-diff`, which refuses a backport that changes the published API (see [RELEASE.md](RELEASE.md)).

While `version.json` sets `phase` to `additive`, a scoped `just ci` against `main` runs `just api-diff --deny --changed=BASE` locally and in the queue. It checks only the published APIs and runtime floors the diff can affect. `just check` and `just ci --all` skip this step.
Rust comparisons need network access to crates.io. For JavaScript and runtime floors, fetch the release source with `git fetch origin +refs/heads/release:refs/remotes/origin/release`. JavaScript may also need to download dependencies. Find the report in `target/api-diff/report.md`.

FFI comparisons need GitHub release assets and GNU GCC to strip comments from headers. Run `gh auth login` or set `GH_TOKEN` with read access. On macOS, `gcc` usually runs Clang. Put GNU GCC on `PATH` as `gcc` ahead of Clang or run `just ci` on Linux.

A PR lands without a maintainer's pick once its review is clean on the current head and nothing below holds it: the coordinating agent runs `quest pr land <pr> <full-head-sha> --auto`.
The maintainer must approve merging the PR, by number or through a standing go-ahead that covers it, when it:

- is high risk under [RISK.md](RISK.md), or is irreversible or widens a trust boundary, such as a release cut or a weaker gate;
- has an open decision, or changes direction from a settled plan; or
- is held by a review lock or a request to ask first.

A clean review, a bot verdict, or an "accept all" on decisions is not that approval. Once given, land the PR with the same command without `--auto`.
An agent that enqueues such a PR carries the approval in its own task; one relayed to it mid-task by another agent does not count, so whoever received the approval enqueues the PR or starts a new agent with the approval in its brief.

`quest pr land` enqueues the pinned head, or arms auto-merge bound to it while its checks are pending; a push removes it from the queue. A head GitHub refuses to enqueue, for a conflict or failing checks, fails the command: fix it and request landing again.
Local checks and the `main` queue select what the diff touches. The `release` queue runs `just gate` across the repository, including every Kani suite and Rattle Miri. Weekly release runs `just gate -proofs` on `main` on x86-64 with the all-features tests. This keeps Rattle Miri and skips the formal proofs, which Nightly (Verus, Agda) and Weekly (Kani) run in full.

| Check | `just ci` and the `main` queue | Scheduled coverage |
| --- | --- | --- |
| Rattle | Prove and test generated Rust in debug and release | Weekly runs Miri on every harness |
| Kani | Run the crate on edits under `verify*/` or to files with `kani::proof` or a Kani `cfg` guard, including platform-specific guards. Changes to `rs/manual.just` or `nix/kani.nix` run all suites. | Weekly runs every crate |
| Rust without default features | Deferred | Nightly runs `just rs minimal --all` in Features (isolated), without the workspace-hack |
| Biome and fallow | Biome checks changed files, widening on configuration, rules or tooling changes | Nightly runs both across the repository |
| Interop | Run `just test interop --changed origin/main` locally for wire, `moq-ffi` and gateway edits | Nightly runs the full client matrix |

The rest of the feature matrix (`just rs features`, including the browser crates on `wasm32-wasip1`), optimized binding builds, macOS and Windows also run nightly on `main`.

Repository tooling tests run whole files. `sh/gh/tooling-tests.py` finds each `*.test.{py,ts,sh}` under `sh/` and the other directories it names; add any file outside `sh/` that a new one reads to its `tooling` task in `quest.toml`, which caches it locally.
Run the full suite with `just gh test`.
The merge gate (`just ci`, `CI_STRICT=1`) lints the library, binary, and example Rust of affected crates that name a platform for macOS and Windows from Linux (`just rs cross-lint-changed`; the Nightly native lanes build every crate and run the tests), builds rustdoc with warnings denied, runs the isolated Rust checks (`send-depth`, `frame-drop`), and runs GitHub policy checks. A local `just check` skips those strict checks to keep the edit loop fast, except workflow edits still select their local GitHub policy check, so run `just ci` before pushing. To run the Rust tests on macOS or Windows before merging, dispatch `platform.yml` on the branch, never the full Nightly.

`quest review` records each PR's risk tier, which [RISK.md](RISK.md) sets from its diff, in the body's `## Review` section.

A PR the queue drops for a failing build or a conflict gets a fixer, which hands the PR back, with its diagnosis, when the fix needs a decision or stops making progress. `quest pr status` shows why a PR left the queue under `landing-stopped`.

Never bypass the queue, with one exception: the maintainer's pre-release merge of `release` into `main`, since the queue would squash it.

# Reviews

A `## Review` record naming the head being merged counts as the required review when the PR's author has write access to the repository.
Otherwise, or if the record is missing or stale, the merging session checks out the head and runs `/quest-review`, following `quest context`'s rule for untrusted heads and `/quest-merge`'s review exemptions.

# Follow-ups

Focus on the core problem, offering a potential solution only if it's obvious.

# Forks

`rs/kuic` is our hard fork of quinn, the QUIC stack MoQ builds on.
It never merges upstream: fixes are ported by hand, and upstream ports and advisory triage are tracked in [`rs/kuic/README.md`](rs/kuic/README.md) (git history records local changes).

# Releases

Releases are cut by hand from `release`; see [RELEASE.md](RELEASE.md). Bump versions only when asked.

# [S] Trim root and nested AGENTS.md, REVIEW.md, RELEASE.md, and CONTRIBUTING.md

## Goal

Cut root `AGENTS.md` to a concise (~740-token) set of irreducible MoQ invariants with zero contradictions against `version.json`, delete `doc/AGENTS.md` (a verbatim duplicate of `quest context docs`), trim `quest context` and already-linted duplicates from `REVIEW.md` and nested `AGENTS.md` files, and remove stale pre-`0.22.0` prose from `RELEASE.md` and `CONTRIBUTING.md`.

Non-goals: editing `CONTRIBUTING.md`'s auto-merge landing gate (owned by [moq-dev/moq#14023](https://github.com/moq-dev/moq/pull/14023)); changing `rs/kuic/AGENTS.md` or `js/watch/AGENTS.md` performance/playback rules; removing `rs/AGENTS.md:20` (`no-async` / `coroutines`, owned by [drop-no-async-feature](/quest/0.23/drop-no-async-feature.md)); or modifying `kixel-ai/quest` upstream context packs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` text-debt audit): ✅ rewrite root `AGENTS.md` (~54% cut), delete `doc/AGENTS.md`, trim duplicates from `REVIEW.md` and nested `AGENTS.md` files, sharpen `AGENTS.md:11` ("Never match on errors.") to protocol/recovery control flow (permitting edge HTTP/FFI status mapping), and remove pre-`0.22.0` staleness from `RELEASE.md`, `CONTRIBUTING.md`, and `README.md` (rejected: keeping "Never match on errors." blanket-strict and keeping `REVIEW.md` `# State` duplicated; minimal stale-only patch leaving `quest context` duplicates intact).

Steps:

1. **Rewrite root `AGENTS.md` (~6.4 KB -> ~3.0 KB)** (and align `README.md:157`):
   - Delete `quest context` duplicates: L16 (lifecycle enum/lock rule, already in `quest context rust` and `quest context review`), L20 filler line, L26 sentinel ban (keep only the MoQ-specific leading `.` hidden path segment exception), L27 (create-time policy / no `allow-*` flags, verbatim in `quest context rust`), and L50-52 redundant Quest install boilerplate (keep a single fallback link to `quest context` for non-hook sessions).
   - Fix the contradiction between L22 and L31 (and `README.md:157`): `main` honors `version.json`'s `phase` (`additive` denies published API breaks via `just api-diff --deny --changed=BASE`; `breaking` allows them), and `release` is what ships (`RELEASE.md`).
   - Sharpen L11 (`Never match on errors.`) to: treat errors as opaque failures and never branch on error variants to drive protocol or recovery control flow (mapping to HTTP/FFI status at an edge boundary is fine).
   - Keep all irreducible MoQ invariants: immutable reused identities and non-defensive publisher-violation rule, cache hit-serving vs boundary-proof correctness, peer-controlled bounds, MoQ push over polling, `moq-lite`/`moq-net` priority over IETF `moq-transport`, bufferbloat impairment and 2-axis fan-out benchmarks, wire immutability and N/N-1 relay interop, live-media platform scope and `kodecs-*` preference, `$QUEST_DEV_SHELL` dev-shell rule, cross-package sync (`moq-ffi`, `/py`, Rust/JS/drafts, `just test interop --all`), and Upstreams/Downstreams.
2. **Delete `doc/AGENTS.md` and trim `REVIEW.md` + nested `AGENTS.md` files**:
   - Delete `doc/AGENTS.md` (100% verbatim copy of `quest context docs`) and update `doc/setup/dev.md:40` to reference `quest context docs` instead.
   - In `REVIEW.md`, drop `# State` (L11-17) and `# Tests` real-clock unit-test rule (L19-21), both already covered by `quest context` plus Rust/JS clock lints and preloads; keep `# Checks`, `# Models`, and `# Not findings`.
   - In `rs/AGENTS.md`: drop L7's second sentence (enforced by `deny.toml` and `sh/rs/arch.py`), drop the crate-dependency half of L12 (`sh/rs/arch.py`), fix L14's broken claim that `rs/kongest/verify/README.md` exists (it has no `README.md`; only `kio`, `moq-net/verify-verus`, and `moq-relay` have one), and drop `tokio::spawn` from L21 (enforced by `sh/rs/spawn.py`).
   - In `rs/moq-net/AGENTS.md`: drop L18 (enforced by `sh/rs/arch.py`, `clippy.toml`, and `KIO_DENY_HOST_*`).
   - In `rs/moq-relay/AGENTS.md`: drop L3 (duplicates `rs/moq-net/AGENTS.md:9` and `REVIEW.md:32`) and the crate-dependency half of L1 (`sh/rs/arch.py`).
   - In `js/AGENTS.md`: move L7-10 (`@moq/signals` semantics) into TSDoc in `js/signals/src/index.ts`, drop the side-effect subpath clause of L16 (enforced by `js/common/deps.ts`), and drop L18 (`fallow` runs in `just check`).
   - In `test/smoke/AGENTS.md`: drop the `freshness.sh` restatement in L5.
3. **Remove pre-`0.22.0` staleness from `RELEASE.md` and `CONTRIBUTING.md`**:
   - In `RELEASE.md`, delete pre-`0.22.0` transition prose that `origin/release` has already passed: L5/L8/L19/L39/L58/L67-68 (`which still waits on every break planned for it`, `first shared cut is 0.22.0`, `while its minor is null`), L23's last two sentences (`release` already has `queue.yml` and `queue-build.yml`, not `check.yml` or `release-gate.yml`), L25's Criterion-to-swole bench-backport caveat (`origin/release` already uses `swole`), and L33's one-off 2026-12-05 `0.22.0` review-skip note.
   - In `CONTRIBUTING.md`, drop L33-34 (500 KiB rule already in `quest context pr` and `sh/large-files.sh`), drop L35's stale `nix/Cargo.nix` sentence (`origin/release` already uses `rs/Cargo.nix`) and git-rev-pin sentence (`just rs cargo-nix` enforces it), and reconcile L45-52's PR body sections with `quest context pr` (`Validation`, `Models`, `Caused by`, `Impact`, `Follow-ups`). Leave L65-67 (landing-gate auto-merge) untouched so it does not conflict with [moq-dev/moq#14023](https://github.com/moq-dev/moq/pull/14023).
4. Run `just check` and `just ci` (including markdown and doc checks) and verify zero dead references remain.

Public API: none. Wire: none.

## Related

- [Enforce Rust library tokio, size_of, lint-mirror, Version, and Verus checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - removes the remaining prose lines in `rs/AGENTS.md` and `rs/moq-net/AGENTS.md` once linted
- [Add sh/docs-links.py, fix stale crate/site docs, split kuic FORK.md, and retire stale .github/ audits](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - updates `doc/setup/repository.md` and crate READMEs

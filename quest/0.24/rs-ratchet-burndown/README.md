# [XS] Verify Rust ratchet allowlists are free of actionable debt

## Goal

Eliminate the actionable debt in `sh/rs/{version-branch,size-of,error-branch,tokio-sync}.allow` across surviving Rust library crates, skipping code scheduled for deletion or Rattle cutover and classifying permanent runtime/OS-thread/binding boundaries in `tokio-sync.allow` alongside `spawn.allow`, with behavioral tests proving every refactor preserves semantics.

Non-goals:
- Refactoring code scheduled for deletion, Rattle cutover, or retirement listed in the mandatory exclusions below.
- Removing or deprecating `pub fn moq_net::Version::is_lite(&self)` (kept public in `0.24` while library callers move to capability predicates).
- Burning all 113 `sh/rs/tokio-sync.allow` files to 0 or adding `Semaphore`/`OwnedSemaphorePermit`/`broadcast` to `rs/kio`.
- Removing permanent foreign C/kernel ABI assertions from `sh/rs/size-of.allow` or legitimate `edge:`/`wire:`/`api:`/`test:` mappings exempted in `sh/rs/scan.py` (see [scan-py-debt-only-allowlists.md](/quest/0.22.0/scan-py-debt-only-allowlists.md)).

## Plan

Decided 2026-12-30 (maintainer, [#15032](https://github.com/moq-dev/moq/issues/15032)):
- ✅ Plan an epic in `quest/0.24/rs-ratchet-burndown/` with 5 independently landable parallel `[S]`/`[M]` children (gated behind `0.23` so [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) deletes legacy `rs/moq-net` before work starts), skipping deleted/rewritten/retiring crates (rejected: a single `[XL]` quest; scheduling in `0.22.0` or `0.23` where it starves `0.23.0` and churns dead code).
- ✅ Keep `pub fn moq_net::Version::is_lite(&self)` public while adding capability predicates in `0.24` for the 3 library callers in `sh/rs/version-branch.allow` (rejected: removing `is_lite()` in `0.23`).
- ✅ Delete both hardcoded byte budgets in `rs/kio/src/waiter/test.rs:41-52` (`WaiterList <= 56` and `Channel<()> <= 200 + mutexes + site`) instead of keeping a permanent `sh/rs/size-of.allow` exemption for `kio`'s own types (rejected: keeping the `kio` waiter `size_of` assertions in `size-of.allow`).
- ✅ Classify permanent runtime, binding, OS-thread, retiring, and non-`kio`-primitive boundaries in `sh/rs/tokio-sync.allow` alongside `sh/rs/spawn.allow` and migrate genuine stateful library `debt:` in `moq-relay`, `moq-auth`, and `moq-watch` onto `kio` (rejected: burning all 113 `tokio-sync.allow` files to 0 including adding `Semaphore`/`broadcast` to `rs/kio`).

Decided 2026-12-30 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Gate this epic on [scan-py-debt-only-allowlists.md](/quest/0.22.0/scan-py-debt-only-allowlists.md) so `sh/rs/error-branch.allow` drops its 105 permanent non-debt files (847 hits) first and holds only `debt:` rows when `0.24` burndown starts (rejected: keeping all 1,222 hits in a central exact-count allowlist forever; reverting `#15030`).

### Baseline snapshot (`origin/main` `19fc2e9e`, [#15030](https://github.com/moq-dev/moq/pull/15030))

- `sh/rs/version-branch.allow`: **3 files / 3 hits** (`rs/moq-relay/src/cluster/beside.rs`, `rs/moq-relay/src/websocket.rs`, `rs/moq-tokio/src/websocket.rs`) -> target **0 data rows** (keep the header-only allowlist file so `sh/rs/scan.py` remains fail-closed).
- `sh/rs/size-of.allow`: **4 files / 16 hits** (`rs/kio/src/waiter/test.rs` 1 counted hit plus 1 uncounted neighboring `Channel<()>` expression; 3 permanent foreign C/kernel ABI files / 15 hits) -> target **3 foreign ABI files / 15 hits** with both `kio` waiter byte budgets deleted.
- `sh/rs/error-branch.allow`: **82 `debt:` files / 375 hits** plus the `debt:` hits split out of the 2 mixed `wire:` files (`rs/moq-net/src/error.rs` and `rs/moq-net/src/ietf/publisher/subscribe.rs`), once [scan-py-debt-only-allowlists.md](/quest/0.22.0/scan-py-debt-only-allowlists.md) removes pure non-debt rows (`edge:`, `wire:`, `api:`, `test:`) from the central allowlist -> target **0 actionable `debt:` rows** (header-only once excluded cutovers also land).
- `sh/rs/tokio-sync.allow`: **113 files / 404 hits** across 15 crates, all currently unclassified `predates this list:` (including 13 retiring `rs/libmoq` files / 42 hits) -> target **0 unclassified `predates this list:` rows**, with genuine stateful library `debt:` in `moq-relay`, `moq-auth`, and `moq-watch` migrated onto `kio`.

### Mandatory exclusions (do not churn dead, cutover, or retiring code)

No child quest touches these files (verify whether any were already deleted by landed cutovers when starting):
- `rs/moq-net/src/{model,lite,ietf}/**`: **18 `error-branch.allow` `debt:` files / 102 hits** (plus `rs/moq-net/src/ietf/publisher/subscribe.rs`, 9 `wire:` hits noting `GoingAway` debt) - deleted/replaced by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md). (`rs/moq-net/src/coding/{decode,reader}.rs`, 2 files / 4 hits, stays in scope in case `cutover-rs.md` retains or moves it to `rs/moq-wire`.)
- `rs/kixel-net/src/link/{driver,mod,stream,transport}.rs`: **4 `error-branch.allow` `debt:` files / 19 hits** - replaced by [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md) and its follow-up binding cutover.
- `rs/moq-auth/src/error.rs`: **1 `error-branch.allow` `debt:` file / 8 hits** - replaced by [rs-cutover.md](/quest/0.24/moq-auth-rattle/rs-cutover.md) (`rs/moq-auth/src/client.rs` and `rs/moq-auth/src/key.rs` stay hand-written and in scope).
- `rs/libmoq/src/*`: **6 `error-branch.allow` `debt:` files / 17 hits** + **13 `tokio-sync.allow` files / 42 hits** - retiring per [c-retire.md](/quest/parked/c-retire.md) and [remove-deprecated-apis.md](/quest/0.24/remove-deprecated-apis.md).

### Standing rules across all children

- **Semantics first, counts second:** Keep every ratchet fail-closed; never lower a count or relabel a `debt:` row as `edge:`/`wire:`/`api:` without eliminating the underlying control-flow branch and adding behavioral regression tests proving error propagation, retry, cancellation, wakeup, and shutdown semantics are preserved.
- **Mixed `debt:` + boundary rows:** Where an `error-branch.allow` row currently carries both `debt:` control-flow branching and genuine `edge:`/`wire:` conversion (for example `rs/moq-relay/src/auth.rs`, `rs/kuic/src/connection/streams/send.rs`, `rs/moq-hls/src/error.rs`), eliminate the control-flow branch(es), keep any remaining pure boundary conversion under `sh/rs/scan.py`'s mechanical/inline boundary exemption, and remove the file from `sh/rs/error-branch.allow` via `python3 sh/rs/scan.py --write`.
- **Re-verify against `main`:** Because `0.23` lands before `0.24`, re-check exact file paths and hit counts against `sh/rs/*.allow` when starting each child.

### Closing task (this `[XS]` epic `README.md`, once every child lands)

1. Run `python3 sh/rs/scan.py` and `python3 sh/rs/scan.test.py`.
2. Audit all four allowlists on `main`:
   - `sh/rs/version-branch.allow` has **0 data rows** (header-only file preserved so `sh/rs/scan.py` continues failing closed on any new version branch).
   - `sh/rs/size-of.allow` lists only permanent foreign C/kernel ABI layouts, and `rs/kio/src/waiter/test.rs` contains neither hardcoded byte budget.
   - `sh/rs/error-branch.allow` has **0 actionable `debt:` rows** outside the excluded cutovers/retiring crates above (pruning any stale rows if an excluded cutover already removed the file, and verifying no `#[deprecated]` error-classifier shims remain once `0.24` runs in `phase = "breaking"`).
   - `sh/rs/tokio-sync.allow` has **0 unclassified `predates this list:` rows**, `sh/rs/scan.py`'s `tokio-sync` header matches its documented boundary prefixes, and any verified remaining non-core stateful-library `debt:` rows are tracked by follow-up GitHub issues.
3. Run `just check` and `just ci`, then delete this epic `README.md` to close [#15032](https://github.com/moq-dev/moq/issues/15032).

Public API: additive capability predicate(s) on `moq_net::Version` (`pub fn Version::is_lite()` remains public) and additive public typed outcomes on `moq-json`, `moq-mux`, `moq-rtsp`, `moq-tokio`, and surviving `moq-net` handles where cross-crate callers currently inspect error variants; removing superseded public error-classifier methods (`moq_rtsp::Error::is_final`, `moq_tokio::Error::{retry,is_auth,status,connect_error}`, `moq_tokio::ConnectError::is_auth`) when `version.json` is in `breaking` phase (marking those PRs `!`), or deprecating them for `remove-deprecated-apis.md` if run in `additive`. Wire: none.

## Required

- [Exempt pure error-mapping boundaries in sh/rs/scan.py so error-branch.allow tracks debt only](/quest/0.22.0/scan-py-debt-only-allowlists.md) - removes the 105 permanent non-debt files (847 hits) from `sh/rs/error-branch.allow` so this epic burns down only genuine `debt:` rows

## Closes

- [#15032](https://github.com/moq-dev/moq/issues/15032)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - deletes 18 legacy `rs/moq-net/src/{model,lite,ietf}/**` `error-branch.allow` `debt:` rows before `0.24`
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - replaces `rs/kixel-net/src/link/{driver,mod,stream,transport}.rs`
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - replaces `rs/moq-auth/src/error.rs` while keeping `client.rs` and `key.rs` hand-written
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - retires `rs/libmoq/src/*` (`error-branch.allow` and `tokio-sync.allow`)
- [Remove deprecated public APIs](/quest/0.24/remove-deprecated-apis.md) - documents `rs/libmoq` freeze/retirement exclusion
- [Turn recurring Rust AGENTS.md prose rules into sh/rs/scan.py ratchets](https://github.com/moq-dev/moq/pull/15030) - added the four counted Rust allowlists

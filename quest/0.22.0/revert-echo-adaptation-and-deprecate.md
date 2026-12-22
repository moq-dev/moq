# [S] Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs

## Goal

Revert unreleased PR [#12741](https://github.com/moq-dev/moq/pull/12741) (`fab672655e`, `EchoBandwidth`, CLI `capture --echo-path` adaptation, and `rs echo-shaped`) from `0.22` `main` (eliminating the `capture --echo-path` listener feedback origin loop in [#13113](https://github.com/moq-dev/moq/issues/13113)), and mark all already-shipped `0.22` `.echo` public APIs deprecated (`#[deprecated]` in Rust, `@deprecated` JSDoc in JS, plus CLI help and doc notes) pointing to `0.23.0`'s `LISTEN`/`PUBLISH` feedback, while keeping `version.json` `phase = "additive"` (`just api-diff --deny`) green.

Non-goals: removing shipped `0.22` `.echo` APIs, changing the `0.22` catalog wire format, or reverting `moq-watch`'s `test-support` feature / `Player::test` helper (used by `rs/moq-cli/src/play/file/test.rs`).

## Plan

Decided 2026-12-22 (maintainer, `/quest-plan`): ✅ revert unreleased PR [#12741](https://github.com/moq-dev/moq/pull/12741) (`fab672655e`) from `0.22` `main` and mark already-shipped `0.22` `.echo` APIs `#[deprecated]` / `@deprecated` pointing to `0.23.0`'s `LISTEN`/`PUBLISH` feedback while keeping `0.22` `phase = "additive"` compliant (rejected: leaving PR `#12741` on `0.22` `main`; skipping `0.22` deprecation; dropping the redesign).

### 1. Revert unreleased PR #12741 (`fab672655e`)

PR [#12741](https://github.com/moq-dev/moq/pull/12741) never shipped on `origin/release`, so removing its unreleased additions keeps `just api-diff --deny` green against published `0.22` baselines:

- **Rust `rs/moq-net` and `rs/moq-tokio`**:
  - Remove `Allocator::capped` (along with its `cap` divider/share/reading/lowest state and `Slice::max`) from `rs/moq-net/src/model/bandwidth.rs` and its unit tests in `rs/moq-net/src/model/bandwidth/tests.rs` (confirmed echo-only on `origin/main`).
  - Remove `Connecting::recv_bandwidth_weak` and `Connection::recv_bandwidth_weak` from `rs/moq-tokio/src/connection.rs` (confirmed echo-only on `origin/main`).
- **Rust `rs/moq-mux` and `rs/moq-cli`**:
  - Delete `rs/moq-mux/src/echo.rs` and `rs/moq-mux/src/echo_test.rs`, remove `pub mod echo;` from `rs/moq-mux/src/lib.rs`, and revert `Writer::wanted` visibility and `Writer::demand` in `rs/moq-mux/src/report.rs`.
  - Revert `rs/moq-cli/src/main.rs` (`Directions` back to `publish: bool, consume: bool`, drop `feedback_prefix`, drop `EchoBandwidth` wiring in `capture`, drop `recv_bandwidth` on `EchoTarget`), `rs/moq-cli/src/report.rs` (`EchoTarget.recv_bandwidth`, `demand_changed`, `Direction::Receive` back to unit variant), `rs/moq-cli/src/report/echo_test.rs` (`receive_estimate_follows_demand_between_report_ticks`), `rs/moq-cli/src/args.rs` (`--echo-path` adaptation sentence), and `rs/moq-cli/src/integration/adapt.rs` (remove the three echo/capped tests added by `fab672655e`, keeping the listener adaptation test updated by `#13002`).
  - Delete `rs/moq-cli/src/integration/echo_shaped.rs`, remove `mod echo_shaped;` from `rs/moq-cli/src/integration/mod.rs`, and remove the `echo-shaped` recipe/job from `rs/justfile` and `.github/workflows/suite-tests.yml`.
  - **Preserve** `rs/moq-watch`'s `test-support` feature, `Player::test`, `rs/moq-watch/src/player/fakes.rs`, `rs/moq-cli/Cargo.toml`'s `moq-watch` dev-dependency, and `rs/Cargo.nix`, because `rs/moq-cli/src/play/file/test.rs` (added in `#13002`) calls `moq_watch::Player::test`.
  - Do not restore the deleted `quest/0.22.x/publish-echo-bitrate-adaptation.md` (superseded by [feedback-bitrate-adaptation.md](/quest/0.23/feedback-bitrate-adaptation.md)).
- **JS `js/net`, `js/publish`, and `js/room`**:
  - Remove `Bandwidth.Allocator.capped` (and its `cap` / `uncapped` handling) from `js/net/src/bandwidth.ts`, `js/net/src/bandwidth.test.ts`, and `js/net/api/index.api.md` (confirmed echo-only on `origin/main`).
  - Delete `js/publish/src/echo-bandwidth.ts` and `js/publish/src/echo-bandwidth.test.ts`, remove `export { EchoBandwidth }` from `js/publish/src/index.ts`, revert `BroadcastInput.bandwidth?` / `BroadcastOutput.bandwidth?` / `EchoBandwidth` wiring in `js/publish/src/broadcast.ts` and `js/publish/src/broadcast.test.ts`, revert encoder fallback in `js/publish/src/audio/encoder.ts`, `js/publish/src/video/encoder.ts`, `js/publish/src/video/encoder.test.ts`, `js/publish/src/element.ts`, `js/publish/api/index.api.md`, and `js/publish/README.md`, and restore encoder `bandwidth` wiring in `js/room/src/local.ts` and `js/room/src/local.test.ts`.

### 2. Deprecate shipped `0.22` `.echo` APIs

Keep every shipped `0.22` symbol intact (do not drop exports or add `@internal` in JS) so `just api-diff --deny` stays green:

- **Rust `rs/hang`**: add `#[deprecated(note = "Replaced by `hang::feedback` over `LISTEN`/`PUBLISH` in 0.23.0.")]` on the `.echo`-broadcast-specific APIs (`hang::echo::SUFFIX` and `hang::echo::is_echo` in `rs/hang/src/echo.rs`, `hang::catalog::Echo` in `rs/hang/src/catalog/echo.rs`, and `hang::catalog::Catalog::echo` in `rs/hang/src/catalog/root.rs`). On `pub mod echo` (`rs/hang/src/lib.rs`) and its snapshot types (`Snapshot`, `Rendition`, `Arrival`, `TRACK`), add a rustdoc deprecation notice (without `#[deprecated]`) noting their `0.23.0` rename to `hang::feedback`, so callers of kept APIs whose signatures reference those types (`hang::health::viewer`, `moq_mux::Source::stats`, `moq_mux::report::Received`, `moq_audio::decode::Stats::arrival`, and downstream crates building with `-D warnings`) do not get unactionable deprecation warnings before `hang::feedback` exists in `0.23.0`. Add scoped `#[allow(deprecated)]` on internal call sites of the deprecated `.echo` items (`rs/hang`, `rs/moq-mux`, `rs/moq-cli`).
- **Rust `rs/moq-mux`**: add `#[deprecated(note = "Replaced by `feedback` over `LISTEN`/`PUBLISH` in 0.23.0.")]` on `moq_mux::Ingest::echo` (`rs/moq-mux/src/ingest.rs`), keeping `Source::stats` and `report::Received` un-deprecated with scoped `#[allow(deprecated)]` on internal call sites (`catalog/producer.rs`, `report.rs`, tests).
- **JS `@moq/hang` (`js/hang`)**: add `@deprecated` JSDoc pointing to `Hang.Feedback` over `LISTEN`/`PUBLISH` in `0.23.0` on the `Echo` namespace re-export (`js/hang/src/index.ts`) and its module/exports (`js/hang/src/echo.ts`), `Catalog.Echo` and `Catalog.EchoSchema` (`js/hang/src/catalog/echo.ts`), and `Catalog.Root.echo` (`js/hang/src/catalog/root.ts`).
- **JS `@moq/watch` (`js/watch`)**: add `@deprecated` JSDoc on `MoqWatch.echo` getter and setter (`js/watch/src/element.ts`) pointing to `feedback` in `0.23.0`. Keep `Player.feedback()` un-deprecated.
- **JS `@moq/publish` (`js/publish`)**: add `@deprecated` JSDoc on `BroadcastInput.echoPath` (`js/publish/src/broadcast.ts`) and `MoqPublish.echoPath` getter and setter (`js/publish/src/element.ts`) pointing to `feedbackPath` / `feedback-path` in `0.23.0`.
- **JS `@moq/room` (`js/room`)**: add `@deprecated` JSDoc on `LocalInput.echoPath` (`js/room/src/local.ts`) pointing to `feedbackPath` in `0.23.0`.
- **CLI and docs**: add deprecation notes to CLI help for `import --echo-path`, `export --echo`, `play --echo`, and `export echo` (`rs/moq-cli/src/args.rs`, `rs/moq-cli/src/play/args.rs`). Revert the adaptation claims from `doc/bin/cli.md`, `doc/lib/js/publish.md`, and `doc/lib/js/room.md`, and add concise deprecation notes across `doc/bin/cli.md`, `doc/concept/stats.md`, `doc/concept/hang.md`, `doc/lib/js/watch.md`, `doc/lib/js/publish.md`, `doc/lib/js/room.md`, `doc/guide/media.md`, and `doc/guide/auth.md` noting that `.echo` broadcasts are deprecated in `0.22` and replaced by `feedback` over `LISTEN`/`PUBLISH` in `0.23.0`.

### 3. Verification

- Run `just api-diff --deny` (Rust and JS) to confirm zero breaking diffs against `origin/release`.
- Run `just check` and targeted Rust/JS test suites covering `moq-net`, `moq-tokio`, `hang`, `moq-mux`, `moq-cli`, `@moq/net`, `@moq/hang`, `@moq/watch`, `@moq/publish`, and `@moq/room`.
- Confirm `moq --connect ... --listen ... import --echo-path viewers capture ...` no longer consumes feedback into the shared origin (`Directions::of` sets `consume: false` for import-only pipelines), closing [#13113](https://github.com/moq-dev/moq/issues/13113).

Public API: removes unreleased PR `#12741` additions (`Allocator::capped`, `Bandwidth.Allocator.capped`, `Connecting::recv_bandwidth_weak`, `Connection::recv_bandwidth_weak`, `moq_mux::echo::EchoBandwidth`, `@moq/publish` `EchoBandwidth` and `BroadcastInput`/`BroadcastOutput.bandwidth`) and marks shipped `0.22` `.echo` APIs deprecated; additive against published `0.22` releases. Wire: none.

## Closes

- [#13113](https://github.com/moq-dev/moq/issues/13113)

## Related

- [Replace .echo broadcasts with feedback over LISTEN/PUBLISH](/quest/0.23/feedback-publish.md) - `0.23.0` replacement for deprecated `0.22` `.echo` APIs
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - re-introduces sole-viewer encoder bitrate adaptation on top of `LISTEN`/`PUBLISH` in `0.23.0`

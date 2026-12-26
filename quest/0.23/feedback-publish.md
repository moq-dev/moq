# [L] Replace .echo broadcasts with feedback over LISTEN/PUBLISH

## Goal

Replace `.echo` broadcasts and `ANNOUNCE` gossip with `LISTEN(prefix)` + `PUBLISH(<prefix>/<viewer>, "feedback.json")` built on [moq-publish.md](/quest/0.23/moq-publish.md) across Rust (`hang`, `moq-mux`, `moq-audio`, `moq-cli`, `moq-watch`), JS (`@moq/hang`, `@moq/watch`, `@moq/publish`, `@moq/room`), `drafts/draft-lcurley-moq-hang.md`, `doc/`, `test/`, and `demo/web/`. Rename `echo` to `feedback` everywhere (`hang::feedback`, `Hang.Feedback`, `catalog.feedback = { path }`, CLI `--feedback` / `--feedback-path` / `moq export feedback`, `<moq-watch feedback="...">`, `<moq-publish feedback-path="...">`, `@moq/room` `LocalInput.feedbackPath`), drop the `.echo` broadcast suffix (`SUFFIX`) and `is_echo` / `isEcho`, and remove the deprecated `0.22` `.echo` APIs.

Non-goals: sole-viewer publisher encoder bitrate adaptation (owned by [feedback-bitrate-adaptation.md](/quest/0.23/feedback-bitrate-adaptation.md)), `moq-ffi` / native bindings (which do not expose echo/feedback APIs today), or cross-repo changes in downstream repositories.

## Plan

Decided 2026-12-22 (maintainer, `/quest-plan`):
- ✅ Replace `.echo` broadcasts + `ANNOUNCE` gossip with `LISTEN(prefix)` + `PUBLISH(<prefix>/<viewer>, "feedback.json")` built on [moq-publish.md](/quest/0.23/moq-publish.md), renaming `echo` to `feedback` everywhere and dropping the `.echo` suffix (`SUFFIX`) and `is_echo` / `isEcho` (rejected: keeping the `echo` name; dropping catalog solicitation).
- ✅ Keep sole-viewer publisher bitrate adaptation in a separate follow-up quest ([feedback-bitrate-adaptation.md](/quest/0.23/feedback-bitrate-adaptation.md)) so `LISTEN`/`PUBLISH` feedback transport and APIs land cleanly first without coupling encoder adaptation (rejected: bundling bitrate adaptation into this quest; dropping sole-viewer bitrate adaptation entirely).

Updated 2026-12-24 (maintainer, `/quest-plan` for [moq-publish.md](/quest/0.23/moq-publish.md)): align with prefix-only `LISTEN(prefix)` (collectors accept `"feedback.json"` and refuse other tracks), dedicated `push`/`listen` grants (instead of `publish`/`subscribe`), and watching covering `LISTEN` claims (`CLAIM_START`/`CLAIM_END`) so viewers open unconditional `PUBLISH` only while listeners exist (removing paused/re-offered push registrations).

Updated 2026-12-25 (maintainer, `/quest-plan` for [moq-publish.md](/quest/0.23/moq-publish.md)): align with N:1 anycast `LISTEN`/`PUBLISH`: one listener (or one anycast collector pool) owns each feedback `<prefix>` rather than passively fanning out to multiple independent listeners on the same prefix (so an adapting publisher in [feedback-bitrate-adaptation.md](/quest/0.23/feedback-bitrate-adaptation.md) owns `<prefix>` exclusively and must not share it with `moq export feedback`); deployments where a second consumer also wants feedback either read the publisher's aggregated `stats.json` or re-publish via 1:N `ANNOUNCE`/`SUBSCRIBE` / use a distinct prefix.

### 1. Wire specification and `hang` schemas (`drafts/draft-lcurley-moq-hang.md`, `rs/hang`, `js/hang`)

- **`drafts/draft-lcurley-moq-hang.md`**: rename the optional root catalog section from `echo: { "path": string }` to `feedback: { "path": string }` (preserving root-containment path resolution rules and MSF omission). Specify that viewers answer solicitation by watching covering `LISTEN` claims and pushing `PUBLISH(<prefix>/<viewer>, "feedback.json")` with no `.echo` suffix, no `ANNOUNCE`, and no catalog, while collectors receive viewer feedback via `LISTEN(<prefix>)` (accepting `"feedback.json"`). Update compression, security, and changelog prose from `echo`/`.echo` to `feedback`.
- **Rust `rs/hang`**:
  - Rename `pub mod echo` (`rs/hang/src/echo.rs`) to `pub mod feedback` (`rs/hang/src/feedback.rs`), keeping `Snapshot`, `Rendition`, `Arrival`, and `TRACK = "feedback.json"`, and dropping `SUFFIX` and `is_echo`.
  - Rename `hang::catalog::Echo` (`rs/hang/src/catalog/echo.rs`) to `hang::catalog::Feedback` (`rs/hang/src/catalog/feedback.rs`) and `Catalog::echo` (`rs/hang/src/catalog/root.rs`) to `Catalog::feedback`.
  - Update `hang::health::viewer` (`rs/hang/src/health.rs`), `rs/hang/src/catalog/fields.rs`, `rs/hang/src/snapshot.rs`, `rs/hang/src/fuzz.rs`, and fixtures (`rs/hang/fixtures/{catalog-stats-echo,echo-snapshot,echo-zero}.json` and `rs/moq-mux/fixtures/catalog-stats-echo.json`) to `feedback`.
- **JS `@moq/hang` (`js/hang`)**:
  - Rename the `Echo` namespace (`js/hang/src/echo.ts`, `js/hang/src/index.ts`) to `Feedback` (`js/hang/src/feedback.ts`), dropping `SUFFIX` and `isEcho` while keeping `TRACK = "feedback.json"`, `ArrivalSchema`/`Arrival`, `RenditionSchema`/`Rendition`/`RenditionInput`, `SnapshotSchema`/`Snapshot`/`SnapshotInput`, and `toJSON`.
  - Rename `Catalog.Echo` and `Catalog.EchoSchema` (`js/hang/src/catalog/echo.ts`) to `Catalog.Feedback` and `Catalog.FeedbackSchema` (`js/hang/src/catalog/feedback.ts`), and `Catalog.Root.echo` (`js/hang/src/catalog/root.ts`) to `Catalog.Root.feedback`.
  - Update `Health.viewer` (`js/hang/src/health.ts`), tests, and API snapshots (`js/hang/api/index.api.md`, `js/hang/api/catalog.api.md`).

### 2. Rust mux, audio, watch, and CLI (`rs/moq-mux`, `rs/moq-audio`, `rs/moq-watch`, `rs/moq-cli`)

- **`rs/moq-mux`**: rename `Ingest::echo` (`rs/moq-mux/src/ingest.rs`) and `catalog::Config::echo` (`rs/moq-mux/src/catalog/producer.rs`) to `feedback: Option<hang::catalog::Feedback>`; update `rs/moq-mux/src/catalog/hang/{consumer,ext}.rs`, `rs/moq-mux/src/stats.rs`, `rs/moq-mux/src/source.rs`, `rs/moq-mux/src/report.rs`, and `rs/moq-mux/src/container/ts/stats.rs` from `hang::echo` to `hang::feedback`.
- **`rs/moq-audio`**: update `moq_audio::decode::Stats::arrival` (`rs/moq-audio/src/decode/consumer.rs`) from `Option<hang::echo::Arrival>` to `Option<hang::feedback::Arrival>`.
- **`rs/moq-watch`**: update doc/type references (`rs/moq-watch/src/player.rs`, `rs/moq-watch/src/media.rs`, `rs/moq-watch/src/video/frames.rs`) to `hang::feedback` so `moq play --feedback` collects decoder and playout metrics via `moq_mux::Source::stats`.
- **`rs/moq-cli`**:
  - Rename CLI flags and subcommands: `import --echo-path` to `import --feedback-path`, `export --echo` to `export --feedback`, `play --echo` to `play --feedback`, and `export echo` to `export feedback` (`rs/moq-cli/src/args.rs`, `rs/moq-cli/src/play/args.rs`, `rs/moq-cli/src/publish.rs` `with_echo` to `with_feedback`, `rs/moq-cli/src/main.rs`, `rs/moq-cli/src/play/mod.rs`, `rs/moq-cli/src/report.rs`). Per `rs/AGENTS.md`, keep `--echo`, `--echo-path`, and `export echo` as hidden deprecated spellings reported through `moq_tokio::cli::Deprecated` failing startup with migration guidance naming the replacement.
  - Replace `.echo` broadcast `ANNOUNCE` publishing in `rs/moq-cli/src/report.rs` (`Echo` to `Feedback`, `EchoTarget` to `FeedbackTarget`, `EchoName` to `FeedbackName`) with push `PUBLISH(<prefix>/<viewer>, "feedback.json")` when the catalog solicits `feedback: { path }`, reconciling on catalog updates, watching covering `LISTEN` claims (`CLAIM_START`/`CLAIM_END`), and opening unconditional `PUBLISH` only while listeners cover `<prefix>/<viewer>` (closing on `CLAIM_END` and warning while continuing playback/export when the session's `push` grant does not cover `<prefix>/<viewer>`). Because viewers watch covering `LISTEN` claims, a collector started after viewers begin playing still receives their feedback without waiting for a catalog update and without paused/re-offered push registrations.
  - Replace `ANNOUNCE` discovery in `export feedback` (`print_echo` to `print_feedback` in `rs/moq-cli/src/report.rs`) with `LISTEN(<prefix>)` (accepting `"feedback.json"` and refusing other tracks), writing one JSON line (`{ "broadcast": "<prefix>/<viewer>", "feedback": ... }`) per received snapshot as viewers start and end with no `.echo` suffix filtering.
  - Drop the `.echo` suffix from `FeedbackName` while still enforcing one valid non-hidden path segment (non-empty, no `/`, not `.`/`..`/`*`/`**`, no leading `.`).

### 3. JS watch, publish, and room (`js/watch`, `js/publish`, `js/room`)

- **`@moq/watch` (`js/watch`)**:
  - Rename `js/watch/src/echo.ts` (`Echo`, `EchoInput`, `EchoProps`) to `feedback-reporter` / `FeedbackReporter` (distinct from `js/watch/src/feedback.ts` `collect`), switch `<moq-watch echo="...">` / `MoqWatch.echo` (`js/watch/src/element.ts`) to `<moq-watch feedback="...">` / `MoqWatch.feedback`, and update `Player.feedback()` (`js/watch/src/player.ts`) to return `Record<string, Feedback.RenditionInput>`.
  - Switch viewer publishing from `origin.route("<prefix>/<name>.echo")` + `ANNOUNCE` to `@moq/net` push `PUBLISH(<prefix>/<name>, "feedback.json")` whenever the watched catalog carries `feedback: { path }` and a covering `LISTEN` claim is active, reconciling on catalog updates and opening/closing `PUBLISH` as `LISTEN` claims appear/disappear.
  - Regenerate `js/watch/api/{index,element}.api.md`.
- **`@moq/publish` (`js/publish`)**:
  - Rename `BroadcastInput.echoPath` (`js/publish/src/broadcast.ts`) to `BroadcastInput.feedbackPath` and `<moq-publish echo-path="...">` / `MoqPublish.echoPath` (`js/publish/src/element.ts`) to `<moq-publish feedback-path="...">` / `MoqPublish.feedbackPath`, writing `catalog.feedback = { path }` (preserving root-containment validation).
  - Regenerate `js/publish/api/{index,element}.api.md`.
- **`@moq/room` (`js/room`)**:
  - Rename `LocalInput.echoPath` (`js/room/src/local.ts`) to required `LocalInput.feedbackPath: Getter<Moq.Path.Relative | undefined>` (aligning with [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md), keeping `LocalProps` optional via `Inputs<LocalInput>`).
  - Regenerate `js/room/api/index.api.md`.

### 4. Demos, test harnesses, docs, migration notes, downstream follow-ups, and verification

- Update in-repo harnesses and demos using the `.echo` contract:
  - `test/interop`: migrate `test/interop/clients/rust/echo.rs` (to `hang::feedback::Snapshot` / `feedback` CLI), `test/interop/clients/js/media.ts`, `test/interop/clients/js/src/{setup,fixture}.ts`, `test/interop/interop.sh`, and `test/interop/README.md` from `echo-path` / `echo` / `export echo` / `.echo` to `feedback-path` / `feedback` / `export feedback` (no `.echo` suffix).
  - `test/native-play/play.py` and `test/justfile`: migrate `--echo-path`, `--echo`, `export echo`, and `viewers/listener.echo` to `--feedback-path`, `--feedback`, `export feedback`, and `viewers/listener`.
  - `demo/web`: migrate `demo/web/src/index.ts` (`watch.echo` -> `watch.feedback`) and `demo/web/src/publish.html` (`echo-path="viewers"` -> `feedback-path="viewers"`).
- Update `doc/concept/stats.md`, `doc/concept/hang.md`, `doc/bin/cli.md`, `doc/bin/cli/{auth,reports}.md`, `doc/lib/js/watch.md`, `doc/lib/js/publish.md`, `doc/lib/js/room.md`, `doc/guide/media.md`, `doc/guide/auth.md`, `js/watch/README.md`, and `js/publish/README.md` for `feedback` over `LISTEN`/`PUBLISH`, renamed flags/attributes/APIs, and grant scopes (`push` on `<prefix>/<viewer>`, `listen` on `<prefix>`).
- Mark the PR title with `!` and document every breaking API, catalog, and CLI migration under the PR's `## Impact` section for `MIGRATE.md` assembly at the `0.23` cut per [RELEASE.md](/RELEASE.md) (`sh/migrate.sh` forbids editing published `MIGRATE.md` files directly before the cut).
- Add unit, multi-hop relay, and Rust<->JS interop tests covering:
  - Catalog `feedback: { path }` solicitation, root-containment rejection, and live path changes/removal.
  - Viewer `PUBLISH(<prefix>/<viewer>, "feedback.json")` delivery across a relay to a `LISTEN(<prefix>)` collector or anycast pool (`moq export feedback` and JS listeners) with zero `ANNOUNCE` churn for viewer feedback.
  - Collector joins after viewers are already playing: viewers observe the `LISTEN(<prefix>)` claim and open `PUBLISH` to deliver snapshots without requiring a new catalog update.
  - Cross-implementation interop: JS `<moq-watch feedback="alice">` -> relay -> Rust `moq export feedback`, and Rust `moq play --feedback alice` / `moq export --feedback alice` -> relay -> JS `LISTEN` collector.
  - View-only token (no `push` grant on the feedback prefix) warns/withholds feedback without closing playback.
- Run `just check`, `just drafts check`, and `just test interop --all`.
- **Downstream follow-ups** (file issues in downstream repos once `0.23` APIs land; no cross-repo PRs here):
  - `moq-dev/studio`: migrate `rs/moq-studio/src/{engine,health}.rs` from `hang::echo` / `.echo` to `hang::feedback` / `LISTEN`.
  - `moq-dev/moq.pro`: update `quest/m3/qos/` from `.echo` to `LISTEN`/`PUBLISH` `feedback.json`.
  - `moq-dev/hang.live`: update `quest/m2/network-xray.md` from `.echo` to `feedback`.

Public API (breaking): removes deprecated `0.22` `.echo` APIs and renames `echo` to `feedback` across `hang` (`hang::feedback`, `catalog::Feedback`, `Catalog::feedback`; drops `SUFFIX` and `is_echo`), `moq-mux` (`Ingest::feedback`), `moq-audio` (`decode::Stats::arrival` type `Option<hang::feedback::Arrival>`), `moq-cli` (`--feedback`, `--feedback-path`, `export feedback`), `@moq/hang` (`Feedback`, `Catalog.Feedback`, `Catalog.FeedbackSchema`, `Catalog.Root.feedback`; drops `SUFFIX` and `isEcho`), `@moq/watch` (`<moq-watch feedback>`, `Player.feedback()` return type), `@moq/publish` (`BroadcastInput.feedbackPath`, `<moq-publish feedback-path>`), and `@moq/room` (`LocalInput.feedbackPath`). Wire (breaking): `hang` catalog section `echo` -> `feedback`, and viewer feedback moves from `ANNOUNCE`'d `<prefix>/<viewer>.echo` broadcasts to `PUBLISH(<prefix>/<viewer>, "feedback.json")` received via `LISTEN(<prefix>)`.

## Required

- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip, JS, and IETF moq-transport](/quest/0.23/moq-publish.md) - provides N:1 anycast `LISTEN(prefix)` and `PUBLISH(broadcast, track)` routing, `push`/`listen` grants, and Rust/JS APIs

## Related

- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - re-introduces sole-viewer encoder bitrate adaptation on top of this quest
- [Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room](/quest/0.23/js-telemetry-fields-required.md) - aligns `LocalInput` required telemetry fields with `LocalInput.feedbackPath`
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - `0.23` deprecated-API sweep (this quest removes the `0.22` `.echo` deprecations together with their replacement)

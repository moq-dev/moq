# [XL] Migrate moq-ffi off UniFFI to snek ffi v2

## Goal

Migrate `rs/moq-ffi` and all retained native language bindings (active wrappers Python, C++, and C; compile-compat and bug-fix wrappers Go, Swift, and Kotlin per `rs/moq-ffi/AGENTS.md`) off UniFFI onto `kixel-ai/snek` `snek ffi` v2 (Rattle FFI facade linked with `moq-tokio`, `moq-video`, and `moq-audio` foreign `staticlib` drivers), staged as a non-breaking C + Python vertical-slice pilot first and a breaking full cutover second that deletes `rs/uniffi-bindgen`, `[tool.maturin]` from root `pyproject.toml`, and the `kixelated/uniffi-*` generator fork pins once `snek ffi` v2 meets all carried-over runtime, ABI, and release requirements.

Non-goals: expanding Go, Swift, or Kotlin beyond their compile-compat and bug-fix tier; deleting UniFFI before Stage 1 passes its parity and lifecycle gates; building throwaway UniFFI shims or unexercised `snek-ffi` features ahead of consumer pull.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md`, keep UniFFI supported for immediately useful FFI work, and gate the generator cutover plus exporter-dependent C/coverage/zero-copy/packaging quests in `parked/` behind `kixel-ai/snek` (formerly `kixel-ai/rattle2`) `snek ffi` v2 (`quest/m18/README.md`) (rejected: blocking every dependent FFI quest on `snek ffi` v2; keeping `rust2`'s `ffi-exporter`).

Updated 2026-12-31 (maintainer, `/quest-import` of [moq-dev/moq#15067](https://github.com/moq-dev/moq/issues/15067)): ✅ fold `#15067` into `quest/parked/snek-ffi-v2.md` (preserving all five dependent `## Required` links in `quest/parked/`), refresh stale `kixel-ai/rattle2` references to `kixel-ai/snek`, narrow `## Waiting` to `kixel-ai/snek`'s `quest/m18/ffi-foreign-drivers.md` plus a published `snek` release pin carrying `#693`, `#754`, `#756`, `#762`, and `#808`, and stage execution as a `[M]` C + Python vertical-slice pilot first followed by a `[L]` full `0.24`+ breaking cutover and UniFFI deletion (rejected: promoting out of `parked/` into `0.24` right now; closing `#15067` as duplicate without updating this stale quest).

Upstream status on `kixel-ai/snek` `main`: `snek ffi` v2 already merges foreign `extern "C"` Rust `staticlib` drivers ([kixel-ai/snek#693](https://github.com/kixel-ai/snek/pull/693)) plus async bindings with cancellation across all seven native languages ([kixel-ai/snek#754](https://github.com/kixel-ai/snek/pull/754), [#756](https://github.com/kixel-ai/snek/pull/756), [#762](https://github.com/kixel-ai/snek/pull/762), [#808](https://github.com/kixel-ai/snek/pull/808)). Further `m18` feature expansion in `kixel-ai/snek` is frozen behind real consumer pull from `rs/moq-ffi`.

### Two-stage rollout

Once `quest/m18/README.md` retires in `kixel-ai/snek` and a published `snek` release carries those fixes, Stage 1 can promote to `0.23.x` (non-breaking) and Stage 2 to `0.24` (breaking), or both can execute sequentially:

1. **Stage 1 (`[M]` pilot, non-breaking alongside UniFFI)**: first bump `moq`'s synchronized `snek` pin (`snek.toml`, `flake.nix`, and `.github/actions/snek/`, following [bump-snek-v0-3-0.md](/quest/0.23/bump-snek-v0-3-0.md), in a standalone pin-bump PR if `moq` does not yet pin a release carrying those commits), then build one vertical slice of `rs/moq-ffi` (for example, connect/session/track + async cancellation + a foreign `moq-tokio` `staticlib` driver) for active wrappers **C + Python** while retaining UniFFI as the shipping compatibility path. Verify `asyncio` running-loop preference, post-`fork` refusal and exit handling per `py/moq-ffi/tests/test_fork.py`, repeated cancellation, drop-before-completion, close races, and foreign-driver failure handling; diff generated artifacts and runtime behavior against UniFFI; and file any `snek-ffi` gaps upstream in `kixel-ai/snek` before expanding to other wrappers or deleting UniFFI.
2. **Stage 2 (`[L]` full cutover, breaking, earliest `0.24` breaking phase)**: after Stage 1 passes its gates and any upstream gaps land, expand across C++ (active) and Go/Swift/Kotlin (compile-compat and bug-fix tier per `rs/moq-ffi/AGENTS.md` without expanding their surface), satisfy all carried-over requirements below, pass every wrapper check plus `just test interop --all`, and delete UniFFI (`rs/uniffi-bindgen`, `[tool.maturin]` from root `pyproject.toml`, and `kixelated/uniffi-*` pins).
3. **Stage 3 (full Rust exit, tracked separately in [ffi-pure-rattle-and-gst-plugin.md](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md))**: decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust roadmap) - linking Rust `moq-tokio`/`moq-audio`/`moq-video` `staticlib` drivers in Stages 1–2 is transitional only; once `kixel-ai/snek#962` (pure-Rattle async event-loop drivers inside `snek ffi` libraries) and [rattle-media](/quest/0.24/rattle-media/README.md) land, retire those Rust `staticlib` drivers so `moq-ffi` runs on pure native Rattle + `kixel-ai/rind` (`rind-c`) + thin OS/GPU/audio C shims.

### Carried-over requirements

Carried-over requirements from the retired `rust2` exporter plan (full history at [`quest/0.23/ffi-exporter.md@5f37ac6f4f`](https://github.com/moq-dev/moq/blob/5f37ac6f4f21de23f97c3ef06864ec4126080a8e/quest/0.23/ffi-exporter.md)):

- **Curated facade and API baseline**: export only the curated `moq-ffi` surface (not every internal `pub` item wholesale), diff every language's public API against the last UniFFI release, and attach/preserve the shared API baseline (`api.json`) for subsequent release checks.
- **Handle lifetime rules**: preserve `moq-ffi`'s broadcast ownership (`Owner` in `rs/moq-ffi/src/producer.rs`: a broadcast stays announced while any publishing handle is alive) and Go's post-`Close` `ErrClosed` behavior (no panic on concurrent close).
- **Kotlin and Android**: retain JVM and Android API 26+ handle-reachability protection ([GHSA-mrxp-mvfr-53r7](https://github.com/mozilla/uniffi-rs/security/advisories/GHSA-mrxp-mvfr-53r7)), keep the Android API 26 NDK/AAR floor for `rs/moq-video` MediaCodec, and keep publishing stripped AARs with signed provenance/symbols to self-hosted `maven.moq.dev` on Cloudflare R2 (`android-symbols.zip` live on GitHub Release before Maven upload).
- **Python**: keep the Python 3.11+ stable-ABI floor (wheels only, no sdist; delete `[tool.maturin]` from root `pyproject.toml`), preserve running-loop preference ([moq-dev/moq#7461](https://github.com/moq-dev/moq/pull/7461)), and preserve safe post-`fork` refusal and exit handling ([moq-dev/moq#12940](https://github.com/moq-dev/moq/issues/12940), `py/moq-ffi/tests/test_fork.py`).
- **Go**: destroy cancelled async results and errors ([moq-dev/moq#7397](https://github.com/moq-dev/moq/pull/7397)) and handle negative `time.Duration` without panicking.
- **Generated C**: emit GLib-style CamelCase types (`MoqError`, `MoqSession`), revert `MoqAudioEncoderFinished` to `MoqAudioEncoderFinish`, pass `bool cancelled` on every async callback with guaranteed single invocation on the dispatcher (`moq_set_dispatcher`), give generated duration fields zero defaults, and include the generated C crate in Nightly `just rs tsan media`.
- **Cleanup and verification**: delete `rs/uniffi-bindgen`, `[tool.maturin]` from root `pyproject.toml`, and the `kixelated/uniffi-*` pins (archiving the forks and retiring [vendor-sync/uniffi](/quest/0.24/vendor-sync/uniffi.md) on the next cycle), run every wrapper check plus `just test interop --all`, and list every generated rename in PR `## Impact` for `MIGRATE.md`.

Public API: Stage 1 non-breaking alongside UniFFI; Stage 2 breaking in `moq-ffi` and every native language binding (generated names, C ABI types/callbacks, no Python sdist; earliest `0.24` breaking phase). Wire: none.

## Waiting

- kixel-ai/snek: complete native Apple, Windows, and Android SDK link verification ([`quest/m18/ffi-foreign-drivers.md`](https://github.com/kixel-ai/snek/blob/main/quest/m18/ffi-foreign-drivers.md)) so [`quest/m18/README.md`](https://github.com/kixel-ai/snek/blob/main/quest/m18/README.md) retires. Check that `quest/m18/ffi-foreign-drivers.md` and `quest/m18/README.md` are retired in `kixel-ai/snek`.
- kixel-ai/snek: publish a `snek` release carrying `#693`, `#754`, `#756`, `#762`, `#808`, and `ffi-foreign-drivers.md` fixes. Check that a published `kixel-ai/snek` release tag includes those commits with all platform tarballs and `SHA256SUMS`.

## Closes

- [#15067](https://github.com/moq-dev/moq/issues/15067)

## Related

- [#13782](https://github.com/moq-dev/moq/issues/13782) - prior issue that retired `quest/0.23/ffi-exporter.md` and created this quest
- [UniFFI generator forks are current](/quest/0.24/vendor-sync/uniffi.md) - stays synced until Stage 2 deletes UniFFI, then retires on the next cycle
- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - synchronized `snek.toml`, `flake.nix`, and `.github/actions/snek/` pin-bump pattern

# [L] Migrate moq-ffi off UniFFI to rattle2 snek ffi v2

## Goal

Migrate `moq-ffi` and all retained native language bindings (Python, Go, Swift, Kotlin, C++, and C) off UniFFI onto `kixel-ai/rattle2` `snek ffi` v2, deleting `rs/uniffi-bindgen`, `[tool.maturin]` from root `pyproject.toml`, and the `kixelated/uniffi-*` generator fork pins once `snek ffi` v2 meets all carried-over runtime, ABI, and release requirements.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md`, keep UniFFI supported for immediately useful FFI work, and gate the generator cutover plus exporter-dependent C/coverage/zero-copy/packaging quests in `parked/` behind `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) (rejected: blocking every dependent FFI quest on `snek ffi` v2; keeping `rust2`'s `ffi-exporter`).

Carried-over requirements from the retired `rust2` exporter plan (full history at [`quest/0.23/ffi-exporter.md@5f37ac6f4f`](https://github.com/moq-dev/moq/blob/5f37ac6f4f21de23f97c3ef06864ec4126080a8e/quest/0.23/ffi-exporter.md)):

- **Curated facade and API baseline**: export only the curated `moq-ffi` surface (not every internal `pub` item wholesale), diff every language's public API against the last UniFFI release, and attach/preserve the shared API baseline (`api.json`) for subsequent release checks.
- **Handle lifetime rules**: preserve `moq-ffi`'s broadcast ownership ([ffi-route-ownership](/quest/0.23/ffi-route-ownership.md): broadcast stays announced while any publishing handle is alive) and Go's post-`Close` `ErrClosed` behavior (no panic on concurrent close).
- **Kotlin and Android**: retain JVM and Android API 26+ handle-reachability protection ([GHSA-mrxp-mvfr-53r7](https://github.com/mozilla/uniffi-rs/security/advisories/GHSA-mrxp-mvfr-53r7)), keep the Android API 26 NDK/AAR floor for `rs/moq-video` MediaCodec, and keep publishing stripped AARs with signed provenance/symbols to self-hosted `maven.moq.dev` on Cloudflare R2 (`android-symbols.zip` live on GitHub Release before Maven upload).
- **Python**: keep the Python 3.11+ stable-ABI floor (wheels only, no sdist; delete `[tool.maturin]` from root `pyproject.toml`), preserve running-loop preference ([moq-dev/moq#7461](https://github.com/moq-dev/moq/pull/7461)), and preserve safe post-`fork` refusal and exit handling ([moq-dev/moq#12940](https://github.com/moq-dev/moq/issues/12940), `py/moq-ffi/tests/test_fork.py`).
- **Go**: destroy cancelled async results and errors ([moq-dev/moq#7397](https://github.com/moq-dev/moq/pull/7397)) and handle negative `time.Duration` without panicking.
- **Generated C**: emit GLib-style CamelCase types (`MoqError`, `MoqSession`), revert `MoqAudioEncoderFinished` to `MoqAudioEncoderFinish`, pass `bool cancelled` on every async callback with guaranteed single invocation on the dispatcher (`moq_set_dispatcher`), give generated duration fields zero defaults, and include the generated C crate in Nightly `just rs tsan media`.
- **Cleanup and verification**: delete `rs/uniffi-bindgen` and the `kixelated/uniffi-*` pins (archiving the forks and retiring [vendor-sync/uniffi](/quest/0.24/vendor-sync/uniffi.md) on the next cycle), run every wrapper check plus `just test interop --all`, and list every generated rename in PR `## Impact` for `MIGRATE.md`.

Public API: breaking in `moq-ffi` and every native language binding (generated names, C ABI types/callbacks, no Python sdist). Wire: none.

## Waiting

- kixel-ai/rattle2: `snek ffi` v2 ([`quest/m18/README.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m18/README.md)) ships native FFI generation for Python, Go, Swift, Kotlin, C++, and C (GLib-style CamelCase types, `bool cancelled` async callbacks, and borrowed/zero-copy buffer support). Check that `quest/m18/README.md` is retired in `kixel-ai/rattle2`.

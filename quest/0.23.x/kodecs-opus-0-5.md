# [S] Upgrade kodecs-opus to 0.5.0 with local AssertUnwindSafe containment

## Goal

Upgrade workspace `kodecs-opus` from `0.3.2` (`Cargo.toml:129` `0.3.0`) to published `0.5.0`, wrap only the owned `kodecs_opus::Encoder` inside `rs/moq-audio/src/encode/backend/libopus.rs` in `std::panic::AssertUnwindSafe` (matching `rs/moq-audio/src/decode/backend/oxideav.rs`), migrate `rs/moq-audio` to the typed `0.5.0` API and explicit `conceal_float` packet-loss concealment path, and verify unwind/reset behavior plus cross-target/FFI builds (`moq-ffi`, `libmoq`).

Non-goals: dropping `RefUnwindSafe` from `moq-audio` (`encode::backend::Backend` or published `Encoder`); adding `unsafe impl RefUnwindSafe` upstream in `moq-dev/kodecs`; folding this upgrade into Dependabot's 22-crate PR `#14934`; changing `moq-audio`'s public API or wire format.

## Plan

Imported 2026-12-29 from [#14937](https://github.com/moq-dev/moq/issues/14937).

Decided 2026-12-29 (triage, `/quest-import` of [#14937](https://github.com/moq-dev/moq/issues/14937)): ✅ plan `[S]` in `0.23.x` upgrading directly to published `kodecs-opus 0.5.0` with local `AssertUnwindSafe` containment on `Libopus.inner` (matching `oxideav.rs`), preserving `moq-audio`'s `RefUnwindSafe` contract without upstream `unsafe` while keeping `0.23.0`'s breaking cut lean (rejected: dropping `RefUnwindSafe` from `moq-audio`; adding `unsafe impl RefUnwindSafe` upstream in `kodecs-opus`; bumping only to `0.4.0` via `#14934`; inline Fix).

### Verified context on `origin/main`

- **Published upstream release**: `kodecs-opus 0.5.0` is published on crates.io (`2026-12-29T17:07:38Z`, not yanked; `moq-dev/kodecs` tag `kodecs-opus-v0.5.0`, commit `55785ac10f`, including [moq-dev/kodecs#815](https://github.com/moq-dev/kodecs/pull/815) typed codec settings and separate PLC, [#822](https://github.com/moq-dev/kodecs/pull/822) in-place initialization and rollback hardening, and [#823](https://github.com/moq-dev/kodecs/pull/823) vectorized DSP).
- **Manifest & sole consumer**: `Cargo.toml:129` (`kodecs-opus = "0.3.0"`, resolved to `0.3.2` in `Cargo.lock:3259-3260`; `[profile.dev.package.kodecs-opus]` at `Cargo.toml:304`). `rs/moq-audio/Cargo.toml:89` is the sole workspace consumer.
- **Unwind-safety boundary**: Since `kodecs-opus 0.4.0` (native Rattle port), the generated `OpusEncoder` stores internal state in `UnsafeCell`, so `kodecs_opus::Encoder` no longer implements `RefUnwindSafe` (failing `E0277` against `encode::backend::Backend: Send + std::panic::UnwindSafe + std::panic::RefUnwindSafe` at `rs/moq-audio/src/encode/backend/mod.rs:43`, pinned by `encoder_is_unwind_safe` at `rs/moq-audio/src/encode/encoder.rs:751-755`). `kodecs_opus::Decoder` already satisfies `decode::backend::Backend`'s unwind bounds. Local precedent is `rs/moq-audio/src/decode/backend/oxideav.rs:39-41`, which wraps only its owned `inner` decoder in `std::panic::AssertUnwindSafe`.

### Implementation steps

1. **Bump manifest, lockfile, and `workspace-hack`**:
   - Update `Cargo.toml:129` from `kodecs-opus = "0.3.0"` to `"0.5.0"`.
   - Refresh `Cargo.lock` and regenerate `rs/workspace-hack/Cargo.toml` (`cargo hakari generate`). Keep no local Cargo `[patch]` overrides.
2. **Wrap only the owned encoder in `AssertUnwindSafe`**:
   - Preserve `encode::backend::Backend: Send + std::panic::UnwindSafe + std::panic::RefUnwindSafe` (`rs/moq-audio/src/encode/backend/mod.rs:43`) and `encoder_is_unwind_safe` (`rs/moq-audio/src/encode/encoder.rs:751-755`).
   - In `rs/moq-audio/src/encode/backend/libopus.rs:18`, wrap only `inner: std::panic::AssertUnwindSafe<kodecs_opus::Encoder>` with a documented invariant comment mirroring `rs/moq-audio/src/decode/backend/oxideav.rs:39-41`: `Libopus` exclusively owns `inner`, its `&self` methods (`bitrate`, `delay`, `name` at `:148-159`) read cached fields without touching `inner`, all mutations require `&mut self` so no alias can observe partially mutated state, and `reset()` (`:134-136`) / `Encoder` error paths (`rs/moq-audio/src/encode/encoder.rs:485-490,510-515`) discard codec state.
3. **Migrate `rs/moq-audio` to the `kodecs-opus 0.5.0` typed API and explicit PLC**:
   - `rs/moq-audio/src/opus.rs:43-58,77-83,159,312-319`:
     - Remove the deleted `kodecs_opus::Error::Unimplemented` match arm in `error()` (`:77-83`, updating the doc comment at `:73-76`) and remove its test assertion in `only_argument_failures_are_unsupported` (`:312-319`).
     - Pass `kodecs_opus::SampleRate::Hz48000` to `kodecs_opus::packet::samples_per_frame` (`:159`).
     - Convert validated rate and channels (`:43-58`) to typed `kodecs_opus::SampleRate` and `kodecs_opus::Channels` (updating `rs/moq-audio/src/encode/encoder.rs:212` if `validate_rate` returns `Result<SampleRate, Error>`).
   - `rs/moq-audio/src/encode/backend/libopus.rs:18,51,65-72,88-90,116,134-136,169-187`:
     - Construct `kodecs_opus::Encoder::new(SampleRate, Channels, Application)` (`:51`) inside `AssertUnwindSafe`.
     - Pass `NonZeroU32` to `self.inner.set_bitrate(...)` (`:88-90`, guaranteed nonzero since `min >= 500`).
     - Drop `.map_err(...)` / `Result` handling on now-infallible `set_signal`, `set_dtx`, `bitrate` (`-> u32`), `lookahead` (`-> usize`) (`:65-72`), `in_dtx` (`-> bool`) (`:116`), and `reset` (`-> ()`) (`:134-136`).
     - Update tests at `:169-187` to pass `SampleRate::Hz48000` and `Channels::Mono` and drop `.unwrap()` on infallible `bitrate()`.
   - `rs/moq-audio/src/decode/backend/libopus.rs:48-58,92-102,150-165,196-197,301`:
     - Replace `Mapping::family0(...)` (`:48-49`) with `Mapping::mono()` / `Mapping::stereo()` and struct-literal `Mapping { streams, coupled, table }` (`:54-58`) with `Mapping::new(mapping.streams(), mapping.coupled(), mapping.table().to_vec()).map_err(|err| opus::error(err, "create"))?`.
     - Update `Decoder::new(SampleRate::Hz48000, &mapping)` (`:92`), infallible `inner.set_gain(Gain::from_q7_8(head.output_gain))` (`:94-96`), and `streams: mapping.streams()` (`:102`).
     - **Explicit PLC path at `:150-165` (`:162`)**: branch `packet.is_empty()` to `self.inner.conceal_float(&mut out)` and non-empty packets to `self.inner.decode_float(packet, &mut out)` (in `0.5.0`, `decode_float(&[], ...)` returns `Error::InvalidPacket`).
     - Update `reset()` (`:196-197`) to call infallible `self.inner.reset()` directly without `.map_err(...)`.
     - Update the `surround()` test encoder constructor at `:301` to pass `SampleRate::Hz48000` and `Channels::Mono`/`Channels::Stereo`.
   - `rs/moq-audio/src/encode/encoder.rs:810`: pass `kodecs_opus::SampleRate::Hz48000` to `kodecs_opus::packet::samples_per_frame`.
4. **Validation**:
   - Run `just rs test -p moq-audio` (and feature combinations), covering normal encode/decode, surround family 1, empty-packet PLC (`conceal_float`), `reset`/reconfigure, `encoder_is_unwind_safe`, and a new `catch_unwind` + `reset()`/drop regression test proving the backend discards state and stays usable after an unwind.
   - Verify cross-target and FFI consumers (`moq-ffi`, `libmoq`, and `just rs cross-lint-changed`) compile cleanly against the published `kodecs-opus 0.5.0` release, then run `just ci`.

Public API: none (`kodecs-opus` is an internal dependency; `moq-audio::encode::Encoder` preserves `UnwindSafe + RefUnwindSafe`). Wire: none.

## Closes

- [#14937](https://github.com/moq-dev/moq/issues/14937)

## Related

- [Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.24/replace-libav-with-kodecs-wasm.md) - planned WASM consumer of `kodecs-opus`

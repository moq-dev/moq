# [S] Remove the undefined behavior moq-opus's safe API reaches today

## Goal

Until [the safe Opus swap](/quest/m3/opus-safe/README.md) replaces the c2rust code, the paths
moq-audio reaches through `moq-opus`'s safe `Decoder` and `Encoder` create no aliased `&mut`,
no `&mut` over a caller's `&[u8]`, and no zeroed `&'static` reference. `cargo miri test -p
moq-opus` (or a Miri run of its decode tests) passes over SILK mono 48 kHz decode, concealment,
and decoder init and reset.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of PRs merged under quest v0.27.0 to v0.29.0. None misbehaves on
today's compiler, but each is undefined behavior behind a safe API that decodes network packets,
so the optimizer may break it at any time. The fixing PR lists each culprit under
`## Caused by`.

- **Mono SILK resampling aliases its output buffer.** With mono output below 48 kHz,
  `rs/moq-opus/src/silk/dec_API.rs:389` creates a live `&mut` slice over `samplesOut`, `:401`
  then reads `samplesOut` through the raw pointer, and the slice is used at `:421`. Move the
  `resample_out_ptr` binding (`:386-390`) below the `delay_stack_alloc` copy (after `:410`).
  Caused by [moq-dev/moq#9578](https://github.com/moq-dev/moq/pull/9578) (found by reviewer).
- **SILK init and reset build zeroed references.** `silk_init_decoder` memsets
  `silk_decoder_state` (`rs/moq-opus/src/silk/init_decoder.rs:15`), which holds `&'static`
  table fields (`structs.rs:79-89`), on every init and reset (`opus_decoder.rs:147`, `:386`,
  `:918`; `dec_API.rs:56`, `:100`). Make those fields `Option<&'static ...>` set by
  `silk_decoder_set_fs`, or write a complete typed default state through a raw pointer
  (`ptr::write`) before any reference to it exists: `opus_decoder_init` zeroes the whole
  allocation first, and `silk_InitDecoder` (`dec_API.rs:56-59`) already forms `&mut` over each
  zeroed channel state, so a typed default written only inside `silk_init_decoder` is too late. Caused by [moq-dev/moq#9578](https://github.com/moq-dev/moq/pull/9578) (found
  by reviewer).
- **Decoding borrows the caller's packet as `&mut`.** The safe `decode_float(&self, packet:
  &[u8])` passes `packet.as_ptr()` down, and `rs/moq-opus/src/src/opus_decoder.rs:297` and
  `rs/moq-opus/src/celt/celt_decoder.rs:925` turn it into `&mut [u8]` through
  `from_raw_parts_mut`, because `ec_ctx.buf` is `&'a mut [u8]` (`entcode.rs:16`) and
  `ec_dec_init` takes `&mut [u8]` (`entdec.rs:44`). Give the decoder a context over `&'a [u8]`
  (or make `ec_ctx` generic over its buffer) and build the input with `slice::from_raw_parts`;
  the encoder keeps `&mut [u8]`. Caused by
  [moq-dev/moq#9797](https://github.com/moq-dev/moq/pull/9797) (found by reviewer).

Skip any bullet whose code the picked safe path has already replaced by the time this starts.

Public API: none. Wire: none.

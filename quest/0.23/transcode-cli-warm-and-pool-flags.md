# [XS] Expose --encoder-warm and --decoder-pool flags on moq transcode

## Goal

Expose `--encoder-warm` (conflicting with `--encoder-sessions` at CLI parse time) and `--decoder-pool <N>` on `moq transcode`, wiring them into `moq_transcode::Config` and documenting the decoder pool's default 1920x1088 coded-picture cap.

Non-goals: adding a CLI flag for `PoolConfig::max_picture`, modifying `moq-transcode` or `moq-video` pool internals, or changing cold-start defaults when neither flag is passed.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12971](https://github.com/moq-dev/moq/issues/12971)):
- ✅ Expose `--encoder-warm` (conflicting with `--encoder-sessions` at parse time) and `--decoder-pool <N>` on `moq transcode` in a follow-up PR once [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845) lands, documenting the decoder pool's default 1920x1088 frame cap (`PoolConfig::new`, `rs/moq-video/src/decode/pool.rs:26-43` in `#12845`) (rejected: folding the CLI flags into draft PR `#12845`).

Guidance:

1. **Add CLI flags (`rs/moq-cli/src/transcode.rs:78,262`)**:
   - Add `--encoder-warm` (`bool`) with `#[usage(long, conflicts("--encoder-sessions"))]` and wire `config.encoder.warm = args.encoder_warm;`.
   - Add `--decoder-pool <N>` (`Option<std::num::NonZeroUsize>`) and wire `if let Some(max_idle) = args.decoder_pool { config.decoder.pool = Some(moq_video::decode::Pool::new(moq_video::decode::PoolConfig::new(max_idle))); }`.
   - In the `--decoder-pool` flag help comment, document that pooled NVDEC decoders allocate buffers for coded pictures up to 1920x1088 by default (portrait 1080x1920 and larger streams bypass the pool and open their own decoder).
   - Note: [moq-dev/moq#12846](https://github.com/moq-dev/moq/pull/12846) also edits `rs/moq-cli/src/transcode.rs`; rebase or merge cleanly against whichever lands first.
2. **Update CLI docs (`doc/bin/cli.md`)**:
   - Document `--encoder-warm` (noting it conflicts with `--encoder-sessions`) and `--decoder-pool <N>` (including the 1920x1088 default frame cap and NVDEC pooling scope) under `## Transcode`.
3. **Tests**:
   - Add CLI arg parsing tests in `rs/moq-cli/src/transcode.rs` verifying `--encoder-warm`, `--decoder-pool 2`, rejection of `--decoder-pool 0`, and parse-time conflict rejection of `--encoder-warm --encoder-sessions 2`.

Public API: additive CLI flags (`--encoder-warm`, `--decoder-pool <N>` on `moq transcode`). Wire: none.

## Required

- [Decoder pool and warm encoders in moq-transcode with an enum lifecycle config](/quest/0.23/transcode-warm-pool.md) - re-lands warm encoders and decoder pool with an enum config after `#12845` is reverted from `0.22.x` in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)

## Related

- [Prove moq-transcode rung, warm-session, and billing lifecycle with klaw](/quest/0.24/kla-non-core/transcode-lifecycle.md) - formal lifecycle proof covering warm encoders and decoder pool

## Closes

- [#12971](https://github.com/moq-dev/moq/issues/12971)
